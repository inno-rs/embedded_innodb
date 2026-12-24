//! Tests of engine startup and shutdown.
#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::{
        innodb::innodb0types::UNIV_PAGE_SIZE,
        srv::{Srv, SrvConfig, SrvShutdown, SrvStartup},
    };

    fn startup(dir: &Path) -> SrvStartup {
        let mut cfg = SrvConfig::in_dir(dir);
        cfg.data_files =
            crate::srv::DataFilePath::parse("ibdata1:10M:autoextend").unwrap();
        cfg.log_file_size = 4 << 20;
        cfg.buf_pool_size = 8 << 20;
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
    /// log files are not).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn o_direct_opens_data_files_uncached() {
        use crate::{srv::FlushMethod, tests::test0fsync::FsyncCounter};
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let mut s = startup(dir.path());
        s.cfg.flush_method = FlushMethod::ODirect;
        let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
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
}
