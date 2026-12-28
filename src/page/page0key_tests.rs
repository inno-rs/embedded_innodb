//! The functions of `page0key` for records that lack the beginning of their
//! key, compared with `rem0rec` and `rem0cmp` for the whole record.

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use crate::{
        data::data0types::{DATA_BLOB, DATA_NOT_NULL, DFieldBuilder, DTuple},
        page::page0key::*,
        rem::{
            rem0cmp::cmp_dtuple_rec,
            rem0rec::{
                REC_INFO_MIN_REC_FLAG, rec_convert_dtuple_to_owned,
                rec_get_nth_field, rec_get_offsets, rec_get_offsets_left_out,
                rec_validate,
            },
            rem0types::{DICT_NORMALIZED, FieldDef, IndexDef},
        },
    };

    /// Two key fields of any length, one of 4 bytes, and a value.
    fn index() -> IndexDef {
        let blob = (DATA_BLOB as u16, DATA_NOT_NULL as u32);
        let fields = vec![
            FieldDef::encoded(0),
            FieldDef::encoded(4),
            FieldDef::encoded(0),
            FieldDef::new(blob.0, blob.1, 0, true),
        ];
        let type_ = DICT_NORMALIZED | crate::rem::rem0types::DICT_CLUSTERED;
        IndexDef::new(7, 0, 3, true, type_, 3, fields)
    }

    type Row = (Vec<u8>, [u8; 4], Vec<u8>, Vec<u8>);

    /// Each text ends with a 0, which is nowhere else, like the encodings
    /// of keys that have no fixed length.
    fn row() -> impl Strategy<Value = Row> {
        let text = || {
            prop::collection::vec(1..3u8, 0..150).prop_map(|mut t| {
                t.push(0);
                t
            })
        };
        let number = prop::array::uniform4(0..2u8);
        (text(), number, text(), prop::collection::vec(any::<u8>(), 0..300))
    }

    fn tuple(index: &IndexDef, row: &Row) -> DTuple {
        let mut t = DTuple::new(4);
        let data = [&row.0[..], &row.1, &row.2, &row.3];
        for (i, d) in data.into_iter().enumerate() {
            t.fields[i] = DFieldBuilder::default()
                .data(d.to_vec())
                .len(d.len())
                .dtype(index.fields[i].dtype())
                .build()
                .unwrap();
        }
        t
    }

    proptest! {
        #[test]
        fn nothing_is_lost(
            row in row(),
            other in row(),
            same in 0..4usize,
            cut in any::<prop::sample::Index>(),
            n_cmp in 1..4usize,
            min in 0..4usize,
        ) {
            let index = index();
            let mut t = tuple(&index, &row);
            let is_min = REC_INFO_MIN_REC_FLAG as usize;
            t.info_bits = if min & 1 != 0 { is_min } else { 0 };
            let (whole, origin) =
                rec_convert_dtuple_to_owned(&index, &t, 0).unwrap();
            let offsets =
                rec_get_offsets(&whole, origin, &index, usize::MAX).unwrap();
            let key_len = offsets.nth(3).0;
            let cut = 1 + cut.index(key_len);
            let left_out = &whole[origin..origin + cut];

            // On the page, something is before the record and behind it.
            let rec = 100 + origin;
            let mut p = vec![0xEE; 100];
            p.extend_from_slice(&whole[..origin]);
            p.extend_from_slice(&whole[origin + cut..]);
            p.extend_from_slice(&[0xEE; 400]);

            // The whole record, and the first fields of it.
            for n in 1..=4 {
                let offsets =
                    rec_get_offsets(&whole, origin, &index, n).unwrap();
                let start = origin - offsets.extra_size();
                let end = origin + offsets.data_size();
                let on_page = offsets.clone().with_left_out(cut);
                let (buf, at, copied) =
                    rec_to_owned_with(&p, rec, on_page, left_out, Vec::new())
                        .unwrap();
                prop_assert_eq!(&buf, &whole[start..end]);
                prop_assert_eq!(at, offsets.extra_size());
                for i in 0..n {
                    prop_assert_eq!(
                        rec_get_nth_field(&buf, at, &copied, i),
                        rec_get_nth_field(&whole, origin, &offsets, i)
                    );
                }
            }

            // A column behind the key.
            let end = rec + whole.len() - origin - cut;
            let of = |b: &[u8], left_out| {
                rec_get_offsets_left_out(b, rec, &index, usize::MAX, left_out)
            };
            // Behind the record there can be nothing.
            let cut_offsets = of(&p[..end], cut).unwrap();
            prop_assert!(of(&p[..end - 1], cut).is_err());
            prop_assert!(of(&p, key_len + 1).is_err());
            // The replay of the log doesn't know that keys are normalised.
            let replayed = IndexDef { type_: 0, ..index.clone() };
            prop_assert_eq!(
                rec_get_offsets_left_out(&p, rec, &replayed, usize::MAX, cut)
                    .unwrap(),
                cut_offsets.clone()
            );
            prop_assert!(cut_offsets.nth_on_page(0).is_err());
            prop_assert_eq!(cut_offsets.size(), whole.len() - cut);
            prop_assert!(rec_validate(&p[..end], rec, &cut_offsets));
            prop_assert_eq!(
                rec_get_nth_field(&p, rec, &cut_offsets, 3).unwrap(),
                rec_get_nth_field(&whole, origin, &offsets, 3).unwrap()
            );

            // The order, also of keys that are equal in the first fields.
            let mut other = other;
            if same > 0 { other.0.clone_from(&row.0); }
            if same > 1 { other.1 = row.1; }
            if same > 2 { other.2.clone_from(&row.2); }
            let mut o = tuple(&index, &other);
            o.info_bits = if min & 2 != 0 { is_min } else { 0 };
            o.n_fields_cmp = n_cmp;
            prop_assert_eq!(
                rec_cmp_with(&o, &p, rec, &cut_offsets, left_out),
                cmp_dtuple_rec(&o, &whole, origin, &offsets)
            );
        }
    }
}
