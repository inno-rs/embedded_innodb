//! Encode -> apply for the page records: each logged page operation is
//! run on a page, its records are encoded and parsed as the redo log
//! carries them and applied to the page as it was before; the result
//! must equal the page the operation produced (byte for byte, also the
//! free space and directory).

#[cfg(test)]
pub(crate) mod tests {
    use rstest::rstest;

    use crate::{
        innodb::innodb0types::{TrxId, UNIV_PAGE_SIZE},
        log::{
            log0apply::{btr_page_reorganize_low, recv_apply_log_rec_body},
            log0recv::{MlogBody, MlogRecord, recv_parse_log_rec},
        },
        mtr::mtr0types::MlogType,
        page::{
            page0cur::{
                PAGE_CUR_LE, page_cur_delete_rec_logged, page_cur_search,
                page_cur_tuple_insert_logged,
            },
            page0page::{
                page_copy_rec_list_end_logged,
                page_copy_rec_list_end_no_locks_logged,
                page_copy_rec_list_start_logged, page_create_logged,
                page_create_prefix_logged, page_delete_rec_list_end_logged,
                page_delete_rec_list_start_logged, page_get_infimum_rec,
                page_get_supremum_rec, page_get_user_recs, page_has_prefixes,
                page_set_max_trx_id_logged, page_validate,
            },
            page0types::{NoLog, PageRedo},
        },
        rem::{rem0rec::rec_get_offsets, rem0types::IndexDef},
        tests::test0utils::{
            Format::{self, Compact, Prefix, Redundant},
            kv_index, kv_index_sys, kv_key, kv_tuple,
        },
    };

    pub(crate) type Recs = Vec<(MlogType, MlogBody)>;

    fn index(comp: bool, sys: bool) -> IndexDef {
        if sys {
            kv_index_sys(comp)
        } else {
            // Without system columns only a secondary index is valid in a
            // redo index description (n_uniq = n).
            let mut index = kv_index(comp);
            index.type_ = 0;
            index
        }
    }

    fn val(k: u32) -> Vec<u8> {
        (0..(k as usize * 7) % 90).map(|i| (k as usize + i) as u8).collect()
    }

    /// A page of `index` with `keys` inserted (unlogged).
    fn page(
        format: Format,
        index: &IndexDef,
        keys: impl IntoIterator<Item = u32>,
    ) -> Vec<u8> {
        let mut p = format.new_page();
        for k in keys {
            insert(&mut p, index, k, &mut NoLog);
        }
        p
    }

    fn insert(p: &mut [u8], index: &IndexDef, k: u32, r: &mut dyn PageRedo) {
        let cur =
            page_cur_search(p, index, &kv_key(index, k), PAGE_CUR_LE).unwrap();
        page_cur_tuple_insert_logged(
            p,
            cur,
            index,
            &kv_tuple(index, k, Some(&val(k))),
            0,
            r,
        )
        .unwrap()
        .unwrap();
    }

    /// Encodes `recs` for page (5, 9), parses them back and applies them
    /// to `before`; the result must be `after`. Returns the types.
    fn check(before: &[u8], after: &[u8], recs: Recs) -> Vec<MlogType> {
        let types = recs.iter().map(|r| r.0).collect();
        if let Some(diff) = replay_diff(before, after, recs) {
            panic!("{types:?}: {diff}");
        }
        types
    }

    /// The first difference between `after` and what the replay of `recs`
    /// makes of `before`.
    pub(crate) fn replay_diff(
        before: &[u8],
        after: &[u8],
        recs: Recs,
    ) -> Option<String> {
        let mut bytes = Vec::new();
        for (ty, body) in recs {
            MlogRecord::new(ty, 5, 9, body).encode(&mut bytes);
        }
        let mut img = before.to_vec();
        let mut pos = 0;
        while pos < bytes.len() {
            let (r, len) = recv_parse_log_rec(&bytes[pos..]).unwrap();
            pos += len;
            if let Err(e) = recv_apply_log_rec_body(&r, &mut img) {
                return Some(format!("{:?}: {e:?}", r.ty));
            }
        }
        let i = (0..UNIV_PAGE_SIZE).find(|&i| img[i] != after[i])?;
        Some(format!("byte {i} differs (redo {} page {})", img[i], after[i]))
    }

