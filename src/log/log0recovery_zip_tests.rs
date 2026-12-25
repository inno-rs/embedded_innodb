//! Crash recovery of a compressed tablespace through the real recovery
//! path (`recv_recovery_from_checkpoint_start` over a [`MemPageStore`]):
//! a workload creates compressed index pages and inserts, deletes and
//! reorganizes records on them, and writes a file-space page, logging
//! every change; pages are flushed as the buffer pool flushes a
//! compressed page (the compressed image, or the frame of a file-space
//! page, with the LSN and checksum of `buf_flush_init_for_writing`).
//! After a crash recovery must rebuild every page image byte for byte,
//! and the compressed index pages must decompress to the workload's
//! records.
#![cfg(test)]

use std::{collections::BTreeMap, path::Path};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use rstest::rstest;

use crate::{
    buf::buf0zip::{
        buf_flush_init_for_writing_zip, buf_page_is_corrupted_zip,
        buf_zip_decompress, zip_image_for_write,
    },
    fil::fil0types::{
        FIL_PAGE_END_LSN_OLD_CHKSUM, FIL_PAGE_NEXT, FIL_PAGE_PREV,
    },
    fsp::{fsp0fsp::fsp_header_init_fields, fsp0types::DICT_TF_ZSSIZE_SHIFT},
    innodb::innodb0types::{DbErr, Lsn, TrxId, UNIV_PAGE_SIZE},
    log::{
        log0apply::{
            btr_page_reorganize_block, mlog_index_desc,
            recv_apply_log_rec_body_page,
        },
        log0group::LogGroupGeometry,
        log0log::Log,
        log0recovery::{
            LogFiles, RecoveryConfig, RecoveryReport,
            recv_recovery_from_checkpoint_start,
        },
        log0recv::{MlogBody, MlogRecord, encode_mtr_group},
        log0store::{FilePageStore, MemPageStore, PageStore, page_buf_zeroed},
    },
    mtr::mtr0types::MlogType,
    os::os0io::default_backend,
    page::{
        page0cur::{page_cur_delete_rec_logged, page_cur_insert_rec_zip},
        page0page::{
            PAGE_DATA, page_create_zip, page_get_user_recs,
            page_set_index_id_zip, page_set_max_trx_id_zip,
            page_zip_reorganize,
        },
        page0zip::{
            PageZipDes, page_zip_calc_checksum, page_zip_size_to_ssize,
        },
        page0zip_tests::{Kind, pred, rec_key},
    },
    rem::{rem0rec::rec_get_offsets, rem0types::IndexDef},
};

const SPACE: u32 = 9;
const N_PAGES: u32 = 8;
/// The file-space page of the workload (`FIL_PAGE_TYPE_ALLOCATED`).
const FSP_PAGE: u32 = 1;
const LOG_BUF: usize = 256 * 1024;

fn geometry() -> LogGroupGeometry {
    LogGroupGeometry::new(2, 1024 * 1024)
}

/// A page of the workload.
#[derive(Clone)]
struct ModelPage {
    frame: Vec<u8>,
    zip: PageZipDes,
    /// The index of a compressed index page.
    kind: Option<Kind>,
    newest: Lsn,
    dirty: bool,
}

impl ModelPage {
    /// The image a flush writes (`zip_size` bytes).
    fn flushed(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.zip.data.len()];
        zip_image_for_write(&self.frame, &self.zip, &mut out);
        if self.newest > 0 {
            buf_flush_init_for_writing_zip(&mut out, self.newest, true);
        }
        out
    }

    fn keys(&self) -> BTreeMap<u32, usize> {
        let index = self.kind.unwrap().index();
        page_get_user_recs(&self.frame)
            .unwrap()
            .into_iter()
            .map(|r| (rec_key(&self.frame, r, &index), r))
            .collect()
    }
}

struct Db {
    store: MemPageStore,
    log: Option<Log>,
    pages: BTreeMap<u32, ModelPage>,
    rng: ChaCha8Rng,
    zip_size: usize,
}

