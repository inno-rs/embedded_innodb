//! Golden tests for the redo apply functions: every operation is
//! performed directly on one page, its redo record is produced by the
//! writer and pushed through encode and parse, and applying it to a copy
//! of the page from before the operation must give the same bytes.
#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rstest::rstest;

    use crate::{
        btr::btr0blob::btr_rec_field_ref_offset,
        data::data0types::{
            DATA_BLOB, DATA_CHAR, DATA_INT, DATA_NOT_NULL, DATA_ROLL_PTR,
            DATA_SYS, DATA_TRX_ID, DATA_UNSIGNED, DATA_VARCHAR, DFieldBuilder,
            DTuple,
        },
        fil::fil0types::{FIL_PAGE_LSN, FIL_PAGE_TYPE, FilPageType},
        innodb::innodb0types::{DbErr, TrxId, UNIV_PAGE_SIZE, UNIV_SQL_NULL},
        log::{
            log0apply::*,
            log0recv::{
                InsertInfo, InsertRec, MlogBody, MlogRecord, SysVals,
                UpdField, UpdVector, encode_insert, encode_list_end_copy,
                encode_rec_insert, recv_parse_log_rec,
            },
        },
        mach::mach0data::{mach_read_from_2, mach_read_from_8},
        mtr::mtr0types::MlogType,
        page::page0key::page_rec_get_offsets,
        page::page0types::NoLog,
        page::{
            page0cur::{
                PAGE_CUR_GE, PAGE_CUR_LE, page_cur_delete_rec,
                page_cur_search, page_cur_tuple_insert_logged,
            },
            page0page::{
                PAGE_GARBAGE, PAGE_HEADER, PAGE_LEVEL, page_create,
                page_delete_rec_list_end, page_delete_rec_list_start,
                page_get_infimum_rec, page_get_n_recs, page_get_supremum_rec,
                page_get_user_recs, page_header_get_field, page_rec_get_next,
                page_validate,
            },
        },
        rem::{
            rem0rec::{
                REC_INFO_MIN_REC_FLAG, rec_get_deleted_flag,
                rec_get_info_bits, rec_get_nth_field, rec_get_offsets,
                rec_set_deleted_flag, rec_set_info_bits, rec_set_nth_field,
            },
            rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
        },
        tests::test0utils::{kv_index, truncated_leaf},
        trx::trx0undo::*,
    };

    // -----------------------------------------------------------------
    // Fixtures.

    /// A clustered index: `id INT UNSIGNED NOT NULL`, `DB_TRX_ID`,
    /// `DB_ROLL_PTR`, `name VARCHAR(400)`, `code CHAR(10)`, `note
    /// VARCHAR(100)`.
    fn clust(comp: bool) -> IndexDef {
        IndexDef::new(
            11,
            0,
            3,
            comp,
            DICT_CLUSTERED | DICT_UNIQUE,
            1,
            vec![
                FieldDef::new(
                    DATA_INT as u16,
                    (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                    4,
                    comp,
                ),
                FieldDef::new(
                    DATA_SYS as u16,
                    (DATA_TRX_ID | DATA_NOT_NULL) as u32,
                    6,
                    comp,
                ),
                FieldDef::new(
                    DATA_SYS as u16,
                    (DATA_ROLL_PTR | DATA_NOT_NULL) as u32,
                    7,
                    comp,
                ),
                FieldDef::new(DATA_VARCHAR as u16, 0, 400, comp),
                FieldDef::new(DATA_CHAR as u16, 0, 10, comp),
                FieldDef::new(DATA_VARCHAR as u16, 0, 100, comp),
            ],
        )
    }

    /// A secondary index on `(name, id)`.
    fn sec(comp: bool) -> IndexDef {
        IndexDef::new(
            12,
            0,
            4,
            comp,
            0,
            2,
            vec![
                FieldDef::new(DATA_VARCHAR as u16, 0, 400, comp),
                FieldDef::new(
                    DATA_INT as u16,
                    (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                    4,
                    comp,
                ),
            ],
        )
    }

    fn field(
        index: &IndexDef,
        n: usize,
        v: Option<Vec<u8>>,
    ) -> crate::data::data0types::DField {
        DFieldBuilder::default()
            .len(v.as_ref().map_or(UNIV_SQL_NULL, Vec::len))
            .data(v.unwrap_or_default())
            .dtype(index.fields[n].dtype())
            .build()
            .unwrap()
    }

    /// A row of [`clust`] or [`sec`] for key `k`; `rng` picks the
    /// optional columns.
    fn row(index: &IndexDef, k: u32, rng: &mut ChaCha8Rng) -> DTuple {
        let name = if rng.random_bool(0.2) {
            None
        } else {
            let len = rng.random_range(0..300);
            Some(vec![b'a' + (k % 26) as u8; len])
        };
        if index.is_clust() {
            let mut t = DTuple::new(6);
            t.fields[0] = field(index, 0, Some(k.to_be_bytes().to_vec()));
            t.fields[1] = field(index, 1, Some(vec![0, 0, 0, 0, 1, k as u8]));
            t.fields[2] = field(index, 2, Some(vec![0x80, 0, 0, 0, 1, 2, 3]));
            t.fields[3] = field(index, 3, name);
            t.fields[4] = field(
                index,
                4,
                if rng.random_bool(0.5) {
                    Some(b"0123456789".to_vec())
                } else {
                    None
                },
            );
            t.fields[5] =
                field(index, 5, Some(vec![b'n'; rng.random_range(0..40)]));
            t
        } else {
            let mut t = DTuple::new(2);
            t.fields[0] = field(index, 0, name);
            t.fields[1] = field(index, 1, Some(k.to_be_bytes().to_vec()));
            t
        }
    }

    fn new_page(comp: bool) -> Vec<u8> {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        page_create(&mut p, comp).unwrap();
        p
    }

    fn validate(p: &[u8], index: &IndexDef) {
        if let Err(e) = page_validate(p, index) {
            panic!("page_validate: {e}");
        }
    }

    fn rec_type(
        index: &IndexDef,
        redundant: MlogType,
        compact: MlogType,
    ) -> MlogType {
        if index.comp { compact } else { redundant }
    }

    /// Encode, parse back (must round-trip) and apply to `before`, which
    /// must then equal `after`.
    fn check_redo(rec: MlogRecord, before: &[u8], after: &[u8]) {
        let bytes = rec.to_bytes();
        let (parsed, len) = recv_parse_log_rec(&bytes).expect("parses");
        assert_eq!(len, bytes.len());
        assert_eq!(parsed, rec);
        let mut page = before.to_vec();
        recv_apply_log_rec_body(&parsed, &mut page).expect("applies");
        if page != after {
            let first = page.iter().zip(after).position(|(a, b)| a != b);
            panic!("{:?}: applied page differs at byte {first:?}", rec.ty);
        }
    }

    fn idx_desc(index: &IndexDef) -> Option<crate::log::log0recv::IndexDesc> {
        mlog_index_desc(index)
    }

    /// Insert `n` random rows and delete some, checking the redo of every
    /// operation. Returns the page.
    fn build(index: &IndexDef, n: u32, seed: u64) -> Vec<u8> {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut p = new_page(index.comp);
        let mut keys: Vec<u32> = Vec::new();
        for _ in 0..n {
            let before = p.clone();
            if !keys.is_empty() && rng.random_bool(0.25) {
                // Delete a random record.
                let k = keys.swap_remove(rng.random_range(0..keys.len()));
                let rec = find(&p, index, k);
                let offsets =
                    rec_get_offsets(&p, rec, index, usize::MAX).unwrap();
                page_cur_delete_rec(&mut p, None, rec, index, &offsets)
                    .unwrap();
                let r = MlogRecord::new(
                    rec_type(
                        index,
                        MlogType::MLogRecDelete,
                        MlogType::MLogCompRecDelete,
                    ),
                    0,
                    3,
                    MlogBody::RecDelete {
                        index: idx_desc(index),
                        offset: rec as u16,
                    },
                );
                check_redo(r, &before, &p);
                continue;
            }
            let k = loop {
                let k = rng.random_range(0..10_000);
                if !keys.contains(&k) {
                    break k;
                }
            };
            let mut t = row(index, k, &mut rng);
            t.n_fields_cmp = index.n_uniq;
            let cur = page_cur_search(&p, index, &t, PAGE_CUR_LE).unwrap();
            let Some(ins) = page_cur_tuple_insert_logged(
                &mut p, cur, index, &t, 0, &mut NoLog,
            )
            .unwrap() else {
                break;
            };
            keys.push(k);
            let offs = rec_get_offsets(&p, ins, index, usize::MAX).unwrap();
            let rec = page_cur_insert_rec_write_log(
                &p,
                ins,
                offs.sizes(),
                cur,
                index,
                false,
            )
            .unwrap();
            let r = MlogRecord::new(
                rec_type(
                    index,
                    MlogType::MLogRecInsert,
                    MlogType::MLogCompRecInsert,
                ),
                0,
                3,
                MlogBody::RecInsert {
                    index: idx_desc(index),
                    rec: rec.to_owned(),
                },
            );
            // The same bytes as those written without a copy.
            let (mut copied, mut direct) = (Vec::new(), Vec::new());
            r.encode(&mut copied);
            encode_rec_insert(&mut direct, (0, 3), index, &rec);
            assert_eq!(direct, copied);
            check_redo(r, &before, &p);
        }
        validate(&p, index);
        p
    }

    /// The record of an insert into any index, or of a copy of records, has
    /// the same bytes as its [`MlogRecord`], the first time and later, and recovery reads the same
    /// from it. A changed clone gets a description of its own.
    #[rstest]
    fn insert_records_of_random_indexes(#[values(1, 2, 3)] seed: u64) {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let types = [DATA_INT, DATA_CHAR, DATA_VARCHAR, DATA_BLOB];
        for _ in 0..500 {
            let comp = rng.random_bool(0.8);
            let n = rng.random_range(1..80);
            let fields = (0..n).map(|_| {
                let ty = types[rng.random_range(0..types.len())];
                let null =
                    if rng.random_bool(0.5) { DATA_NOT_NULL } else { 0 };
                let len = rng.random_range(1..600);
                FieldDef::new(ty as u16, null as u32, len, comp)
            });
            let mut fields: Vec<_> = fields.collect();
            let n_uniq = rng.random_range(1..=n);
            // As in every clustered index, they follow the key.
            let sys = |prtype, len| {
                let prtype = (prtype | DATA_NOT_NULL) as u32;
                FieldDef::new(DATA_SYS as u16, prtype, len, comp)
            };
            let sys = [sys(DATA_TRX_ID, 6), sys(DATA_ROLL_PTR, 7)];
            fields.splice(n_uniq..n_uniq, sys);
            let index =
                IndexDef::new(1, 0, 3, comp, DICT_CLUSTERED, n_uniq, fields);
            let check = |index: &IndexDef, rng: &mut ChaCha8Rng| {
                let page =
                    (rng.random::<u32>() >> 8, rng.random_range(0..999));
                let end = rng.random_range(0..300);
                let info = rng.random_bool(0.5).then(|| InsertInfo {
                    info_and_status_bits: rng.random(),
                    origin_offset: rng.random_range(0..300),
                    mismatch_index: rng.random_range(0..300),
                });
                let rec = InsertRec {
                    cursor_offset: Some(rng.random_range(0..16_384)),
                    info,
                    data: vec![rng.random(); end],
                };
                let mut bytes = Vec::new();
                let borrowed = InsertRec {
                    cursor_offset: rec.cursor_offset,
                    info: rec.info,
                    data: &rec.data[..],
                };
                encode_rec_insert(&mut bytes, page, index, &borrowed);
                // The same for a copy of two records to an empty page.
                let short = InsertRec { cursor_offset: None, ..rec.clone() };
                let mut inserts = Vec::new();
                encode_insert(&mut inserts, &short);
                encode_insert(&mut inserts, &short);
                let mut copy = Vec::new();
                encode_list_end_copy(&mut copy, page, index, &inserts);
                let ty = rec_type(
                    index,
                    MlogType::MLogListEndCopyCreated,
                    MlogType::MLogCompListEndCopyCreated,
                );
                let body = MlogBody::ListEndCopyCreated {
                    index: idx_desc(index),
                    recs: vec![short; 2],
                };
                let want = MlogRecord::new(ty, page.0, page.1, body);
                assert_eq!(copy, want.to_bytes());
                let parsed = recv_parse_log_rec(&copy).unwrap();
                assert_eq!(parsed, (want, copy.len()));
                let ty = rec_type(
                    index,
                    MlogType::MLogRecInsert,
                    MlogType::MLogCompRecInsert,
                );
                let body = MlogBody::RecInsert { index: idx_desc(index), rec };
                let want = MlogRecord::new(ty, page.0, page.1, body);
                assert_eq!(bytes, want.to_bytes());
                let parsed = recv_parse_log_rec(&bytes).unwrap();
                assert_eq!(parsed, (want, bytes.len()));
            };
            check(&index, &mut rng);
            check(&index, &mut rng);
            let mut changed = index.clone();
            changed.fields.push(FieldDef::new(DATA_INT as u16, 0, 4, comp));
            check(&changed, &mut rng);
            check(&IndexDef { type_: 0, ..index.clone() }, &mut rng);
            check(&index, &mut rng);
        }
    }

    fn key_of(p: &[u8], index: &IndexDef, rec: usize) -> u32 {
        let offsets = rec_get_offsets(p, rec, index, usize::MAX).unwrap();
        let n = if index.is_clust() { 0 } else { 1 };
        u32::from_be_bytes(
            rec_get_nth_field(p, rec, &offsets, n)
                .unwrap()
                .try_into()
                .unwrap(),
        )
    }

    fn find(p: &[u8], index: &IndexDef, k: u32) -> usize {
        page_get_user_recs(p)
            .unwrap()
            .into_iter()
            .find(|&r| key_of(p, index, r) == k)
            .unwrap()
    }

    // -----------------------------------------------------------------
    // Index pages.

    #[rstest]
    fn insert_and_delete(
        #[values(false, true)] comp: bool,
        #[values(true, false)] clustered: bool,
        #[values(1, 2, 3)] seed: u64,
    ) {
        let index = if clustered { clust(comp) } else { sec(comp) };
        let p = build(&index, 300, seed);
        assert!(page_get_n_recs(&p) > 10);
        assert!(
            page_header_get_field(&p, PAGE_GARBAGE) > 0,
            "free list exercised"
        );
    }

    #[rstest]
    fn list_end_and_start_delete(
        #[values(false, true)] comp: bool,
        #[values(true, false)] clustered: bool,
    ) {
        let index = if clustered { clust(comp) } else { sec(comp) };
        let p = build(&index, 120, 7);
        let recs = page_get_user_recs(&p).unwrap();
        for &at in &[0, 1, recs.len() / 3, recs.len() / 2, recs.len() - 1] {
            let rec = recs[at];
            let mut end = p.clone();
            page_delete_rec_list_end(&mut end, None, rec, &index, None)
                .unwrap();
            validate(&end, &index);
            let r = MlogRecord::new(
                rec_type(
                    &index,
                    MlogType::MLogListEndDelete,
                    MlogType::MLogCompListEndDelete,
                ),
                0,
                3,
                MlogBody::ListDelete {
                    index: idx_desc(&index),
                    offset: rec as u16,
                },
            );
            check_redo(r, &p, &end);

            let mut start = p.clone();
            page_delete_rec_list_start(&mut start, None, rec, &index).unwrap();
            validate(&start, &index);
            let r = MlogRecord::new(
                rec_type(
                    &index,
                    MlogType::MLogListStartDelete,
                    MlogType::MLogCompListStartDelete,
                ),
                0,
                3,
                MlogBody::ListDelete {
                    index: idx_desc(&index),
                    offset: rec as u16,
                },
            );
            check_redo(r, &p, &start);
        }
    }

    #[rstest]
    fn copy_to_created_page(
        #[values(false, true)] comp: bool,
        #[values(true, false)] clustered: bool,
        #[values(0, 1, 5, 40)] from: usize,
    ) {
        let index = if clustered { clust(comp) } else { sec(comp) };
        let src = build(&index, 150, 11);
        let recs = page_get_user_recs(&src).unwrap();
        let from = recs[from.min(recs.len() - 1)];
        let empty = new_page(comp);
        let mut dst = empty.clone();
        crate::page::page0cur::page_copy_rec_list_end_to_created_page_logged(
            &mut dst, &src, from, &index, &mut NoLog,
        )
        .unwrap();
        validate(&dst, &index);
        // The short inserts, as page_copy_rec_list_end_to_created_page
        // logs them: each record against its predecessor.
        let mut short = Vec::new();
        let mut prev = page_get_infimum_rec(&dst);
        let mut rec = page_rec_get_next(&dst, prev).unwrap();
        while rec != page_get_supremum_rec(&dst) {
            let offs = rec_get_offsets(&dst, rec, &index, usize::MAX).unwrap();
            short.push(
                page_cur_insert_rec_write_log(
                    &dst,
                    rec,
                    offs.sizes(),
                    prev,
                    &index,
                    true,
                )
                .unwrap()
                .to_owned(),
            );
            prev = rec;
            rec = page_rec_get_next(&dst, rec).unwrap();
        }
        let r = MlogRecord::new(
            rec_type(
                &index,
                MlogType::MLogListEndCopyCreated,
                MlogType::MLogCompListEndCopyCreated,
            ),
            0,
            3,
            MlogBody::ListEndCopyCreated {
                index: idx_desc(&index),
                recs: short,
            },
        );
        check_redo(r, &empty, &dst);
    }

    #[rstest]
    fn reorganize(
        #[values(false, true)] comp: bool,
        #[values(true, false)] clustered: bool,
    ) {
        let index = if clustered { clust(comp) } else { sec(comp) };
        let mut p = build(&index, 200, 5);
        p[PAGE_HEADER + PAGE_LEVEL + 1] = 0; // a leaf
        let before_keys: Vec<u32> = page_get_user_recs(&p)
            .unwrap()
            .into_iter()
            .map(|r| key_of(&p, &index, r))
            .collect();
        let mut direct = p.clone();
        btr_page_reorganize_low(&mut direct, &index).unwrap();
        validate(&direct, &index);
        assert_eq!(page_header_get_field(&direct, PAGE_GARBAGE), 0);
        let after_keys: Vec<u32> = page_get_user_recs(&direct)
            .unwrap()
            .into_iter()
            .map(|r| key_of(&direct, &index, r))
            .collect();
        assert_eq!(before_keys, after_keys);
        let r = MlogRecord::new(
            rec_type(
                &index,
                MlogType::MLogPageReorganize,
                MlogType::MLogCompPageReorganize,
            ),
            0,
            3,
            MlogBody::PageReorganize { index: idx_desc(&index) },
        );
        check_redo(r, &p, &direct);
    }

    #[rstest]
    fn delete_marks_and_update_in_place(#[values(false, true)] comp: bool) {
        let index = clust(comp);
        let p = build(&index, 60, 3);
        let sys = SysVals {
            pos: 1,
            roll_ptr: [0x81, 0, 0, 0x22, 0, 0x33, 0x44],
            trx_id: 0xABCDEF,
        };
        for rec in page_get_user_recs(&p).unwrap().into_iter().step_by(7) {
            // Clustered delete mark, with and without the system fields.
            for flags in [0, BTR_KEEP_SYS_FLAG] {
                let mut direct = p.clone();
                rec_set_deleted_flag(&mut direct, rec, comp, true);
                if flags == 0 {
                    let offsets =
                        rec_get_offsets(&direct, rec, &index, usize::MAX)
                            .unwrap();
                    rec_set_nth_field(
                        &mut direct,
                        rec,
                        &offsets,
                        1,
                        Some(&[0, 0, 0, 0xAB, 0xCD, 0xEF]),
                    )
                    .unwrap();
                    rec_set_nth_field(
                        &mut direct,
                        rec,
                        &offsets,
                        2,
                        Some(&sys.roll_ptr),
                    )
                    .unwrap();
                }
                let r = MlogRecord::new(
                    rec_type(
                        &index,
                        MlogType::MLogRecClustDeleteMark,
                        MlogType::MLogCompRecClustDeleteMark,
                    ),
                    0,
                    3,
                    MlogBody::ClustDeleteMark {
                        index: idx_desc(&index),
                        flags,
                        val: 1,
                        sys,
                        offset: rec as u16,
                    },
                );
                check_redo(r, &p, &direct);
                assert!(rec_get_deleted_flag(&direct, rec, comp));
            }
            // Secondary delete mark (type 11 for both formats).
            let mut direct = p.clone();
            rec_set_deleted_flag(&mut direct, rec, comp, true);
            let r = MlogRecord::new(
                MlogType::MLogRecSecDeleteMark,
                0,
                3,
                MlogBody::SecDeleteMark {
                    index: None,
                    val: 1,
                    offset: rec as u16,
                },
            );
            check_redo(r, &p, &direct);
            // Update in place of `code` (same size) and `note` (same size).
            let offsets =
                rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
            let note_len = offsets.nth_size(5);
            let mut fields = vec![UpdField {
                field_no: 5,
                data: Some(vec![b'Z'; note_len]),
            }];
            if !offsets.nth_sql_null(4) {
                fields.push(UpdField {
                    field_no: 4,
                    data: Some(b"abcdefghij".to_vec()),
                });
            }
            let update = UpdVector { info_bits: 0, fields };
            let mut direct = p.clone();
            let o = rec_get_offsets(&direct, rec, &index, usize::MAX).unwrap();
            rec_set_info_bits(&mut direct, rec, comp, 0);
            rec_set_nth_field(
                &mut direct,
                rec,
                &o,
                1,
                Some(&[0, 0, 0, 0xAB, 0xCD, 0xEF]),
            )
            .unwrap();
            rec_set_nth_field(&mut direct, rec, &o, 2, Some(&sys.roll_ptr))
                .unwrap();
            for f in &update.fields {
                rec_set_nth_field(
                    &mut direct,
                    rec,
                    &o,
                    f.field_no as usize,
                    f.data.as_deref(),
                )
                .unwrap();
            }
            let r = MlogRecord::new(
                rec_type(
                    &index,
                    MlogType::MLogRecUpdateInPlace,
                    MlogType::MLogCompRecUpdateInPlace,
                ),
                0,
                3,
                MlogBody::UpdateInPlace {
                    index: idx_desc(&index),
                    flags: 0,
                    sys,
                    offset: rec as u16,
                    update,
                },
            );
            check_redo(r, &p, &direct);
            // Min rec mark.
            let mut direct = p.clone();
            let bits = rec_get_info_bits(&direct, rec, comp);
            rec_set_info_bits(
                &mut direct,
                rec,
                comp,
                bits | REC_INFO_MIN_REC_FLAG,
            );
            let r = MlogRecord::new(
                rec_type(
                    &index,
                    MlogType::MLogRecMinMark,
                    MlogType::MLogCompRecMinMark,
                ),
                0,
                3,
                MlogBody::MinMark { offset: rec as u16 },
            );
            check_redo(r, &p, &direct);
        }
    }

    #[rstest]
    fn redundant_update_to_and_from_null() {
        let index = clust(false);
        let p = build(&index, 40, 9);
        for rec in page_get_user_recs(&p).unwrap() {
            let o = rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
            let data = if o.nth_sql_null(4) {
                Some(b"klmnopqrst".to_vec())
            } else {
                None
            };
            let update = UpdVector {
                info_bits: 0x20,
                fields: vec![UpdField { field_no: 4, data }],
            };
            let mut direct = p.clone();
            rec_set_info_bits(&mut direct, rec, false, 0x20);
            rec_set_nth_field(
                &mut direct,
                rec,
                &o,
                4,
                update.fields[0].data.as_deref(),
            )
            .unwrap();
            let sys = SysVals { pos: 1, roll_ptr: [0; 7], trx_id: 0 };
            let r = MlogRecord::new(
                MlogType::MLogRecUpdateInPlace,
                0,
                3,
                MlogBody::UpdateInPlace {
                    index: None,
                    flags: BTR_KEEP_SYS_FLAG,
                    sys,
                    offset: rec as u16,
                    update,
                },
            );
            check_redo(r, &p, &direct);
        }
    }

    #[rstest]
    fn page_create_record(#[values(false, true)] comp: bool) {
        let index = clust(comp);
        let p = build(&index, 30, 1);
        let mut direct = p.clone();
        page_create(&mut direct, comp).unwrap();
        let ty = if comp {
            MlogType::MLogCompPageCreate
        } else {
            MlogType::MLogPageCreate
        };
        check_redo(MlogRecord::new(ty, 0, 3, MlogBody::Empty), &p, &direct);
        // The other format too: page create allows any page.
        let mut direct = p.clone();
        page_create(&mut direct, !comp).unwrap();
        let ty = if comp {
            MlogType::MLogPageCreate
        } else {
            MlogType::MLogCompPageCreate
        };
        check_redo(MlogRecord::new(ty, 0, 3, MlogBody::Empty), &p, &direct);
    }

    #[test]
    fn mismatched_format_is_corrupt() {
        let p = build(&clust(true), 10, 1);
        let rec = page_get_user_recs(&p).unwrap()[0];
        let r = MlogRecord::new(
            MlogType::MLogRecDelete,
            0,
            3,
            MlogBody::RecDelete { index: None, offset: rec as u16 },
        );
        let mut q = p.clone();
        assert!(matches!(
            recv_apply_log_rec_body(&r, &mut q),
            Err(ApplyError::Corrupt(_))
        ));
        let r = MlogRecord::new(
            MlogType::MLogCompRecDelete,
            0,
            3,
            MlogBody::RecDelete { index: idx_desc(&clust(true)), offset: 7 },
        );
        assert!(recv_apply_log_rec_body(&r, &mut q).is_err());
    }

    // -----------------------------------------------------------------
    // Index descriptions.

    #[rstest]
    fn index_description_round_trip(#[values(true, false)] clustered: bool) {
        let index = if clustered { clust(true) } else { sec(true) };
        let desc = mlog_index_desc(&index).unwrap();
        assert_eq!(desc.n_uniq as usize, index.n_unique_in_tree());
        if clustered {
            // id INT NOT NULL, DB_TRX_ID, DB_ROLL_PTR, VARCHAR(400),
            // CHAR(10), VARCHAR(100).
            assert_eq!(
                desc.fields,
                vec![0x8004, 0x8006, 0x8007, 0x7FFF, 10, 0]
            );
        } else {
            assert_eq!(desc.fields, vec![0x7FFF, 0x8004]);
        }
        let dummy = mlog_parse_index(Some(&desc));
        assert_eq!(dummy.is_clust(), clustered);
        assert_eq!(dummy.n_nullable, index.n_nullable);
        assert_eq!(dummy.n_unique_in_tree(), index.n_unique_in_tree());
        for (a, b) in dummy.fields.iter().zip(&index.fields) {
            assert_eq!(a.fixed_len, b.fixed_len);
            assert_eq!(a.nullable(), b.nullable());
            assert_eq!(a.is_big(), b.is_big());
        }
        assert!(mlog_index_desc(&clust(false)).is_none());
    }

    /// The restore field of normalised keys is one field after the unique
    /// ones; that is not a clustered index.
    #[test]
    fn index_description_with_restore_field() {
        let mut index = sec(true);
        index.fields.push(FieldDef::encoded(0));
        index.restore = true;
        let desc = mlog_index_desc(&index).unwrap();
        assert_eq!((desc.n_uniq, desc.fields.len()), (2, 3));
        let dummy = mlog_parse_index(Some(&desc));
        assert!(!dummy.is_clust() && dummy.restore);
        assert_eq!(dummy.n_unique_in_tree(), 2);
    }

    // -----------------------------------------------------------------
    // Byte writes and page initializations.

    #[test]
    fn byte_writes() {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        let cases = [
            (MlogType::MLog1Byte, 100u16, 0xAB),
            (MlogType::MLog2Bytes, 200, 0xABCD),
            (MlogType::MLog4Bytes, 300, 0xDEAD_BEEF),
        ];
        for (ty, offset, value) in cases {
            let r =
                MlogRecord::new(ty, 1, 2, MlogBody::NBytes { offset, value });
            recv_apply_log_rec_body(&r, &mut p).unwrap();
        }
        assert_eq!(p[100], 0xAB);
        assert_eq!(&p[200..202], &[0xAB, 0xCD]);
        assert_eq!(&p[300..304], &[0xDE, 0xAD, 0xBE, 0xEF]);
        let r = MlogRecord::new(
            MlogType::MLog8Bytes,
            1,
            2,
            MlogBody::EightBytes { offset: 400, value: 0x0102_0304_0506_0708 },
        );
        recv_apply_log_rec_body(&r, &mut p).unwrap();
        assert_eq!(&p[400..408], &[1, 2, 3, 4, 5, 6, 7, 8]);
        let r = MlogRecord::new(
            MlogType::MLogWriteString,
            1,
            2,
            MlogBody::WriteString { offset: 500, data: b"hello".to_vec() },
        );
        recv_apply_log_rec_body(&r, &mut p).unwrap();
        assert_eq!(&p[500..505], b"hello");
    }

    #[test]
    fn init_file_page_and_ibuf_bitmap() {
        let mut p = vec![0x5Au8; UNIV_PAGE_SIZE];
        let r = MlogRecord::new(
            MlogType::MLogInitFilePage,
            7,
            123,
            MlogBody::Empty,
        );
        recv_apply_log_rec_body(&r, &mut p).unwrap();
        assert_eq!(&p[4..8], &123u32.to_be_bytes());
        assert_eq!(&p[34..38], &7u32.to_be_bytes());
        assert_eq!(&p[16..24], &[0; 8]);
        assert_eq!(&p[UNIV_PAGE_SIZE - 8..], &[0; 8]);
        assert_eq!(p[0], 0x5A, "the rest of the page is left alone");
        assert_eq!(p[38], 0x5A);

        let r = MlogRecord::new(
            MlogType::MLogIbufBitmapInit,
            7,
            1,
            MlogBody::Empty,
        );
        recv_apply_log_rec_body(&r, &mut p).unwrap();
        assert_eq!(
            mach_read_from_2(&p[FIL_PAGE_TYPE..]),
            FilPageType::IbufBitmap as u16
        );
        assert!(p[94..94 + 8192].iter().all(|&b| b == 0));
        assert_eq!(p[94 + 8192], 0x5A);
    }

    // -----------------------------------------------------------------
    // Undo pages.

    fn rd2(p: &[u8], off: usize) -> usize {
        mach_read_from_2(&p[off..]) as usize
    }

    fn apply(p: &mut [u8], ty: MlogType, body: MlogBody) {
        let r = MlogRecord::new(ty, 0, 9, body);
        let (parsed, _) = recv_parse_log_rec(&r.to_bytes()).unwrap();
        recv_apply_log_rec_body(&parsed, p).unwrap();
    }

    #[test]
    fn undo_page_life_cycle() {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        apply(
            &mut p,
            MlogType::MLogUndoInit,
            MlogBody::UndoInit { undo_type: TRX_UNDO_INSERT as u32 },
        );
        assert_eq!(
            mach_read_from_2(&p[FIL_PAGE_TYPE..]),
            FilPageType::UndoLog as u16
        );
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START), 56);
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), 56);
        // The segment header follows the page header; the log header
        // follows the segment header.
        crate::mach::mach0data::mach_write_to_2(
            &mut p[TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE..],
            (TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE) as u16,
        );
        apply(
            &mut p,
            MlogType::MLogUndoHdrCreate,
            MlogBody::UndoHdr { trx_id: 0x1234 },
        );
        let hdr = TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE;
        assert_eq!(rd2(&p, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG), hdr);
        assert_eq!(
            rd2(&p, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE),
            TRX_UNDO_ACTIVE as usize
        );
        assert_eq!(mach_read_from_8(&p[hdr..]), 0x1234);
        assert_eq!(rd2(&p, hdr + TRX_UNDO_DEL_MARKS), 1);
        let first = hdr + TRX_UNDO_LOG_OLD_HDR_SIZE;
        assert_eq!(rd2(&p, hdr + TRX_UNDO_LOG_START), first);
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), first);

        apply(
            &mut p,
            MlogType::MLogUndoInsert,
            MlogBody::UndoInsert { data: b"undo-rec".to_vec() },
        );
        assert_eq!(rd2(&p, first), first + 12);
        assert_eq!(&p[first + 2..first + 10], b"undo-rec");
        assert_eq!(rd2(&p, first + 10), first);
        assert_eq!(
            rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE),
            first + 12
        );

        apply(&mut p, MlogType::MLogUndoEraseEnd, MlogBody::Empty);
        assert!(p[first + 12..UNIV_PAGE_SIZE - 8].iter().all(|&b| b == 0xFF));
        assert_eq!(&p[UNIV_PAGE_SIZE - 8..], &[0; 8]);

        // A second header on the same page, then discard it again.
        apply(
            &mut p,
            MlogType::MLogUndoHdrCreate,
            MlogBody::UndoHdr { trx_id: 0x99 },
        );
        let hdr2 = first + 12;
        assert_eq!(rd2(&p, hdr + TRX_UNDO_NEXT_LOG), hdr2);
        assert_eq!(rd2(&p, hdr2 + TRX_UNDO_PREV_LOG), hdr);
        apply(&mut p, MlogType::MLogUndoHdrDiscard, MlogBody::Empty);
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), hdr2);
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START), first);
        assert_eq!(rd2(&p, hdr + TRX_UNDO_NEXT_LOG), 0);
        assert_eq!(
            rd2(&p, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE),
            TRX_UNDO_CACHED as usize
        );
        assert_eq!(rd2(&p, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG), hdr);

        apply(
            &mut p,
            MlogType::MLogUndoHdrReuse,
            MlogBody::UndoHdr { trx_id: 0x77 },
        );
        assert_eq!(mach_read_from_8(&p[hdr..]), 0x77);
        assert_eq!(rd2(&p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), first);
        assert_eq!(
            rd2(&p, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE),
            TRX_UNDO_ACTIVE as usize
        );

        // Reuse needs an insert undo page.
        apply(
            &mut p,
            MlogType::MLogUndoInit,
            MlogBody::UndoInit { undo_type: 2 },
        );
        let r = MlogRecord::new(
            MlogType::MLogUndoHdrReuse,
            0,
            9,
            MlogBody::UndoHdr { trx_id: 1 },
        );
        assert!(recv_apply_log_rec_body(&r, &mut p).is_err());
        let _ = TrxId(0);
    }

    // -----------------------------------------------------------------
    // Page LSN handling.

    fn recv(rec: MlogRecord, start: u64, end: u64) -> RecvRecord {
        let bytes = rec.to_bytes();
        let hdr = 1
            + crate::mach::mach0data::mach_get_compressed_size(rec.space)
            + crate::mach::mach0data::mach_get_compressed_size(rec.page_no);
        RecvRecord {
            rec,
            start_lsn: start,
            end_lsn: end,
            body_len: bytes.len() - hdr,
        }
    }

    fn one_byte(offset: u16, value: u32) -> MlogRecord {
        MlogRecord::new(
            MlogType::MLog1Byte,
            0,
            5,
            MlogBody::NBytes { offset, value },
        )
    }

    #[test]
    fn recover_page_skips_old_records_and_stamps_lsn() {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        crate::mach::mach0data::mach_write_to_8(&mut p[FIL_PAGE_LSN..], 1000);
        let recs = vec![
            recv(one_byte(100, 1), 900, 950), // older than the page
            recv(one_byte(101, 2), 1000, 1100), // applied
            recv(one_byte(102, 3), 1100, 1200), // applied
        ];
        let out = recv_recover_page(&mut p, &recs, 0).unwrap();
        assert_eq!(out.modified, Some((1000, 1200)));
        assert_eq!(out.page_lsn, 1000);
        assert_eq!(&p[100..103], &[0, 2, 3]);
        // start + body length (2-byte offset + 1-byte value).
        assert_eq!(mach_read_from_8(&p[FIL_PAGE_LSN..]), 1103);
        assert_eq!(mach_read_from_8(&p[UNIV_PAGE_SIZE - 8..]), 1103);

        // Nothing newer: nothing applied, nothing stamped.
        let mut q = p.clone();
        let out = recv_recover_page(&mut q, &recs[..1], 0).unwrap();
        assert_eq!(out.modified, None);
        assert_eq!(q, p);

        // The buffer pool's newest modification wins over the page LSN.
        let mut q = p.clone();
        let out = recv_recover_page(&mut q, &recs, 1100).unwrap();
        assert_eq!(out.modified, Some((1100, 1200)));
    }

    #[test]
    fn init_file_page_resets_the_page_lsn() {
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        crate::mach::mach0data::mach_write_to_8(&mut p[FIL_PAGE_LSN..], 5000);
        let recs = vec![
            recv(
                MlogRecord::new(
                    MlogType::MLogInitFilePage,
                    0,
                    5,
                    MlogBody::Empty,
                ),
                100,
                200,
            ),
            recv(one_byte(100, 9), 200, 300),
        ];
        let out = recv_recover_page(&mut p, &recs, 0).unwrap();
        assert_eq!(out.modified, Some((100, 300)));
        assert_eq!(p[100], 9);
        assert_eq!(mach_read_from_8(&p[FIL_PAGE_LSN..]), 203);
    }

    // -----------------------------------------------------------------
    // File operations.

    #[derive(Default)]
    struct Spaces(Vec<(u32, Vec<u8>)>);

    impl TablespaceOps for Spaces {
        fn exists(&self, space: u32) -> bool {
            self.0.iter().any(|s| s.0 == space)
        }
        fn space_id_for_name(&self, name: &[u8]) -> Option<u32> {
            self.0.iter().find(|s| s.1 == name).map(|s| s.0)
        }
        fn delete(
            &mut self,
            space: u32,
        ) -> Result<(), crate::innodb::innodb0types::DbErr> {
            self.0.retain(|s| s.0 != space);
            Ok(())
        }
        fn rename(
            &mut self,
            space: u32,
            new_name: &[u8],
        ) -> Result<(), crate::innodb::innodb0types::DbErr> {
            for s in &mut self.0 {
                if s.0 == space {
                    s.1 = new_name.to_vec();
                }
            }
            Ok(())
        }
        fn create(
            &mut self,
            space: u32,
            name: &[u8],
            _flags: u32,
        ) -> Result<(), crate::innodb::innodb0types::DbErr> {
            self.0.push((space, name.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn file_operations_replay() {
        let mut s = Spaces::default();
        let op = |ty, space, page_no, name: &[u8], new_name: Option<&[u8]>| {
            MlogRecord::new(
                ty,
                space,
                page_no,
                MlogBody::FileOp {
                    flags: 0,
                    name: name.to_vec(),
                    new_name: new_name.map(<[u8]>::to_vec),
                },
            )
        };
        fil_op_replay(
            &op(MlogType::MLogFileCreate, 5, 0, b"db/t\0", None),
            &mut s,
        )
        .unwrap();
        fil_op_replay(
            &op(MlogType::MLogFileCreate, 6, 1, b"db/tmp\0", None),
            &mut s,
        )
        .unwrap();
        assert_eq!(s.0, vec![(5, b"db/t\0".to_vec())]);
        fil_op_replay(
            &op(MlogType::MLogFileRename, 5, 0, b"db/t\0", Some(b"db/u\0")),
            &mut s,
        )
        .unwrap();
        assert_eq!(s.space_id_for_name(b"db/u\0"), Some(5));
        fil_op_replay(
            &op(MlogType::MLogFileDelete, 5, 0, b"db/u\0", None),
            &mut s,
        )
        .unwrap();
        assert!(s.0.is_empty());
        // Space 0 is never replayed, and file operations leave pages alone.
        let r = op(MlogType::MLogFileDelete, 0, 0, b"x\0", None);
        fil_op_replay(&r, &mut s).unwrap();
        let mut p = vec![0u8; UNIV_PAGE_SIZE];
        recv_apply_log_rec_body(&r, &mut p).unwrap();
        assert!(p.iter().all(|&b| b == 0));
        let _ = (PAGE_CUR_GE, page_create);
    }

    /// A damaged record of the log, or a damaged page, can name a field that
    /// begins in the bytes that the page leaves out.
    #[test]
    fn a_field_that_is_left_out_is_corruption() {
        let index = kv_index(true);
        let p = truncated_leaf(1000..1020, 1023, 3);
        let rec = page_get_user_recs(&p).unwrap()[5];
        let sys = SysVals { pos: 0, roll_ptr: [0; 7], trx_id: 1 };
        let r = MlogRecord::new(
            MlogType::MLogCompRecClustDeleteMark,
            0,
            3,
            MlogBody::ClustDeleteMark {
                index: idx_desc(&index),
                flags: 0,
                val: 1,
                sys,
                offset: rec as u16,
            },
        );
        let r = recv_apply_log_rec_body(&r, &mut p.clone());
        let layer = Err(ApplyError::from(DbErr::Corruption));
        assert_eq!(r, layer);

        let offsets =
            page_rec_get_offsets(&p, rec, &index, usize::MAX).unwrap();
        assert_eq!(offsets.left_out(), 3);
        let r = btr_rec_field_ref_offset(rec, &offsets, 0);
        assert_eq!(r, Err(DbErr::Corruption));
        let r = rec_set_nth_field(&mut p.clone(), rec, &offsets, 0, None);
        assert_eq!(r, Err(DbErr::Corruption));
    }
}
