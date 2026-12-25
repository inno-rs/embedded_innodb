#[cfg(test)]
mod tests {
    use std::{sync::Arc, thread};

    use crate::{
        innodb::innodb0types::{DbErr, IB_FILE_BLOCK_SIZE, UNIV_PAGE_SIZE},
        os::os0file::{
            CreateMode, OsErrorKind, OsFile, os_file_delete, os_file_exists,
        },
    };

    /// Returns a path for `name` inside a fresh per-test temp directory.
    /// Keep the returned `TempDir` alive while the file is in use.
    fn temp_file(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let path = dir.path().join(name);
        (dir, path)
    }

    #[test]
    fn write_then_read_round_trips() {
        let (_dir, path) = temp_file("rw");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();

        let mut data = b"Hello, world!".to_vec();
        data.resize(IB_FILE_BLOCK_SIZE, 0);
        f.write_all_at(&data, 0).unwrap();

        let mut out = vec![0u8; IB_FILE_BLOCK_SIZE];
        f.read_exact_at(&mut out, 0).unwrap();
        assert_eq!(out, data);

        os_file_delete(&path).unwrap();
        assert!(!os_file_exists(&path));
    }

    #[test]
    fn positional_writes_do_not_share_a_cursor() {
        let (_dir, path) = temp_file("pos");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        f.write_all_at(&[2u8; 512], 512).unwrap();
        f.write_all_at(&[1u8; 512], 0).unwrap();
        let mut out = [0u8; 1024];
        f.read_exact_at(&mut out, 0).unwrap();
        assert!(out[..512].iter().all(|&b| b == 1));
        assert!(out[512..].iter().all(|&b| b == 2));
    }

    #[test]
    fn read_past_eof_is_a_short_read_error() {
        let (_dir, path) = temp_file("short");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        f.write_all_at(&[7u8; 100], 0).unwrap();

        // Partially beyond EOF.
        let mut buf = [0u8; 512];
        let err = f.read_exact_at(&mut buf, 0).unwrap_err();
        assert_eq!(err.kind, OsErrorKind::ShortRead);

        // Entirely beyond EOF.
        let err = f.read_exact_at(&mut buf, 4096).unwrap_err();
        assert_eq!(err.kind, OsErrorKind::ShortRead);
        assert_eq!(DbErr::from(err), DbErr::IoError);
    }