impl Db {
    async fn create(dir: &Path, seed: u64, zip_size: usize) -> Self {
        let store = MemPageStore::new();
        // The system tablespace holds nothing here, but recovery expects
        // it.
        store.create_space(0, 8);
        store.create_zip_space(SPACE, N_PAGES, zip_size);
        let log = Log::create(&*default_backend(), dir, geometry(), LOG_BUF)
            .await
            .unwrap();
        log.checkpoint(None, true).await.unwrap();
        let pages = (0..N_PAGES)
            .map(|p| {
                (
                    p,
                    ModelPage {
                        frame: vec![0u8; UNIV_PAGE_SIZE],
                        zip: PageZipDes::new(zip_size),
                        kind: None,
                        newest: 0,
                        dirty: false,
                    },
                )
            })
            .collect();
        Self {
            store,
            log: Some(log),
            pages,
            rng: ChaCha8Rng::seed_from_u64(seed),
            zip_size,
        }
    }

    fn log(&self) -> &Log {
        self.log.as_ref().expect("not crashed")
    }

    /// Logs `recs` of page `page_no` as one mtr.
    async fn commit(&mut self, page_no: u32, recs: Vec<(MlogType, MlogBody)>) {
        if recs.is_empty() {
            return;
        }
        let recs: Vec<_> = recs
            .into_iter()
            .map(|(ty, body)| MlogRecord::new(ty, SPACE, page_no, body))
            .collect();
        let bytes = encode_mtr_group(&recs);
        let r = self.log().append_with(&bytes, |r| r).await.unwrap();
        let m = self.pages.get_mut(&page_no).unwrap();
        m.newest = r.end_lsn;
        m.dirty = true;
    }

    /// Initializes page `page_no` (`fsp_init_file_page`) and, with
    /// `kind`, creates a compressed index page on it (`btr_page_create`).
    async fn create_page(&mut self, page_no: u32, kind: Option<Kind>) {
        let mut recs = Vec::new();
        let m = self.pages.get_mut(&page_no).unwrap();
        let init = MlogRecord::new(
            MlogType::MLogInitFilePage,
            SPACE,
            page_no,
            MlogBody::Empty,
        );
        recv_apply_log_rec_body_page(&init, &mut m.frame, Some(&mut m.zip))
            .unwrap();
        recs.push((init.ty, init.body));
        if let Some(kind) = kind {
            let index = kind.index();
            // The sibling links are set before the page is created
            // (btr_page_alloc then btr_page_create keeps them).
            for (off, v) in [(FIL_PAGE_PREV, 41u32), (FIL_PAGE_NEXT, 43u32)] {
                m.frame[off..off + 4].copy_from_slice(&v.to_be_bytes());
                recs.push((
                    MlogType::MLog4Bytes,
                    MlogBody::NBytes { offset: off as u16, value: v },
                ));
                m.zip.data[off..off + 4].copy_from_slice(&v.to_be_bytes());
            }
            let level = if kind.leaf() { 0 } else { 1 };
            page_create_zip(
                &mut m.frame,
                &mut m.zip,
                &index,
                level,
                &mut recs,
            )
            .unwrap();
            page_set_index_id_zip(
                &mut m.frame,
                Some(&mut m.zip),
                index.id,
                &mut recs,
            );
            if kind == Kind::Sec {
                page_set_max_trx_id_zip(
                    &mut m.frame,
                    Some(&mut m.zip),
                    TrxId(0x1234),
                    &mut recs,
                );
            }
        }
        m.kind = kind;
        self.commit(page_no, recs).await;
    }

