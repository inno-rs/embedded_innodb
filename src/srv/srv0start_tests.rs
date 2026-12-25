//! Tests of the log part of startup.
#[cfg(test)]
mod tests {
    use rstest::rstest;

    #[allow(unused_imports)]
    use crate::tests::test0utils::block;
    use crate::{
        innodb::innodb0types::{DbErr, Lsn},
        log::{
            log0group::recv_find_max_checkpoint,
            log0log::NoPreflush,
            log0recv::{MlogBody, MlogRecord, encode_mtr_group},
            log0store::{FilePageStore, MemPageStore, PageStore},
            log0types::{
                LOG_BLOCK_HDR_SIZE, LOG_FILE_HDR_SIZE, LOG_START_LSN,
            },
        },
        mtr::mtr0types::MlogType,
        os::os0io::default_backend,
        srv::srv0start::{
            LogStartup, SrvLogConfig, srv_log_file_paths, srv_start_log,
            srv_start_log_and_recover,
        },
    };

    fn cfg(dir: &std::path::Path) -> SrvLogConfig {
        SrvLogConfig {
            log_dir: dir.to_path_buf(),
            n_files: 2,
            file_size: 4 << 20,
            buf_size: 256 * 1024,
            use_checksums: true,
            recovery_memory: 16 << 20,
            force_recovery: 0,
        }
    }

    fn store() -> MemPageStore {
        let s = MemPageStore::new();
        s.create_space(0, 16);
        s
    }

    fn write(page_no: u32, byte: u8) -> Vec<u8> {
        encode_mtr_group(&[MlogRecord::new(
            MlogType::MLogWriteString,
            0,
            page_no,
            MlogBody::WriteString { offset: 100, data: vec![byte; 10] },
        )])
    }

    /// Only a part of a new page was written. The log has all of it, so it is
    /// not left out as a damaged page.
    #[rstest]
    #[tokio::test]
    async fn a_new_page_written_in_part(#[values(0, 1)] force_recovery: u32) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        let LogStartup::Created(log) =
            srv_start_log(&*backend, &cfg, true, &store, (0, 0))
                .await
                .unwrap()
        else {
            panic!("expected a new log");
        };
        log.make_checkpoint_at(&NoPreflush, None, true).await.unwrap();
        let ty = MlogType::MLogInitFilePage;
        let init = MlogRecord::new(ty, 0, 3, MlogBody::Empty);
        log.append(&encode_mtr_group(&[init])).await.unwrap();
        let end = log.append(&write(3, 0xAB)).await.unwrap();
        log.flush_up_to(end).await.unwrap();
        drop(log);
        let mut page = store.page(0, 3).unwrap();
        page[..4096].fill(0xCD);
        store.write_page(0, 3, &page).await.unwrap();
        store.flush().await.unwrap();

        cfg.force_recovery = force_recovery;
        srv_start_log_and_recover(&*backend, &cfg, false, &store, (0, 0))
            .await
            .unwrap();
        let page = store.page(0, 3).unwrap();
        assert_eq!(page[100..110], [0xAB; 10]);
        assert!(page[110..4096].iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn new_database_then_restart_and_recover() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        let LogStartup::Created(log) =
            srv_start_log(&*backend, &cfg, true, &store, (0, 0))
                .await
                .unwrap()
        else {
            panic!("expected a new log");
        };
        assert_eq!(log.get_lsn(), LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn);
        // trx_sys_create makes the first checkpoint.
        log.make_checkpoint_at(&NoPreflush, None, true).await.unwrap();
        let end = log.append(&write(3, 0xAB)).await.unwrap();
        log.flush_up_to(end).await.unwrap();
        drop(log);

        // Restart: the log exists, so recovery runs and redoes the write.
        let (log, report) =
            srv_start_log_and_recover(&*backend, &cfg, false, &store, (0, 0))
                .await
                .unwrap();
        let report = report.unwrap();
        assert!(report.needed_recovery);
        assert_eq!(report.recovered_lsn, end);
        assert_eq!(log.get_lsn(), end);
        assert_eq!(&store.page(0, 3).unwrap()[100..110], &[0xAB; 10]);

        // A new database over existing log files is refused.
        drop(log);
        let err = srv_start_log(&*backend, &cfg, true, &store, (0, 0))
            .await
            .unwrap_err();
        assert_eq!(err, DbErr::Error);
    }

    /// The log at the last checkpoint is gone. The start fails before it
    /// changes a page, and 1.0.6's highest `force_recovery` skips the log.
    #[tokio::test]
    async fn missing_log_at_the_checkpoint_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        let LogStartup::Created(log) =
            srv_start_log(&*backend, &cfg, true, &store, (0, 0))
                .await
                .unwrap()
        else {
            panic!("expected a new log");
        };
        for byte in 0..100 {
            log.append(&write(3, byte)).await.unwrap();
        }
        log.make_checkpoint_at(&NoPreflush, None, true).await.unwrap();
        let checkpoint = log.last_checkpoint_lsn();
        let end = log.append(&write(3, 0xAB)).await.unwrap();
        log.flush_up_to(end).await.unwrap();
        drop(log);
        // As if the log had gone round: another block is where it was.
        let path = &srv_log_file_paths(&cfg)[0];
        let mut file = std::fs::read(path).unwrap();
        let block = (checkpoint - LOG_START_LSN) as usize / 512 * 512;
        file[LOG_FILE_HDR_SIZE + block..][..4].copy_from_slice(&[0, 0, 9, 9]);
        std::fs::write(path, file).unwrap();

        let before = store.page(0, 3).unwrap();
        for level in [0, 5] {
            cfg.force_recovery = level;
            let r = srv_start_log_and_recover(
                &*backend,
                &cfg,
                false,
                &store,
                (0, 0),
            );
            assert_eq!(r.await.unwrap_err(), DbErr::Corruption);
        }
        assert!(store.page(0, 3).unwrap() == before);
        cfg.force_recovery = 6;
        srv_start_log_and_recover(&*backend, &cfg, false, &store, (0, 0))
            .await
            .unwrap();
    }