    #[test]
    fn open_missing_file_is_not_found_not_panic() {
        let (_dir, path) = temp_file("missing");
        let err = OsFile::create(&path, CreateMode::OsFileOpen).unwrap_err();
        assert_eq!(err.kind, OsErrorKind::NotFound);
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn create_existing_file_is_already_exists() {
        let (_dir, path) = temp_file("dup");
        let _f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        let err = OsFile::create(&path, CreateMode::OsFileCreate).unwrap_err();
        assert_eq!(err.kind, OsErrorKind::AlreadyExists);
    }

    #[test]
    fn overwrite_truncates() {
        let (_dir, path) = temp_file("ow");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        f.write_all_at(&[1u8; 4096], 0).unwrap();
        drop(f);
        let f = OsFile::create(&path, CreateMode::OsFileOverwrite).unwrap();
        assert_eq!(f.size().unwrap(), 0);
    }

    #[test]
    fn create_path_makes_parent_directories() {
        let (dir, _) = temp_file("x");
        let path = dir.path().join("a/b/c.ibd");
        let f = OsFile::create(&path, CreateMode::OsFileCreatePath).unwrap();
        assert_eq!(f.path(), path.as_path());
        assert!(os_file_exists(&path));
    }

    #[test]
    fn delete_missing_file_is_an_error() {
        let (_dir, path) = temp_file("nope");
        let err = os_file_delete(&path).unwrap_err();
        assert_eq!(err.kind, OsErrorKind::NotFound);
    }

    #[test]
    fn set_size_grows_with_zeros_and_shrinks() {
        let (_dir, path) = temp_file("size");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        assert_eq!(f.size().unwrap(), 0);

        let new_size = (UNIV_PAGE_SIZE * 10) as u64;
        f.set_size(new_size).unwrap();
        assert_eq!(f.size().unwrap(), new_size);

        let mut page = vec![0xFFu8; UNIV_PAGE_SIZE];
        f.read_exact_at(&mut page, (UNIV_PAGE_SIZE * 9) as u64).unwrap();
        assert!(page.iter().all(|&b| b == 0));

        f.set_size(UNIV_PAGE_SIZE as u64).unwrap();
        assert_eq!(f.size().unwrap(), UNIV_PAGE_SIZE as u64);
    }

    /// Also if a part of the file is there already.
    #[cfg(target_os = "linux")]
    #[test]
    fn set_size_takes_the_space() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, path) = temp_file("space");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        for pages in [4, 5, 69] {
            let size = (UNIV_PAGE_SIZE * pages) as u64;
            f.set_size(size).unwrap();
            let m = std::fs::metadata(&path).unwrap();
            assert_eq!(m.len(), size);
            assert!(m.blocks() * 512 >= size, "{} blocks", m.blocks());
        }
    }

    #[test]
    fn fsync_and_fdatasync_succeed() {
        let (_dir, path) = temp_file("sync");
        let f = OsFile::create(&path, CreateMode::OsFileCreate).unwrap();
        f.write_all_at(&[3u8; IB_FILE_BLOCK_SIZE], 0).unwrap();
        f.fsync().unwrap();
        f.sync_data().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_directory_for_io_is_an_error_not_a_panic() {
        // open(2) with O_RDWR on a directory fails with EISDIR.
        let (dir, _) = temp_file("x");
        let err =
            OsFile::create(dir.path(), CreateMode::OsFileOpen).unwrap_err();
        assert_eq!(err.op, "open");
        assert_eq!(DbErr::from(err), DbErr::IoError);
    }

    #[test]
    fn concurrent_positional_io_from_many_threads() {
        let (_dir, path) = temp_file("conc");
        let f =
            Arc::new(OsFile::create(&path, CreateMode::OsFileCreate).unwrap());
        let n = 16;
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let f = f.clone();
                thread::spawn(move || {
                    let block = [i as u8; IB_FILE_BLOCK_SIZE];
                    f.write_all_at(&block, (i * IB_FILE_BLOCK_SIZE) as u64)
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        for i in 0..n {
            let mut out = [0u8; IB_FILE_BLOCK_SIZE];
            f.read_exact_at(&mut out, (i * IB_FILE_BLOCK_SIZE) as u64)
                .unwrap();
            assert!(out.iter().all(|&b| b == i as u8));
        }
    }

    /// `OpenFlags::sync` opens the file with `O_SYNC` (the log files with
    /// `flush_method = O_DSYNC`); `nocache` (`O_DIRECT`) leaves the file
    /// usable.
    #[cfg(unix)]
    #[test]
    fn open_flags_reach_the_file() {
        use std::os::fd::AsRawFd;

        use crate::os::os0file::OpenFlags;
        let (_dir, path) = temp_file("flags");
        let sync = OpenFlags { sync: true, nocache: false };
        let f = OsFile::create_with(&path, CreateMode::OsFileCreate, sync)
            .unwrap();
        // SAFETY: F_GETFL on an open descriptor owned by `f`.
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(fl & libc::O_SYNC, 0);
        drop(f);
        let f = OsFile::create(&path, CreateMode::OsFileOpen).unwrap();
        // SAFETY: as above.
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(fl & libc::O_SYNC, 0);
        drop(f);
        let nocache = OpenFlags { sync: false, nocache: true };
        let f = OsFile::create_with(&path, CreateMode::OsFileOpen, nocache)
            .unwrap();
        let data = vec![7u8; UNIV_PAGE_SIZE];
        f.write_all_at(&data, 0).unwrap();
        let mut out = vec![0u8; UNIV_PAGE_SIZE];
        f.read_exact_at(&mut out, 0).unwrap();
        assert_eq!(out, data);
    }
}
