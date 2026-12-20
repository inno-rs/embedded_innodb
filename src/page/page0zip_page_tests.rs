//! Tests of the page layer on compressed pages (phase C1): record
//! inserts and deletes (`page_cur_insert_rec_zip`, `page_cur_delete_rec`
//! with a `page_zip`), directory slot splits and balancing, record list
//! copies, moves and deletes with their compression failure paths,
//! `page_zip_reorganize`, and the redo records of every operation
//! replayed by the recovery code onto the before-image (frame and
//! compressed page) of the operation.
#![cfg(test)]

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::page0zip_tests::{Kind, ZIP_SIZES, body, rec_key};
use crate::{
    fil::fil0types::{
        FIL_PAGE_NEXT, FIL_PAGE_PREV, FIL_PAGE_TYPE, FilPageType,
    },
    innodb::innodb0types::{TrxId, UNIV_PAGE_SIZE},
    log::{
        log0apply::{
            btr_page_reorganize_block, mlog_index_desc,
            recv_apply_log_rec_body_page,
        },
        log0recv::{MlogBody, MlogRecord, recv_parse_log_rec},
    },
    mtr::mtr0types::MlogType,
    page::{
        page0cur::{
            PageInsert, page_cur_delete_rec, page_cur_delete_rec_logged,
            page_cur_insert_rec_low, page_cur_insert_rec_zip,
            page_cur_rec_insert,
        },
        page0page::{
            CopiedRecs, PAGE_DIR_SLOT_MAX_N_OWNED, PAGE_DIR_SLOT_MIN_N_OWNED,
            PAGE_HEAP_NO_USER_LOW, PAGE_NEW_INFIMUM, ReorgMap,
            page_copy_rec_list_end, page_copy_rec_list_start, page_create_zip,
            page_delete_rec_list_end_logged,
            page_delete_rec_list_start_logged, page_dir_get_n_slots,
            page_dir_slot_get_n_owned, page_find_rec_with_heap_no,
            page_get_max_trx_id, page_get_n_recs, page_get_user_recs,
            page_heap_nos, page_move_rec_list_end, page_move_rec_list_start,
            page_rec_get_heap_no, page_set_index_id, page_set_max_trx_id_zip,
            page_validate, page_zip_reorganize,
        },
        page0types::{NoLog, PageRedo},
        page0zip::{PageZipDes, page_zip_validate},
    },
    rem::{
        rem0rec::{
            REC_N_NEW_EXTRA_BYTES, rec_get_info_and_status_bits,
            rec_get_offsets,
        },
        rem0types::IndexDef,
    },
};

const SPACE: u32 = 9;
const PAGE_NO: u32 = 3;

/// A compressed page and its uncompressed twin, which receives the same
/// operations through the uncompressed code paths.
struct ZPage {
    kind: Kind,
    index: IndexDef,
    page: Vec<u8>,
    zip: PageZipDes,
    /// The keys on the compressed page.
    keys: BTreeMap<u32, usize>,
    plain: Vec<u8>,
    plain_keys: BTreeMap<u32, usize>,
    /// Inserts that reorganized the page.
    reorganized: usize,
    /// Inserts refused.
    refused: usize,
}

/// The FIL header and index page header fields a page of `kind` gets
/// before `page_create` (which keeps them).
fn page_template(kind: Kind, index: &IndexDef) -> Vec<u8> {
    let mut p = vec![0u8; UNIV_PAGE_SIZE];
    p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].copy_from_slice(&41u32.to_be_bytes());
    p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].copy_from_slice(&43u32.to_be_bytes());
    p[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&(FilPageType::Index as u16).to_be_bytes());
    page_set_index_id(&mut p, index.id);
    let _ = kind;
    p
}