    #[rstest]
    fn insert_and_delete(
        #[values(Redundant, Compact, Prefix)] format: Format,
        #[values(false, true)] sys: bool,
    ) {
        let comp = format.comp();
        let index = index(comp, sys);
        let before = page(format, &index, (0..60).map(|k| k * 3));
        let mut p = before.clone();
        let mut recs = Recs::new();
        // Inserts in the middle, at both ends and over freed space.
        for k in [31, 0u32.wrapping_sub(0), 200, 1, 2, 89] {
            insert(&mut p, &index, k + 1000 * (k == 0) as u32, &mut recs);
        }
        let recs_list = page_get_user_recs(&p).unwrap();
        for &rec in recs_list.iter().step_by(4) {
            let offsets =
                rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
            page_cur_delete_rec_logged(
                &mut p, None, rec, &index, &offsets, &mut recs,
            )
            .unwrap();
        }
        for k in [4, 10, 16] {
            insert(&mut p, &index, k + 10_000, &mut recs);
        }
        page_validate(&p, &index).unwrap();
        let types = check(&before, &p, recs);
        let (ins, del) = if comp {
            (MlogType::MLogCompRecInsert, MlogType::MLogCompRecDelete)
        } else {
            (MlogType::MLogRecInsert, MlogType::MLogRecDelete)
        };
        assert!(types.contains(&ins) && types.contains(&del));
    }

    #[rstest]
    fn list_deletes_and_copies(
        #[values(Redundant, Compact, Prefix)] format: Format,
        #[values(false, true)] sys: bool,
    ) {
        let comp = format.comp();
        let index = index(comp, sys);
        let src = page(format, &index, 10..90);
        let mid = page_get_user_recs(&src).unwrap()[40];

        // LIST_END_DELETE / LIST_START_DELETE.
        for start in [false, true] {
            let mut p = src.clone();
            let mut recs = Recs::new();
            if start {
                page_delete_rec_list_start_logged(
                    &mut p, None, mid, &index, &mut recs,
                )
                .unwrap();
            } else {
                page_delete_rec_list_end_logged(
                    &mut p, None, mid, &index, None, &mut recs,
                )
                .unwrap();
            }
            let t = check(&src, &p, recs);
            assert_eq!(t.len(), 1);
        }

        // LIST_END_COPY_CREATED (empty page) and REC_INSERTs (not empty),
        // and the copy of a list start.
        let empty = page(format, &index, []);
        let mut p = empty.clone();
        let mut recs = Recs::new();
        page_copy_rec_list_end_logged(&mut p, &src, mid, &index, &mut recs)
            .unwrap();
        page_validate(&p, &index).unwrap();
        let t = check(&empty, &p, recs);
        assert_eq!(
            t,
            vec![if comp {
                MlogType::MLogCompListEndCopyCreated
            } else {
                MlogType::MLogListEndCopyCreated
            }]
        );
        for end in [true, false] {
            // The copied records go after the infimum (end) or after the
            // last record (start) of the destination.
            let some =
                page(format, &index, if end { [1000, 1001] } else { [1, 2] });
            let mut p = some.clone();
            let mut recs = Recs::new();
            if end {
                let at = page_get_infimum_rec(&src);
                page_copy_rec_list_end_logged(
                    &mut p, &src, at, &index, &mut recs,
                )
                .unwrap();
            } else {
                let at = page_get_supremum_rec(&src);
                page_copy_rec_list_start_logged(
                    &mut p, &src, at, &index, &mut recs,
                )
                .unwrap();
            }
            page_validate(&p, &index).unwrap();
            check(&some, &p, recs);
        }
        let some = page(format, &index, [1000, 1001]);
        let mut p = some.clone();
        let mut recs = Recs::new();
        page_copy_rec_list_end_no_locks_logged(
            &mut p,
            &src,
            page_get_infimum_rec(&src),
            &index,
            &mut recs,
        )
        .unwrap();
        check(&some, &p, recs);
    }

    #[rstest]
    fn create_reorganize_and_header_fields(
        #[values(Redundant, Compact, Prefix)] format: Format,
    ) {
        let comp = format.comp();
        let index = index(comp, true);
        let before = page(format, &index, 0..50);
        // PAGE_CREATE over a used page.
        let mut p = before.clone();
        let mut recs = Recs::new();
        match format {
            Prefix => page_create_prefix_logged(&mut p, &mut recs),
            _ => page_create_logged(&mut p, comp, &mut recs),
        }
        .unwrap();
        page_set_max_trx_id_logged(&mut p, TrxId(77), &mut recs);
        check(&before, &p, recs);
        // PAGE_REORGANIZE (btr_page_reorganize_low logs only the record).
        let mut p = before.clone();
        for &rec in page_get_user_recs(&p).unwrap().iter().step_by(3) {
            let offsets =
                rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
            page_cur_delete_rec_logged(
                &mut p, None, rec, &index, &offsets, &mut NoLog,
            )
            .unwrap();
        }
        let fragmented = p.clone();
        btr_page_reorganize_low(&mut p, &index).unwrap();
        page_validate(&p, &index).unwrap();
        assert_eq!(page_has_prefixes(&p), format == Prefix);
        let recs = vec![(
            if comp {
                MlogType::MLogCompPageReorganize
            } else {
                MlogType::MLogPageReorganize
            },
            MlogBody::PageReorganize {
                index: crate::log::log0apply::mlog_index_desc(&index),
            },
        )];
        check(&fragmented, &p, recs);
    }
}