    /// One random operation on a random page.
    async fn op(&mut self) {
        let page_no = self.rng.random_range(0..N_PAGES);
        if page_no == FSP_PAGE {
            // A file-space page: MLOG_4BYTES within the compressed size.
            let off = self.rng.random_range(38..self.zip_size - 8 - 4);
            let value = self.rng.random::<u32>();
            let m = self.pages.get_mut(&page_no).unwrap();
            m.frame[off..off + 4].copy_from_slice(&value.to_be_bytes());
            m.zip.data[off..off + 4].copy_from_slice(&value.to_be_bytes());
            let body = MlogBody::NBytes { offset: off as u16, value };
            self.commit(page_no, vec![(MlogType::MLog4Bytes, body)]).await;
            return;
        }
        let Some(kind) = self.pages[&page_no].kind else { return };
        let index = kind.index();
        let choice = self.rng.random_range(0..20);
        let key = self.rng.random_range(1..3000u32);
        let pick = self.rng.random::<u32>() as usize;
        let mut recs = Vec::new();
        let m = self.pages.get_mut(&page_no).unwrap();
        let keys = m.keys();
        match choice {
            0..=11 => {
                if keys.contains_key(&key) {
                    return;
                }
                let (buf, origin) = kind.rec(&index, key);
                let offsets =
                    rec_get_offsets(&buf, origin, &index, usize::MAX).unwrap();
                let mut cur = pred(&keys, key);
                let before = (m.frame.clone(), m.zip.clone());
                let res = page_cur_insert_rec_zip(
                    &mut m.frame,
                    &mut m.zip,
                    &mut cur,
                    &index,
                    &buf,
                    origin,
                    &offsets,
                    &mut recs,
                )
                .unwrap();
                if res.is_none() {
                    // Refused (btr would split): nothing changed.
                    assert_eq!(m.zip, before.1);
                    m.frame = before.0;
                    return;
                }
            }
            12..=17 => {
                if keys.is_empty() {
                    return;
                }
                let k = *keys.keys().nth(pick % keys.len()).unwrap();
                let rec = keys[&k];
                let offsets =
                    rec_get_offsets(&m.frame, rec, &index, usize::MAX)
                        .unwrap();
                page_cur_delete_rec_logged(
                    &mut m.frame,
                    Some(&mut m.zip),
                    rec,
                    &index,
                    &offsets,
                    &mut recs,
                )
                .unwrap();
            }
            18 => {
                recs.push((
                    MlogType::MLogCompPageReorganize,
                    MlogBody::PageReorganize {
                        index: mlog_index_desc(&index),
                    },
                ));
                btr_page_reorganize_block(
                    &mut m.frame,
                    Some(&mut m.zip),
                    &index,
                )
                .unwrap();
            }
            _ => {
                let before = (m.frame.clone(), m.zip.clone());
                let r = page_zip_reorganize(
                    &mut m.frame,
                    &mut m.zip,
                    &index,
                    &mut recs,
                )
                .unwrap();
                if r.is_none() {
                    // The callers restore the page; nothing is logged.
                    (m.frame, m.zip) = before;
                    recs.clear();
                }
            }
        }
        self.commit(page_no, recs).await;
    }

    /// Flushes each dirty page with probability `p`, log first.
    async fn flush_pages(&mut self, p: f64) {
        let log = self.log.as_ref().unwrap();
        let mut n = 0;
        for (&page_no, m) in &mut self.pages {
            if m.dirty && self.rng.random_bool(p) {
                log.flush_up_to(m.newest).await.unwrap();
                let mut buf = vec![0u8; UNIV_PAGE_SIZE];
                buf[..self.zip_size].copy_from_slice(&m.flushed());
                self.store
                    .write_page(SPACE, page_no, &buf[..].try_into().unwrap())
                    .await
                    .unwrap();
                m.dirty = false;
                n += 1;
            }
        }
        if n > 0 {
            self.store.flush().await.unwrap();
        }
    }

    async fn checkpoint(&mut self) {
        // Every page logged before the checkpoint must be flushed: flush
        // all of them (a sharp checkpoint).
        self.flush_pages(1.0).await;
        self.log().checkpoint(None, false).await.unwrap();
    }

