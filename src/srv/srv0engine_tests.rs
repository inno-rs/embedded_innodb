//! Tests of engine startup and shutdown.
#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::os::fd::BorrowedFd;
    use std::{path::Path, time::Duration};

    use rstest::rstest;

    use crate::{
        buf::pool::BufferPool,
        fil::fil0types::{FILL_NULL, FilHeader},
        fsp::fsp0fsp::{
            FSEG_PAGE_DATA, FsegHeaderRef, fseg_alloc_free_page, fseg_create,
            fsp_header_get_tablespace_size, fsp_validate,
        },
        fsp::fsp0types::Direction,
        fut::fut0fut::waiting,
        innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
        log::log0log::Preflush,
        mtr::mtr0mtr::Mtr,
        os::os0io::default_backend,
        page::page0types::{PageWrite, Unlogged, set},
        srv::{
            PageFormat, PageSplit, Srv, SrvConfig, SrvShutdown, SrvStartup,
            srv0engine::{StackPreflush, creation_was_cut},
        },
        tests::{test0crash::CrashIo, test0pool::pool_from_env},
        trx::trx0rec::UndoField,
    };

    fn startup(dir: &Path) -> SrvStartup {
        let mut cfg = SrvConfig::in_dir(dir);
        cfg.data_files =
            crate::srv::DataFilePath::parse("ibdata1:10M:autoextend").unwrap();
        cfg.log_file_size = 4 << 20;
        cfg.buf_pool_size = 8 << 20;
        cfg.pool_impl = pool_from_env();
        cfg.page_format = PageFormat::from_env();
        cfg.page_split = PageSplit::from_env();
        SrvStartup {
            cfg,
            lock_wait_timeout: 50,
            flush_log_at_trx_commit: 1,
            file_per_table: true,
            rollback_on_timeout: true,
            max_purge_lag: 0,
            pre_rollback_hook: None,
        }
    }

    /// [`startup`] with `n` rollback segments.
    fn startup_rsegs(dir: &Path, n: usize) -> SrvStartup {
        let mut s = startup(dir);
        s.cfg.rollback_segments = n;
        s
    }

    /// Starts and stops the engine; returns the number of rollback segments
    /// it had.
    async fn count_rsegs(s: SrvStartup) -> usize {
        let srv = Srv::startup(s).await.unwrap();
        let n = srv.trx_sys.rseg_ids().len();
        {
            let mut m = srv.io.mtr().await.unwrap();
            waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
        }
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        n
    }

    /// A child process that is being started has copies of all descriptors
    /// for a moment. They don't keep the database locked after a shutdown.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_shutdown_unlocks_the_data_file() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        let data = dir.path().canonicalize().unwrap().join("ibdata1");
        let mut copies = Vec::new();
        for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
            let entry = entry.unwrap();
            if std::fs::read_link(entry.path()).is_ok_and(|f| f == data) {
                let name = entry.file_name().into_string().unwrap();
                // SAFETY: the engine that has opened it is still running.
                let fd =
                    unsafe { BorrowedFd::borrow_raw(name.parse().unwrap()) };
                copies.push(fd.try_clone_to_owned().unwrap());
            }
        }
        assert!(!copies.is_empty());
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        drop(srv);
        count_rsegs(startup(dir.path())).await;
    }

    /// The background task of the log doesn't wait either for the pool to write
    /// its oldest pages, and makes it write a whole batch.
    #[tokio::test]
    async fn the_task_of_the_log_starts_a_batch() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        let pool = &srv.stack.pool;
        // One after the other, so that they are not equally old.
        for page_no in 300..340 {
            let mut m = Mtr::start(pool, &*srv.log).await.unwrap();
            let id = PageId { space_id: 0, page_no };
            let s = m.create(id).await.unwrap();
            m.page_mut(s).write_u32(100, page_no);
            m.commit().await.unwrap();
        }
        let stack = StackPreflush(srv.stack.clone());
        let oldest = stack.oldest_modification().unwrap();
        let dirty = pool.stats().pages_dirty;
        assert!(stack.flush_list(oldest + 1, false).await.unwrap());
        pool.wait_io_idle().await;
        let written = dirty - pool.stats().pages_dirty;
        assert!(written >= 30, "{written} of {dirty}");
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
    }

    fn flushed_lsn(dir: &Path) -> u64 {
        let f = std::fs::read(dir.join("ibdata1")).unwrap();
        u64::from_be_bytes(f[26..34].try_into().unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_shutdown_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        assert!(srv.created);
        assert_eq!(
            std::fs::metadata(dir.path().join("ibdata1")).unwrap().len(),
            10 << 20
        );
        assert!(dir.path().join("ib_logfile0").exists());
        assert!(dir.path().join("ib_logfile1").exists());
        assert!(srv.dict.table_check_if_in_cache(b"SYS_TABLES").is_some());
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        let lsn = flushed_lsn(dir.path());
        assert!(lsn > 0);
        drop(srv);

        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        assert!(!srv.created);
        assert!(srv.log.get_lsn() >= lsn);
        // A transaction that writes nothing commits.
        let trx = srv.trx_sys.trx_begin(Default::default()).await.unwrap();
        trx.commit().await.unwrap();
        srv.commit_log_write().await.unwrap();
        srv.shutdown(SrvShutdown::NoIbufMergePurge).await.unwrap();
        assert!(flushed_lsn(dir.path()) >= lsn);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crash_shutdown_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        srv.shutdown(SrvShutdown::NoBufpoolFlush).await.unwrap();
        drop(srv);
        // The data files were never flushed after creation.
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        assert!(!srv.created);
        assert!(srv.dict.table_check_if_in_cache(b"SYS_INDEXES").is_some());
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
    }

    /// After a failed write, the log is never written again, so a commit
    /// can't become durable any more. It says so, whatever it would wait for.
    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn commits_fail_after_the_log(#[values(0, 1, 2)] mode: u64) {
        let dir = tempfile::tempdir().unwrap();
        let io = CrashIo::new();
        let s = startup(dir.path());
        let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
        srv.trx_sys.set_flush_log_at_trx_commit(mode);
        let change = async || {
            let trx = srv.trx_sys.trx_begin(Default::default()).await.unwrap();
            let key = [UndoField::new(b"k")];
            trx.report_insert(42, &key).await.unwrap();
            trx
        };
        change().await.commit().await.unwrap();
        let trx = change().await;
        io.fail_log(true);
        let log = &srv.log;
        assert!(log.flush_up_to(log.get_lsn()).await.is_err());
        io.fail_log(false);
        assert_eq!(trx.commit().await, Err(DbErr::IoError));
        assert_eq!(change().await.commit().await, Err(DbErr::IoError));
        // The API asks the log for one that has changed nothing. A rollback
        // ends like this, too.
        let trx = srv.trx_sys.trx_begin(Default::default()).await.unwrap();
        trx.commit().await.unwrap();
        assert!(srv.shutdown(SrvShutdown::Normal).await.is_err());
    }

    /// The tasks of an engine that is dropped without a shutdown end, and
    /// free its memory and its files.
    #[test]
    fn a_dropped_engine_ends_its_tasks() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let ended = rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let srv = Srv::startup(startup(dir.path())).await.unwrap();
            let left = std::sync::Arc::downgrade(&srv.fil);
            drop(srv);
            for _ in 0..1000 {
                if left.strong_count() == 0 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        });
        // A task that never waits would keep it for ever.
        rt.shutdown_background();
        assert!(ended);
    }

    /// The start that makes new log files for a good database is cut short
    /// before the first checkpoint (log F4). Nobody may be told to delete the
    /// data files then, only if the database itself was never complete.
    #[tokio::test]
    async fn new_log_files_are_not_a_new_database() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        let data = dir.path().join("ibdata1");
        let log = dir.path().join("ib_logfile0");
        let len = std::fs::metadata(&log).unwrap().len() as usize;
        std::fs::write(&log, vec![0; len]).unwrap();
        let start = Srv::startup(startup(dir.path())).await;
        assert_eq!(start.err(), Some(DbErr::Error));
        let backend = default_backend();
        let was_cut =
            || creation_was_cut(&*backend, data.clone(), log.clone());
        assert!(!was_cut().await.unwrap());
        // As before the first shutdown.
        let mut bytes = std::fs::read(&data).unwrap();
        set!(Unlogged(&mut bytes[..]), FilHeader, file_flush_lsn, 0u64);
        std::fs::write(&data, bytes).unwrap();
        assert!(was_cut().await.unwrap());
    }

    /// While something is left of a dropped engine that can still write, the
    /// database can't be opened again.
    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_engine_keeps_the_next_one_out(
        #[values(true, false)] log: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let start = || Srv::startup(startup(dir.path()));
        let srv = start().await.unwrap();
        // What a task has that writes.
        let left: Box<dyn std::any::Any + Send> = match log {
            true => Box::new(srv.log.clone()),
            false => Box::new(srv.fil.clone()),
        };
        drop(srv);
        assert_eq!(start().await.err(), Some(DbErr::Error));
        // The next start waits for a task that ends soon.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(left);
        });
        let srv = start().await.unwrap();
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
    }

    /// The missing rollback segments are created, in an old database too, and
    /// none is ever removed. There may be more of them than frames.
    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rollback_segments_are_created(
        #[values(true, false)] redo_log: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let with = |n| {
            let mut s = startup_rsegs(dir.path(), n);
            s.cfg.redo_log = redo_log;
            // The segments write more redo than fits.
            s.cfg.log_file_size = 1 << 20;
            s
        };
        assert_eq!(count_rsegs(with(1)).await, 1);
        assert_eq!(count_rsegs(with(5)).await, 5);
        assert_eq!(count_rsegs(with(2)).await, 5);
        let mut forced = with(8);
        forced.cfg.force_recovery = 1;
        assert_eq!(count_rsegs(forced).await, 5);
        assert_eq!(count_rsegs(with(1000)).await, 128);
        let mut small = with(1);
        small.cfg.buf_pool_size = 64 * UNIV_PAGE_SIZE as u64;
        assert_eq!(count_rsegs(small).await, 128);
    }

    /// Without space for more rollback segments the engine starts with those
    /// it has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rollback_segments_need_space() {
        let dir = tempfile::tempdir().unwrap();
        let full = |n| {
            let mut s = startup_rsegs(dir.path(), n);
            s.cfg.data_files =
                crate::srv::DataFilePath::parse("ibdata1:10M").unwrap();
            s
        };
        let srv = Srv::startup(full(1)).await.unwrap();
        let offset = FSEG_PAGE_DATA;
        let mut m = srv.io.mtr().await.unwrap();
        let page = waiting(&mut m, |io| fseg_create(io, 0, 0, offset))
            .await
            .unwrap()
            .unwrap();
        m.commit().await.unwrap();
        drop(m);
        loop {
            let mut m = srv.io.mtr().await.unwrap();
            let hdr = FsegHeaderRef { page_no: page, off: offset };
            let up = Direction::FspUp;
            let new =
                waiting(&mut m, |io| fseg_alloc_free_page(io, 0, hdr, 0, up))
                    .await;
            m.commit().await.unwrap();
            if matches!(new, Ok(FILL_NULL) | Err(DbErr::OutOfFileSpace)) {
                break;
            }
            new.unwrap();
        }
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        drop(srv);
        assert_eq!(count_rsegs(full(5)).await, 1);
    }

    /// After a crash while the rollback segments are created, the database
    /// has some of them, each complete. The next start creates the others.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crash_while_rollback_segments_are_created() {
        const N: usize = 64;
        let old = tempfile::tempdir().unwrap();
        assert_eq!(count_rsegs(startup_rsegs(old.path(), 1)).await, 1);
        let mut partly = 0;
        for crash_at in 1.. {
            let dir = tempfile::tempdir().unwrap();
            for f in std::fs::read_dir(old.path()).unwrap() {
                let f = f.unwrap();
                std::fs::copy(f.path(), dir.path().join(f.file_name()))
                    .unwrap();
            }
            let io = CrashIo::new();
            io.crash_after(crash_at, crash_at, false);
            let s = startup_rsegs(dir.path(), N);
            let srv =
                Srv::startup_with_backend(s, io.backend()).await.unwrap();
            let crashed = io.crashed();
            io.crash_now();
            srv.shutdown(SrvShutdown::NoBufpoolFlush).await.unwrap();
            drop(srv);

            let left = count_rsegs(startup_rsegs(dir.path(), 1)).await;
            println!("crash at write {crash_at}: {left} segments");
            partly += usize::from(1 < left && left < N);
            assert_eq!(count_rsegs(startup_rsegs(dir.path(), N)).await, N);
            if !crashed {
                break;
            }
        }
        assert!(partly > 0, "no crash was between two creations");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mis_sized_data_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let srv = Srv::startup(startup(dir.path())).await.unwrap();
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        drop(srv);
        let mut s = startup(dir.path());
        s.cfg.data_files =
            crate::srv::DataFilePath::parse("ibdata1:20M").unwrap();
        assert!(Srv::startup(s).await.is_err());
        // A second, new file is added to the system tablespace.
        let mut s = startup(dir.path());
        s.cfg.data_files =
            crate::srv::DataFilePath::parse("ibdata1:10M;ibdata2:2M").unwrap();
        let srv = Srv::startup(s).await.unwrap();
        assert_eq!(
            std::fs::metadata(dir.path().join("ibdata2")).unwrap().len(),
            2 * 64 * UNIV_PAGE_SIZE as u64
        );
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
    }

    /// The data file is longer than the header of its tablespace says, as
    /// after a power failure during an extension. The next start uses its
    /// whole megabytes, but none with `force_recovery`. A header that says
    /// more than there is stays as it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_data_file_is_longer_than_its_header_says() {
        let dir = tempfile::tempdir().unwrap();
        let size = async |force_recovery| {
            let mut s = startup(dir.path());
            s.cfg.force_recovery = force_recovery;
            s.cfg.data_files =
                crate::srv::DataFilePath::parse("ibdata1:10M:autoextend")
                    .unwrap();
            let srv = Srv::startup(s).await.unwrap();
            let mut m = srv.io.mtr().await.unwrap();
            waiting(&mut m, |io| fsp_validate(io, 0)).await.unwrap();
            let size =
                waiting(&mut m, fsp_header_get_tablespace_size).await.unwrap();
            m.commit().await.unwrap();
            drop(m);
            srv.shutdown(SrvShutdown::Normal).await.unwrap();
            size
        };
        let path = dir.path().join("ibdata1");
        let set_len = |quarters: u64| {
            let f = std::fs::OpenOptions::new().write(true).open(&path);
            f.unwrap().set_len(quarters << 18).unwrap();
        };
        assert_eq!(size(0).await, 10 << 6);
        set_len(4 * 12 + 1);
        assert_eq!(size(1).await, 10 << 6);
        assert_eq!(size(4).await, 10 << 6);
        assert_eq!(size(0).await, 12 << 6);
        set_len(4 * 11);
        assert_eq!(size(0).await, 12 << 6);
    }

    /// `flush_method = O_DSYNC`: the log files are opened with `O_SYNC`
    /// and never fsynced after their creation, through commits and
    /// checkpoints to shutdown; with `fsync` they are.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn o_dsync_never_fsyncs_the_log() {
        use crate::{srv::FlushMethod, tests::test0fsync::FsyncCounter};
        for method in [FlushMethod::ODsync, FlushMethod::Fsync] {
            let dir = tempfile::tempdir().unwrap();
            let io = FsyncCounter::default();
            let mut s = startup(dir.path());
            s.cfg.flush_method = method;
            let srv =
                Srv::startup_with_backend(s, io.backend()).await.unwrap();
            assert_eq!(srv.log.flush_method(), method);
            let created = io.log_fsyncs();
            let trx = srv.trx_sys.trx_begin(Default::default()).await.unwrap();
            trx.commit().await.unwrap();
            srv.commit_log_write().await.unwrap();
            srv.shutdown(SrvShutdown::Normal).await.unwrap();
            let o_dsync = method == FlushMethod::ODsync;
            assert_eq!(io.flags("ib_logfile0").unwrap().sync, o_dsync);
            assert!(!io.flags("ibdata1").unwrap().nocache);
            assert_eq!(io.log_fsyncs() == created, o_dsync, "{method:?}");
            assert!(io.data_fsyncs() > 0);
            drop(srv);
            // The database opens again (recovery reads O_SYNC-written logs).
            let mut s = startup(dir.path());
            s.cfg.flush_method = method;
            let srv =
                Srv::startup_with_backend(s, io.backend()).await.unwrap();
            assert!(!srv.created);
            srv.shutdown(SrvShutdown::Normal).await.unwrap();
        }
    }

    /// `flush_method = O_DIRECT`: the data files are opened uncached (the
    /// log files are not). They are synced as with `fsync`: neither their size
    /// nor the cache of the disk is covered by `O_DIRECT`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn o_direct_opens_data_files_uncached() {
        use crate::{srv::FlushMethod, tests::test0fsync::FsyncCounter};
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let mut s = startup(dir.path());
        s.cfg.flush_method = FlushMethod::ODirect;
        let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
        // A page at the end that nobody uses.
        let page_no = srv.fil.space_get_size(0).await as u32 - 1;
        for _ in 0..3 {
            let page = vec![0; UNIV_PAGE_SIZE];
            srv.fil.write(0, page_no, 0, &page).await.unwrap();
            let before = io.data_fsyncs();
            let pool = &srv.stack.pool;
            srv.log.checkpoint_at_oldest(pool, true, true).await.unwrap();
            assert!(io.data_fsyncs() > before);
        }
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        assert!(io.flags("ibdata1").unwrap().nocache);
        let log = io.flags("ib_logfile0").unwrap();
        assert!(!log.nocache && !log.sync);
    }

    /// A `tracing` writer into a shared buffer.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(b);
            Ok(b.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock()).into_owned()
        }
    }

    /// `print_verbose_log` gates the startup and shutdown messages (set at
    /// startup, and changed while running).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn print_verbose_log_gates_startup_and_shutdown_messages() {
        use std::sync::atomic::Ordering;
        for verbose in [true, false] {
            let out = Captured::default();
            let w = out.clone();
            let sub = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || w.clone())
                .finish();
            let _g = tracing::subscriber::set_default(sub);
            let dir = tempfile::tempdir().unwrap();
            let mut s = startup(dir.path());
            s.cfg.print_verbose_log = verbose;
            let srv = Srv::startup(s).await.unwrap();
            assert_eq!(out.text().contains("started; log sequence"), verbose);
            // Changed at run time (`ib_cfg_set`).
            srv.vars.print_verbose_log.store(!verbose, Ordering::Relaxed);
            srv.shutdown(SrvShutdown::Normal).await.unwrap();
            let text = out.text();
            assert_eq!(text.contains("starting shutdown"), !verbose);
            assert_eq!(text.contains("shutdown completed"), !verbose);
            // Other informational messages are not gated, as in 1.0.6.
            assert!(text.contains("creating the system tablespace"));
        }
    }

    /// The log says which file keeps the engine from starting. One that isn't
    /// there is no reason, as in 1.0.6. (A directory can't be opened as a
    /// file, not even by root.)
    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let start = || Srv::startup(startup(dir.path()));
        let srv = start().await.unwrap();
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
        let file = dir.path().join("db/t.ibd");
        std::fs::create_dir_all(&file).unwrap();
        let out = Captured::default();
        let w = out.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        let _g = tracing::subscriber::set_default(sub);
        assert_eq!(start().await.err(), Some(DbErr::IoError));
        let name = file.display().to_string();
        assert!(out.text().contains(&name), "{}", out.text());
        std::fs::remove_dir(&file).unwrap();
        let srv = start().await.unwrap();
        srv.shutdown(SrvShutdown::Normal).await.unwrap();
    }

    /// The data directory is the root of a file system. (Root can read all of
    /// it, and then this shows nothing.)
    #[cfg(unix)]
    #[tokio::test]
    async fn lost_and_found_is_no_database() {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let lost = dir.path().join("lost+found");
        std::fs::create_dir(&lost).unwrap();
        std::fs::set_permissions(&lost, Permissions::from_mode(0o0)).unwrap();
        for _ in 0..2 {
            let srv = Srv::startup(startup(dir.path())).await.unwrap();
            srv.shutdown(SrvShutdown::Normal).await.unwrap();
        }
    }
}