/// Replays `recs` (encoded, parsed back) on the before-image
/// `(page, zip)` with the recovery code and checks that both images
/// equal the result of the operation.
fn check_redo(
    before: (&[u8], &PageZipDes),
    after: (&[u8], &PageZipDes),
    recs: Vec<(MlogType, MlogBody)>,
    what: &str,
) {
    let mut img = before.0.to_vec();
    let mut zimg = before.1.clone();
    let types: Vec<_> = recs.iter().map(|r| r.0).collect();
    for (ty, body) in recs {
        let rec = MlogRecord::new(ty, SPACE, PAGE_NO, body);
        let bytes = rec.to_bytes();
        let (parsed, len) = recv_parse_log_rec(&bytes).unwrap();
        assert_eq!(len, bytes.len(), "{what}: record length");
        assert_eq!(parsed, rec, "{what}: record round trip");
        recv_apply_log_rec_body_page(&parsed, &mut img, Some(&mut zimg))
            .unwrap_or_else(|e| panic!("{what}: applying {ty:?}: {e}"));
    }
    if let Some(i) =
        zimg.data.iter().zip(&*after.1.data).position(|(a, b)| a != b)
    {
        panic!("{what}: compressed byte {i} differs from the redo {types:?}");
    }
    assert_eq!(
        (zimg.m_end, zimg.n_blobs, zimg.m_nonempty),
        (after.1.m_end, after.1.n_blobs, after.1.m_nonempty),
        "{what}: descriptor {types:?}"
    );
    if let Some(i) = img.iter().zip(after.0).position(|(a, b)| a != b) {
        panic!("{what}: frame byte {i} differs from the redo {types:?}");
    }
}

/// The user records of a page: (info and status bits, record bytes
/// without the fixed header), in key order.
fn contents(page: &[u8], index: &IndexDef) -> Vec<(u8, Vec<u8>)> {
    page_get_user_recs(page)
        .unwrap()
        .into_iter()
        .map(|r| {
            let o = rec_get_offsets(page, r, index, usize::MAX).unwrap();
            let start = r - o.extra_size();
            let mut b = page[start..r - REC_N_NEW_EXTRA_BYTES].to_vec();
            b.extend_from_slice(&page[r..r + o.data_size()]);
            (rec_get_info_and_status_bits(page, r, true), b)
        })
        .collect()
}

/// The content of the record with heap number `heap_no`.
fn rec_content(page: &[u8], index: &IndexDef, heap_no: usize) -> Vec<u8> {
    let r = page_find_rec_with_heap_no(page, heap_no).expect("heap_no");
    let o = rec_get_offsets(page, r, index, usize::MAX).unwrap();
    page[r..r + o.data_size()].to_vec()
}

fn key_map(page: &[u8], index: &IndexDef) -> BTreeMap<u32, usize> {
    page_get_user_recs(page)
        .unwrap()
        .into_iter()
        .map(|r| (rec_key(page, r, index), r))
        .collect()
}

/// Checks a reorganization map: the old heap numbers on `old` and the
/// new ones on `new` name the same records.
fn check_reorg_map(old: &[u8], new: &[u8], index: &IndexDef, map: &ReorgMap) {
    assert_eq!(map.len(), page_get_n_recs(new) + 2);
    for &(o, n) in &map[1..map.len() - 1] {
        assert_eq!(rec_content(old, index, o), rec_content(new, index, n));
    }
}