    fn assert_recovered(&self) {
        for (&page_no, m) in &self.pages {
            let mut got = self.store.page(SPACE, page_no).unwrap();
            let mut want = m.flushed();
            assert!(!buf_page_is_corrupted_zip(&got[..self.zip_size], true));
            if m.kind.is_none() && self.zip_size == UNIV_PAGE_SIZE {
                // The frame of a file-space page is written whole: its
                // old-style trailer LSN is what the last recovery (or
                // read) left in the frame, which the model does not
                // track (1.0.6 does not maintain it on compressed pages).
                // The checksum covers it.
                let t = UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_OLD_CHKSUM;
                got[t..].fill(0);
                want[t..].fill(0);
                got[..4].fill(0);
                want[..4].fill(0);
            }
            if got[..self.zip_size] != want[..] {
                let first =
                    got.iter().zip(&want).position(|(a, b)| a != b).unwrap();
                panic!(
                    "zip {} page {page_no} ({:?}) differs at byte {first}",
                    self.zip_size, m.kind
                );
            }
            assert!(got[self.zip_size..].iter().all(|&b| b == 0));
            if let Some(kind) = m.kind {
                // The recovered page decompresses to the same records.
                let mut zip = PageZipDes::new(self.zip_size);
                zip.data.copy_from_slice(&got[..self.zip_size]);
                let mut frame = vec![0u8; UNIV_PAGE_SIZE];
                assert!(buf_zip_decompress(&mut zip, &mut frame, true));
                let index: IndexDef = kind.index();
                let recs = |p: &[u8]| -> Vec<u32> {
                    page_get_user_recs(p)
                        .unwrap()
                        .into_iter()
                        .map(|r| rec_key(p, r, &index))
                        .collect()
                };
                assert_eq!(recs(&frame), recs(&m.frame));
            }
        }
    }
}

async fn recover(
    dir: &Path,
    store: &impl PageStore,
) -> Result<(Log, RecoveryReport), DbErr> {
    recover_with(dir, store, false).await
}

async fn recover_with(
    dir: &Path,
    store: &impl PageStore,
    skip_damaged: bool,
) -> Result<(Log, RecoveryReport), DbErr> {
    let files = LogFiles::open(&*default_backend(), dir, 2).await?;
    let mut cfg = RecoveryConfig::new(LOG_BUF, 0);
    cfg.skip_damaged = skip_damaged;
    let recovery =
        recv_recovery_from_checkpoint_start(files, store, &cfg).await?;
    recovery.finish(store).await
}

/// A database that has worked for a while and then crashed, and the end of
/// its log.
async fn crashed(dir: &Path, zip_size: usize, seed: u64) -> (Db, Lsn) {
    let mut db = Db::create(dir, seed, zip_size).await;
    db.create_page(FSP_PAGE, None).await;
    let kinds = [
        Kind::Clust,
        Kind::ClustExt,
        Kind::Sec,
        Kind::ClustNode,
        Kind::SecNode,
    ];
    for (i, kind) in kinds.into_iter().enumerate() {
        db.create_page(2 + i as u32, Some(kind)).await;
    }
    for i in 0..600 {
        db.op().await;
        if i % 37 == 36 {
            db.flush_pages(0.4).await;
        }
        if i % 250 == 249 {
            db.checkpoint().await;
        }
    }
    let n_recs: usize = db
        .pages
        .values()
        .filter(|m| m.kind.is_some())
        .map(|m| m.keys().len())
        .sum();
    assert!(n_recs > 50, "zip {zip_size}: {n_recs} records");
    let durable = db.log().get_lsn();
    db.log().flush_up_to(durable).await.unwrap();
    db.log = None;
    (db, durable)
}

