//! Pages in the prefix format (docs/design/page-format.md): random changes,
//! each compared with a model, checked by `page_validate`, and replayed from
//! its redo records.

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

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
                PAGE_CUR_LE, page_cur_delete_rec_logged, page_cur_search,
                page_cur_tuple_insert_logged,
            },
            page0page::*,
            page0redo_tests::tests::{Recs, replay_diff},
            page0types::NoLog,
        },
        rem::{
            rem0key::KeyCol,
            rem0rec::{
                REC_STATUS_NODE_PTR, rec_get_nth_field, rec_get_offsets,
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
            (b"cb", b"ca", "the low key isn't below the high key"),
        ] {
            let mut bad = p.clone();
            let low = LowKey { bytes: low.to_vec(), cut: false };
            assert!(page_set_limits(&mut bad, &low, high, false));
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
        let cut = part(b"");
        assert!(page_set_limits(&mut p, &cut, b"ca", false));
        page_validate(&p, &index).unwrap();
        assert_eq!(page_get_low_key(&p), cut);
        assert_eq!(p[16369..16376], [6, 0, 2, 0, 0, 0, 0]);
        for (at, byte, what) in
            [(16373, 1, "1 left out"), (16375, 1, "limits of 1 and 2")]
        {
            let mut bad = p.clone();
            bad[at] = byte;
            let e = page_simple_validate(&bad).unwrap_err();
            assert!(e.contains(what), "{e}");
        }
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
}