impl ZPage {
    fn new(kind: Kind, zip_size: usize) -> Self {
        let index = kind.index();
        let mut page = page_template(kind, &index);
        let mut zip = PageZipDes::new(zip_size);
        let mut recs = Vec::new();
        let before = (page.clone(), zip.clone());
        let level = if kind.leaf() { 0 } else { 1 };
        page_create_zip(&mut page, &mut zip, &index, level, &mut recs)
            .unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].0, MlogType::MLogZipPageCompress);
        check_redo((&before.0, &before.1), (&page, &zip), recs, "create");
        let mut plain = page_template(kind, &index);
        crate::page::page0page::page_create(&mut plain, true).unwrap();
        crate::page::page0page::page_set_level(&mut plain, level);
        let mut z = ZPage {
            kind,
            index,
            page,
            zip,
            keys: BTreeMap::new(),
            plain,
            plain_keys: BTreeMap::new(),
            reorganized: 0,
            refused: 0,
        };
        if kind == Kind::Sec {
            z.op("max_trx_id", |p, zip, _, r| {
                page_set_max_trx_id_zip(p, Some(zip), TrxId(0x1234), r);
            });
            crate::page::page0page::page_set_max_trx_id(
                &mut z.plain,
                TrxId(0x1234),
            );
        }
        z.check();
        z
    }

    /// Runs `f` on the compressed page with a redo collector, checks the
    /// redo and the page.
    fn op<R>(
        &mut self,
        what: &str,
        f: impl FnOnce(
            &mut [u8],
            &mut PageZipDes,
            &IndexDef,
            &mut dyn PageRedo,
        ) -> R,
    ) -> R {
        let before = (self.page.clone(), self.zip.clone());
        let mut recs: Vec<(MlogType, MlogBody)> = Vec::new();
        let r = f(&mut self.page, &mut self.zip, &self.index, &mut recs);
        check_redo(
            (&before.0, &before.1),
            (&self.page, &self.zip),
            recs,
            what,
        );
        r
    }

    fn check(&mut self) {
        assert!(page_zip_validate(&self.zip, &self.page), "validate");
        validate(&self.page, &self.index);
        self.keys = key_map(&self.page, &self.index);
        self.plain_keys = key_map(&self.plain, &self.index);
        assert_eq!(
            contents(&self.page, &self.index),
            contents(&self.plain, &self.index),
            "records differ from the uncompressed twin"
        );
        // The directory invariants (page_dir_slot_check).
        let n = page_dir_get_n_slots(&self.page);
        for s in 1..n - 1 {
            let o = page_dir_slot_get_n_owned(&self.page, s);
            assert!(
                (PAGE_DIR_SLOT_MIN_N_OWNED..=PAGE_DIR_SLOT_MAX_N_OWNED)
                    .contains(&o),
                "slot {s} owns {o}"
            );
        }
    }

    /// Inserts `key`; returns whether it was inserted.
    fn insert(&mut self, key: u32) -> bool {
        if self.keys.contains_key(&key) {
            return false;
        }
        let (buf, origin) = self.kind.rec(&self.index, key);
        let offsets =
            rec_get_offsets(&buf, origin, &self.index, usize::MAX).unwrap();
        let cur = super::page0zip_tests::pred(&self.keys, key);
        let before = (self.page.clone(), self.zip.clone());
        let res = self.op("insert", |p, zip, index, r| {
            let mut cur = cur;
            let res = page_cur_insert_rec_zip(
                p, zip, &mut cur, index, &buf, origin, &offsets, r,
            )
            .unwrap();
            if let Some(PageInsert { rec, .. }) = &res {
                // The cursor stays on the predecessor.
                assert_eq!(
                    crate::page::page0page::page_rec_get_next(p, cur).unwrap(),
                    *rec
                );
            }
            res
        });
        let Some(ins) = res else {
            self.refused += 1;
            assert_eq!(self.zip, before.1, "refused insert changed page_zip");
            assert_eq!(body(&self.page), body(&before.0), "not restored");
            return false;
        };
        if let Some(map) = &ins.reorganized {
            self.reorganized += 1;
            // The page was reorganized after the record was inserted on
            // the uncompressed page: the map covers it too.
            assert_eq!(map.len(), page_get_n_recs(&self.page) + 2);
        }
        assert_eq!(rec_key(&self.page, ins.rec, &self.index), key);
        // The twin: reorganize if the heap is too fragmented.
        let pcur = super::page0zip_tests::pred(&self.plain_keys, key);
        let ok = page_cur_insert_rec_low(
            &mut self.plain,
            pcur,
            &self.index,
            &buf,
            origin,
            &offsets,
        )
        .unwrap();
        if ok.is_none() {
            btr_page_reorganize_block(&mut self.plain, None, &self.index)
                .unwrap()
                .unwrap();
            let pcur = super::page0zip_tests::pred(
                &key_map(&self.plain, &self.index),
                key,
            );
            page_cur_insert_rec_low(
                &mut self.plain,
                pcur,
                &self.index,
                &buf,
                origin,
                &offsets,
            )
            .unwrap()
            .expect(
                "the uncompressed page holds what the compressed one does",
            );
        }
        self.check();
        true
    }

    fn delete(&mut self, key: u32) {
        let rec = self.keys[&key];
        let offsets =
            rec_get_offsets(&self.page, rec, &self.index, usize::MAX).unwrap();
        self.op("delete", |p, zip, index, r| {
            page_cur_delete_rec_logged(p, Some(zip), rec, index, &offsets, r)
                .unwrap();
        });
        let prec = self.plain_keys[&key];
        let poffsets =
            rec_get_offsets(&self.plain, prec, &self.index, usize::MAX)
                .unwrap();
        page_cur_delete_rec(
            &mut self.plain,
            None,
            prec,
            &self.index,
            &poffsets,
        )
        .unwrap();
        self.check();
    }

    fn reorganize(&mut self) -> bool {
        let old = self.page.clone();
        let res = self.op("reorganize", |p, zip, index, r| {
            page_zip_reorganize(p, zip, index, r).unwrap()
        });
        match res {
            Some(map) => {
                check_reorg_map(&old, &self.page, &self.index, &map);
                self.check();
                true
            }
            None => {
                // The caller restores the page.
                assert!(crate::page::page0zip::page_zip_decompress_low(
                    &mut self.zip,
                    &mut self.page,
                    false
                ));
                assert_eq!(body(&self.page), body(&old));
                false
            }
        }
    }

    /// `btr_page_reorganize` on the compressed page:
    /// `MLOG_COMP_PAGE_REORGANIZE` and the unlogged rebuild.
    fn btr_reorganize(&mut self) {
        let old = self.page.clone();
        let res = self.op("btr reorganize", |p, zip, index, r| {
            r.log(
                MlogType::MLogCompPageReorganize,
                MlogBody::PageReorganize { index: mlog_index_desc(index) },
            );
            btr_page_reorganize_block(p, Some(zip), index).unwrap()
        });
        if let Some(map) = res {
            check_reorg_map(&old, &self.page, &self.index, &map);
        } else {
            assert_eq!(self.page, old);
        }
        self.check();
    }

    fn fill(&mut self, keys: impl IntoIterator<Item = u32>) -> usize {
        let mut n = 0;
        for k in keys {
            if self.insert(k) {
                n += 1;
            }
        }
        n
    }
}

