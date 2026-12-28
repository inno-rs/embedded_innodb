//! Tests of building index entries, rows and row references.

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use crate::buf::pool::runtime::BoxFuture;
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
        data::data0types::{DATA_ROLL_PTR, DATA_ROW_ID, DATA_TRX_ID, DTuple},
        innodb::innodb0types::UNIV_SQL_NULL,
        page::page0cur::PAGE_CUR_LE,
        rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
        row::{
            row0ext::{ExternRead, RowExt},
            row0row::*,
            row0test::{Env, key1, t1_row},
            row0types::{RecCopy, RowIndex, dfield_bytes},
        },
        srv::KeyFormat,
    };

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
        let (back, ext) = row_build(&t, &rec, None).await.unwrap();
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

    struct FakeBlobs;
    impl ExternRead for FakeBlobs {
        fn ext_prefix<'a>(
            &'a mut self,
            local: &'a [u8],
            len: usize,
        ) -> BoxFuture<'a, Result<Vec<u8>, crate::innodb::innodb0types::DbErr>>
        {
            let mut v =
                local[..local.len() - BTR_EXTERN_FIELD_REF_SIZE].to_vec();
            v.extend(std::iter::repeat_n(b'x', 1000));
            v.truncate(len);
            Box::pin(async move { Ok(v) })
        }
        fn ext_full<'a>(
            &'a mut self,
            _: &'a [u8],
        ) -> BoxFuture<'a, Result<Vec<u8>, crate::innodb::innodb0types::DbErr>>
        {
            unreachable!()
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
            row_build(&t, &rec, Some(&mut FakeBlobs)).await.unwrap();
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
            let r = btr_cur_optimistic_insert(
                &mut io,
                BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG,
                &mut cur,
                index,
                &mut e,
                0,
                &mut None,
                &mut big,
            )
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
