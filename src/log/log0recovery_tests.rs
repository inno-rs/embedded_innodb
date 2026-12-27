//! Recovery tests: a workload writes the log and flushes pages to an
//! in-memory page store; after a crash, recovery must rebuild every page
//! exactly as the workload left it in memory.
#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    use parking_lot::Mutex;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use tokio::task::yield_now;

    use crate::{
        buf::buf0checksum::{
            buf_flush_init_for_writing, buf_page_is_corrupted,
        },
        buf::pool::dblwr::DblwrArea,
        fil::fil0types::FIL_PAGE_LSN,
        innodb::innodb0types::{DbErr, Lsn, UNIV_PAGE_SIZE},
        log::{
            log0apply::{fsp_init_file_page_low, recv_apply_log_rec_body},
            log0block::log_block_get_data_len,
            log0group::{LogGroupGeometry, recv_find_max_checkpoint},
            log0log::Log,
            log0recovery::{
                LogFiles, RECV_PARSING_BUF_SIZE, RecoveryConfig,
                RecoveryReport, recv_recovery_from_checkpoint_start,
            },
            log0recv::{MlogBody, MlogRecord, encode_mtr_group},
            log0store::{MemPageStore, PageBuf, PageStore, page_buf_zeroed},
            log0types::{
                LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_FILE_HDR_SIZE,
            },
        },
        mach::mach0data::{mach_read_from_8, mach_write_to_4},
        mtr::mtr0types::MlogType,
        os::os0io::default_backend,
        tests::test0fsync::FsyncCounter,
        trx::trx0sys::{
            TRX_SYS_DOUBLEWRITE, TRX_SYS_DOUBLEWRITE_BLOCK1,
            TRX_SYS_DOUBLEWRITE_BLOCK2, TRX_SYS_DOUBLEWRITE_MAGIC,
            TRX_SYS_DOUBLEWRITE_MAGIC_N, TRX_SYS_DOUBLEWRITE_REPEAT,
            TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED,
            TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N, TRX_SYS_PAGE_NO,
        },
    };

    const SYS_SIZE: u32 = 192;
    const USER_SPACE: u32 = 7;
    const USER_SIZE: u32 = 16;
    const DBLWR: DblwrArea = DblwrArea { block1: 64, block2: 128 };
    const LOG_BUF: usize = 64 * 1024;

    fn geometry() -> LogGroupGeometry {
        LogGroupGeometry::new(2, 128 * 1024)
    }

    /// A page of the workload: contents, newest modification, oldest
    /// unflushed modification.
    #[derive(Clone)]
    struct ModelPage {
        page: PageBuf,
        newest: Lsn,
        oldest: Option<Lsn>,
    }

    impl ModelPage {
        /// The page as a flush writes it.
        fn flushed(&self) -> PageBuf {
            let mut p = self.page.clone();
            if self.newest > 0 {
                buf_flush_init_for_writing(&mut p, self.newest, true);
            }
            p
        }
    }

    struct Db {
        store: MemPageStore,
        log: Option<Log>,
        pages: BTreeMap<(u32, u32), ModelPage>,
        rng: ChaCha8Rng,
        dblwr: bool,
    }

    fn trx_sys_page() -> PageBuf {
        let mut p = page_buf_zeroed();
        let h = TRX_SYS_DOUBLEWRITE;
        for base in [h, h + TRX_SYS_DOUBLEWRITE_REPEAT] {
            mach_write_to_4(
                &mut p[base + TRX_SYS_DOUBLEWRITE_MAGIC..],
                TRX_SYS_DOUBLEWRITE_MAGIC_N,
            );
            mach_write_to_4(
                &mut p[base + TRX_SYS_DOUBLEWRITE_BLOCK1..],
                DBLWR.block1,
            );
            mach_write_to_4(
                &mut p[base + TRX_SYS_DOUBLEWRITE_BLOCK2..],
                DBLWR.block2,
            );
        }
        mach_write_to_4(
            &mut p[h + TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED..],
            TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N,
        );
        buf_flush_init_for_writing(&mut p, 1, true);
        p
    }

    impl Db {
        async fn create(dir: &Path, seed: u64, dblwr: bool) -> Self {
            let store = MemPageStore::new();
            store.create_space(0, SYS_SIZE);
            store.create_space(USER_SPACE, USER_SIZE);
            if dblwr {
                store.put_page(0, TRX_SYS_PAGE_NO, &trx_sys_page()[..]);
            }
            let log =
                Log::create(&*default_backend(), dir, geometry(), LOG_BUF)
                    .await
                    .unwrap();
            let mut pages = BTreeMap::new();
            let ids =
                (0..40).filter(|&p| p != TRX_SYS_PAGE_NO).map(|p| (0, p));
            for (space, page_no) in
                ids.chain((0..USER_SIZE).map(|p| (USER_SPACE, p)))
            {
                // As fsp_init_file_page leaves a page, written once.
                let mut page = page_buf_zeroed();
                fsp_init_file_page_low(&mut page[..], space, page_no);
                buf_flush_init_for_writing(&mut page, 1, true);
                store.put_page(space, page_no, &page[..]);
                pages.insert(
                    (space, page_no),
                    ModelPage { page, newest: 0, oldest: None },
                );
            }
            // Every log starts with a checkpoint (log_make_checkpoint_at
            // when the database is created).
            log.checkpoint(None, true).await.unwrap();
            Self {
                store,
                log: Some(log),
                pages,
                rng: ChaCha8Rng::seed_from_u64(seed),
                dblwr,
            }
        }

        fn log(&self) -> &Log {
            self.log.as_ref().expect("not crashed")
        }

        fn random_record(&mut self) -> MlogRecord {
            let keys: Vec<_> = self.pages.keys().copied().collect();
            let (space, page_no) = keys[self.rng.random_range(0..keys.len())];
            let body_offset = |rng: &mut ChaCha8Rng, len: usize| {
                rng.random_range(38..UNIV_PAGE_SIZE - 8 - len) as u16
            };
            match self.rng.random_range(0..20) {
                0 => MlogRecord::new(
                    MlogType::MLogInitFilePage,
                    space,
                    page_no,
                    MlogBody::Empty,
                ),
                1 => MlogRecord::new(
                    MlogType::MLogIbufBitmapInit,
                    space,
                    page_no,
                    MlogBody::Empty,
                ),
                2..=5 => {
                    let (ty, len) = [
                        (MlogType::MLog1Byte, 1),
                        (MlogType::MLog2Bytes, 2),
                        (MlogType::MLog4Bytes, 4),
                    ][self.rng.random_range(0..3)];
                    let offset = body_offset(&mut self.rng, len);
                    let value = self.rng.random::<u32>()
                        & ((1u64 << (8 * len)) - 1) as u32;
                    MlogRecord::new(
                        ty,
                        space,
                        page_no,
                        MlogBody::NBytes { offset, value },
                    )
                }
                6 => {
                    let offset = body_offset(&mut self.rng, 8);
                    let value = self.rng.random();
                    MlogRecord::new(
                        MlogType::MLog8Bytes,
                        space,
                        page_no,
                        MlogBody::EightBytes { offset, value },
                    )
                }
                _ => {
                    let len = if self.rng.random_bool(0.1) {
                        self.rng.random_range(500..3000)
                    } else {
                        self.rng.random_range(1..200)
                    };
                    let offset = body_offset(&mut self.rng, len);
                    let data = (0..len).map(|_| self.rng.random()).collect();
                    MlogRecord::new(
                        MlogType::MLogWriteString,
                        space,
                        page_no,
                        MlogBody::WriteString { offset, data },
                    )
                }
            }
        }

        /// Run one mtr of `n` random records; returns its end LSN.
        async fn mtr(&mut self, n: usize) -> Lsn {
            let recs: Vec<_> = (0..n).map(|_| self.random_record()).collect();
            self.log_mtr(&recs).await
        }

        /// Run one mtr with these records; returns its end LSN.
        async fn log_mtr(&mut self, recs: &[MlogRecord]) -> Lsn {
            let bytes = encode_mtr_group(recs);
            let r = self.log().append_with(&bytes, |r| r).await.unwrap();
            for rec in recs {
                let m = self.pages.get_mut(&(rec.space, rec.page_no)).unwrap();
                recv_apply_log_rec_body(rec, &mut m.page[..]).unwrap();
                m.newest = r.end_lsn;
                m.oldest.get_or_insert(r.start_lsn);
            }
            r.end_lsn
        }

        /// Flush dirty pages (each with probability `p`), log first.
        async fn flush_pages(&mut self, p: f64) {
            let mut batch = Vec::new();
            let log = self.log.as_ref().expect("not crashed");
            for (&(space, page_no), m) in &mut self.pages {
                if m.oldest.is_some() && self.rng.random_bool(p) {
                    log.flush_up_to(m.newest).await.unwrap();
                    batch.push((space, page_no, m.flushed()));
                    m.oldest = None;
                }
            }
            for chunk in batch.chunks(128) {
                if self.dblwr {
                    let pages: Vec<_> =
                        chunk.iter().map(|(s, p, b)| (*s, *p, &**b)).collect();
                    DBLWR.write_pages(&self.store, &pages).await.unwrap();
                } else {
                    for (s, p, b) in chunk {
                        self.store.write_page(*s, *p, b).await.unwrap();
                    }
                    self.store.flush().await.unwrap();
                }
            }
        }

        async fn checkpoint(&mut self) {
            let oldest = self.pages.values().filter_map(|m| m.oldest).min();
            self.log().checkpoint(oldest, false).await.unwrap();
        }

        /// A workload of `n_mtrs` mtrs with page flushes and checkpoints.
        async fn run(&mut self, n_mtrs: usize) {
            for i in 0..n_mtrs {
                let n = if self.rng.random_bool(0.3) {
                    1
                } else {
                    self.rng.random_range(2..6)
                };
                self.mtr(n).await;
                if i % 7 == 6 {
                    self.flush_pages(0.3).await;
                }
                if i % 25 == 24 {
                    self.checkpoint().await;
                }
            }
        }

        /// Assert that every page in the store is what the workload had.
        fn assert_pages_recovered(&self, store: &MemPageStore) {
            for (&(space, page_no), m) in &self.pages {
                let got = store.page(space, page_no).unwrap();
                let want = m.flushed();
                if got != want {
                    let first =
                        got.iter().zip(want.iter()).position(|(a, b)| a != b);
                    panic!(
                        "space {space} page {page_no} differs at {first:?}: page lsn {} want {}",
                        mach_read_from_8(&got[FIL_PAGE_LSN..]),
                        m.newest
                    );
                }
            }
        }
    }

    /// The pages of a [`Db`], with reads and writes that take a while.
    #[derive(Default)]
    struct SlowStore {
        pages: MemPageStore,
        n_reads: AtomicUsize,
        max_reads: AtomicUsize,
        n_writes: AtomicUsize,
        max_writes: AtomicUsize,
        /// `max_writes` at each flush, which sets it back.
        overlaps: Mutex<Vec<usize>>,
        /// The write that fails, counted from 1, and how many came before.
        fails: usize,
        begun: AtomicUsize,
    }

    impl PageStore for SlowStore {
        fn space_exists(&self, space: u32) -> bool {
            self.pages.space_exists(space)
        }

        fn space_size(&self, space: u32) -> Option<u32> {
            self.pages.space_size(space)
        }

        async fn read_page(
            &self,
            space: u32,
            page_no: u32,
        ) -> Result<PageBuf, DbErr> {
            let n = self.n_reads.fetch_add(1, Relaxed) + 1;
            self.max_reads.fetch_max(n, Relaxed);
            yield_now().await;
            self.n_reads.fetch_sub(1, Relaxed);
            self.pages.read_page(space, page_no).await
        }

        async fn write_page(
            &self,
            space: u32,
            page_no: u32,
            page: &[u8; UNIV_PAGE_SIZE],
        ) -> Result<(), DbErr> {
            if self.begun.fetch_add(1, Relaxed) + 1 == self.fails {
                return Err(DbErr::OutOfFileSpace);
            }
            let n = self.n_writes.fetch_add(1, Relaxed) + 1;
            self.max_writes.fetch_max(n, Relaxed);
            yield_now().await;
            self.pages.write_page(space, page_no, page).await?;
            self.n_writes.fetch_sub(1, Relaxed);
            Ok(())
        }

        async fn flush(&self) -> Result<(), DbErr> {
            assert_eq!(self.n_writes.load(Relaxed), 0);
            self.overlaps.lock().push(self.max_writes.swap(0, Relaxed));
            self.pages.flush().await
        }
    }

    async fn recover<S: PageStore>(
        dir: &Path,
        store: &S,
        cfg: &RecoveryConfig,
    ) -> Result<(Log, RecoveryReport), DbErr> {
        let files = LogFiles::open(&*default_backend(), dir, 2).await?;
        let recovery =
            recv_recovery_from_checkpoint_start(files, store, cfg).await?;
        recovery.finish(store).await
    }

    fn cfg() -> RecoveryConfig {
        RecoveryConfig::new(LOG_BUF, 0)
    }

    #[tokio::test]
    async fn recovers_committed_work_after_a_crash() {
        for seed in 0..4 {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Db::create(dir.path(), seed, seed % 2 == 0).await;
            db.run(600).await;
            let durable = db.log().get_lsn();
            assert!(durable > geometry().capacity(), "the log wrapped around");
            db.log().flush_up_to(durable).await.unwrap();
            // A tail that never reaches the log files is lost.
            let before_tail = db.pages.clone();
            for _ in 0..3 {
                db.mtr(2).await;
            }
            db.pages = before_tail;
            db.log = None;

            let (log, report) =
                recover(dir.path(), &db.store, &cfg()).await.unwrap();
            assert!(report.needed_recovery);
            assert!(!report.found_corrupt_log);
            assert_eq!(report.recovered_lsn, durable);
            assert_eq!(log.get_lsn(), durable);
            db.assert_pages_recovered(&db.store);

            // The recovered log continues: more work, another crash.
            // Recovery wrote every page it changed.
            db.log = Some(log);
            db.pages.values_mut().for_each(|m| m.oldest = None);
            db.run(200).await;
            let durable = db.log().get_lsn();
            db.log().flush_up_to(durable).await.unwrap();
            db.log = None;
            let (_log, report) =
                recover(dir.path(), &db.store, &cfg()).await.unwrap();
            assert_eq!(report.recovered_lsn, durable);
            db.assert_pages_recovered(&db.store);
        }
    }

    #[tokio::test]
    async fn apply_batches_when_the_hash_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 11, true).await;
        // No checkpoints: everything since the start is recovered.
        for _ in 0..250 {
            db.mtr(3).await;
        }
        db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
        db.log = None;
        let mut cfg = cfg();
        cfg.available_memory = 4096;
        let (_log, report) =
            recover(dir.path(), &db.store, &cfg).await.unwrap();
        assert!(report.n_batches > 1, "{report:?}");
        db.assert_pages_recovered(&db.store);
    }

    /// The pages of a batch are read and written at the same time, but never
    /// more than the doublewrite buffer has room for.
    #[tokio::test]
    async fn the_pages_of_a_batch_overlap() {
        const SPACE: u32 = 9;
        for dblwr in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Db::create(dir.path(), 5, dblwr).await;
            db.store.create_space(SPACE, 200);
            let init = |p| {
                let ty = MlogType::MLogInitFilePage;
                MlogRecord::new(ty, SPACE, p, MlogBody::Empty)
            };
            let bytes =
                encode_mtr_group(&(0..200).map(init).collect::<Vec<_>>());
            let end =
                db.log().append_with(&bytes, |r| r).await.unwrap().end_lsn;
            db.log().flush_up_to(end).await.unwrap();
            db.log = None;
            let store =
                SlowStore { pages: db.store.clone(), ..Default::default() };
            let (_log, report) =
                recover(dir.path(), &store, &cfg()).await.unwrap();
            assert_eq!(report.n_pages_applied, 200);
            assert_eq!(store.max_reads.load(Relaxed), 128);
            // First the doublewrite buffer is read. Each batch then writes the
            // copies and the pages.
            let overlaps: &[_] =
                if dblwr { &[0, 128, 128, 72, 72] } else { &[128, 72] };
            assert_eq!(*store.overlaps.lock(), overlaps);
            for p in 0..200 {
                let page = db.store.page(SPACE, p).unwrap();
                assert_eq!(mach_read_from_8(&page[FIL_PAGE_LSN..]), end);
            }
        }
    }

    /// The disk is full for one of the writes of a batch, to the doublewrite
    /// buffer or to a page. Recovery fails when the others have ended, and
    /// after a power failure the next one has everything.
    #[tokio::test]
    async fn a_write_of_a_batch_fails() {
        // Of the 56 pages, most are in the log.
        for (fails, home) in [(1, false), (20, false), (61, true), (80, true)]
        {
            for keep in [0, 5, 10] {
                let dir = tempfile::tempdir().unwrap();
                let mut db = Db::create(dir.path(), 6, true).await;
                // No page is written, so there is nothing to restore before.
                for _ in 0..100 {
                    db.mtr(3).await;
                }
                db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
                let n = db.pages.values().filter(|m| m.oldest.is_some());
                let n = n.count();
                assert_eq!(fails > n, home);
                db.log = None;
                let store = SlowStore {
                    pages: db.store.clone(),
                    fails,
                    ..Default::default()
                };
                let err =
                    recover(dir.path(), &store, &cfg()).await.unwrap_err();
                assert_eq!(err, DbErr::OutOfFileSpace);
                assert_eq!(store.n_writes.load(Relaxed), 0);
                // Not synced, because one is missing.
                assert_eq!(db.store.n_pending(), n - 1);
                db.store.crash(keep, true);
                recover(dir.path(), &db.store, &cfg()).await.unwrap();
                db.assert_pages_recovered(&db.store);
            }
        }
    }

    /// Recovery can read every mini-transaction that the log accepts, also one
    /// that is larger than the parsing buffer of 1.0.6 (log E11).
    #[tokio::test]
    async fn a_group_larger_than_the_parsing_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 4, true).await;
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 8 << 20);
        let backend = default_backend();
        let log = Log::create(&*backend, dir.path(), geometry, 16 << 20);
        let log = log.await.unwrap();
        log.checkpoint(None, true).await.unwrap();
        db.log = Some(log);
        db.mtr(3).await;
        let start = db.log().get_lsn();
        let end = db.mtr(15_000).await;
        assert!(end - start > RECV_PARSING_BUF_SIZE as Lsn);
        let end = db.mtr(3).await;
        db.log().flush_up_to(end).await.unwrap();
        db.log = None;
        let (_log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        assert_eq!(report.recovered_lsn, end);
        db.assert_pages_recovered(&db.store);
    }

    #[tokio::test]
    async fn clean_shutdown_needs_no_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 3, true).await;
        db.run(100).await;
        db.flush_pages(1.0).await;
        db.log().checkpoint(None, true).await.unwrap();
        let lsn = db.log().get_lsn();
        db.log = None;
        let header = std::fs::read(dir.path().join("ib_logfile0")).unwrap();
        let (cp, _) =
            recv_find_max_checkpoint(&header[..LOG_FILE_HDR_SIZE]).unwrap();
        assert_eq!(cp.lsn, lsn);
        let n_writes = db.store.n_writes();
        let (log, report) =
            recover(dir.path(), &db.store, &RecoveryConfig::new(LOG_BUF, lsn))
                .await
                .unwrap();
        assert!(!report.needed_recovery);
        assert_eq!(report.n_pages_applied, 0);
        assert_eq!(
            db.store.n_writes(),
            n_writes,
            "nothing written to the data files"
        );
        assert_eq!(log.get_lsn(), lsn);
        // The checkpoint info was rewritten with the next number.
        let header = std::fs::read(dir.path().join("ib_logfile0")).unwrap();
        let (cp2, _) =
            recv_find_max_checkpoint(&header[..LOG_FILE_HDR_SIZE]).unwrap();
        assert_eq!(
            (cp2.no, cp2.lsn, cp2.offset),
            (cp.no + 1, cp.lsn, cp.offset)
        );
        db.assert_pages_recovered(&db.store);

        // A flushed LSN in the data files that does not match the
        // checkpoint starts crash recovery anyway.
        let (_log, report) = recover(
            dir.path(),
            &db.store,
            &RecoveryConfig::new(LOG_BUF, lsn - 1),
        )
        .await
        .unwrap();
        assert!(report.needed_recovery);
    }

    /// Write raw bytes into the log group at `lsn` as complete blocks,
    /// bypassing the writer (to plant an incomplete mtr group).
    #[tokio::test]
    async fn trailing_incomplete_group_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 5, true).await;
        db.run(50).await;
        let complete = db.log().get_lsn();
        let pages = db.pages.clone();
        // A multi-record group without MLOG_MULTI_REC_END: the records
        // reach the files but must not be applied.
        let recs: Vec<_> = (0..3).map(|_| db.random_record()).collect();
        let mut bytes = encode_mtr_group(&recs);
        bytes.pop(); // MLOG_MULTI_REC_END
        db.log().append(&bytes).await.unwrap();
        db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
        db.log = None;
        db.pages = pages;

        let (log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        assert_eq!(report.recovered_lsn, complete);
        db.assert_pages_recovered(&db.store);

        // The log continues where the complete groups end, over the
        // garbage; the next recovery sees the new group, not the old one.
        db.log = Some(log);
        db.pages.values_mut().for_each(|m| m.oldest = None);
        let end = db.mtr(4).await;
        db.log().flush_up_to(end).await.unwrap();
        db.log = None;
        let (_log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        assert_eq!(report.recovered_lsn, end);
        db.assert_pages_recovered(&db.store);
    }

    /// A record in the middle of the log makes no sense, although the checksum
    /// of its block is right (log E8). The start is refused and leaves the
    /// log as it is, so it can be tried again. If damage is skipped, all changes
    /// before the record are there.
    #[tokio::test]
    async fn a_corrupt_record_is_not_the_end_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 5, true).await;
        db.run(50).await;
        let good = db.log().get_lsn();
        let pages = db.pages.clone();
        db.log().append(&[0x7F]).await.unwrap();
        let end = db.mtr(3).await;
        db.log().flush_up_to(end).await.unwrap();
        db.log = None;
        db.pages = pages;
        let log_files = || {
            ["ib_logfile0", "ib_logfile1"]
                .map(|f| std::fs::read(dir.path().join(f)).unwrap())
        };
        let before = log_files();
        for _ in 0..2 {
            let r = recover(dir.path(), &db.store, &cfg()).await;
            assert_eq!(r.err(), Some(DbErr::Corruption));
            assert!(log_files() == before);
        }
        let mut cfg = cfg();
        cfg.skip_damaged = true;
        let (_log, report) =
            recover(dir.path(), &db.store, &cfg).await.unwrap();
        assert!(report.found_corrupt_log);
        assert_eq!(report.recovered_lsn, good);
        db.assert_pages_recovered(&db.store);
    }

    /// A killed process can leave log that is not durable. Recovery makes
    /// it so, in every file.
    #[tokio::test]
    async fn the_log_is_durable_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 9, true).await;
        let end = db.mtr(3).await;
        db.log().write_to(end, false).await.unwrap();
        db.log = None;
        let io = FsyncCounter::default();
        let files = LogFiles::open(&io, dir.path(), 2).await.unwrap();
        recv_recovery_from_checkpoint_start(files, &db.store, &cfg())
            .await
            .unwrap();
        for name in ["ib_logfile0", "ib_logfile1"] {
            assert!(io.fsyncs(|f| f == name) > 0, "{name}");
        }
    }

    /// The log file and the offset in it of the block at `lsn`.
    fn log_block_at(
        dir: &Path,
        geometry: LogGroupGeometry,
        lsn: Lsn,
    ) -> (PathBuf, usize) {
        let header = std::fs::read(dir.join("ib_logfile0")).unwrap();
        let (cp, _) =
            recv_find_max_checkpoint(&header[..LOG_FILE_HDR_SIZE]).unwrap();
        let off = geometry.calc_lsn_offset(lsn, cp.lsn, u64::from(cp.offset));
        let (file, at) = geometry.file_and_offset(off);
        (dir.join(format!("ib_logfile{file}")), at as usize)
    }

    /// Log that an earlier recovery left behind, because a block before it
    /// was missing, is still in the files. When the new log has grown up to
    /// it and its own next block was lost, the old one must not be taken
    /// for it.
    #[tokio::test]
    async fn log_of_before_the_last_recovery_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 8, true).await;
        db.run(40).await;
        db.flush_pages(1.0).await;
        db.checkpoint().await;
        let mid = db.log().get_lsn();
        let mut states = vec![(mid, db.pages.clone())];
        while db.log().get_lsn() < mid + 40 * LOG_BLOCK_SIZE as Lsn {
            let end = db.mtr(3).await;
            db.log().flush_up_to(end).await.unwrap();
            states.push((end, db.pages.clone()));
        }
        let geometry = db.log().geometry();
        db.log = None;
        // The first block after `mid` is missing.
        let block_size = LOG_BLOCK_SIZE as Lsn;
        let first = mid - mid % block_size + block_size;
        let (path, at) = log_block_at(dir.path(), geometry, first);
        let mut f = std::fs::read(&path).unwrap();
        f[at..at + LOG_BLOCK_SIZE].fill(0);
        std::fs::write(&path, &f).unwrap();

        let (log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        states.retain(|(end, _)| *end <= report.recovered_lsn);
        db.pages = states.last().unwrap().1.clone();
        db.pages.values_mut().for_each(|m| m.oldest = None);
        db.log = Some(log);
        // The new log grows over the first of the old blocks.
        let mut end = report.recovered_lsn;
        while end < first + 2 * block_size {
            end = db.mtr(1).await;
            states.push((end, db.pages.clone()));
        }
        let last = end - end % block_size;
        let (path, at) = log_block_at(dir.path(), geometry, last);
        let mut old = std::fs::read(&path).unwrap();
        let old = old.drain(at..at + LOG_BLOCK_SIZE).collect::<Vec<_>>();
        assert_eq!(log_block_get_data_len(&old), LOG_BLOCK_SIZE);
        db.log().flush_up_to(end).await.unwrap();
        db.log = None;
        // All of that write but its last block survives.
        let mut f = std::fs::read(&path).unwrap();
        f[at..at + LOG_BLOCK_SIZE].copy_from_slice(&old);
        std::fs::write(&path, &f).unwrap();

        let (_log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        let (want_lsn, want_pages) = states
            .iter()
            .rev()
            .find(|(e, _)| *e <= last + LOG_BLOCK_HDR_SIZE as Lsn)
            .unwrap();
        assert!(!report.found_corrupt_log);
        assert_eq!(report.recovered_lsn, *want_lsn);
        db.pages = want_pages.clone();
        db.assert_pages_recovered(&db.store);
    }

    #[tokio::test]
    async fn torn_log_block_ends_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 8, true).await;
        db.run(40).await;
        db.flush_pages(1.0).await;
        db.checkpoint().await;
        let mid = db.log().get_lsn();
        // Fill a few blocks, keeping the pages after every mtr.
        let mut states = vec![(mid, db.pages.clone())];
        let mut end = mid;
        while end < mid + 3 * LOG_BLOCK_SIZE as Lsn {
            end = db.mtr(3).await;
            states.push((end, db.pages.clone()));
        }
        db.log().flush_up_to(end).await.unwrap();
        let geometry = db.log().geometry();
        db.log = None;
        // Tear the second block after `mid`.
        let block_lsn =
            mid - mid % LOG_BLOCK_SIZE as Lsn + LOG_BLOCK_SIZE as Lsn;
        let (path, at) = log_block_at(dir.path(), geometry, block_lsn);
        let mut f = std::fs::read(&path).unwrap();
        let block = &mut f[at..at + LOG_BLOCK_SIZE];
        assert_eq!(log_block_get_data_len(block), LOG_BLOCK_SIZE);
        block[100] ^= 0xFF; // the checksum no longer matches
        std::fs::write(&path, &f).unwrap();

        let (_log, report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        // Recovery ends with the last group that ends before the torn
        // block's data.
        let (want_lsn, want_pages) = states
            .iter()
            .rev()
            .find(|(e, _)| *e <= block_lsn + LOG_BLOCK_HDR_SIZE as Lsn)
            .unwrap();
        assert_eq!(report.recovered_lsn, *want_lsn);
        db.pages = want_pages.clone();
        db.assert_pages_recovered(&db.store);
    }

    #[tokio::test]
    async fn torn_page_is_restored_from_the_doublewrite_buffer() {
        for keep in [0, 1, 5] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Db::create(dir.path(), 21 + keep as u64, true).await;
            db.run(80).await;
            db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
            // A flush batch: doublewrite copies are synced, then the crash
            // hits while the pages are written to their homes.
            let mut batch = Vec::new();
            for (&(space, page_no), m) in &mut db.pages {
                if m.oldest.is_some() {
                    batch.push((space, page_no, m.flushed()));
                    m.oldest = None;
                }
            }
            assert!(batch.len() > keep + 1);
            for (i, (_, _, page)) in batch.iter().enumerate().take(128) {
                db.store
                    .write_page(0, DBLWR.page_no(i as u32), page)
                    .await
                    .unwrap();
            }
            db.store.flush().await.unwrap();
            for (s, p, b) in batch.iter().take(128) {
                db.store.write_page(*s, *p, b).await.unwrap();
            }
            db.store.crash(keep, true);
            let (torn_space, torn_page, _) = &batch[keep];
            assert!(buf_page_is_corrupted(
                &db.store.page(*torn_space, *torn_page).unwrap(),
                true
            ));
            db.log = None;
            let (_log, report) =
                recover(dir.path(), &db.store, &cfg()).await.unwrap();
            assert!(report.needed_recovery);
            db.assert_pages_recovered(&db.store);
        }
    }

    #[tokio::test]
    async fn torn_page_without_doublewrite_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 31, false).await;
        db.run(30).await;
        db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
        let (&(space, page_no), m) =
            db.pages.iter().find(|(_, m)| m.oldest.is_some()).unwrap();
        let mut page = m.flushed();
        // An older version of the page underneath half of the new one.
        page[UNIV_PAGE_SIZE / 2..].fill(0x11);
        db.store.put_page(space, page_no, &page[..]);
        db.log = None;
        let err = recover(dir.path(), &db.store, &cfg()).await.unwrap_err();
        assert_eq!(err, DbErr::Corruption);
    }

    /// The first write of a page was torn: the first and the last sector still
    /// have the zeros of a new file, and the middle is new. The check of 1.0.6
    /// takes that for a sound page with LSN 0, so the doublewrite buffer
    /// doesn't restore it. The log has the page from its creation on.
    #[tokio::test]
    async fn a_new_page_with_only_its_middle_is_rebuilt() {
        for dblwr in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Db::create(dir.path(), 51, dblwr).await;
            let id = (USER_SPACE, 3);
            db.store.put_page(id.0, id.1, &[0; UNIV_PAGE_SIZE]);
            db.pages.get_mut(&id).unwrap().page = page_buf_zeroed();
            let write = |offset, byte| {
                let data = vec![byte; 300];
                let body = MlogBody::WriteString { offset, data };
                MlogRecord::new(MlogType::MLogWriteString, id.0, id.1, body)
            };
            let end = (UNIV_PAGE_SIZE - 400) as u16;
            let ty = MlogType::MLogInitFilePage;
            let new = MlogRecord::new(ty, id.0, id.1, MlogBody::Empty);
            let first = [new, write(100, 1), write(8000, 2), write(end, 3)];
            db.log_mtr(&first).await;

            let written = db.pages[&id].flushed();
            if dblwr {
                let copies = [(id.0, id.1, &*written)];
                DBLWR.write_pages(&db.store, &copies).await.unwrap();
            }
            let mut torn = written;
            torn[..512].fill(0);
            torn[UNIV_PAGE_SIZE - 512..].fill(0);
            assert!(!buf_page_is_corrupted(&torn, true));
            db.store.put_page(id.0, id.1, &torn[..]);
            // Changes after the write, also of what it has.
            db.log_mtr(&[write(8100, 4), write(end - 50, 5)]).await;
            db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
            db.log = None;

            recover(dir.path(), &db.store, &cfg()).await.unwrap();
            db.assert_pages_recovered(&db.store);
        }
    }

    #[tokio::test]
    async fn records_for_missing_spaces_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::create(dir.path(), 41, true).await;
        db.run(60).await;
        db.log().flush_up_to(db.log().get_lsn()).await.unwrap();
        db.log = None;
        db.store.drop_space(USER_SPACE);
        db.pages.retain(|k, _| k.0 != USER_SPACE);
        let (_log, _report) =
            recover(dir.path(), &db.store, &cfg()).await.unwrap();
        db.assert_pages_recovered(&db.store);
        assert!(db.store.page(USER_SPACE, 0).is_none());
    }
}