/// `page_validate`, except for the record order on secondary index
/// pages: the generated secondary records are ordered by the key in
/// their last field, not by the collation of the index (the compressed
/// page format does not depend on the order).
fn validate(page: &[u8], index: &IndexDef) {
    if index.is_clust() {
        page_validate(page, index).unwrap();
    } else {
        page_heap_nos(page).unwrap();
    }
}

/// Deterministic generator.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }
}

#[test]
fn create_zip_every_kind_and_size() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            let z = ZPage::new(kind, zip_size);
            assert_eq!(page_get_n_recs(&z.page), 0);
            assert_eq!(z.zip.m_start, z.zip.m_end);
            assert_eq!(page_dir_get_n_slots(&z.page), 2);
        }
    }
}

#[test]
fn inserts_and_deletes_in_random_orders() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            for seed in 0..2u64 {
                let mut z = ZPage::new(kind, zip_size);
                let mut g = Lcg(seed * 7919 + zip_size as u64);
                let mut inserted = 0;
                for step in 0..250 {
                    let keys: Vec<u32> = z.keys.keys().copied().collect();
                    if keys.is_empty() || g.next() % 3 != 0 {
                        if z.insert(1 + g.next() % 600) {
                            inserted += 1;
                        }
                    } else {
                        let k = keys[g.next() as usize % keys.len()];
                        z.delete(k);
                    }
                    if step % 50 == 49 {
                        z.btr_reorganize();
                    }
                }
                assert!(inserted > 3, "{kind:?} {zip_size}: {inserted}");
                // Empty the page again: slots merge down to two.
                let keys: Vec<u32> = z.keys.keys().copied().collect();
                for k in keys {
                    z.delete(k);
                }
                assert_eq!(page_dir_get_n_slots(&z.page), 2);
            }
        }
    }
}

#[test]
fn ascending_and_descending_fill_split_slots() {
    for kind in Kind::ALL {
        for zip_size in [1024, 4096, 16384] {
            let mut z = ZPage::new(kind, zip_size);
            let n = z.fill(1..400);
            assert!(n > 0);
            if n > 2 * PAGE_DIR_SLOT_MAX_N_OWNED {
                assert!(page_dir_get_n_slots(&z.page) > 2);
            }
            let mut z = ZPage::new(kind, zip_size);
            z.fill((1..400).rev());
            // A full page refuses further inserts and stays intact.
            let refused_before = z.refused;
            z.fill(1000..1010);
            assert!(z.refused >= refused_before);
        }
    }
}

