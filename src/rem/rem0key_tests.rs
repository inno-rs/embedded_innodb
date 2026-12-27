#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_CHAR, DATA_DECIMAL,
            DATA_DOUBLE, DATA_FLOAT, DATA_INT, DATA_NOT_NULL, DATA_VARCHAR,
            DATA_VARCLIENT,
        },
        rem::{rem0cmp::cmp_data_data, rem0key::*, rem0types::FieldDef},
    };

    type Val = Option<Vec<u8>>;

    /// Few distinct bytes, so that values share prefixes and end in the
    /// characters the encodings treat specially.
    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        let b = prop_oneof![
            4 => Just(b' '),
            1 => Just(0u8),
            1 => Just(1u8),
            1 => Just(2u8),
            1 => Just(0x1Fu8),
            1 => Just(0x21u8),
            1 => Just(0xFFu8),
            2 => Just(b'a'),
            1 => any::<u8>(),
        ];
        prop::collection::vec(b, 0..12)
    }

    fn column() -> impl Strategy<Value = (FieldDef, BoxedStrategy<Vec<u8>>)> {
        let fixed = |n: usize| {
            bytes()
                .prop_map(move |mut v| {
                    v.resize(n, b' ');
                    v
                })
                .boxed()
        };
        let f = |t: usize, p: usize, len| {
            FieldDef::new(t as u16, p as u32, len, true)
        };
        let float = prop_oneof![
            Just(0.0f32),
            Just(-0.0),
            Just(f32::INFINITY),
            Just(f32::NEG_INFINITY),
            any::<f32>().prop_filter("NaN has no order", |x| !x.is_nan()),
        ]
        .prop_map(|x| x.to_le_bytes().to_vec());
        let double = prop_oneof![
            Just(0.0f64),
            Just(-0.0),
            Just(f64::NEG_INFINITY),
            any::<f64>().prop_filter("NaN has no order", |x| !x.is_nan()),
        ]
        .prop_map(|x| x.to_le_bytes().to_vec());
        let columns = vec![
            (f(DATA_INT, 0, 4), fixed(4)),
            (f(DATA_CHAR, 0, 5), fixed(5)),
            (f(DATA_VARCHAR, 0, 12), bytes().boxed()),
            (f(DATA_BINARY, 63 << 16, 12), bytes().boxed()),
            (f(DATA_BLOB, DATA_BINARY_TYPE, 0), bytes().boxed()),
            (f(DATA_BLOB, 8 << 16, 0), bytes().boxed()),
            (f(DATA_BLOB, 33 << 16, 0), bytes().boxed()),
            (f(DATA_VARCLIENT, 0, 12), bytes().boxed()),
            (f(DATA_FLOAT, 0, 4), float.boxed()),
            (f(DATA_DOUBLE, 0, 8), double.boxed()),
            (
                f(DATA_DECIMAL, 0, 20),
                "[ ]{0,2}-?[+0]{0,2}[0-9]{0,4}"
                    .prop_map(String::into_bytes)
                    .boxed(),
            ),
        ];
        (
            prop::sample::select((0..columns.len()).collect::<Vec<_>>()),
            any::<bool>(),
        )
            .prop_map(move |(i, not_null)| {
                let (mut f, s) = columns[i].clone();
                if not_null {
                    f.prtype |= DATA_NOT_NULL as u32;
                }
                (f, s)
            })
    }

    /// The columns of an index and `n` keys.
    fn keys(
        n: usize,
    ) -> impl Strategy<Value = (Vec<FieldDef>, Vec<Vec<Val>>)> {
        prop::collection::vec(column(), 1..4).prop_flat_map(move |cols| {
            let row: Vec<BoxedStrategy<Val>> = cols
                .iter()
                .map(|(f, s)| {
                    if f.nullable() {
                        prop::option::weighted(0.8, s.clone()).boxed()
                    } else {
                        s.clone().prop_map(Some).boxed()
                    }
                })
                .collect();
            let defs = cols.into_iter().map(|c| c.0).collect::<Vec<_>>();
            (Just(defs), prop::collection::vec(row, n))
        })
    }

    fn encode(defs: &[FieldDef], row: &[Val]) -> (Vec<Vec<u8>>, Vec<u8>) {
        let mut restore = Vec::new();
        let fields = defs
            .iter()
            .zip(row)
            .map(|(f, v)| {
                let mut key = Vec::new();
                KeyCol::of(f)
                    .encode(v.as_deref(), &mut key, &mut restore)
                    .expect("encodes");
                key
            })
            .collect();
        trim_restore(&mut restore);
        (fields, restore)
    }

    fn separator(
        defs: &[FieldDef],
        below: &[Vec<u8>],
        above: &[Vec<u8>],
    ) -> Vec<Vec<u8>> {
        let mut s = above.to_vec();
        let cols = defs.iter().map(|f| Some(KeyCol::of(f)));
        shorten_separator(cols, below.iter().map(|f| &f[..]), &mut s);
        s
    }

    fn typed_cmp(defs: &[FieldDef], a: &[Val], b: &[Val]) -> Ordering {
        defs.iter()
            .zip(a.iter().zip(b))
            .map(|(f, (x, y))| {
                cmp_data_data(f.mtype, f.prtype, x.as_deref(), y.as_deref())
            })
            .find(|c| *c != 0)
            .unwrap_or(0)
            .cmp(&0)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5_000))]

        /// `memcmp` of the encodings is the typed comparison, also when
        /// the record goes on after its key.
        #[test]
        fn encoded_keys_sort_as_the_values(
            (defs, rows) in keys(2),
            tail in bytes(),
            n in 1usize..4,
        ) {
            let n = n.min(defs.len());
            let want = typed_cmp(&defs[..n], &rows[0][..n], &rows[1][..n]);
            let a = encode(&defs, &rows[0]).0[..n].concat();
            let mut b = encode(&defs, &rows[1]).0.concat();
            b.extend_from_slice(&tail);
            let (got, common) = cmp_key(&a, &b);
            prop_assert_eq!(got, want);
            let bytewise =
                a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            prop_assert_eq!(common, bytewise);
        }

        /// Every value comes back exactly.
        #[test]
        fn decoding_gives_the_value_back((defs, rows) in keys(1)) {
            let (fields, restore) = encode(&defs, &rows[0]);
            let mut r = &restore[..];
            for ((f, k), v) in defs.iter().zip(&fields).zip(&rows[0]) {
                let c = KeyCol::of(f);
                prop_assert_eq!(&c.decode(k, &mut r).unwrap(), v);
                // Its end is found, whatever follows, and only behind it.
                let more = [&k[..], &[0, 1, 0x20, 0xFF]].concat();
                prop_assert_eq!(c.encoded_len(&more), Some(k.len()));
                for end in 0..k.len() {
                    prop_assert_eq!(c.encoded_len(&k[..end]), None);
                }
                prop_assert_eq!(c.is_null(k), v.is_none());
                if let Some(raw) = c.raw_value(k) {
                    prop_assert_eq!(raw.unwrap(), v.as_deref());
                }
                if c.fixed_len() != 0 {
                    prop_assert_eq!(k.len(), c.fixed_len() as usize);
                }
            }
            prop_assert!(r.is_empty());
        }

        /// A separator is above the key before and not above the one after
        /// it. It is a key of the same columns, so it isn't the beginning of
        /// another one, and none is the beginning of it.
        #[test]
        fn separators_are_keys_between_the_two((defs, rows) in keys(3)) {
            let mut keys: Vec<_> =
                rows.iter().map(|r| encode(&defs, r).0).collect();
            let other = keys.pop().unwrap().concat();
            keys.sort_by_key(|k| k.concat());
            let [below, above] = &keys[..] else { unreachable!() };
            let s = separator(&defs, below, above);
            let (s_bytes, end) = (s.concat(), above.concat());
            prop_assert!(s_bytes <= end);
            prop_assert!(below == above || below.concat() < s_bytes);
            for ((f, field), whole) in defs.iter().zip(&s).zip(above) {
                prop_assert!(field.len() <= whole.len());
                let restore = &mut &[][..];
                prop_assert!(KeyCol::of(f).decode(field, restore).is_ok());
            }
            for key in [&below.concat(), &end, &other] {
                let related =
                    key.starts_with(&s_bytes) || s_bytes.starts_with(key);
                prop_assert!(!related || *key == s_bytes);
            }
        }

        /// Damaged bytes give an error or some value, never a panic.
        #[test]
        fn decoding_garbage_does_not_panic(
            (f, _) in column(), key in bytes(), restore in bytes(),
        ) {
            let _ = KeyCol::of(&f).decode(&key, &mut &restore[..]);
        }
    }

    /// Two texts and a number in each key. Only the first text can be NULL.
    #[rstest]
    // Up to the first character that differs, and nothing of the second text.
    #[case(["smith", "john"], ["smythe", "anna"], ["smy", ""])]
    // The first text ends where the other one goes on.
    #[case(["smith", "x"], ["smithson", "x"], ["smiths", ""])]
    // Only the second text differs. The first one stays whole.
    #[case(["smith", "anna"], ["smith", "john"], ["smith", "j"])]
    // One character differs, and there is nothing to cut in this text.
    #[case(["a", "x"], ["b", "yes"], ["b", ""])]
    // A space at the end of what is left would count as padding, so its escape
    // sequence stays.
    #[case(["a", "x"], ["a bcd", "x"], ["a ", ""])]
    // Below a space: "a" would be above the key.
    #[case(["B", "x"], ["a\u{1}bcd", "x"], ["a\u{1}", ""])]
    // The same, but in the second text, which can't become empty.
    #[case(["a", "x"], ["b", "\u{1}bcd"], ["b", "\u{1}bcd"])]
    fn a_separator_ends_soon(
        #[case] below: [&str; 2],
        #[case] above: [&str; 2],
        #[case] want: [&str; 2],
    ) {
        let text = FieldDef::new(DATA_VARCHAR as u16, 0, 20, true);
        let number = FieldDef::new(DATA_INT as u16, 0, 4, true);
        let not_null = DATA_NOT_NULL as u32;
        let defs =
            [text.clone(), FieldDef { prtype: not_null, ..text }, number];
        let encoded = |v: [&str; 2]| {
            let [a, b] = v.map(|v| Some(v.as_bytes().to_vec()));
            encode(&defs, &[a, b, Some(vec![1; 4])]).0
        };
        let s = separator(&defs, &encoded(below), &encoded(above));
        let want: Vec<_> = want
            .iter()
            .zip(&defs)
            .map(|(v, f)| {
                // `encode` drops a space at the end.
                let mut key = vec![1; usize::from(f.nullable())];
                for &b in v.as_bytes() {
                    key.push(b);
                    if b == b' ' {
                        key.push(2);
                    }
                }
                key.extend([b' ', 1]);
                key
            })
            .collect();
        assert_eq!(s[..2], want);
    }

    #[test]
    fn a_key_that_loses_nothing_needs_no_restore_bytes() {
        let f = FieldDef::new(DATA_VARCHAR as u16, 0, 20, true);
        let row = [Some(b"plain".to_vec())];
        assert_eq!(encode(std::slice::from_ref(&f), &row).1, b"");
        let row = [Some(b"plain  ".to_vec())];
        assert_eq!(encode(&[f], &row).1, [2]);
    }

    /// The dictionary adds a charset to the type of a string column when
    /// it loads a table; the encoding must not depend on that.
    #[test]
    fn the_encoding_is_the_same_after_a_restart() {
        use crate::{
            data::data0types::{DATA_CLIENT, DATA_FIXBINARY},
            dict::dict0rec::SysColumnsRow,
        };
        for mtype in [
            DATA_VARCHAR,
            DATA_CHAR,
            DATA_FIXBINARY,
            DATA_BINARY,
            DATA_BLOB,
            DATA_INT,
            DATA_FLOAT,
            DATA_DOUBLE,
            DATA_DECIMAL,
            DATA_VARCLIENT,
            DATA_CLIENT,
        ] {
            for p in [0, DATA_NOT_NULL, DATA_BINARY_TYPE] {
                let new = FieldDef::new(mtype as u16, p as u32, 4, true);
                let row = SysColumnsRow {
                    table_id: 1,
                    pos: 0,
                    name: "c".into(),
                    mtype: mtype as u32,
                    prtype: p as u32,
                    len: 4,
                    prec: 0,
                };
                let mut loaded = new.clone();
                loaded.prtype = row.loaded_prtype();
                assert_eq!(KeyCol::of(&new), KeyCol::of(&loaded), "{mtype}");
                // A fixed-length column too long to be stored as such.
                let long = |f: &FieldDef| {
                    KeyCol::of(&FieldDef { fixed_len: 0, ..f.clone() })
                };
                assert_eq!(long(&new), long(&loaded), "{mtype}");
            }
        }
    }
}
