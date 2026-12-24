//! The searches of the key prefix prototype (issue #304) must find what
//! the engine's search finds, with the same matched fields and bytes.

#[path = "../benches/key_prefix/mod.rs"]
mod key_prefix;

use innodb::{
    page::page0cur::{
        MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_L, PAGE_CUR_LE,
        page_cur_search_with_key,
    },
    rem::{rem0cmp::TupleKey, rem0types::IndexDef},
};
use key_prefix::*;
use rand::Rng;
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};

/// Compares all searches for `fields` in all modes.
fn check(p: &[u8], index: &IndexDef, fields: &[Vec<u8>]) {
    let tuple = tuple(index, fields);
    let key = TupleKey::new(index, &tuple).unwrap().unwrap();
    let slots = slot_prefixes(p);
    let (pointers, recs) = rec_prefixes(p);
    for mode in [PAGE_CUR_L, PAGE_CUR_LE, PAGE_CUR_G, PAGE_CUR_GE] {
        let mut m = MatchCache::default();
        let rec = page_cur_search_with_key(
            p,
            index,
            &tuple,
            Some(&key),
            mode,
            &mut m,
        );
        let today = (rec.unwrap(), m);
        let s = Search { index, tuple: &tuple, key: &key, mode };
        let all = Range {
            below: 0,
            not_above: slots.array.len(),
            low: None,
            up: None,
        };
        let found = [
            s.in_slots(p, all, || ()),
            s.slots::<Loop>(p, slots, || ()),
            s.slots::<Avx2>(p, slots, || ()),
            s.slots::<Halve>(p, slots, || ()),
            s.recs::<Loop>(p, pointers, recs, || ()),
            s.recs::<Avx2>(p, pointers, recs, || ()),
            s.recs::<Halve>(p, pointers, recs, || ()),
        ];
        assert_eq!(found, [today; 7], "mode {mode}, key {fields:x?}");
    }
}

#[test]
fn same_result_as_the_engine() {
    let mut rng = ChaCha8Rng::seed_from_u64(304);
    for shape in SHAPES {
        let keys = sorted_keys(shape, 30_000, &mut rng);
        let index = index_of(shape, 4);
        for (n, max) in [
            (0, SHARED - 2),
            (1, SHARED - 2),
            (4, SHARED - 2),
            (15, SHARED - 2),
            (150, SHARED - 2),
            (350, SHARED - 2),
            // Without a shared prefix, and with one that is too short.
            (150, 0),
            (150, 1),
        ] {
            for shuffled in [false, true] {
                // Every other key is on the page, and the rest is not.
                let at = rng.random_range(20..keys.len() - 2 * n - 20);
                let on_page: Vec<_> =
                    keys[at..at + 2 * n].iter().step_by(2).cloned().collect();
                let order = shuffled.then_some(&mut rng);
                let mut p = build_page(&index, &on_page, 4, order).unwrap();
                assert!(write_arrays(&mut p, &index, max));
                let near = &keys[at - 20..at + 2 * n + 20];
                let ends = [&keys[0], &keys[29_000]];
                for (i, key) in near.iter().chain(ends).enumerate() {
                    check(&p, &index, key);
                    if i % 16 != 0 {
                        continue;
                    }
                    // Fewer fields, and a last field that is cut off.
                    for n_fields in 1..=key.len() {
                        let mut fields = key[..n_fields].to_vec();
                        check(&p, &index, &fields);
                        while fields[n_fields - 1].pop().is_some() {
                            check(&p, &index, &fields);
                        }
                    }
                }
            }
        }
    }
}

/// Prefixes with the top bit set, and arrays of all lengths around the
/// width of a register.
#[test]
fn counts_are_unsigned() {
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for n in 0..40 {
        for _ in 0..200 {
            let values = [0, 1, 1 << 31, (1 << 31) - 1, u32::MAX, 77];
            let mut pick = || values[rng.random_range(0..values.len())];
            let mut array: Vec<u32> = (0..n).map(|_| pick()).collect();
            array.sort_unstable();
            let (a, b) = (pick(), pick());
            let (lo, hi) = (a.min(b), a.max(b));
            let expected = (
                array.iter().filter(|&&x| x < lo).count(),
                array.iter().filter(|&&x| x <= hi).count(),
            );
            let bytes: Vec<_> =
                array.iter().map(|x| x.to_le_bytes()).collect();
            assert_eq!(Loop::count(&bytes, lo, hi), expected);
            assert_eq!(Avx2::count(&bytes, lo, hi), expected);
            assert_eq!(Halve::count(&bytes, lo, hi), expected);
        }
    }
}