#[test]
fn full_pages_reorganize_or_refuse() {
    // Fill with inserts and deletes so that the modification log fills
    // up: inserts then go through page_cur_insert_rec_zip_reorg.
    let mut reorganized = 0;
    let mut refused = 0;
    for kind in Kind::ALL {
        for zip_size in [1024, 2048, 8192] {
            let mut z = ZPage::new(kind, zip_size);
            let mut g = Lcg(zip_size as u64 + kind as u64);
            for _ in 0..400 {
                if !z.insert(1 + g.next() % 3000) && !z.keys.is_empty() {
                    let keys: Vec<u32> = z.keys.keys().copied().collect();
                    z.delete(keys[g.next() as usize % keys.len()]);
                }
            }
            reorganized += z.reorganized;
            refused += z.refused;
        }
    }
    assert!(reorganized > 0, "no insert reorganized a page");
    assert!(refused > 0, "no insert was refused");
}

#[test]
fn page_zip_reorganize_frees_the_garbage() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            let mut z = ZPage::new(kind, zip_size);
            z.fill((1..300).step_by(3));
            let keys: Vec<u32> = z.keys.keys().copied().collect();
            for k in keys.iter().step_by(2) {
                z.delete(*k);
            }
            assert!(
                crate::page::page0page::page_header_get_field(
                    &z.page,
                    crate::page::page0page::PAGE_GARBAGE
                ) > 0
                    || keys.len() < 2
            );
            if z.reorganize() {
                assert_eq!(
                    crate::page::page0page::page_header_get_field(
                        &z.page,
                        crate::page::page0page::PAGE_GARBAGE
                    ),
                    0
                );
                assert_eq!(
                    crate::page::page0page::page_dir_get_n_heap(&z.page),
                    page_get_n_recs(&z.page) + PAGE_HEAP_NO_USER_LOW
                );
            }
            // Inserting after the reorganization still works.
            z.fill(1000..1005);
        }
    }
}

/// Checks a copy result: the moved records have the same content on the
/// source (old heap numbers) and the destination (new heap numbers).
fn check_copied(src: &[u8], dst: &[u8], index: &IndexDef, c: &CopiedRecs) {
    for &(o, n) in &c.moved {
        assert_eq!(rec_content(src, index, o), rec_content(dst, index, n));
    }
    // `ret` is a record of the destination page.
    assert!(page_heap_nos(dst).is_ok());
    assert!(
        c.ret == PAGE_NEW_INFIMUM || page_rec_get_heap_no(dst, c.ret) < 0x2000
    );
}

/// How a copy ended: 0 skipped, 1 refused, 2 compressed, 3 reorganized.
fn copy_case(
    kind: Kind,
    zip_size: usize,
    end: bool,
    dst_keys: &[u32],
) -> usize {
    let mut src = ZPage::new(kind, zip_size);
    src.fill((500..700).map(|k| k * 2));
    if src.keys.len() < 2 {
        return 0;
    }
    let keys: Vec<u32> = src.keys.keys().copied().collect();
    let split_key = keys[keys.len() / 3];
    let split = src.keys[&split_key];
    let mut dst = ZPage::new(kind, zip_size);
    for &k in dst_keys {
        dst.insert(k);
    }
    // The callers (btr) only copy records that fit on the uncompressed
    // destination page.
    if crate::page::page0page::page_get_data_size(&src.page)
        > crate::page::page0page::page_get_max_insert_size(
            &dst.page,
            page_get_n_recs(&src.page),
        )
    {
        return 0;
    }
    let dst_before = (dst.page.clone(), dst.zip.clone());
    let src_page = src.page.clone();
    let res = dst.op(
        if end { "copy end" } else { "copy start" },
        |p, zip, index, r| {
            if end {
                page_copy_rec_list_end(
                    p,
                    Some(zip),
                    &src_page,
                    split,
                    index,
                    r,
                )
            } else {
                page_copy_rec_list_start(
                    p,
                    Some(zip),
                    &src_page,
                    split,
                    index,
                    r,
                )
            }
            .unwrap()
        },
    );
    match res {
        None => {
            // Restored from the unchanged compressed page.
            assert_eq!(dst.zip, dst_before.1);
            assert_eq!(body(&dst.page), body(&dst_before.0));
            1
        }
        Some(c) => {
            check_copied(&src.page, &dst.page, &dst.index, &c);
            let n_copied = if end {
                keys.iter().filter(|&&k| k >= split_key).count()
            } else {
                keys.iter().filter(|&&k| k < split_key).count()
            };
            assert_eq!(c.moved.len(), n_copied);
            assert!(page_zip_validate(&dst.zip, &dst.page));
            validate(&dst.page, &dst.index);
            if kind == Kind::Sec {
                assert_eq!(page_get_max_trx_id(&dst.page), TrxId(0x1234));
            }
            if let Some(map) = &c.reorganized {
                assert_eq!(map.len(), page_get_n_recs(&dst.page) + 2);
                3
            } else {
                2
            }
        }
    }
}

