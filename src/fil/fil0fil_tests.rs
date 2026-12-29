#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, ops::Deref, sync::Arc, time::Duration};

    use rstest::{fixture, rstest};

    use crate::{
        buf::buf0checksum::buf_page_check,
        fil::{
            fil0fil::Fil,
            fil0types::{
                FIL_IBD_FILE_INITIAL_SIZE, FIL_PAGE_SPACE_ID, FilHeader,
                FilType,
            },
        },
        fsp::fsp0fsp::{FSP_HEADER_OFFSET, FSP_SPACE_FLAGS, FSP_SPACE_ID},
        innodb::innodb0types::{
            DbErr, IB_FILE_BLOCK_SIZE, PageId, UNIV_PAGE_SIZE,
        },
        os::{
            os0file::{CreateMode, IORequest, OsFile},
            os0io::{FlaggedBackend, OpenFlags, RawBuf},
        },
        tests::{
            test0crash::CrashIo, test0fsync::FsyncCounter,
            test0logged::Logged, test0utils::temp_data_home,
        },
    };

    /// A `Fil` whose data_home is a per-test temporary directory, which is
    /// removed (after the `Fil` is dropped) at the end of the test.
    struct TestFil {
        fil: Arc<Fil>,
        _data_home: tempfile::TempDir,
    }

    impl Deref for TestFil {
        type Target = Fil;

        fn deref(&self) -> &Fil {
            &self.fil
        }
    }

    impl TestFil {
        fn path(&self, name: &str) -> String {
            self._data_home.path().join(name).to_str().unwrap().to_string()
        }

        /// Create a file of `pages` zero pages and return its path.
        fn make_file(&self, name: &str, pages: usize) -> String {
            let path = self.path(name);
            let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
            f.set_size((pages * UNIV_PAGE_SIZE) as u64).unwrap();
            path
        }
    }

    #[fixture]
    fn fil() -> TestFil {
        let (data_home, config) = temp_data_home();
        TestFil {
            fil: Arc::new(Fil::new_with_config(10, config)),
            _data_home: data_home,
        }
    }

    fn page_of(byte: u8) -> Box<[u8; UNIV_PAGE_SIZE]> {
        Box::new([byte; UNIV_PAGE_SIZE])
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn space_create_rejects_duplicate_name_or_id(fil: TestFil) {
        assert!(fil.space_create("test", 10, 0, FilType::FilTablespace));
        assert!(!fil.space_create("test", 10, 0, FilType::FilTablespace));
        assert!(!fil.space_create("test_2", 10, 0, FilType::FilTablespace));
        assert!(fil.space_create("test_2", 11, 0, FilType::FilTablespace));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn space_lookup_by_name_and_id(fil: TestFil) {
        assert!(fil.space_get_by_name("test").is_none());
        assert!(fil.space_get_by_id(20).is_none());
        assert!(fil.space_create("test", 20, 20, FilType::FilTablespace));
        let by_name = fil.space_get_by_name("test").unwrap();
        let by_id = fil.space_get_by_id(20).unwrap();
        assert!(Arc::ptr_eq(&by_name, &by_id));
        assert_eq!(by_id.id, 20);
        assert_eq!(by_id.flags, 20);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn node_create_requires_space(fil: TestFil) {
        assert!(!fil.node_create("test", 100, 20, false));
        assert!(fil.space_create("test", 20, 20, FilType::FilTablespace));
        assert!(fil.node_create("test", 100, 20, false));
        assert_eq!(fil.space_get_file_node_count(20), 1);
        assert_eq!(fil.space_get_size(20).await, 100);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn tablespace_version_increments(fil: TestFil) {
        assert!(fil.space_get_version(0).is_none());
        for space_id in 0..10 {
            assert!(fil.space_create(
                &format!("test_{space_id}"),
                space_id,
                20,
                FilType::FilTablespace,
            ));
            assert_eq!(
                fil.space_get_version(space_id).unwrap(),
                space_id as i64 + 1
            );
        }
        assert!(!fil.tablespace_deleted_or_being_deleted(3, 4));
        assert!(!fil.tablespace_deleted_or_being_deleted(3, -1));
        assert!(fil.tablespace_deleted_or_being_deleted(3, 5));
        assert!(fil.tablespace_deleted_or_being_deleted(99, -1));
        fil.start_delete(3);
        assert!(fil.tablespace_deleted_or_being_deleted(3, 4));
        assert!(!fil.tablespace_deleted_or_being_deleted(4, 5));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    #[case(FilType::FilTablespace, "test", 20)]
    #[case(FilType::FilLog, "log_space", 21)]
    async fn space_get_type(
        fil: TestFil,
        #[case] fil_type: FilType,
        #[case] file_name: &str,
        #[case] space_id: u32,
    ) {
        assert!(fil.space_get_type(space_id).is_none());
        assert!(fil.space_create(file_name, space_id, 20, fil_type));
        assert_eq!(fil.space_get_type(space_id), Some(fil_type));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn io_to_missing_space_is_tablespace_deleted(fil: TestFil) {
        let mut buf = page_of(0);
        let err =
            fil.read_page(PageId { space_id: 0, page_no: 0 }, &mut buf).await;
        assert_eq!(err, Err(DbErr::TablespaceDeleted));
        let err =
            fil.write_page(PageId { space_id: 0, page_no: 0 }, &buf).await;
        assert_eq!(err, Err(DbErr::TablespaceDeleted));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn io_outside_space_bounds_is_an_error(fil: TestFil) {
        let path = fil.make_file("s", 4);
        assert!(fil.space_create(&path, 5, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 4, 5, false));
        let mut buf = page_of(0);
        assert_eq!(
            fil.read_page(PageId { space_id: 5, page_no: 4 }, &mut buf).await,
            Err(DbErr::Error)
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn io_on_missing_file_is_an_error_not_a_panic(fil: TestFil) {
        let path = fil.path("never_created");
        assert!(fil.space_create(&path, 5, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 4, 5, false));
        let mut buf = page_of(0);
        assert_eq!(
            fil.read_page(PageId { space_id: 5, page_no: 0 }, &mut buf).await,
            Err(DbErr::TablespaceDeleted)
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn short_file_read_is_an_io_error(fil: TestFil) {
        // The node claims 4 pages but the file only holds 1.
        let path = fil.make_file("short", 1);
        assert!(fil.space_create(&path, 5, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 4, 5, false));
        let mut buf = page_of(0);
        assert_eq!(
            fil.read_page(PageId { space_id: 5, page_no: 2 }, &mut buf).await,
            Err(DbErr::IoError)
        );
        assert!(
            fil.read_page(PageId { space_id: 5, page_no: 0 }, &mut buf)
                .await
                .is_ok()
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn pages_map_across_multiple_nodes(fil: TestFil) {
        let a = fil.make_file("ibdata1", 3);
        let b = fil.make_file("ibdata2", 2);
        assert!(fil.space_create(&a, 0, 0, FilType::FilTablespace));
        assert!(fil.node_create(&a, 3, 0, false));
        assert!(fil.node_create(&b, 2, 0, false));
        assert_eq!(fil.space_get_size(0).await, 5);

        for page_no in 0..5u32 {
            let p = page_of(page_no as u8 + 1);
            fil.write_page(PageId { space_id: 0, page_no }, &p).await.unwrap();
        }
        // Page 3 is page 0 of the second file.
        let f2 = OsFile::create(&b, CreateMode::OsFileOpen).unwrap();
        let mut raw = vec![0u8; UNIV_PAGE_SIZE];
        f2.read_exact_at(&mut raw, 0).unwrap();
        assert!(raw.iter().all(|&x| x == 4));
        f2.read_exact_at(&mut raw, UNIV_PAGE_SIZE as u64).unwrap();
        assert!(raw.iter().all(|&x| x == 5));

        for page_no in 0..5u32 {
            let mut p = page_of(0);
            fil.read_page(PageId { space_id: 0, page_no }, &mut p)
                .await
                .unwrap();
            assert!(p.iter().all(|&x| x == page_no as u8 + 1));
        }
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn sub_page_io_with_byte_offset(fil: TestFil) {
        let path = fil.make_file("log", 2);
        assert!(fil.space_create(&path, 9, 0, FilType::FilLog));
        assert!(fil.node_create(&path, 2, 9, false));
        let mut block = [7u8; IB_FILE_BLOCK_SIZE];
        fil.io(
            IORequest::AsyncLogWrite,
            false,
            9,
            1,
            1024,
            &mut block,
            IB_FILE_BLOCK_SIZE,
        )
        .await
        .unwrap();
        let mut page = page_of(0);
        fil.read_page(PageId { space_id: 9, page_no: 1 }, &mut page)
            .await
            .unwrap();
        assert!(page[..1024].iter().all(|&x| x == 0));
        assert!(page[1024..1536].iter().all(|&x| x == 7));
        assert!(page[1536..].iter().all(|&x| x == 0));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn flush_tracks_unflushed_spaces(fil: TestFil) {
        let path = fil.make_file("f", 2);
        assert!(fil.space_create(&path, 20, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 2, 20, false));
        assert_eq!(fil.unflushed_space_list_len(), 0);

        fil.write_page(PageId { space_id: 20, page_no: 1 }, &page_of(1))
            .await
            .unwrap();
        assert_eq!(fil.unflushed_space_list_len(), 1);

        fil.flush(20).await.unwrap();
        assert_eq!(fil.unflushed_space_list_len(), 0);

        fil.write_page(PageId { space_id: 20, page_no: 0 }, &page_of(1))
            .await
            .unwrap();
        fil.flush_file_spaces(FilType::FilTablespace).await.unwrap();
        assert_eq!(fil.unflushed_space_list_len(), 0);

        // Flushing a space that does not exist is not an error.
        fil.flush(12345).await.unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn space_free_unregisters(fil: TestFil) {
        let path = fil.make_file("f", 2);
        assert!(fil.space_create(&path, 20, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 2, 20, false));
        fil.write_page(PageId { space_id: 20, page_no: 0 }, &page_of(1))
            .await
            .unwrap();
        assert!(fil.space_free(20));
        assert!(!fil.space_free(20));
        assert!(fil.space_get_by_name(&path).is_none());
        assert_eq!(fil.unflushed_space_list_len(), 0);
        let mut buf = page_of(0);
        assert_eq!(
            fil.read_page(PageId { space_id: 20, page_no: 0 }, &mut buf).await,
            Err(DbErr::TablespaceDeleted)
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn single_table_space_page0_matches_reference_layout(fil: TestFil) {
        let id = fil
            .create_new_single_table_space(
                20,
                "t1",
                0,
                FIL_IBD_FILE_INITIAL_SIZE,
            )
            .await
            .unwrap();
        assert_eq!(id, 20);
        assert!(fil.space_get_file_node_count(id) > 0);
        assert_eq!(fil.space_get_size(id).await, FIL_IBD_FILE_INITIAL_SIZE);

        let path = fil.make_ibd_filename("t1");
        let f = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
        assert_eq!(
            f.size().unwrap(),
            (FIL_IBD_FILE_INITIAL_SIZE * UNIV_PAGE_SIZE) as u64
        );

        let mut page = page_of(0xAA);
        fil.read_page(PageId { space_id: id, page_no: 0 }, &mut page)
            .await
            .unwrap();
        // Space id big-endian at FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID (34).
        assert_eq!(
            &page[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4],
            &[0, 0, 0, 20]
        );
        // FSP_SPACE_ID and FSP_SPACE_FLAGS in the space header.
        let sid = FSP_HEADER_OFFSET + FSP_SPACE_ID;
        assert_eq!(&page[sid..sid + 4], &[0, 0, 0, 20]);
        let flg = FSP_HEADER_OFFSET + FSP_SPACE_FLAGS;
        assert_eq!(&page[flg..flg + 4], &[0, 0, 0, 0]);
        // LSN 0 and a valid 1.0.6 checksum pair.
        assert!(page[16..24].iter().all(|&b| b == 0));
        assert_eq!(buf_page_check(&page, true), Ok(()));
        assert_ne!(&page[0..4], &[0, 0, 0, 0]);

        // Creating the same table again fails cleanly.
        assert!(
            fil.create_new_single_table_space(21, "t1", 0, 4).await.is_err()
        );
    }

    /// `FSP_SPACE_FLAGS` of a compact table with `zip_size` pages.
    fn zflags(zip_size: usize) -> usize {
        (((zip_size / 512).trailing_zeros() << 1) | 1) as usize
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn compressed_single_table_space_create_io_and_reopen(
        fil: TestFil,
        #[values(1024, 2048, 4096, 8192, 16384)] zip_size: usize,
    ) {
        use crate::{
            buf::buf0zip::buf_page_is_corrupted_zip,
            fil::fil0fil::fil_initial_page0,
            page::page0zip::page_zip_calc_checksum,
        };
        let flags = zflags(zip_size);
        let id = fil
            .create_new_single_table_space(
                30,
                "zt",
                flags,
                FIL_IBD_FILE_INITIAL_SIZE,
            )
            .await
            .unwrap();
        assert_eq!(fil.space_zip_size(id), Some(zip_size));
        assert_eq!(fil.space_get_size(id).await, FIL_IBD_FILE_INITIAL_SIZE);
        // The file is FIL_IBD_FILE_INITIAL_SIZE * UNIV_PAGE_SIZE bytes, as
        // in 1.0.6, whatever the page size.
        let path = fil.make_ibd_filename("zt");
        let f = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
        assert_eq!(
            f.size().unwrap(),
            (FIL_IBD_FILE_INITIAL_SIZE * UNIV_PAGE_SIZE) as u64
        );
        // Page 0 is a zip_size image with the compressed-page checksum.
        let page = fil.read(id, 0, 0, zip_size).await.unwrap();
        assert_eq!(page, fil_initial_page0(id, flags as u32, zip_size));
        assert!(!buf_page_is_corrupted_zip(&page, true));
        assert_eq!(
            u32::from_be_bytes(page[0..4].try_into().unwrap()),
            page_zip_calc_checksum(&page)
        );
        assert_eq!(
            &page[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4],
            &[0, 0, 0, 30]
        );
        let flg = FSP_HEADER_OFFSET + FSP_SPACE_FLAGS;
        assert_eq!(&page[flg..flg + 4], &(flags as u32).to_be_bytes());
        // Pages are zip_size bytes at page_no * zip_size.
        let a = vec![0xA1u8; zip_size];
        let b = vec![0xB2u8; zip_size];
        fil.write(id, 2, 0, &a).await.unwrap();
        fil.write(id, 3, 0, &b).await.unwrap();
        assert_eq!(fil.read(id, 2, 0, zip_size).await.unwrap(), a);
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(&raw[2 * zip_size..3 * zip_size], &a[..]);
        assert_eq!(&raw[3 * zip_size..4 * zip_size], &b[..]);
        // A read past the end of the space fails.
        assert!(
            fil.read(id, FIL_IBD_FILE_INITIAL_SIZE as u32, 0, zip_size)
                .await
                .is_err()
        );
        // Extension counts compressed pages.
        assert!(fil.extend_space_to_desired_size(0, id, 200).await);
        assert_eq!(fil.space_get_size(id).await, 200);
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, (200 * zip_size).max(4 * UNIV_PAGE_SIZE) as u64);
        // Reopen: the size is the file's bytes in compressed pages.
        assert!(fil.space_free(id));
        assert!(fil.open_single_table_tablespace(id, "zt").await.unwrap());
        assert_eq!(fil.space_zip_size(id), Some(zip_size));
        assert_eq!(fil.space_get_size(id).await as u64, len / zip_size as u64);
        assert_eq!(fil.read(id, 3, 0, zip_size).await.unwrap(), b);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_space_flags_are_refused(fil: TestFil) {
        // A size code past 16 KiB.
        assert!(
            fil.create_new_single_table_space(31, "bad", 6 << 1 | 1, 4)
                .await
                .is_err()
        );
        // The system tablespace is never compressed.
        assert!(!fil.space_create(
            "sys",
            0,
            zflags(1024),
            FilType::FilTablespace
        ));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn single_table_space_with_id_zero_gets_assigned_id(fil: TestFil) {
        assert!(fil.space_create("sys", 0, 0, FilType::FilTablespace));
        let id =
            fil.create_new_single_table_space(0, "t2", 0, 4).await.unwrap();
        assert_ne!(id, 0);
        assert_eq!(fil.space_get_type(id), Some(FilType::FilTablespace));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    #[case("test_file", "test_file.ibd")]
    #[case("another_test", "another_test.ibd")]
    async fn make_ibd_filename(
        fil: TestFil,
        #[case] file_name: &str,
        #[case] expected: &str,
    ) {
        let data_home = format!("{}/", fil._data_home.path().display());
        assert_eq!(
            fil.make_ibd_filename(file_name),
            format!("{data_home}{expected}")
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn extend_space_grows_last_file(fil: TestFil) {
        let id = fil
            .create_new_single_table_space(
                20,
                "ext",
                0,
                FIL_IBD_FILE_INITIAL_SIZE,
            )
            .await
            .unwrap();
        assert!(fil.extend_space_to_desired_size(0, id, 10).await);
        assert_eq!(fil.space_get_size(id).await, 10);
        let f = OsFile::create(
            fil.make_ibd_filename("ext"),
            CreateMode::OsFileOpen,
        )
        .unwrap();
        assert_eq!(f.size().unwrap(), (UNIV_PAGE_SIZE * 10) as u64);
        // The new pages are addressable.
        fil.write_page(PageId { space_id: id, page_no: 9 }, &page_of(3))
            .await
            .unwrap();
        // Shrinking is a no-op.
        assert!(fil.extend_space_to_desired_size(0, id, 5).await);
        assert_eq!(fil.space_get_size(id).await, 10);
        assert!(!fil.extend_space_to_desired_size(0, 999, 5).await);
    }

    /// Only a space that isn't there is `TablespaceDeleted`.
    #[rstest]
    #[tokio::test]
    async fn dropped_and_failed_are_different(fil: TestFil) {
        let gone = Some(DbErr::TablespaceDeleted);
        assert_eq!(fil.acquire(20).await.err(), gone);
        assert!(fil.loaded(20).is_none());
        // Of unknown size, so the file has to be opened. A directory can't.
        let path = fil.make_ibd_filename("t");
        assert!(fil.space_create(&path, 20, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 0, 20, false));
        assert_eq!(fil.acquire(20).await.err(), gone);
        std::fs::create_dir(&path).unwrap();
        assert_eq!(fil.acquire(20).await.err(), Some(DbErr::IoError));
        let r = fil.open_single_table_tablespace(21, "t").await;
        assert_eq!(r, Err(DbErr::IoError));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, vec![0; 3 * UNIV_PAGE_SIZE]).unwrap();
        assert_eq!(fil.acquire(20).await.unwrap().size_in_pages(), 3);
    }

    /// Pages that are added ahead can be used, but only the ordinary extension
    /// counts them. It finds them there, also after a rename.
    #[tokio::test]
    async fn a_file_grows_ahead() {
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        let id =
            fil.create_new_single_table_space(20, "ext", 0, 4).await.unwrap();
        let sizes = async || {
            (fil.space_size_in_use(id).await, fil.space_get_size(id).await)
        };
        let before = io.data_fsyncs();
        assert!(fil.grow_ahead(id, 20).await);
        assert!(fil.grow_ahead(id, 10).await);
        assert_eq!(sizes().await, (4, 20));
        let page = [3; UNIV_PAGE_SIZE];
        fil.write_page(PageId { space_id: id, page_no: 19 }, &page)
            .await
            .unwrap();
        assert!(fil.extend_space_to_desired_size(0, id, 10).await);
        assert_eq!(sizes().await, (10, 20));
        fil.rename_tablespace(id, "new").await.unwrap();
        // It doesn't get less.
        assert!(fil.extend_space_to_desired_size(0, id, 5).await);
        assert_eq!(sizes().await, (10, 20));
        assert!(fil.extend_space_to_desired_size(0, id, 20).await);
        assert_eq!(sizes().await, (20, 20));
        // One for the pages and one before the rename.
        assert_eq!(io.data_fsyncs(), before + 2);
        assert!(fil.grow_ahead(id, 30).await);
        assert!(fil.extend_space_to_desired_size(0, id, 40).await);
        assert_eq!(sizes().await, (40, 40));
        io.fail(Some("set_len"));
        assert!(!fil.grow_ahead(id, 50).await);
        assert_eq!(sizes().await, (40, 40));
    }

    /// Two tasks extend a file at the same time. The one that wants less
    /// doesn't cut it, whichever of them comes first.
    #[rstest]
    #[tokio::test]
    async fn a_late_extension_does_not_cut(
        #[values(true, false)] less_first: bool,
    ) {
        let (_data_home, config) = temp_data_home();
        let io = CrashIo::new();
        let fil = Fil::with_backend(10, config, io.backend());
        let id =
            fil.create_new_single_table_space(20, "ext", 0, 4).await.unwrap();
        // Opens the file.
        assert!(fil.grow_ahead(id, 5).await);
        io.suspend();
        let more = fil.grow_ahead(id, 30);
        let less = fil.extend_space_to_desired_size(0, id, 20);
        let ok = match less_first {
            true => tokio::join!(less, more),
            false => tokio::join!(more, less),
        };
        assert_eq!(ok, (true, true));
        let len = std::fs::metadata(fil.make_ibd_filename("ext"));
        assert_eq!(len.unwrap().len(), 30 * UNIV_PAGE_SIZE as u64);
        assert_eq!(fil.space_get_size(id).await, 30);
        assert_eq!(fil.space_size_in_use(id).await, 20);
    }

    /// The new size is durable before anyone sees it: a log record with it
    /// may be flushed at any time.
    #[tokio::test]
    async fn extended_file_is_fsynced() {
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        let id =
            fil.create_new_single_table_space(20, "ext", 0, 4).await.unwrap();
        let before = io.data_fsyncs();
        assert!(fil.extend_space_to_desired_size(0, id, 10).await);
        assert_eq!(io.data_fsyncs(), before + 1);
        assert!(fil.extend_space_to_desired_size(0, id, 10).await);
        assert_eq!(io.data_fsyncs(), before + 1);
    }

    /// The name of a file, and that it is gone, is durable at once.
    #[tokio::test]
    async fn directories_are_fsynced() {
        let (data_home, config) = temp_data_home();
        let home = data_home.path();
        let db = &*home.join("db");
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        // Also a directory that exists: whoever created it may have died.
        for _ in 0..2 {
            assert!(fil.mkdir("db").await);
            assert_eq!(io.dir_syncs(), [home]);
        }
        let id = fil.create_new_single_table_space(20, "db/a", 0, 4).await;
        assert_eq!(io.dir_syncs(), [db]);
        let id = id.unwrap();
        let old = fil.rename_tablespace(id, "db/b").await;
        assert_eq!(
            (old.as_deref(), io.dir_syncs()),
            (Some("db/a"), vec![db.into()])
        );
        // It has the name already.
        fil.rename_tablespace(id, "db/b").await.unwrap();
        assert!(io.dir_syncs().is_empty());
        fil.rename_tablespace(id, "c").await.unwrap();
        assert_eq!(io.dir_syncs(), [home, db]);
        fil.delete_tablespace(id).await.unwrap();
        assert_eq!(io.dir_syncs(), [home]);
    }

    /// The fsync of a directory fails after a rename from `o` to `n`. The file
    /// has its new name, and the fsync is repeated before another directory is
    /// synced. Until it succeeds, nothing is renamed or created.
    #[rstest]
    #[tokio::test]
    async fn a_failed_fsync_of_a_directory_is_repeated(
        #[values("sync_dir /n", "sync_dir /o")] fails: &'static str,
    ) {
        let (data_home, config) = temp_data_home();
        let dir = |name: &str| data_home.path().join(name);
        let (n, o, p) = (&*dir("n"), &*dir("o"), &*dir("p"));
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        for db in ["n", "o", "p"] {
            assert!(fil.mkdir(db).await);
        }
        let create = async |id, name| {
            fil.create_new_single_table_space(id, name, 0, 4).await
        };
        create(20, "o/a").await.unwrap();
        create(21, "o/b").await.unwrap();
        io.dir_syncs();
        io.fail(Some(fails));
        let old = fil.rename_tablespace(20, "n/a").await;
        assert_eq!(old.as_deref(), Some("o/a"));
        assert!(n.join("a.ibd").exists());
        let (done, left) = match fails {
            "sync_dir /n" => (vec![], vec![n, o]),
            _ => (vec![n], vec![o]),
        };
        assert_eq!(io.dir_syncs(), done);
        // It fails again, and is not forgotten.
        for _ in 0..2 {
            create(22, "p/c").await.unwrap_err();
            assert_eq!(fil.rename_tablespace(21, "p/b").await, None);
            assert!(!fil.mkdir("q").await);
            fil.sync_names().await.unwrap_err();
        }
        assert!(!dir("q").exists() && o.join("b.ibd").exists());
        assert_eq!(std::fs::read_dir(p).unwrap().count(), 0);
        assert!(io.dir_syncs().is_empty());
        io.fail(None);
        create(22, "p/c").await.unwrap();
        assert_eq!(io.dir_syncs(), [left, vec![p]].concat());
        assert!(fil.rename_tablespace(21, "p/b").await.is_some());
        assert_eq!(io.dir_syncs(), [p, o]);
    }

    /// The same, and then the directory is deleted. That blocks nothing.
    #[tokio::test]
    async fn a_deleted_directory_needs_no_fsync() {
        let (data_home, config) = temp_data_home();
        let home = data_home.path();
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        for db in ["n", "o"] {
            assert!(fil.mkdir(db).await);
        }
        let created = fil.create_new_single_table_space(20, "o/a", 0, 4);
        created.await.unwrap();
        io.fail(Some("sync_dir /n"));
        fil.rename_tablespace(20, "n/a").await.unwrap();
        fil.delete_tablespace(20).await.unwrap();
        io.fail(None);
        io.dir_syncs();
        assert!(fil.rmdir("n").await);
        assert_eq!(io.dir_syncs(), [home.join("o"), home.into()]);
        fil.create_new_single_table_space(21, "o/b", 0, 4).await.unwrap();
        assert_eq!(io.dir_syncs(), [home.join("o")]);
    }

    /// What changes a data file first makes the mark durable that the engine
    /// runs without a log. If it can't, it changes nothing.
    #[rstest]
    #[tokio::test]
    async fn the_first_change_writes_the_mark(
        #[values("write", "raw", "create", "extend", "delete", "rename")]
        what: &str,
    ) {
        let (_data_home, config) = temp_data_home();
        let home = _data_home.path();
        std::fs::create_dir(home.join("db")).unwrap();
        let sys = home.join("ibdata1");
        std::fs::write(&sys, vec![0; 4 * UNIV_PAGE_SIZE]).unwrap();
        let io = CrashIo::new();
        let fil = Fil::with_backend(10, config, io.backend());
        let name = sys.to_str().unwrap();
        assert!(fil.space_create(name, 0, 0, FilType::FilTablespace));
        assert!(fil.node_create(name, 4, 0, false));
        fil.create_new_single_table_space(20, "db/a", 0, 4).await.unwrap();
        let page = [7; UNIV_PAGE_SIZE];
        let change = async || match what {
            "write" => fil.write(20, 1, 0, &page).await.is_ok(),
            "raw" => {
                let mut page = page;
                let buf = RawBuf::from_slice(&mut page);
                // SAFETY: `page` lives longer than the write.
                unsafe { fil.write_raw(20, 1, 0, buf) }.await.is_ok()
            }
            "create" => {
                let r = fil.create_new_single_table_space(21, "db/b", 0, 4);
                r.await.is_ok()
            }
            "extend" => fil.extend_space_to_desired_size(4, 20, 8).await,
            "delete" => fil.delete_tablespace(20).await.is_some(),
            _ => fil.rename_tablespace(20, "db/c").await.is_some(),
        };
        let files = || {
            let all = std::fs::read_dir(home.join("db")).unwrap();
            all.map(|f| f.unwrap().path())
                .map(|p| (p.clone(), std::fs::read(p).unwrap()))
                .collect::<BTreeMap<_, _>>()
        };
        let mark = || {
            let page = std::fs::read(&sys).unwrap();
            FilHeader::of(&page[..UNIV_PAGE_SIZE]).file_flush_lsn.get()
        };
        let before = files();
        fil.mark_first_change(1).await;
        io.fail_read(0);
        assert!(!change().await);
        assert_eq!(mark(), 0);
        assert!(files() == before);
        assert!(change().await);
        assert_eq!(mark(), 1);
        assert!(files() != before);
        // It is written once. A shutdown writes an LSN over it.
        fil.write_flushed_lsn(0, 5000).await.unwrap();
        fil.write(0, 1, 0, &page).await.unwrap();
        assert_eq!(mark(), 5000);
    }

    /// If the size of a file can't be read or changed, an extension changes
    /// nothing. The file is longer than its space, and must not get shorter.
    #[rstest]
    #[tokio::test]
    async fn a_failed_extension_changes_nothing(
        #[values(("size", 10), ("set_len", 30))] (call, pages): (
            &'static str,
            usize,
        ),
    ) {
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Fil::with_backend(10, config, io.backend());
        let id =
            fil.create_new_single_table_space(20, "ext", 0, 4).await.unwrap();
        let path = fil.make_ibd_filename("ext");
        let len = || std::fs::metadata(&path).unwrap().len();
        let long = 20 * UNIV_PAGE_SIZE as u64;
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_len(long).unwrap();
        // Opens the file, which asks for its size too.
        assert!(fil.extend_space_to_desired_size(0, id, 5).await);
        io.fail(Some(call));
        assert!(!fil.extend_space_to_desired_size(0, id, pages).await);
        assert_eq!((len(), fil.space_get_size(id).await), (long, 5));
        io.fail(None);
        assert!(fil.extend_space_to_desired_size(0, id, pages).await);
        let now = long.max((pages * UNIV_PAGE_SIZE) as u64);
        assert_eq!((len(), fil.space_get_size(id).await), (now, pages));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_io_on_one_space(fil: TestFil) {
        let path = fil.make_file("conc", 32);
        assert!(fil.space_create(&path, 3, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 32, 3, false));
        let handles: Vec<_> = (0..8u32)
            .map(|t| {
                let fil = fil.fil.clone();
                tokio::spawn(async move {
                    for round in 0..20u32 {
                        let page_no = t * 4 + round % 4;
                        let id = PageId { space_id: 3, page_no };
                        let p = page_of(page_no as u8);
                        fil.write_page(id, &p).await.unwrap();
                        let mut r = page_of(0xFF);
                        fil.read_page(id, &mut r).await.unwrap();
                        assert!(r.iter().all(|&b| b == page_no as u8));
                    }
                    fil.flush(3).await.unwrap();
                })
            })
            .collect();
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(fil.unflushed_space_list_len(), 0);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_read_leaves_buffer_untouched(fil: TestFil) {
        let path = fil.make_file("cancel", 4);
        assert!(fil.space_create(&path, 3, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 4, 3, false));
        fil.write_page(PageId { space_id: 3, page_no: 1 }, &page_of(9))
            .await
            .unwrap();

        // Poll once, then drop the future at its await point. Either the
        // read finished within that poll (buffer fully updated) or it was
        // cancelled (buffer untouched); a partial update is never visible.
        for _ in 0..50 {
            let mut buf = page_of(0x55);
            let done = {
                let fut = fil
                    .read_page(PageId { space_id: 3, page_no: 1 }, &mut buf);
                tokio::time::timeout(std::time::Duration::ZERO, fut).await
            };
            match done {
                Ok(r) => {
                    r.unwrap();
                    assert!(buf.iter().all(|&b| b == 9));
                }
                Err(_) => assert!(buf.iter().all(|&b| b == 0x55)),
            }
        }
        let mut buf = page_of(0);

        // A cancelled write may or may not land, but the space is usable
        // and a later flush leaves nothing unflushed.
        {
            let p = page_of(7);
            let fut = fil.write_page(PageId { space_id: 3, page_no: 2 }, &p);
            let _ = tokio::time::timeout(std::time::Duration::ZERO, fut).await;
        }
        fil.flush(3).await.unwrap();
        assert_eq!(fil.unflushed_space_list_len(), 0);
        fil.read_page(PageId { space_id: 3, page_no: 1 }, &mut buf)
            .await
            .unwrap();
        assert!(buf.iter().all(|&b| b == 9));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn raw_io_reads_and_writes_caller_memory(fil: TestFil) {
        use crate::os::os0io::RawBuf;
        let path = fil.make_file("raw", 4);
        assert!(fil.space_create(&path, 4, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 4, 4, false));

        // A contiguous "region" of frames, as a vmcache-style pool has.
        let mut region = vec![0u8; 4 * UNIV_PAGE_SIZE];
        for (i, frame) in region.chunks_mut(UNIV_PAGE_SIZE).enumerate() {
            frame.fill(i as u8 + 1);
        }
        for page_no in 0..4u32 {
            let frame = &mut region[page_no as usize * UNIV_PAGE_SIZE..]
                [..UNIV_PAGE_SIZE];
            // SAFETY: `frame` is valid and not otherwise used until the
            // future completes.
            unsafe { fil.write_raw(4, page_no, 0, RawBuf::from_slice(frame)) }
                .await
                .unwrap();
        }
        region.fill(0);
        // Read pages 3..0 back into frames 0..3 of the region.
        for i in 0..4usize {
            let frame = &mut region[i * UNIV_PAGE_SIZE..][..UNIV_PAGE_SIZE];
            // SAFETY: as above.
            unsafe {
                fil.read_raw(
                    4,
                    3 - i as u32,
                    0,
                    RawBuf::from_slice(frame),
                    true,
                )
            }
            .await
            .unwrap();
        }
        for (i, frame) in region.chunks(UNIV_PAGE_SIZE).enumerate() {
            assert!(frame.iter().all(|&b| b == 4 - i as u8), "frame {i}");
        }

        // Sub-page raw I/O and errors are reported like the owned API.
        let mut small = [0u8; IB_FILE_BLOCK_SIZE];
        // SAFETY: as above.
        unsafe {
            fil.read_raw(4, 2, 512, RawBuf::from_slice(&mut small), true)
        }
        .await
        .unwrap();
        assert!(small.iter().all(|&b| b == 3));
        let mut frame = page_of(0);
        // SAFETY: as above.
        let r = unsafe {
            fil.read_raw(4, 9, 0, RawBuf::from_slice(&mut frame[..]), true)
        }
        .await;
        assert_eq!(r, Err(DbErr::Error));
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn dropped_raw_read_never_touches_memory_afterwards(fil: TestFil) {
        use crate::os::os0io::RawBuf;
        let path = fil.make_file("rawcancel", 2);
        assert!(fil.space_create(&path, 5, 0, FilType::FilTablespace));
        assert!(fil.node_create(&path, 2, 5, false));
        fil.write_page(PageId { space_id: 5, page_no: 1 }, &page_of(9))
            .await
            .unwrap();
        for _ in 0..50 {
            let mut frame = page_of(0x55);
            {
                // SAFETY: `frame` is not used until the future is gone, and
                // dropping the future waits for the in-flight read.
                let fut = unsafe {
                    fil.read_raw(
                        5,
                        1,
                        0,
                        RawBuf::from_slice(&mut frame[..]),
                        true,
                    )
                };
                let _ =
                    tokio::time::timeout(std::time::Duration::ZERO, fut).await;
            }
            // The future is gone: the backend must no longer write here.
            frame.fill(0xAA);
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            assert!(frame.iter().all(|&b| b == 0xAA));
        }
    }

    /// Drives `fut` on this thread without a runtime (the backend then
    /// runs its I/O inline).
    fn block_on_thread<F: std::future::Future>(fut: F) -> F::Output {
        use std::{
            sync::Arc,
            task::{Context, Poll, Wake, Waker},
            thread::{self, Thread},
        };
        struct ThreadWaker(Thread);
        impl Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let mut fut = std::pin::pin!(fut);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
            thread::park();
        }
    }

    #[test]
    fn raw_io_works_without_a_runtime() {
        use crate::os::os0io::RawBuf;
        let (data_home, config) = temp_data_home();
        let fil = Fil::new_with_config(10, config);
        let id = block_on_thread(
            fil.create_new_single_table_space(8, "rawlb", 0, 4),
        )
        .unwrap();
        let mut p = page_of(0);
        // SAFETY: `p` is valid and unused until the call returns.
        block_on_thread(unsafe {
            fil.read_raw(id, 0, 0, RawBuf::from_slice(&mut p[..]), true)
        })
        .unwrap();
        assert_eq!(
            &p[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4],
            &[0, 0, 0, 8]
        );
        assert!(buf_page_check(&p, true).is_ok());
        drop(data_home);
    }

    #[test]
    fn async_api_works_without_a_runtime() {
        let (data_home, config) = temp_data_home();
        let fil = Fil::new_with_config(10, config);
        let id =
            block_on_thread(fil.create_new_single_table_space(7, "lb", 0, 4))
                .unwrap();
        let mut p = page_of(0);
        block_on_thread(
            fil.read_page(PageId { space_id: id, page_no: 0 }, &mut p),
        )
        .unwrap();
        assert_eq!(
            &p[FIL_PAGE_SPACE_ID..FIL_PAGE_SPACE_ID + 4],
            &[0, 0, 0, 7]
        );
        drop(data_home);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn open_files_are_limited_by_closing_the_lru_file(fil: TestFil) {
        // max_n_open is 10; the system tablespace stays open.
        let sys = fil.make_file("ibdata1", 8);
        assert!(fil.space_create(&sys, 0, 0, FilType::FilTablespace));
        assert!(fil.node_create(&sys, 8, 0, false));
        fil.read_page(PageId { space_id: 0, page_no: 0 }, &mut page_of(0))
            .await
            .unwrap();
        let mut ids = Vec::new();
        for i in 0..30u32 {
            let id = fil
                .create_new_single_table_space(100 + i, &format!("t{i}"), 0, 4)
                .await
                .unwrap();
            ids.push(id);
        }
        // Writes, fsyncs and reads through every space, twice over.
        for round in 0..2u8 {
            for &id in &ids {
                let p = page_of(round + 1);
                fil.write_page(PageId { space_id: id, page_no: 3 }, &p)
                    .await
                    .unwrap();
                fil.flush(id).await.unwrap();
                assert!(fil.n_open() <= 10, "{} open", fil.n_open());
            }
            for &id in &ids {
                let mut p = page_of(0);
                fil.read_page(PageId { space_id: id, page_no: 3 }, &mut p)
                    .await
                    .unwrap();
                assert_eq!(p[100], round + 1);
                assert!(fil.n_open() <= 10, "{} open", fil.n_open());
            }
        }
        // The system tablespace was never closed.
        assert!(fil.space_get_by_id(0).unwrap().nodes().nodes[0].is_open());
        // Unflushed writes keep a file open until a flush: the limit is
        // then exceeded only after the flush failed to help, never by
        // closing a modified file.
        for &id in &ids[..12] {
            fil.write_page(PageId { space_id: id, page_no: 2 }, &page_of(9))
                .await
                .unwrap();
        }
        for &id in &ids[..12] {
            let mut p = page_of(0);
            fil.read_page(PageId { space_id: id, page_no: 2 }, &mut p)
                .await
                .unwrap();
            assert_eq!(p[0], 9);
        }
        assert!(fil.n_open() <= 10, "{} open", fil.n_open());
    }

    /// The runtime ends during an fsync. If that one had an error, nobody has
    /// learned of it, and on Linux the next fsync would succeed. So it counts
    /// as failed (log A14).
    #[test]
    fn the_runtime_ends_in_an_fsync() {
        let new_rt = || tokio::runtime::Runtime::new().unwrap();
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Arc::new(Fil::with_backend(10, config, io.backend()));
        let first = new_rt();
        let page = PageId { space_id: 20, page_no: 3 };
        first.block_on(async {
            let new = fil.create_new_single_table_space(20, "a", 0, 4);
            new.await.unwrap();
            fil.write_page(page, &page_of(1)).await.unwrap();
            io.hold(Some("fsync"));
            let other = fil.clone();
            tokio::spawn(async move { other.flush(20).await });
            while io.n_held() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        // The call that is held never goes on.
        first.shutdown_timeout(Duration::from_secs(60));
        io.hold(None);
        new_rt().block_on(async {
            assert_eq!(fil.flush(20).await, Err(DbErr::IoError));
            let r = fil.write_page(page, &page_of(2)).await;
            assert_eq!(r, Err(DbErr::IoError));
        });
    }

    /// I/O that the end of the runtime prevents is no error for the user.
    #[test]
    fn the_end_of_the_runtime_is_not_logged() {
        let (_data_home, config) = temp_data_home();
        // Without `sync`, another thread can still do the write.
        let sync = OpenFlags { sync: true, nocache: false };
        let backend =
            FlaggedBackend::wrap(FsyncCounter::default().backend(), sync);
        let fil = Fil::with_backend(10, config, backend);
        let page = PageId { space_id: 20, page_no: 3 };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let new = fil.create_new_single_table_space(20, "a", 0, 4);
            new.await.unwrap();
            fil.write_page(page, &page_of(1)).await.unwrap();
        });
        let ended = rt.handle().clone();
        rt.shutdown_timeout(Duration::from_secs(60));
        let mut r = None;
        let log = Logged::of(tracing::Level::ERROR, || {
            r = Some(ended.block_on(async {
                let read = fil.read(20, 3, 0, UNIV_PAGE_SIZE).await;
                (read, fil.write_page(page, &page_of(2)).await)
            }));
        });
        assert_eq!(r, Some((Err(DbErr::IoError), Err(DbErr::IoError))));
        assert_eq!(log, "");
    }

    /// Many tasks need more files than may be open, and all open ones have
    /// writes that are not synced (log D6). None waits for ever. If the fsync
    /// fails that lets files be closed, no later fsync succeeds.
    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn many_tasks_need_files_beyond_the_limit(
        #[values(false, true)] fsync_fails: bool,
    ) {
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Arc::new(Fil::with_backend(10, config, io.backend()));
        let mut ids = Vec::new();
        for i in 0..40 {
            let name = format!("t{i}");
            let id = fil.create_new_single_table_space(100 + i, &name, 0, 4);
            ids.push(id.await.unwrap());
        }
        let write = async |id| {
            let page = PageId { space_id: id, page_no: 3 };
            fil.write_page(page, &page_of(id as u8)).await
        };
        for id in &ids[..10] {
            write(*id).await.unwrap();
        }
        if fsync_fails {
            io.fail(Some("fsync"));
        }
        let mut tasks = tokio::task::JoinSet::new();
        for id in ids.clone() {
            let fil = fil.clone();
            tasks.spawn(async move {
                let page = PageId { space_id: id, page_no: 3 };
                for _ in 0..3 {
                    // Nothing is written any more after a failed fsync.
                    let r = fil.write_page(page, &page_of(id as u8)).await;
                    assert!(r.is_ok() || fsync_fails);
                    fil.read_page(page, &mut page_of(0)).await.unwrap();
                }
            });
        }
        let end = Duration::from_secs(60);
        let all = tokio::time::timeout(end, tasks.join_all()).await;
        all.expect("a task waits for ever");
        io.fail(None);
        for id in ids {
            assert_eq!(fil.flush(id).await.is_err(), fsync_fails);
            let mut page = page_of(0);
            let at = PageId { space_id: id, page_no: 3 };
            fil.read_page(at, &mut page).await.unwrap();
            assert!(fsync_fails || page[0] == id as u8);
        }
    }

    /// The pages of one batch are written at the same time, each to another
    /// closed file. That doesn't open them all at once (log D6).
    #[tokio::test]
    async fn a_batch_of_writes_keeps_the_limit() {
        let (_data_home, config) = temp_data_home();
        let fil = Arc::new(Fil::with_backend(
            10,
            config,
            FsyncCounter::default().backend(),
        ));
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..40 {
            let name = format!("t{i}");
            let id = fil.create_new_single_table_space(100 + i, &name, 0, 4);
            let page = PageId { space_id: id.await.unwrap(), page_no: 3 };
            let fil = fil.clone();
            // They run in this thread, and so only from the first wait below.
            tasks
                .spawn(async move { fil.write_page(page, &page_of(1)).await });
        }
        for r in tasks.join_all().await {
            r.unwrap();
        }
        assert!(fil.n_open() <= 10, "{} open", fil.n_open());
    }

    /// Two tasks need the same closed file (log D5). One opens it, the other
    /// waits for that, and they go on with one handle, which counts once.
    #[tokio::test]
    async fn two_tasks_open_the_same_file() {
        let (_data_home, config) = temp_data_home();
        let io = FsyncCounter::default();
        let fil = Arc::new(Fil::with_backend(10, config, io.backend()));
        let new = fil.create_new_single_table_space(20, "a", 0, 4);
        new.await.unwrap();
        assert_eq!(fil.n_open(), 0);
        io.hold(Some("open"));
        let mut tasks = tokio::task::JoinSet::new();
        for page_no in 0..2 {
            let fil = fil.clone();
            tasks.spawn(async move {
                let page = PageId { space_id: 20, page_no };
                fil.read_page(page, &mut page_of(0)).await.unwrap();
            });
        }
        while io.n_held() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(io.n_held(), 1, "both open it");
        io.hold(None);
        tasks.join_all().await;
        assert_eq!(fil.n_open(), 1);
        assert!(fil.try_to_close_file_in_lru());
        assert_eq!(fil.n_open(), 0);
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_with_io_in_flight_is_not_closed(fil: TestFil) {
        let a =
            fil.create_new_single_table_space(50, "a", 0, 4).await.unwrap();
        fil.read_page(PageId { space_id: a, page_no: 0 }, &mut page_of(0))
            .await
            .unwrap();
        let space = fil.space_get_by_id(a).unwrap();
        // A handle held elsewhere stands for an I/O in flight.
        let held = space.nodes().nodes[0].file.clone().unwrap();
        assert!(!fil.try_to_close_file_in_lru());
        drop(held);
        assert!(fil.try_to_close_file_in_lru());
        assert!(!space.nodes().nodes[0].is_open());
        // A written but not flushed file is not closed either.
        fil.write_page(PageId { space_id: a, page_no: 1 }, &page_of(3))
            .await
            .unwrap();
        assert!(!fil.try_to_close_file_in_lru());
        fil.flush(a).await.unwrap();
        assert!(fil.try_to_close_file_in_lru());
    }
}