async fn crash_and_recover(zip_size: usize, seed: u64) {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, durable) = crashed(dir.path(), zip_size, seed).await;
    let (log, report) = recover(dir.path(), &db.store).await.unwrap();
    assert!(report.needed_recovery);
    assert_eq!(report.recovered_lsn, durable);
    db.assert_recovered();

    // The recovered database continues: more work, another crash.
    db.log = Some(log);
    for m in db.pages.values_mut() {
        m.dirty = false;
    }
    for _ in 0..150 {
        db.op().await;
    }
    let durable = db.log().get_lsn();
    db.log().flush_up_to(durable).await.unwrap();
    db.log = None;
    let (_log, report) = recover(dir.path(), &db.store).await.unwrap();
    assert_eq!(report.recovered_lsn, durable);
    db.assert_recovered();
}

/// With `skip_damaged`, recovery leaves a damaged page as it is. A page that
/// was never written is not damaged, and gets its changes.
#[rstest]
#[tokio::test]
async fn skips_only_damaged_pages(#[values(true, false)] checksum_fits: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::create(dir.path(), 1, 4096).await;
    db.create_page(FSP_PAGE, None).await;
    db.create_page(2, Some(Kind::Clust)).await;
    db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
    db.flush_pages(1.0).await;
    let mut bad = db.store.page(SPACE, 2).unwrap();
    // It can't be decompressed any more.
    bad[PAGE_DATA..1100].fill(0xAB);
    if checksum_fits {
        let sum = page_zip_calc_checksum(&bad[..4096]);
        bad[..4].copy_from_slice(&sum.to_be_bytes());
    }
    db.store.write_page(SPACE, 2, &bad).await.unwrap();
    db.store.flush().await.unwrap();
    db.create_page(3, Some(Kind::Clust)).await;
    db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
    db.log = None;
    recover(dir.path(), &db.store).await.err().unwrap();
    recover_with(dir.path(), &db.store, true).await.unwrap();
    assert!(db.store.page(SPACE, 2).unwrap() == bad);
    db.pages.remove(&2);
    db.assert_recovered();
}

#[tokio::test]
async fn recovers_compressed_pages_after_a_crash() {
    for (i, zip_size) in
        [1024, 2048, 4096, 8192, 16384].into_iter().enumerate()
    {
        crash_and_recover(zip_size, i as u64).await;
    }
}

/// The same with files, as a start of the engine recovers them (log E12). The
/// size of the pages is in the first one.
#[rstest]
#[tokio::test]
async fn recovers_the_file_of_a_compressed_table(
    #[values(1024, 2048, 4096, 8192, 16384)] zip_size: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, durable) = crashed(dir.path(), zip_size, 1).await;
    // The workload leaves page 0 alone.
    db.pages.remove(&0);
    let mut bytes = vec![0; zip_size];
    let ssize = page_zip_size_to_ssize(zip_size).unwrap();
    let flags = u32::from(ssize) << DICT_TF_ZSSIZE_SHIFT;
    fsp_header_init_fields(&mut bytes, SPACE, flags);
    for page_no in 1..N_PAGES {
        let page = db.store.page(SPACE, page_no).unwrap();
        bytes.extend(&page[..zip_size]);
    }
    let ibd = dir.path().join("db/t.ibd");
    std::fs::create_dir(dir.path().join("db")).unwrap();
    std::fs::write(&ibd, &bytes).unwrap();
    let system = vec![0; 8 * UNIV_PAGE_SIZE];
    std::fs::write(dir.path().join("ibdata1"), system).unwrap();

    let open = FilePageStore::open_dir_default(dir.path(), &["ibdata1"]);
    let store = open.await.unwrap();
    assert_eq!(store.space_size(SPACE), Some(N_PAGES));
    let (_log, report) = recover(dir.path(), &store).await.unwrap();
    assert_eq!(report.recovered_lsn, durable);

    let recovered = std::fs::read(&ibd).unwrap();
    assert_eq!(recovered.len(), bytes.len());
    assert_eq!(recovered[..zip_size], bytes[..zip_size]);
    for (page_no, image) in recovered.chunks(zip_size).enumerate() {
        let mut page = page_buf_zeroed();
        page[..zip_size].copy_from_slice(image);
        db.store.put_page(SPACE, page_no as u32, &page[..]);
    }
    db.assert_recovered();
}