#[test]
fn copy_rec_list_end_and_start_with_compression_failures() {
    let mut seen = [0usize; 4];
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            for end in [true, false] {
                // page_copy_rec_list_end inserts before the records of
                // the destination, page_copy_rec_list_start after them.
                let base = if end { 5000 } else { 1 };
                seen[copy_case(kind, zip_size, end, &[])] += 1;
                let few: Vec<u32> = (0..5).map(|k| base + 2 * k).collect();
                seen[copy_case(kind, zip_size, end, &few)] += 1;
                let many: Vec<u32> = (0..120).map(|k| base + k).collect();
                seen[copy_case(kind, zip_size, end, &many)] += 1;
            }
        }
    }
    assert!(seen[1] > 0 && seen[2] > 0, "outcomes {seen:?}");
}

#[test]
fn move_rec_lists_between_compressed_pages() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            for end in [true, false] {
                let mut src = ZPage::new(kind, zip_size);
                src.fill((1..150).map(|k| k * 3));
                let keys: Vec<u32> = src.keys.keys().copied().collect();
                if keys.len() < 3 {
                    continue;
                }
                let split = src.keys[&keys[keys.len() / 2]];
                let mut dst = ZPage::new(kind, zip_size);
                let (sb, zb) = (src.page.clone(), src.zip.clone());
                let (db, dzb) = (dst.page.clone(), dst.zip.clone());
                let mut src_recs = Vec::new();
                let mut dst_recs = Vec::new();
                let res = if end {
                    page_move_rec_list_end(
                        &mut dst.page,
                        Some(&mut dst.zip),
                        &mut src.page,
                        Some(&mut src.zip),
                        split,
                        &src.index,
                        &mut dst_recs,
                        &mut src_recs,
                    )
                } else {
                    page_move_rec_list_start(
                        &mut dst.page,
                        Some(&mut dst.zip),
                        &mut src.page,
                        Some(&mut src.zip),
                        split,
                        &src.index,
                        &mut dst_recs,
                        &mut src_recs,
                    )
                }
                .unwrap();
                check_redo(
                    (&db, &dzb),
                    (&dst.page, &dst.zip),
                    dst_recs,
                    "move dst",
                );
                check_redo(
                    (&sb, &zb),
                    (&src.page, &src.zip),
                    src_recs,
                    "move src",
                );
                let Some(c) = res else { continue };
                check_copied(&sb, &dst.page, &dst.index, &c);
                assert_eq!(
                    page_get_n_recs(&src.page) + page_get_n_recs(&dst.page),
                    keys.len()
                );
                for z in [&src, &dst] {
                    assert!(page_zip_validate(&z.zip, &z.page));
                    validate(&z.page, &z.index);
                }
            }
        }
    }
}

