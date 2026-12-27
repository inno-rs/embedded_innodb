//! Pages in the prefix format (docs/design/page-format.md): random changes,
//! each compared with a model, checked by `page_validate`, and replayed from
//! its redo records.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_NOT_NULL, DATA_ROLL_PTR, DATA_SYS, DATA_TRX_ID,
            DFieldBuilder, DTuple,
        },
        innodb::innodb0types::UNIV_PAGE_SIZE,
        log::log0apply::{btr_page_reorganize_low, mlog_index_desc},
        log::log0recv::MlogBody,
        mtr::mtr0types::MlogType,
        page::{
            page0cur::{
                PAGE_CUR_LE, page_cur_delete_rec, page_cur_delete_rec_logged,
                page_cur_insert_rec_logged, page_cur_search,
                page_cur_tuple_insert_logged,
            },
            page0key::{page_rec_get_offsets, page_rec_to_owned},
            page0page::*,
            page0redo_tests::tests::{Recs, replay_diff},
            page0types::NoLog,
        },
        rem::{
            rem0key::KeyCol,
            rem0rec::{
                REC_STATUS_NODE_PTR, btr_rec_set_deleted_flag,
                rec_convert_dtuple_to_owned, rec_get_heap_no,
                rec_get_info_bits, rec_get_nth_field, rec_get_offsets,
            },
            rem0types::{
                DICT_CLUSTERED, DICT_NORMALIZED, DICT_UNIQUE, FieldDef,
                IndexDef,
            },
        },
        tests::{
            test0rules::{Plant, plant},
            test0utils::{kv_index, kv_key, kv_tuple},
        },
    };

    fn binary() -> FieldDef {
        FieldDef::new(DATA_BINARY as u16, DATA_NOT_NULL as u32, 300, true)
    }

    /// A normalised index with a key of `n` byte strings: a clustered one
    /// with the system columns and a value, or a secondary one with a
    /// restore field.
    fn index(n: usize, clust: bool) -> IndexDef {
        let mut fields = vec![FieldDef::encoded(0); n];
        let mut type_ = DICT_NORMALIZED;
        if clust {
            type_ |= DICT_CLUSTERED | DICT_UNIQUE;
            for (prtype, len) in [(DATA_TRX_ID, 6), (DATA_ROLL_PTR, 7)] {
                let prtype = (prtype | DATA_NOT_NULL) as u32;
                fields.push(FieldDef::new(DATA_SYS as u16, prtype, len, true));
            }
            fields.push(binary());
        } else {
            fields.push(FieldDef::encoded(0));
        }
        let mut index = IndexDef::new(7, 0, 3, true, type_, n, fields);
        index.restore = !clust;
        index
    }

    fn encode(v: &[u8]) -> Vec<u8> {
        let mut key = Vec::new();
        KeyCol::of(&binary())
            .encode(Some(v), &mut key, &mut Vec::new())
            .unwrap();
        key
    }

    /// A row: the key fields, then bytes that aren't 0 in all other fields.
    fn tuple(index: &IndexDef, key: &[Vec<u8>], value: usize) -> DTuple {
        let mut t = DTuple::new(index.fields.len());
        for (i, def) in index.fields.iter().enumerate() {
            let len =
                if def.fixed_len > 0 { def.fixed_len.into() } else { value };
            let data = key.get(i).cloned().unwrap_or(vec![0xEE; len]);
            t.fields[i] = DFieldBuilder::default()
                .len(data.len())
                .data(data)
                .dtype(def.dtype())
                .build()
                .unwrap();
        }
        t.n_fields_cmp = key.len();
        t
    }

    /// The high key that a neighbour beginning with `key` gives.
    fn high_key(index: &IndexDef, key: &[Vec<u8>]) -> (Vec<u8>, usize) {
        let mut t = tuple(index, key, 0);
        t.fields.truncate(key.len());
        t.fields.push(
            DFieldBuilder::default()
                .len(4)
                .data(vec![0xEE; 4])
                .dtype(FieldDef::encoded(4).dtype())
                .build()
                .unwrap(),
        );
        t.n_fields = t.fields.len();
        t.info_bits = REC_STATUS_NODE_PTR as usize;
        page_build_high_key(index, &t).unwrap()
    }

    fn new_page() -> Vec<u8> {
        let mut p = vec![0xAA; UNIV_PAGE_SIZE];
        page_create_prefix(&mut p).unwrap();
        page_set_level(&mut p, 0);
        p
    }

    fn insert(
        p: &mut [u8],
        index: &IndexDef,
        t: &DTuple,
        recs: &mut Recs,
    ) -> bool {
        let at = page_cur_search(p, index, t, PAGE_CUR_LE).unwrap();
        page_cur_tuple_insert_logged(p, at, index, t, 0, recs)
            .unwrap()
            .is_some()
    }

    fn common(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b).take_while(|(a, b)| a == b).count()
    }

    /// What must be on the page.
    #[derive(Default)]
    struct Model {
        /// The keys. (The page has them in the same order.)
        keys: BTreeSet<Vec<u8>>,
        shared: Vec<u8>,
        /// The high key and the size of its header.
        high: Option<(Vec<u8>, usize)>,
        flags: u8,
    }

    impl Model {
        /// Whether all keys, and `key` too, are below the high key.
        fn is_below_high(&self, key: &[u8]) -> bool {
            self.high.as_ref().is_none_or(|(b, header)| key < &b[*header..])
        }

        fn insert(&mut self, key: &[u8]) {
            let n = match self.keys.is_empty() {
                true => key.len().min(32),
                false => common(&self.shared, key),
            };
            self.shared = key[..n].to_vec();
            self.keys.insert(key.to_vec());
        }

        /// The page is built anew, with the keys that are left.
        fn rebuild(&mut self) {
            self.shared.clear();
            for k in std::mem::take(&mut self.keys) {
                self.insert(&k);
            }
        }

        /// Compares the keys, the tail and the directory. Finds the keys
        /// and the slots without the functions that are tested.
        fn check(&self, p: &[u8], index: &IndexDef) -> Result<(), String> {
            let key = |rec| {
                let offsets =
                    rec_get_offsets(p, rec, index, usize::MAX).unwrap();
                (0..index.n_uniq)
                    .flat_map(|i| {
                        rec_get_nth_field(p, rec, &offsets, i).unwrap()
                    })
                    .copied()
                    .collect::<Vec<u8>>()
            };
            let recs = page_get_user_recs(p).unwrap();
            if !recs.iter().map(|&r| key(r)).eq(self.keys.iter().cloned()) {
                return Err("model: other keys".into());
            }
            let n = self.shared.len();
            let mut tail = self.shared.clone();
            tail.resize(32, 0);
            tail.extend([n as u8, self.flags]);
            let (high, header) = self.high.clone().unwrap_or_default();
            tail.extend((high.len() as u16).to_be_bytes());
            tail.extend((header as u16).to_be_bytes());
            tail.extend([0, 0]);
            if p[16336..16376] != tail {
                return Err("model: tail".into());
            }
            let end = 16336 - high.len();
            if p[end..16336] != high {
                return Err("model: high key".into());
            }
            for i in 0..page_dir_get_n_slots(p) {
                let slot = &p[end - 6 * (i + 1)..][..6];
                let rec = usize::from(u16::from_be_bytes([slot[4], slot[5]]));
                let mut want = match page_rec_is_user_rec(rec) {
                    true => key(rec)[n..].to_vec(),
                    false => vec![],
                };
                want.resize(want.len().max(4), 0);
                if slot[..4] != want[..4] {
                    return Err(format!("model: prefix of slot {i}"));
                }
            }
            Ok(())
        }
    }

    /// How often something interesting happened.
    #[derive(Debug, Default)]
    struct Seen {
        cut: usize,
        longest: usize,
        full: usize,
        slots: usize,
        high: usize,
        no_room: usize,
    }

    /// Random changes of one page.
    fn run(seed: u64, seen: &mut Seen) -> Result<(), String> {
        let rng = &mut ChaCha8Rng::seed_from_u64(seed);
        let n_cols = rng.random_range(1..3);
        let index = index(n_cols, rng.random());
        // Most keys begin with the same bytes, and some end soon after.
        let base = vec![b'x'; rng.random_range(0..40)];
        // Every other page gets full.
        let fill = seed % 2 == 0;
        let value = if fill { 290 } else { rng.random_range(1..250) };
        let mut p = new_page();
        let mut model = Model::default();
        let key = |rng: &mut ChaCha8Rng| {
            let mut v = base.clone();
            if rng.random_bool(0.01) {
                v.truncate(rng.random_range(0..=v.len()));
            }
            let end = rng.random_range(0..5);
            v.extend((0..end).map(|_| rng.random_range(b'a'..b'e')));
            let mut key = vec![encode(&v)];
            if n_cols == 2 {
                let v: u8 = rng.random_range(0..3);
                key.push(encode(&vec![v; v.into()]));
            }
            key
        };
        for _ in 0..300 {
            let before = p.clone();
            let mut recs = Recs::new();
            let user = page_get_user_recs(&p).unwrap();
            let nth = rng.random_range(0..=user.len());
            let rec = user.get(nth).copied();
            // The page whose redo records these are.
            let mut from = before.clone();
            let op = match fill && rng.random_bool(0.9) {
                true => rng.random_range(0..20) / 19 * 97,
                false => rng.random_range(0..100),
            };
            match op {
                0..75 => {
                    let key = key(rng);
                    let bytes = key.concat();
                    if model.keys.contains(&bytes)
                        || !model.is_below_high(&bytes)
                    {
                        continue;
                    }
                    let len = rng.random_range(0..=value);
                    let t = tuple(&index, &key, len);
                    if insert(&mut p, &index, &t, &mut recs) {
                        let old = model.shared.len();
                        model.insert(&bytes);
                        seen.cut += usize::from(model.shared.len() < old);
                    } else {
                        seen.full += 1;
                    }
                }
                75..90 => {
                    let Some(rec) = rec else { continue };
                    let offsets =
                        rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
                    page_cur_delete_rec_logged(
                        &mut p, None, rec, &index, &offsets, &mut recs,
                    )
                    .unwrap();
                    let key = model.keys.iter().nth(nth).unwrap().clone();
                    model.keys.remove(&key);
                }
                op @ 90..94 => {
                    let Some(rec) = rec else { continue };
                    let key = model.keys.iter().nth(nth).unwrap().clone();
                    let end = model.keys.split_off(&key);
                    if op < 92 {
                        page_delete_rec_list_end_logged(
                            &mut p, None, rec, &index, None, &mut recs,
                        )
                        .unwrap();
                    } else {
                        page_delete_rec_list_start_logged(
                            &mut p, None, rec, &index, &mut recs,
                        )
                        .unwrap();
                        model.keys = end;
                    }
                }
                op @ 94..97 => {
                    // The page is replaced by a new one with a part of its
                    // records.
                    let Some(rec) = rec else { continue };
                    let key = model.keys.iter().nth(nth).unwrap().clone();
                    let end = model.keys.split_off(&key);
                    from = new_page();
                    let mut dst = from.clone();
                    if op < 96 {
                        page_copy_rec_list_end_logged(
                            &mut dst, &p, rec, &index, &mut recs,
                        )
                        .unwrap();
                        model.keys = end;
                    } else {
                        page_copy_rec_list_start_logged(
                            &mut dst, &p, rec, &index, &mut recs,
                        )
                        .unwrap();
                    }
                    model.rebuild();
                    (model.high, model.flags) = (None, 0);
                    p = dst;
                }
                97..98 => {
                    let mut key = key(rng);
                    // Now and then a long one.
                    let more = rng.random_range(0..5) / 4 * 1500;
                    key[0].splice(0..0, vec![b'y'; more]);
                    let high = high_key(&index, &key);
                    let high = rng.random_bool(0.8).then_some(high);
                    let old = std::mem::replace(&mut model.high, high);
                    let last = model.keys.last();
                    if last.is_some_and(|k| !model.is_below_high(k)) {
                        model.high = old;
                        continue;
                    }
                    let flags = rng.random_range(0..2);
                    let high = model
                        .high
                        .as_ref()
                        .map(|(bytes, h)| HighKey { bytes, header: *h });
                    if page_set_high_key_logged(&mut p, high, flags, &mut recs)
                    {
                        model.flags = flags;
                        seen.high += 1;
                    } else {
                        assert!(p == before && recs.is_empty());
                        model.high = old;
                        seen.no_room += 1;
                    }
                }
                _ => {
                    btr_page_reorganize_low(&mut p, &index).unwrap();
                    recs.push((
                        MlogType::MLogCompPageReorganize,
                        MlogBody::PageReorganize {
                            index: mlog_index_desc(&index),
                        },
                    ));
                    model.rebuild();
                }
            }
            seen.longest = seen.longest.max(model.shared.len());
            seen.slots = seen.slots.max(page_dir_get_n_slots(&p));
            page_validate(&p, &index)
                .map_err(|e| format!("page_validate: {e}"))?;
            model.check(&p, &index)?;
            if let Some(e) = replay_diff(&from, &p, recs) {
                return Err(format!("replay: {e}"));
            }
        }
        Ok(())
    }

    #[test]
    fn random_changes() {
        let mut seen = Seen::default();
        for seed in 0..60 {
            run(seed, &mut seen)
                .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
        assert!(seen.cut > 50 && seen.full > 50, "{seen:?}");
        assert!(seen.longest == 32 && seen.slots > 10, "{seen:?}");
        assert!(seen.high > 50 && seen.no_room > 0, "{seen:?}");
    }

    /// `page_validate` finds the wrong prefixes, not only the model. Only
    /// the model knows that there was a high key.
    #[test]
    fn planted_mistakes_are_found() {
        for (bug, what) in [
            (Plant::SlotsNotComputedAgain, "has a wrong prefix"),
            (Plant::PrefixBehindKey, "has a wrong prefix"),
            (Plant::HighKeyLost, "model: tail"),
        ] {
            plant(Some(bug));
            let found = (0..20).any(|seed| {
                run(seed, &mut Seen::default())
                    .is_err_and(|e| e.contains(what))
            });
            plant(None);
            assert!(found, "{bug:?}");
        }
    }

    /// The bytes of the design document.
    #[test]
    fn golden_bytes() {
        let index = index(1, true);
        let mut p = new_page();
        assert_eq!(page_header_get_field(&p, PAGE_N_HEAP), 0xC002);
        assert_eq!(page_dir_get_n_heap(&p), 2);
        assert_eq!(page_get_free_space_of_empty(&p), 16204);
        assert_eq!(p[16336..16376], [0; 40]);
        assert_eq!(
            p[16324..16336],
            [0, 0, 0, 0, 0, 0x70, 0, 0, 0, 0, 0, 0x63]
        );
        // The slot is split at the ninth record, and the new one points to
        // the fourth. Its key has 2 bytes after the shared prefix.
        for v in [
            &b"ab"[..],
            b"aba",
            b"abb",
            b"abc",
            b"abd",
            b"abe",
            b"abf",
            b"abg",
        ] {
            let t = tuple(&index, &[encode(v)], 5);
            assert!(insert(&mut p, &index, &t, &mut Recs::new()));
        }
        page_validate(&p, &index).unwrap();
        assert_eq!(page_dir_get_n_slots(&p), 3);
        assert_eq!(p[16336..16370], *b"ab\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x02\0");
        assert_eq!(p[16324..16328], *b"c\0\0\0");
        let high = high_key(&index, &[encode(b"ac")]);
        assert_eq!(high, (b"\x04\0\0\x01\0\0ac\0\0".to_vec(), 6));
        let (bytes, header) = (&high.0[..], high.1);
        let key = HighKey { bytes, header };
        assert!(page_set_high_key(&mut p, Some(key), PAGE_UNFINISHED));
        page_validate(&p, &index).unwrap();
        assert_eq!(p[16326..16336], *bytes);
        assert_eq!(p[16369..16376], [1, 0, 10, 0, 6, 0, 0]);
        assert_eq!(p[16314..16318], *b"c\0\0\0");
        assert_eq!(page_get_high_key(&p), Some(key));
        assert_eq!(page_get_high_key_rec(&p), Some(16332));
        assert!(page_is_unfinished(&p));
        assert_eq!(page_get_free_space_of_empty(&p), 16204 - 10);
        // The heap number keeps both flags.
        assert_eq!(page_header_get_field(&p, PAGE_N_HEAP), 0xC000 + 10);
    }

    #[test]
    fn validate_finds_damage() {
        let index = index(1, true);
        let mut p = new_page();
        for i in 0..30u8 {
            let t = tuple(&index, &[encode(&[b'k', b'a' + i])], 5);
            assert!(insert(&mut p, &index, &t, &mut Recs::new()));
        }
        page_validate(&p, &index).unwrap();
        let first = page_get_user_recs(&p).unwrap()[0];
        let slot = |n: usize| 16336 - 6 * (n + 1);
        let last = page_dir_get_n_slots(&p) - 1;
        for (at, what) in [
            (16336, "doesn't begin with the shared prefix"),
            (first, "doesn't begin with the shared prefix"),
            (16340, "aren't 0"),
            (16375, "aren't 0"),
            (slot(0), "slot 0 of infimum or supremum has a key"),
            (slot(last) + 3, "of infimum or supremum has a key"),
            (slot(1), "dir slot 1 has a wrong prefix"),
            (slot(2) + 3, "dir slot 2 has a wrong prefix"),
        ] {
            let mut bad = p.clone();
            bad[at] ^= 1;
            let e = page_validate(&bad, &index).unwrap_err();
            assert!(e.contains(what), "{at}: {e}");
        }
        for (at, bytes, what) in [
            (16368, &[33][..], "shared prefix of 33 bytes"),
            (16369, &[4], "aren't 0"),
            (16370, &[0, 5, 0, 5], "high key of 5 bytes"),
            (16370, &[0, 0, 0, 5], "high key of 0 bytes"),
            (16370, &[0x0B, 0xFD, 0, 6], "high key of 3069 bytes"),
            (16370, &[0xFF, 0xFF, 0, 6], "nonsensical"),
            // More slots than fit on a page.
            (PAGE_HEADER + PAGE_N_DIR_SLOTS, &[0x0F, 0xFF], "nonsensical"),
            (PAGE_HEADER + PAGE_N_HEAP, &[0x40, 0x20], "redundant"),
        ] {
            let mut bad = p.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            let e = page_simple_validate(&bad).unwrap_err();
            assert!(e.contains(what), "{at}: {e}");
        }
        // The last key is not below the high key, and a high key that is
        // shorter than its header says.
        let (bytes, header) = high_key(&index, &[encode(&[b'k', b'a' + 29])]);
        assert!(page_set_high_key(
            &mut p,
            Some(HighKey { bytes: &bytes, header }),
            0
        ));
        let e = page_validate(&p, &index).unwrap_err();
        assert!(e.contains("isn't below the high key"), "{e}");
        p[16336 - bytes.len()] -= 1;
        let e = page_validate(&p, &index).unwrap_err();
        assert!(e.contains("key of 3 bytes in the high key"), "{e}");
    }

    /// Both limits of a truncated page: the bytes of the design document, a
    /// reorganisation, replay, a low key without room, and wrong keys.
    #[test]
    fn limits_of_a_truncated_page() {
        let index = index(1, true);
        let mut p = vec![0xAA; UNIV_PAGE_SIZE];
        page_create_truncated(&mut p).unwrap();
        page_set_level(&mut p, 0);
        assert!(page_is_truncated(&p) && page_has_prefixes(&p));
        assert_eq!(p[16336..16376][33], PAGE_TRUNCATED);
        assert_eq!(page_get_low_key(&p), LowKey::default());
        let empty = p.clone();
        let mut recs = Recs::new();
        for v in [&b"b"[..], b"bc", b"c"] {
            let t = tuple(&index, &[encode(v)], 5);
            assert!(insert(&mut p, &index, &t, &mut recs));
        }
        let low = LowKey { bytes: b"abc".to_vec(), cut: false };
        let mut set = |p: &mut [u8], low: &LowKey, high: &[u8], unfinished| {
            page_set_limits_logged(p, &index, low, high, unfinished, &mut recs)
                .unwrap()
                .is_some()
        };
        assert!(set(&mut p, &low, b"ca", true));
        assert_eq!(p[16331..16336], *b"abcca");
        assert_eq!(p[16369..16376], [3, 0, 2, 0, 0, 0, 3]);
        assert_eq!(page_get_free_space_of_empty(&p), 16204 - 5);
        page_validate(&p, &index).unwrap();
        // Only the flag changes.
        assert!(set(&mut p, &low, b"ca", false));
        assert_eq!(page_get_low_key(&p), low);
        assert_eq!(page_get_high_key(&p).unwrap().bytes, b"ca");
        assert!(!page_is_unfinished(&p));
        assert_eq!(recs.last().unwrap().0, MlogType::MLog1Byte);
        assert_eq!(replay_diff(&empty, &p, recs), None);

        let before = page_get_user_recs(&p).unwrap().len();
        btr_page_reorganize_low(&mut p, &index).unwrap();
        page_validate(&p, &index).unwrap();
        assert_eq!(page_get_user_recs(&p).unwrap().len(), before);
        assert_eq!(page_get_low_key(&p), low);
        assert_eq!(page_get_high_key(&p).unwrap().bytes, b"ca");

        for (low, high, what) in [
            (&b"bb"[..], &b"ca"[..], "is below the low key"),
            (b"a", b"bb", "isn't below the high key"),
            (b"d", b"ca", "the low key isn't below the high key"),
        ] {
            let mut bad = p.clone();
            let low = LowKey { bytes: low.to_vec(), cut: false };
            page_set_limits(&mut bad, &index, &low, high, false)
                .unwrap()
                .unwrap();
            let e = page_validate(&bad, &index).unwrap_err();
            assert!(e.contains(what), "{e}");
        }
        // What both limits have in common stays, also when the high key
        // changes later.
        let part = |b: &[u8]| LowKey { bytes: b.to_vec(), cut: true };
        assert_eq!(low.without_room(b"abx"), part(b"ab"));
        assert_eq!(part(b"ab").without_room(b"ac"), part(b"a"));
        assert_eq!(low.without_room(b""), part(b""));
        // Without room, the page only says that there is a limit.
        let cut = LowKey { bytes: vec![], cut: true };
        page_set_limits(&mut p, &index, &cut, b"ca", false).unwrap().unwrap();
        page_validate(&p, &index).unwrap();
        assert_eq!(page_get_low_key(&p), cut);
        assert_eq!(p[16369..16376], [6, 0, 2, 0, 0, 0, 0]);
        for (at, byte, what) in
            [(16373, 3, "3 left out"), (16375, 1, "limits of 1 and 2")]
        {
            let mut bad = p.clone();
            bad[at] = byte;
            let e = page_simple_validate(&bad).unwrap_err();
            assert!(e.contains(what), "{e}");
        }
    }

    /// Limits that make the records longer or shorter: they stay the same
    /// records, and replay makes the same page.
    #[test]
    fn limits_change_what_is_left_out() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        // Limits that end in the first field, behind it, and in the second.
        let limits = [
            (vec![], vec![]),
            (encode(b"kaaaaa"), encode(b"kzz")),
            (encode(b"kmmmaa"), encode(b"kmmmzz")),
            ([encode(b"kmmmm"), encode(b"")].concat(), {
                [encode(b"kmmmm"), encode(b"zz")].concat()
            }),
            ([encode(b"kmmmm"), encode(b"mmma")].concat(), {
                [encode(b"kmmmm"), encode(b"mmmz")].concat()
            }),
        ];
        let mut seen = BTreeSet::new();
        for clust in [true, false] {
            let index = index(2, clust);
            let mut p = vec![0xAA; UNIV_PAGE_SIZE];
            page_create_truncated(&mut p).unwrap();
            page_set_level(&mut p, 0);
            for i in 0..60u32 {
                let mut second = b"mmmm".to_vec();
                second.extend(i.wrapping_mul(0x9E37_79B9).to_be_bytes());
                let key = [encode(b"kmmmm"), encode(&second)];
                let value = rng.random_range(0..90);
                let t = tuple(&index, &key, value);
                assert!(insert(&mut p, &index, &t, &mut Recs::new()));
            }
            // Heap numbers in another order, a delete mark, and garbage.
            for n in [3, 17, 40] {
                let rec = page_get_user_recs(&p).unwrap()[n];
                let offsets =
                    page_rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
                page_cur_delete_rec(&mut p, None, rec, &index, &offsets)
                    .unwrap();
            }
            let marked = page_get_user_recs(&p).unwrap()[5];
            btr_rec_set_deleted_flag(&mut p, None, marked, true, true);
            // The whole records without their heap numbers and links.
            let whole = |p: &[u8]| -> Vec<(u8, Vec<u8>)> {
                let recs = page_get_user_recs(p).unwrap();
                let whole = |&rec: &usize| {
                    let offsets =
                        page_rec_get_offsets(p, rec, &index, usize::MAX)
                            .unwrap();
                    let (buf, at, _) =
                        page_rec_to_owned(p, rec, offsets).unwrap();
                    (rec_get_info_bits(p, rec, true), buf[at..].to_vec())
                };
                recs.iter().map(whole).collect()
            };
            let heap_nos = |p: &[u8]| -> Vec<usize> {
                let recs = page_get_user_recs(p).unwrap();
                recs.iter().map(|&r| rec_get_heap_no(p, r, true)).collect()
            };
            let rows = whole(&p);
            for i in 0..40 {
                let (low, high) = &limits[rng.random_range(0..limits.len())];
                let cut = page_get_n_left_out(&p) > 0 && i % 7 == 0;
                let low = match cut {
                    true => LowKey { cut, ..page_get_low_key(&p) },
                    false => LowKey { bytes: low.clone(), cut },
                };
                let (before, mut recs) = (p.clone(), Recs::new());
                let old = page_get_n_left_out(&p);
                let map = page_set_limits_logged(
                    &mut p,
                    &index,
                    &low,
                    high,
                    i % 2 == 0,
                    &mut recs,
                );
                let map = map.unwrap().unwrap();
                let new = page_get_n_left_out(&p);
                seen.insert(new);
                assert_eq!(new, common(&low.bytes, high));
                assert_eq!(whole(&p), rows);
                assert_eq!(map.is_empty(), old == new);
                if !map.is_empty() {
                    let (from, to): (Vec<_>, Vec<_>) = map.into_iter().unzip();
                    // Infimum and supremum are at both ends.
                    let all = 1..from.len() - 1;
                    assert_eq!(from[all.clone()], heap_nos(&before));
                    assert_eq!(to[all], heap_nos(&p));
                }
                assert_eq!(replay_diff(&before, &p, recs), None);
                page_validate(&p, &index).unwrap();

                let before = p.clone();
                btr_page_reorganize_low(&mut p, &index).unwrap();
                assert_eq!(whole(&p), rows);
                assert_eq!(page_get_low_key(&p), page_get_low_key(&before));
                page_validate(&p, &index).unwrap();
            }

            // Copies between pages that leave out another number of bytes.
            for (low, high) in &limits {
                let low = LowKey { bytes: low.clone(), cut: false };
                let mut dst = vec![0xAA; UNIV_PAGE_SIZE];
                page_create_truncated(&mut dst).unwrap();
                page_set_level(&mut dst, 0);
                page_set_limits(&mut dst, &index, &low, high, false)
                    .unwrap()
                    .unwrap();
                let empty = dst.clone();
                let first = page_get_infimum_rec(&p);
                let mut recs = Recs::new();
                page_copy_rec_list_end_logged(
                    &mut dst, &p, first, &index, &mut recs,
                )
                .unwrap();
                assert_eq!(whole(&dst), rows);
                assert_eq!(replay_diff(&empty, &dst, recs), None);
                page_validate(&dst, &index).unwrap();

                let (mut dst, mut recs) = (empty.clone(), Recs::new());
                let end = page_get_supremum_rec(&p);
                page_copy_rec_list_start_logged(
                    &mut dst, &p, end, &index, &mut recs,
                )
                .unwrap();
                assert_eq!(whole(&dst), rows);
                assert_eq!(replay_diff(&empty, &dst, recs), None);
                page_validate(&dst, &index).unwrap();
            }
            // Limits whose common bytes the keys don't begin with, also if
            // the page leaves out as many bytes already.
            for (low, high) in [(b"kaaaaa", b"kzz"), (b"kmmmaa", b"kmz")] {
                let limit =
                    |bytes: &[u8]| LowKey { bytes: encode(bytes), cut: false };
                page_set_limits(&mut p, &index, &limit(low), high, false)
                    .unwrap()
                    .unwrap();
                let before = p.clone();
                let other = limit(b"xaaaaa");
                let e = page_set_limits(&mut p, &index, &other, b"xz", false);
                assert!(e.is_err() && p == before);
            }
        }
        // Nothing, inside of a field, and more than the first one.
        assert_eq!(seen, BTreeSet::from([0, 1, 4, 7, 10]));
    }

    /// The space that is kept free for the directory is enough.
    #[test]
    fn a_full_page_keeps_its_directory() {
        let index = kv_index(true);
        let mut p = new_page();
        let mut n = 0;
        while insert(
            &mut p,
            &index,
            &kv_tuple(&index, n, None),
            &mut Recs::new(),
        ) {
            n += 1;
        }
        page_validate(&p, &index).unwrap();
        // Take away every other record, so that slots merge, and fill the
        // page again.
        for k in (0..n).step_by(2) {
            let rec =
                page_cur_search(&p, &index, &kv_key(&index, k), PAGE_CUR_LE)
                    .unwrap();
            let offsets =
                rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
            page_cur_delete_rec_logged(
                &mut p, None, rec, &index, &offsets, &mut NoLog,
            )
            .unwrap();
        }
        page_validate(&p, &index).unwrap();
        for k in (0..n).step_by(2) {
            let t = kv_tuple(&index, k, None);
            assert!(insert(&mut p, &index, &t, &mut Recs::new()));
        }
        page_validate(&p, &index).unwrap();
        assert_eq!(page_get_n_recs(&p), n as usize);
    }

    /// The records of a page in the truncated format, for the tests of insert.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        Clust,
        Sec,
        NodePtr,
    }

    /// A page with a high key that leaves out the first `n` bytes of its keys,
    /// because its low key has no more.
    fn truncated_page(high: &[u8], n: usize) -> Vec<u8> {
        let mut p = vec![0xAA; UNIV_PAGE_SIZE];
        page_create_truncated(&mut p).unwrap();
        page_set_level(&mut p, 0);
        let low = LowKey { bytes: high[..n].to_vec(), cut: false };
        let index = kv_index(true);
        page_set_limits(&mut p, &index, &low, high, false).unwrap().unwrap();
        assert_eq!(page_get_n_left_out(&p), n);
        p
    }

    /// Checks a page that leaves out `n` bytes against its `rows`, in the
    /// order of their keys: the bytes of each record, the slots and the space.
    fn check_truncated(
        p: &[u8],
        index: &IndexDef,
        n: usize,
        rows: &BTreeMap<Vec<u8>, DTuple>,
    ) {
        let recs = page_get_user_recs(p).unwrap();
        assert_eq!(recs.len(), rows.len());
        let mut size = 0;
        for (&rec, t) in recs.iter().zip(rows.values()) {
            let (whole, at) =
                rec_convert_dtuple_to_owned(index, t, 0).unwrap();
            // Without the bytes that belong to the place on the page.
            let lens = &whole[..at - 5];
            assert_eq!(&p[rec - at..rec - 5], lens, "lengths");
            let data = &whole[at + n..];
            assert_eq!(&p[rec..rec + data.len()], data, "data");
            size += whole.len() - n;
        }
        assert_eq!(page_get_data_size(p), size);
        let shared = rows
            .keys()
            .map(|k| common(k, rows.keys().next().unwrap()) - n)
            .min()
            .map_or(32, |s| s.min(32));
        // After a deletion it can be shorter than it had to be, and an empty
        // page keeps it until its first record comes.
        let len = usize::from(p[16368]);
        assert!(len <= shared, "{len} of {shared} bytes are shared");
        let end =
            16336 - usize::from(u16::from_be_bytes([p[16370], p[16371]]));
        let keys: Vec<_> = rows.keys().collect();
        for i in 1..page_dir_get_n_slots(p) - 1 {
            let slot = &p[end - 6 * (i + 1)..][..6];
            let rec = usize::from(u16::from_be_bytes([slot[4], slot[5]]));
            let nth = recs.iter().position(|&r| r == rec).unwrap();
            let mut head = keys[nth][n + len..].to_vec();
            head.resize(head.len().max(4), 0);
            assert_eq!(slot[..4], head[..4], "slot {i}");
        }
    }

    /// Inserts into a page that leaves out the beginning of its keys: nothing,
    /// a part of the first field, all of it, a part of the second one, which
    /// has a fixed length, all of that, and a part of the third. Deleted
    /// records leave room that others take. Every change is replayed.
    #[rstest]
    fn truncated_inserts(
        #[values(Kind::Clust, Kind::Sec, Kind::NodePtr)] kind: Kind,
        #[values(0, 1, 2, 3, 4, 5)] place: usize,
    ) {
        let mut index = index(3, kind == Kind::Clust);
        index.fields[1] = FieldDef::encoded(4);
        let first = encode(b"smith");
        let common = [&first[..], &[0, 0, 1, 2], b"ab"].concat();
        let n = first.len();
        let n = [0, 3, n, n + 2, n + 4, n + 6][place];
        let mut p = truncated_page(&[&common[..], &[0xFF]].concat(), n);
        page_set_level(&mut p, usize::from(kind == Kind::NodePtr));

        let rng = &mut ChaCha8Rng::seed_from_u64(place as u64);
        let mut rows = BTreeMap::new();
        let (mut full, mut reused) = (0, 0);
        for _ in 0..700 {
            let before = p.clone();
            let mut recs = Recs::new();
            let user = page_get_user_recs(&p).unwrap();
            if !user.is_empty() && rng.random_bool(0.2) {
                let nth = rng.random_range(0..user.len());
                let offsets =
                    page_rec_get_offsets(&p, user[nth], &index, usize::MAX)
                        .unwrap();
                page_cur_delete_rec_logged(
                    &mut p, None, user[nth], &index, &offsets, &mut recs,
                )
                .unwrap();
                let key: &Vec<u8> = rows.keys().nth(nth).unwrap();
                let key = key.clone();
                rows.remove(&key);
            } else {
                let len = rng.random_range(0..6);
                let end: Vec<u8> =
                    (0..len).map(|_| rng.random_range(b'a'..=b'z')).collect();
                let key = vec![
                    first.clone(),
                    vec![0, 0, 1, 2],
                    encode(&[b"ab", &end[..]].concat()),
                ];
                let mut t = tuple(&index, &key, rng.random_range(0..200));
                if kind == Kind::NodePtr {
                    t.fields.truncate(3);
                    t.fields.push(
                        DFieldBuilder::default()
                            .len(4)
                            .data(vec![0xEE; 4])
                            .dtype(FieldDef::encoded(4).dtype())
                            .build()
                            .unwrap(),
                    );
                    t.n_fields = 4;
                    t.info_bits = REC_STATUS_NODE_PTR as usize;
                }
                let key = key.concat();
                if rows.contains_key(&key) {
                    continue;
                }
                let at = match rows.range(..key.clone()).count() {
                    0 => page_get_infimum_rec(&p),
                    i => user[i - 1],
                };
                let heap = page_dir_get_n_heap(&p);
                let done = page_cur_tuple_insert_logged(
                    &mut p, at, &index, &t, 0, &mut recs,
                )
                .unwrap();
                if done.is_some() {
                    reused += usize::from(page_dir_get_n_heap(&p) == heap);
                    rows.insert(key, t);
                } else {
                    full += 1;
                    assert!(p == before && recs.is_empty());
                }
            }
            check_truncated(&p, &index, n, &rows);
            assert_eq!(replay_diff(&before, &p, recs), None);
        }
        assert!(reused > 10, "{reused} records in place of deleted ones");
        assert!(full > 0 || kind == Kind::NodePtr);
    }

    /// A page takes no record whose key doesn't begin with the bytes that it
    /// leaves out, and none that has another number of them left out.
    #[test]
    fn truncated_page_refuses_other_records() {
        let index = index(1, true);
        let mut p = truncated_page(b"smz", 2);
        let before = p.clone();
        let at = page_get_infimum_rec(&p);
        for key in [&b"sn"[..], b"s", b""] {
            let t = tuple(&index, &[encode(key)], 3);
            page_cur_tuple_insert_logged(
                &mut p, at, &index, &t, 0, &mut NoLog,
            )
            .unwrap_err();
        }
        let t = tuple(&index, &[encode(b"smith")], 3);
        let (b, rec) = rec_convert_dtuple_to_owned(&index, &t, 0).unwrap();
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        page_cur_insert_rec_logged(
            &mut p, at, &index, &b, rec, &offsets, &mut NoLog,
        )
        .unwrap_err();
        assert!(p == before);
        page_cur_tuple_insert_logged(&mut p, at, &index, &t, 0, &mut NoLog)
            .unwrap()
            .unwrap();
    }

    /// The low key changes, but had no room before and has none now. What
    /// both limits have in common still becomes shorter. A record that doesn't
    /// begin with it isn't taken from another page.
    #[test]
    fn a_cut_low_key_changes() {
        let index = index(1, false);
        let key = |k: &[u8]| tuple(&index, &[encode(k)], 3);
        let high = encode(b"smithz");
        let page = |limits: Option<&LowKey>, k: &[u8]| {
            let mut p = vec![0xAA; UNIV_PAGE_SIZE];
            page_create_truncated(&mut p).unwrap();
            page_set_level(&mut p, 0);
            if let Some(low) = limits {
                page_set_limits(&mut p, &index, low, &high, false)
                    .unwrap()
                    .unwrap();
            }
            assert!(insert(&mut p, &index, &key(k), &mut Recs::new()));
            p
        };
        let low = |k: &[u8]| {
            LowKey { bytes: encode(k), cut: false }.without_room(&high)
        };
        let mut p = page(Some(&low(b"smitha")), b"smithb");
        let src = page(None, b"smaxyz");
        let rec = page_get_user_recs(&src).unwrap()[0];
        let copy = |p: &mut [u8]| {
            let at = page_get_infimum_rec(p);
            crate::page::page0cur::page_cur_insert_from_page_logged(
                p, at, &index, &src, rec, &mut NoLog,
            )
        };
        assert_eq!(page_get_n_left_out(&p), 5);
        assert!(copy(&mut p).is_err());
        // A page that never had a record takes them in another way.
        let mut empty = vec![0xAA; UNIV_PAGE_SIZE];
        page_create_truncated(&mut empty).unwrap();
        page_set_level(&mut empty, 0);
        page_set_limits(&mut empty, &index, &low(b"smitha"), &high, false)
            .unwrap()
            .unwrap();
        let copied = page_copy_rec_list_end(
            &mut empty, None, &src, rec, &index, &mut NoLog,
        );
        assert!(copied.is_err());

        // Offsets of a whole record don't delete one that lacks bytes, and
        // nothing of that is in the log.
        let short = page_get_user_recs(&p).unwrap()[0];
        let whole = page_rec_get_offsets(&p, short, &index, usize::MAX)
            .unwrap()
            .with_left_out(0);
        let (before, mut log) = (p.clone(), Recs::new());
        page_cur_delete_rec_logged(
            &mut p, None, short, &index, &whole, &mut log,
        )
        .unwrap_err();
        assert!(p == before && log.is_empty());
        // Nor is there a search by type, which would need whole records.
        let mut typed = index.clone();
        typed.type_ &= !DICT_NORMALIZED;
        page_cur_search(&p, &typed, &key(b"smithb"), PAGE_CUR_LE).unwrap_err();

        let new = low(b"smaxyz");
        page_set_limits_logged(&mut p, &index, &new, &high, false, &mut NoLog)
            .unwrap()
            .unwrap();
        assert_eq!(page_get_n_left_out(&p), 2);
        let rec = copy(&mut p).unwrap().unwrap();
        let first = crate::page::page0key::page_rec_prefix_to_dtuple(
            &p, rec, &index, 1,
        );
        assert_eq!(first.unwrap().fields[0].data, encode(b"smaxyz"));
        page_validate(&p, &index).unwrap();
    }
}
