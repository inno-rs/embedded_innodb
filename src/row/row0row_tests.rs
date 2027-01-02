//! Tests of building index entries, rows and row references.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::mtr::mtr0stop::Stop;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use crate::fut::fut0fut::waiting;
    use crate::{
        btr::{
            btr0btr::btr_validate_index,
            btr0cur::{
                BtrCur, InsertResult, btr_cur_optimistic_insert,
                btr_cur_search_to_nth_level,
            },
            btr0pcur::BtrPcur,
            btr0types::*,
        },
        data::data0types::{
            DATA_ROLL_PTR, DATA_ROW_ID, DATA_TRX_ID, DATA_VARCHAR, DTuple,
        },
        dict::dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictTable,
        },
        innodb::innodb0types::UNIV_SQL_NULL,
        page::page0cur::PAGE_CUR_LE,
        rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
        row::{
            row0ext::{ExternRead, RowExt},
            row0row::*,
            row0test::{Env, IndexSpec, SPACE, key1, t1_row},
            row0types::{
                RecCopy, RowIndex, col_dtype, data_field, dfield_bytes,
                null_field, set_field,
            },
            row0upd::{Upd, UpdField, try_row_upd_replace},
        },
        srv::KeyFormat,
    };

    /// Which fields of the clustered index an undo record needs, for purge: the
    /// columns of all indexes, and the restore field of a key that is stored
    /// normalised.
    #[rstest]
    #[tokio::test]
    async fn ordering_fields_of_a_table(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut t = DictTable::new("db/t", SPACE, 3, DICT_TF_COMPACT);
        t.id = 21;
        for name in ["a", "b", "c"] {
            t.add_col(name, DATA_VARCHAR as u32, 0, 20);
        }
        let mut env = Env::new(format).await;
        let indexes: [IndexSpec<'_>; 2] = [
            ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("b", 0)]),
            ("c", 0, &[("c", 5)]),
        ];
        let t = env.create_table(t, &indexes).await;
        // b, DB_TRX_ID, DB_ROLL_PTR, a, c
        let mut part = vec![true, false, false, false, true];
        let mut fields = vec![0, 4];
        if format == KeyFormat::Normalized {
            part.push(false);
            fields.push(5);
        }
        assert_eq!((&t.ord_part, &t.ord_fields), (&part, &fields));
    }

    fn bytes(t: &DTuple) -> Vec<Option<Vec<u8>>> {
        t.fields[..t.n_fields]
            .iter()
            .map(|f| dfield_bytes(f).map(<[u8]>::to_vec))
            .collect()
    }

    /// The column values of an entry of `index`.
    fn values(index: &RowIndex, e: &DTuple) -> Vec<Option<Vec<u8>>> {
        let n = index.n_fields();
        let v = index.value_tuple(n, |i| dfield_bytes(&e.fields[i]));
        bytes(&v.unwrap())
    }

    fn b(s: &[u8]) -> Option<Vec<u8>> {
        Some(s.to_vec())
    }

    #[rstest]
    #[tokio::test]
    async fn index_entries(
        #[values(false, true)] comp: bool,
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut env = Env::new(format).await;
        let t = env.t1(comp).await;
        let mut row = t1_row(&t, 7, Some(b"seven"), Some(b"0123456789abcdef"));
        row_set_sys_col(&t, &mut row, DATA_ROW_ID, 1);
        row_set_sys_col(&t, &mut row, DATA_TRX_ID, 0x1234);
        row_set_sys_col(&t, &mut row, DATA_ROLL_PTR, 0x0000_8000_0006_0056);

        let clust = row_build_index_entry(&row, None, t.clust()).unwrap();
        assert_eq!(clust.n_fields_cmp, 1);
        assert_eq!(
            bytes(&clust),
            vec![
                b(&[0, 0, 0, 7]),
                b(&[0, 0, 0, 0, 0x12, 0x34]),
                Some(mach_write_be(0x0000_8000_0006_0056, 7)),
                b(b"seven"),
                b(b"0123456789abcdef"),
            ]
        );
        let sec = row_build_index_entry(&row, None, &t.indexes[1]).unwrap();
        assert_eq!(sec.n_fields_cmp, 2);
        assert_eq!(
            values(&t.indexes[1], &sec),
            vec![b(b"seven"), b(&[0, 0, 0, 7])]
        );
        let pre = row_build_index_entry(&row, None, &t.indexes[2]).unwrap();
        assert_eq!(
            values(&t.indexes[2], &pre),
            vec![b(b"0123456789"), b(&[0, 0, 0, 7])]
        );

        // row_build is the inverse on the clustered record.
        let rec = RecCopy::from_tuple(&t.clust().def, &clust, 0).unwrap();
        let (back, ext) = try_row_build(&t, &rec, None).unwrap();
        assert!(ext.is_none());
        let mut expect = row.clone();
        // DB_ROW_ID is not in a clustered index with a user key.
        expect.fields[t.sys_col_no(DATA_ROW_ID)].len = UNIV_SQL_NULL;
        expect.fields[t.sys_col_no(DATA_ROW_ID)].data.clear();
        assert_eq!(bytes(&back), bytes(&expect));
        assert_eq!(row_get_rec_trx_id(&t, &rec).unwrap(), 0x1234);
        assert_eq!(
            row_get_rec_roll_ptr(&t, &rec).unwrap(),
            0x0000_8000_0006_0056
        );

        // The row reference of a secondary record.
        let srec = RecCopy::from_tuple(&t.indexes[2].def, &pre, 0).unwrap();
        let r = row_build_row_ref(&t, &t.indexes[2], &srec).unwrap();
        assert_eq!(bytes(&r), vec![b(&[0, 0, 0, 7])]);
        assert_eq!(
            bytes(&row_build_row_ref_from_row(&t, &row).unwrap()),
            vec![b(&[0, 0, 0, 7])]
        );
        let (e, n_ext) = row_rec_to_index_entry(&srec, &t.indexes[2]);
        assert_eq!(n_ext, 0);
        assert_eq!(bytes(&e), bytes(&pre));

        // NULLs stay NULL; a NULL never gets a prefix.
        let row = t1_row(&t, 8, None, None);
        let pre = row_build_index_entry(&row, None, &t.indexes[2]).unwrap();
        assert_eq!(values(&t.indexes[2], &pre), vec![None, b(&[0, 0, 0, 8])]);
    }

    /// All values of a record in a row are those of the single fields.
    #[rstest]
    #[tokio::test]
    async fn values_in_a_row(
        #[values(false, true)] comp: bool,
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
        #[values(None, Some(&b"seven"[..]), Some(&b""[..]))] a: Option<&[u8]>,
        #[values(None, Some(&b"0123456789abcdef"[..]))] b: Option<&[u8]>,
    ) {
        let mut env = Env::new(format).await;
        let t = env.t1(comp).await;
        let mut row = t1_row(&t, 7, a, b);
        row_set_sys_col(&t, &mut row, DATA_TRX_ID, 0x1234);
        row_set_sys_col(&t, &mut row, DATA_ROLL_PTR, 0x0000_8000_0006_0056);
        for index in &t.indexes {
            let entry = row_build_index_entry(&row, None, index).unwrap();
            let rec = RecCopy::from_tuple(&index.def, &entry, 0).unwrap();
            let fields = Vec::from_iter(rec.fields());
            let single = (0..rec.n_fields()).map(|i| rec.field(i));
            assert_eq!(fields, Vec::from_iter(single));
            let values = index.values(&rec).unwrap();
            let all = Vec::from_iter(values.iter().map(Result::unwrap));
            let n = rec.n_fields();
            let single = (0..n).map(|i| values.get(i).unwrap());
            assert_eq!(all, Vec::from_iter(single));
        }
    }

    /// The entries made from a record of the clustered index are those made from
    /// the row, also if its key has only the beginning of a column, and after an
    /// update.
    #[rstest]
    #[tokio::test]
    async fn entries_of_a_record(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
        #[values(None, Some(&b"0123456789abcdef"[..]), Some(&b""[..]))]
        b: Option<&[u8]>,
    ) {
        let mut t = DictTable::new("db/t", SPACE, 3, DICT_TF_COMPACT);
        t.id = 21;
        for name in ["a", "b", "c"] {
            t.add_col(name, DATA_VARCHAR as u32, 0, 20);
        }
        let mut env = Env::new(format).await;
        let indexes: [IndexSpec<'_>; 4] = [
            ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("a", 3)]),
            ("a", 0, &[("a", 0)]),
            ("b", 0, &[("b", 5), ("a", 0)]),
            ("c", 0, &[("c", 0), ("b", 0)]),
        ];
        let t = env.create_table(t, &indexes).await;
        let mut row = t.row_template();
        set_field(&mut row.fields[0], Some(b"longer than the key"));
        set_field(&mut row.fields[1], b);
        set_field(&mut row.fields[2], Some(b"c"));
        row_set_sys_col(&t, &mut row, DATA_TRX_ID, 0x1234);
        row_set_sys_col(&t, &mut row, DATA_ROLL_PTR, 0x0000_8000_0006_0056);
        let clust = row_build_index_entry(&row, None, t.clust()).unwrap();
        let rec = RecCopy::from_tuple(&t.clust().def, &clust, 0).unwrap();
        let values = t.clust().values(&rec).unwrap();
        let new_val = match b {
            None => data_field(col_dtype(&t.dict.cols[1]), b"new value"),
            Some(_) => null_field(col_dtype(&t.dict.cols[1])),
        };
        let field_no = t.clust_pos(1).unwrap();
        let fields = vec![UpdField { field_no, new_val, orig_len: 0 }];
        let update = Upd { info_bits: 0, fields };
        let mut new = row.clone();
        try_row_upd_replace(&t, &mut new, &update, None).unwrap();
        for index in &t.indexes[1..] {
            for (row, update) in [(&row, None), (&new, Some(&update))] {
                let of_rec =
                    row_build_index_entry_of_rec(&t, &values, update, index);
                let of_row = row_build_index_entry(row, None, index);
                assert!(of_row.is_some());
                assert_eq!(format!("{of_rec:?}"), format!("{of_row:?}"));
            }
        }
    }

    struct FakeBlobs;
    impl ExternRead for FakeBlobs {
        fn ext_prefix(
            &mut self,
            local: &[u8],
            len: usize,
        ) -> Result<Vec<u8>, Stop> {
            let mut v =
                local[..local.len() - BTR_EXTERN_FIELD_REF_SIZE].to_vec();
            v.extend(std::iter::repeat_n(b'x', 1000));
            v.truncate(len);
            Ok(v)
        }
    }

    #[rstest]
    #[tokio::test]
    async fn externally_stored_prefixes(
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut env = Env::new(format).await;
        let t = env.t1(true).await;
        // A clustered entry whose c3 is stored externally with a 2-byte
        // local prefix and a non-zero BLOB pointer.
        let mut row = t1_row(&t, 1, None, Some(b"ab"));
        row_set_sys_col(&t, &mut row, DATA_TRX_ID, 5);
        row_set_sys_col(&t, &mut row, DATA_ROLL_PTR, 6);
        let c3 = &mut row.fields[2];
        c3.data.extend_from_slice(&[
            0, 0, 0, 5, 0, 0, 0, 9, 0, 0, 0, 38, 0, 0, 0, 0, 0, 0, 3, 232,
        ]);
        c3.len = c3.data.len();
        c3.ext = true;
        let clust = row_build_index_entry(&row, None, t.clust()).unwrap();
        assert!(clust.fields[4].ext);
        let rec = RecCopy::from_tuple(&t.clust().def, &clust, 1).unwrap();
        assert!(rec.is_ext(4));
        let (row2, ext) =
            try_row_build(&t, &rec, Some(&mut FakeBlobs)).unwrap();
        let ext = ext.unwrap();
        assert_eq!(ext.cols, vec![2]);
        assert_eq!(ext.lookup(2).unwrap().unwrap().len(), 768);
        let e =
            row_build_index_entry(&row2, Some(&ext), &t.indexes[2]).unwrap();
        assert_eq!(
            values(&t.indexes[2], &e),
            vec![b(b"abxxxxxxxx"), b(&[0, 0, 0, 1])]
        );
        assert!(!e.fields[0].ext);

        // A BLOB pointer that is not written yet: the entry cannot be
        // built.
        let zero = RowExt { cols: vec![2], bufs: vec![None] };
        assert!(
            row_build_index_entry(&row2, Some(&zero), &t.indexes[2]).is_none()
        );
    }

    #[tokio::test]
    async fn row_ids_flush_every_margin() {
        let flushed = Arc::new(AtomicU64::new(0));
        let f = flushed.clone();
        let a = RowIdAlloc::new(
            255,
            Some(Box::new(move |v| {
                f.store(v, Ordering::SeqCst);
                Ok(())
            })),
        );
        assert_eq!(a.next().unwrap(), 255);
        assert_eq!(flushed.load(Ordering::SeqCst), 0);
        assert_eq!(a.next().unwrap(), 256);
        assert_eq!(flushed.load(Ordering::SeqCst), 256);
        assert_eq!(a.peek(), 257);
    }

    #[rstest]
    #[tokio::test]
    async fn search_index_entry(
        #[values(false, true)] comp: bool,
        #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    ) {
        let mut env = Env::new(format).await;
        let t = env.t1(comp).await;
        let index = &t.indexes[1].def;
        let mut io = env.io.mtr().await.unwrap();
        for k in [3u32, 1, 2] {
            let row = t1_row(&t, k, Some(format!("v{k}").as_bytes()), None);
            let mut e =
                row_build_index_entry(&row, None, &t.indexes[1]).unwrap();
            let mut cur = BtrCur::for_index(index);
            btr_cur_search_to_nth_level(
                &mut io,
                index,
                0,
                &e,
                PAGE_CUR_LE,
                BTR_MODIFY_LEAF,
                &mut cur,
            )
            .await
            .unwrap();
            let mut big = None;
            let r = waiting(&mut io, |io| {
                btr_cur_optimistic_insert(
                    io,
                    BTR_NO_LOCKING_FLAG
                        | BTR_NO_UNDO_LOG_FLAG
                        | BTR_KEEP_SYS_FLAG,
                    &mut cur,
                    index,
                    &mut e,
                    0,
                    &mut None,
                    &mut big,
                )
            })
            .await
            .unwrap();
            assert!(matches!(r, InsertResult::Inserted(_)));
            io.commit().await.unwrap();
        }
        btr_validate_index(&mut io, index).await.unwrap();
        let mut pcur = BtrPcur::new(index);
        let mut e = t1_row(&t, 2, Some(b"v2"), None);
        let e2 = row_build_index_entry(&e, None, &t.indexes[1]).unwrap();
        assert!(
            row_search_index_entry(
                &mut io,
                index,
                &e2,
                BTR_SEARCH_LEAF,
                &mut pcur
            )
            .await
            .unwrap()
        );
        io.commit().await.unwrap();
        e.fields[0].data = 9u32.to_be_bytes().to_vec();
        let e9 = row_build_index_entry(&e, None, &t.indexes[1]).unwrap();
        assert!(
            !row_search_index_entry(
                &mut io,
                index,
                &e9,
                BTR_SEARCH_LEAF,
                &mut pcur
            )
            .await
            .unwrap()
        );
        io.commit().await.unwrap();
        let k = key1(&t, 1, Some(b"v0"));
        assert!(
            !row_search_index_entry(
                &mut io,
                index,
                &k,
                BTR_SEARCH_LEAF,
                &mut pcur
            )
            .await
            .unwrap()
        );
        io.commit().await.unwrap();
    }
}