#[test]
fn delete_rec_list_end_and_start() {
    for kind in Kind::ALL {
        for zip_size in ZIP_SIZES {
            for end in [true, false] {
                let mut z = ZPage::new(kind, zip_size);
                z.fill((1..200).map(|k| k * 5 % 401));
                let keys: Vec<u32> = z.keys.keys().copied().collect();
                if keys.len() < 2 {
                    continue;
                }
                let k = keys[keys.len() * 2 / 5];
                let rec = z.keys[&k];
                z.op("list delete", |p, zip, index, r| {
                    if end {
                        page_delete_rec_list_end_logged(
                            p,
                            Some(zip),
                            rec,
                            index,
                            None,
                            r,
                        )
                    } else {
                        page_delete_rec_list_start_logged(
                            p,
                            Some(zip),
                            rec,
                            index,
                            r,
                        )
                    }
                    .unwrap()
                });
                // The twin.
                let prec = z.plain_keys[&k];
                if end {
                    crate::page::page0page::page_delete_rec_list_end(
                        &mut z.plain,
                        None,
                        prec,
                        &z.index,
                        None,
                    )
                    .unwrap();
                } else {
                    crate::page::page0page::page_delete_rec_list_start(
                        &mut z.plain,
                        None,
                        prec,
                        &z.index,
                    )
                    .unwrap();
                }
                z.check();
                let left = if end {
                    keys.iter().filter(|&&x| x < k).count()
                } else {
                    keys.iter().filter(|&&x| x >= k).count()
                };
                assert_eq!(page_get_n_recs(&z.page), left);
                // The freed space is reused.
                z.fill(2000..2020);
            }
        }
    }
}

#[test]
fn rec_insert_dispatches_on_the_page_kind() {
    let kind = Kind::Clust;
    let index = kind.index();
    let (buf, origin) = kind.rec(&index, 7);
    let offsets = rec_get_offsets(&buf, origin, &index, usize::MAX).unwrap();
    // Uncompressed: MLOG_COMP_REC_INSERT.
    let mut plain = page_template(kind, &index);
    crate::page::page0page::page_create(&mut plain, true).unwrap();
    let mut recs = Vec::new();
    let mut cur = PAGE_NEW_INFIMUM;
    let ins = page_cur_rec_insert(
        &mut plain, None, &mut cur, &index, &buf, origin, &offsets, &mut recs,
    )
    .unwrap()
    .unwrap();
    assert!(ins.reorganized.is_none());
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].0, MlogType::MLogCompRecInsert);
    // Compressed: also MLOG_COMP_REC_INSERT (room in the log).
    let mut z = ZPage::new(kind, 4096);
    let mut recs = Vec::new();
    let mut cur = PAGE_NEW_INFIMUM;
    page_cur_rec_insert(
        &mut z.page,
        Some(&mut z.zip),
        &mut cur,
        &index,
        &buf,
        origin,
        &offsets,
        &mut recs,
    )
    .unwrap()
    .unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].0, MlogType::MLogCompRecInsert);
    assert!(page_zip_validate(&z.zip, &z.page));
    // Without a redo collector nothing is logged.
    let mut z = ZPage::new(kind, 4096);
    let mut cur = PAGE_NEW_INFIMUM;
    page_cur_insert_rec_zip(
        &mut z.page,
        &mut z.zip,
        &mut cur,
        &index,
        &buf,
        origin,
        &offsets,
        &mut NoLog,
    )
    .unwrap()
    .unwrap();
    assert!(page_zip_validate(&z.zip, &z.page));
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u32),
    Delete(usize),
    Reorganize,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (1u32..2000).prop_map(Op::Insert),
        3 => any::<usize>().prop_map(Op::Delete),
        1 => Just(Op::Reorganize),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Random insert/delete sequences on a compressed page agree with
    /// the same sequence on an uncompressed page, the compressed page
    /// validates after every operation and every operation's redo
    /// reproduces it.
    #[test]
    fn random_ops_match_the_uncompressed_page(
        kind in prop::sample::select(Kind::ALL.to_vec()),
        zip_size in prop::sample::select(ZIP_SIZES.to_vec()),
        ops in prop::collection::vec(op_strategy(), 1..80),
    ) {
        let mut z = ZPage::new(kind, zip_size);
        for op in ops {
            match op {
                Op::Insert(k) => {
                    z.insert(k);
                }
                Op::Delete(i) => {
                    let keys: Vec<u32> = z.keys.keys().copied().collect();
                    if !keys.is_empty() {
                        z.delete(keys[i % keys.len()]);
                    }
                }
                Op::Reorganize => z.btr_reorganize(),
            }
        }
    }
}