    /// The size of every new log file is durable before the log is used. A
    /// start would refuse the files if one had lost it.
    #[tokio::test]
    async fn new_log_files_are_fsynced() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let io = crate::tests::test0fsync::FsyncCounter::default();
        srv_start_log(&io, &cfg, true, &store(), (0, 0)).await.unwrap();
        for i in 0..cfg.n_files {
            let name = format!("ib_logfile{i}");
            assert_eq!(io.fsyncs(|f| f == name), 1, "{name}");
        }
        // And so are their names.
        assert_eq!(io.dir_syncs(), [dir.path()]);
    }

    /// A start without one of the log files is refused, and so is the next
    /// one: it creates no file that could be taken for the missing one.
    #[rstest]
    #[tokio::test]
    async fn a_refused_start_creates_no_log_file(
        #[values(0, 1)] missing: usize,
        #[values(true, false)] create_new_db: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        srv_start_log(&*backend, &cfg, true, &store, (0, 0)).await.unwrap();
        let paths = srv_log_file_paths(&cfg);
        std::fs::remove_file(&paths[missing]).unwrap();
        for _ in 0..2 {
            srv_start_log(&*backend, &cfg, create_new_db, &store, (0, 0))
                .await
                .unwrap_err();
            assert!(!paths[missing].exists());
        }
    }

    #[tokio::test]
    async fn missing_or_mis_sized_log_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        srv_start_log(&*backend, &cfg, true, &store, (0, 0)).await.unwrap();
        let paths = srv_log_file_paths(&cfg);
        std::fs::remove_file(&paths[1]).unwrap();
        assert!(
            srv_start_log(&*backend, &cfg, false, &store, (0, 0))
                .await
                .is_err()
        );
        std::fs::write(&paths[1], vec![0u8; 1 << 20]).unwrap();
        assert!(
            srv_start_log(&*backend, &cfg, false, &store, (0, 0))
                .await
                .is_err()
        );
        // Logs too small for the margins.
        let small = SrvLogConfig { file_size: 256 << 10, ..cfg.clone() };
        let other = tempfile::tempdir().unwrap();
        let small =
            SrvLogConfig { log_dir: other.path().to_path_buf(), ..small };
        assert!(
            srv_start_log(&*backend, &small, true, &store, (0, 0))
                .await
                .is_err()
        );
    }

    /// Log files deleted after a clean shutdown are recreated at the data
    /// files' flushed LSN (recv_reset_logs).
    #[tokio::test]
    async fn recreated_log_files_start_at_the_flushed_lsn() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg(dir.path());
        let store = store();
        let backend = default_backend();
        let flushed: Lsn = 1_234_567;
        // Mismatching flushed LSNs: the shutdown was not clean.
        assert!(
            srv_start_log(
                &*backend,
                &cfg,
                false,
                &store,
                (flushed - 1, flushed)
            )
            .await
            .is_err()
        );
        for p in srv_log_file_paths(&cfg) {
            let _ = std::fs::remove_file(p);
        }
        let LogStartup::Created(log) =
            srv_start_log(&*backend, &cfg, false, &store, (flushed, flushed))
                .await
                .unwrap()
        else {
            panic!("expected a reset log");
        };
        let start = flushed.next_multiple_of(512);
        assert_eq!(log.get_lsn(), start + LOG_BLOCK_HDR_SIZE as Lsn);
        assert_eq!(
            log.last_checkpoint_lsn(),
            start + LOG_BLOCK_HDR_SIZE as Lsn
        );
        drop(log);
        let header = std::fs::read(dir.path().join("ib_logfile0")).unwrap();
        let (cp, _) =
            recv_find_max_checkpoint(&header[..LOG_FILE_HDR_SIZE]).unwrap();
        assert_eq!((cp.no, cp.lsn), (1, start + LOG_BLOCK_HDR_SIZE as Lsn));
        assert_eq!(cp.offset as usize, LOG_FILE_HDR_SIZE + LOG_BLOCK_HDR_SIZE);
        // The next start opens them; nothing to redo.
        let lsn = cp.lsn;
        let (_log, report) = srv_start_log_and_recover(
            &*backend,
            &cfg,
            false,
            &store,
            (lsn, lsn),
        )
        .await
        .unwrap();
        assert!(!report.unwrap().needed_recovery);
    }

    #[tokio::test]
    async fn file_page_store_finds_single_table_tablespaces() {
        let dir = tempfile::tempdir().unwrap();
        let backend = default_backend();
        let mut page0 = vec![0u8; 16384];
        page0[26..34].copy_from_slice(&777u64.to_be_bytes());
        let mut sys = page0.clone();
        sys.resize(4 * 16384, 0);
        std::fs::write(dir.path().join("ibdata1"), &sys).unwrap();
        std::fs::write(dir.path().join("ibdata2"), vec![0u8; 2 * 16384])
            .unwrap();
        std::fs::create_dir(dir.path().join("db")).unwrap();
        let mut ibd = vec![0u8; 4 * 16384];
        ibd[38..42].copy_from_slice(&9u32.to_be_bytes());
        std::fs::write(dir.path().join("db/t.ibd"), &ibd).unwrap();

        let store = FilePageStore::open_dir(
            &*backend,
            dir.path(),
            &["ibdata1", "ibdata2"],
        )
        .await
        .unwrap();
        assert_eq!(store.space_size(0), Some(6));
        assert_eq!(store.space_size(9), Some(4));
        assert!(!store.space_exists(1));
        assert_eq!(store.system_flushed_lsn_range().await.unwrap(), (0, 777));
        // Page 5 is in ibdata2; page 7 is past the end and extends it.
        let mut p = [0u8; 16384];
        p[100] = 5;
        store.write_page(0, 5, &p).await.unwrap();
        p[100] = 7;
        store.write_page(0, 7, &p).await.unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.read_page(0, 5).await.unwrap()[100], 5);
        assert_eq!(store.read_page(0, 7).await.unwrap()[100], 7);
        assert_eq!(store.read_page(0, 6).await.unwrap()[100], 0);
        assert_eq!(store.space_size(0), Some(8));
        assert_eq!(
            std::fs::metadata(dir.path().join("ibdata2")).unwrap().len(),
            4 * 16384
        );
    }
}
