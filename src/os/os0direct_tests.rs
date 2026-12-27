use std::{
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};

use rstest::rstest;

use super::*;
use crate::{
    api::{
        Config, Engine, LckMode, ShutdownMode, TableSchema, TblFmt, TrxLevel,
    },
    buf::pool::api::PoolImpl,
    fil::fil0fil::Fil,
    os::{
        os0file::{CreateMode, OpenFlags, OsErrorKind, OsResult},
        os0io::{
            FlaggedBackend, IoBackend, IoFile, IoFuture, StdIoBackend,
            StdIoFile, uring_backend,
        },
    },
    srv::srv0srv,
};

const BLOCK: usize = 4096;

/// A new file that is used directly and wants these alignments. The file
/// system may want less, or nothing at all: most tests are about our side.
/// `None` if it has no `O_DIRECT`.
fn direct(dir: &Path, mem: usize, block: usize) -> Option<OsFile> {
    let flags = OpenFlags { sync: false, nocache: true };
    let mode = CreateMode::OsFileOverwrite;
    let path = dir.join("f");
    let mut f = OsFile::create_with(&path, mode, flags).unwrap();
    let mut asked = OpenOptions::new();
    asked.read(true).custom_flags(libc::O_DIRECT);
    // Otherwise the tests would pass without any direct I/O.
    assert_eq!(f.direct.is_some(), asked.open(path).is_ok());
    f.direct.as_ref()?;
    f.direct = Some(Direct::new(mem, block));
    Some(f)
}

fn has_o_direct(f: &OsFile) -> bool {
    // SAFETY: an open descriptor and no pointers.
    let flags = unsafe { libc::fcntl(f.file.as_raw_fd(), libc::F_GETFL) };
    assert_ne!(flags, -1);
    assert_eq!(flags & libc::O_DIRECT != 0, f.direct_now().is_some());
    flags & libc::O_DIRECT != 0
}

/// Memory at `off` bytes after an alignment to two blocks.
fn memory(len: usize, off: usize) -> (AlignedBuf, std::ops::Range<usize>) {
    (AlignedBuf::new(len + off, 2 * BLOCK), off..off + len)
}

/// Memory that isn't aligned goes through a buffer, and the file stays direct.
#[test]
fn unaligned_memory_is_copied() {
    let dir = tempfile::tempdir().unwrap();
    let Some(f) = direct(dir.path(), BLOCK, BLOCK) else { return };
    let p = BLOCK as *const u8;
    assert!(matches!(f.way(p, 2 * BLOCK, 0), Way::AsIs));
    let Way::Bounce(b) = f.way(p.wrapping_add(16), 2 * BLOCK, 0) else {
        panic!("it is used as it is");
    };
    assert_eq!(b.len(), 2 * BLOCK);
    assert!(b.as_ptr().addr().is_multiple_of(BLOCK));
    for (n, off) in [0, 1, 16, 512].into_iter().enumerate() {
        let (mut m, range) = memory(2 * BLOCK, off);
        for (i, b) in m[range.clone()].iter_mut().enumerate() {
            *b = (i / 7 + n) as u8;
        }
        let at = (n * 2 * BLOCK) as u64;
        f.write_all_at(&m[range.clone()], at).unwrap();
        assert_eq!(std::fs::read(&f.path).unwrap()[at as usize..], m[range]);
        let (mut back, range2) = memory(2 * BLOCK, off);
        f.read_exact_at(&mut back[range2.clone()], at).unwrap();
        assert_eq!(back[range2], m[off..]);
    }
    assert!(has_o_direct(&f));
}

/// An offset or a length that isn't aligned ends direct I/O for this handle.
#[test]
fn small_pages_go_through_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let small = BLOCK / 4;
    for (len, offset) in [(small, 0), (BLOCK, small), (small, small)] {
        for write in [true, false] {
            let Some(f) = direct(dir.path(), 512, BLOCK) else { return };
            f.write_all_at(&[1; 2 * BLOCK], 0).unwrap();
            assert!(has_o_direct(&f));
            let mut data = vec![1; len];
            if write {
                data.fill(2);
                f.write_all_at(&data, offset as u64).unwrap();
            }
            assert_eq!(has_o_direct(&f), !write);
            let mut back = vec![0; len];
            f.read_exact_at(&mut back, offset as u64).unwrap();
            assert_eq!(back, data);
            assert!(!has_o_direct(&f));
            // Nothing is copied any more.
            let unaligned = std::ptr::dangling::<u8>();
            assert!(matches!(f.way(unaligned, BLOCK, 0), Way::AsIs));
        }
    }
}

/// A file ends in the middle of a page, as a damaged one can. That is a short
/// read. The way of the file stays, because others may write to it directly.
#[test]
fn a_read_at_an_odd_end() {
    let dir = tempfile::tempdir().unwrap();
    for off in [0, 16] {
        let Some(f) = direct(dir.path(), 512, 512) else { return };
        f.write_all_at(&vec![1; 8 * BLOCK], 0).unwrap();
        for end in [7 * BLOCK, 7 * BLOCK + 512, 7 * BLOCK + 700] {
            f.set_size(end as u64).unwrap();
            let (mut m, range) = memory(4 * BLOCK, off);
            let at = (4 * BLOCK) as u64;
            let e = f.read_exact_at(&mut m[range], at).unwrap_err();
            assert_eq!(e.kind, OsErrorKind::ShortRead, "{end}: {e}");
            assert!(has_o_direct(&f));
            assert_eq!(f.ends_after(end), !end.is_multiple_of(512));
        }
    }
}

/// `EINVAL` for an operation that looks right: the file goes through the cache,
/// and the operation is repeated, but not for ever.
#[test]
fn einval_is_repeated_once() {
    let dir = tempfile::tempdir().unwrap();
    let Some(f) = direct(dir.path(), 1, 1) else { return };
    let einval = || io::Error::from_raw_os_error(libc::EINVAL);
    let nothing = io::ErrorKind::WriteZero;
    // The second one finds the file changed already.
    for _ in 0..2 {
        let mut n = 0;
        let r = f.go_on(10, nothing, |_| {
            n += 1;
            if n == 1 { Err(einval()) } else { Ok(10) }
        });
        r.unwrap();
        assert_eq!(n, 2);
        assert!(!has_o_direct(&f));
    }
    let mut n = 0;
    let r = f.go_on(10, nothing, |_| {
        n += 1;
        Err(einval())
    });
    assert_eq!(r.unwrap_err().raw_os_error(), Some(libc::EINVAL));
    assert_eq!(n, 2);
    // The real error, on a file system that asks for an alignment.
    let Some(f) = direct(dir.path(), 1, 1) else { return };
    let (m, range) = memory(BLOCK, 1);
    f.write_all_at(&m[range.clone()], 1).unwrap();
    let mut back = vec![1; BLOCK];
    f.read_exact_at(&mut back, 1).unwrap();
    assert_eq!(back, m[range]);
}

/// What the cache has of a file, and has read ahead, is never read again after
/// a direct write, neither directly nor by the cache.
#[test]
fn the_cache_keeps_no_old_copy() {
    let dir = tempfile::tempdir().unwrap();
    let n = 64 * BLOCK;
    let Some(f) = direct(dir.path(), BLOCK, BLOCK) else { return };
    let cached =
        OsFile::create(dir.path().join("f"), CreateMode::OsFileOpen).unwrap();
    let mut back = vec![0; n];
    for round in 1..20 {
        // As recovery does it, without the fsync.
        cached.write_all_at(&vec![round; n], 0).unwrap();
        f.read_exact_at(&mut back, 0).unwrap();
        assert!(back.iter().all(|b| *b == round));
        cached.read_exact_at(&mut back[..BLOCK], 0).unwrap();
        f.write_all_at(&vec![round + 100; n], 0).unwrap();
        cached.read_exact_at(&mut back, 0).unwrap();
        assert!(back.iter().all(|b| *b == round + 100));
    }
}

/// The log says only once in a process that there is no direct I/O. This runs
/// itself again, because another test can have said it here.
#[test]
fn a_refusal_is_said_once() {
    const CHILD: &str = "INNODB_TEST_REFUSED";
    if std::env::var_os(CHILD).is_some() {
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .finish();
        let _g = tracing::subscriber::set_default(sub);
        // Devices of the kernel that have no O_DIRECT.
        for path in ["/dev/null", "/dev/zero", "/dev/null"] {
            let flags = OpenFlags { sync: false, nocache: true };
            let mode = CreateMode::OsFileRaw;
            let f = OsFile::create_with(path, mode, flags).unwrap();
            assert!(f.direct.is_none());
            f.write_all_at(&[1; 100], 3).unwrap();
            assert!(!f.leave_direct());
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["a_refusal_is_said_once", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(text.matches("no O_DIRECT for").count(), 1, "{text}");
    assert!(text.contains("'/dev/null'"), "{text}");
}

/// The thread pool on a disk with blocks of `block` bytes, which wants the
/// memory aligned like that, too. It knows the files opened for direct I/O.
#[derive(Debug, Clone)]
struct Disk {
    block: usize,
    opened: Arc<Mutex<Vec<Weak<OsFile>>>>,
}

impl Disk {
    /// The files that are open, and whether each is still direct.
    fn files(&self) -> Vec<(String, bool)> {
        let opened = self.opened.lock().unwrap();
        let name = |f: &OsFile| {
            f.path.file_name().unwrap().to_string_lossy().into_owned()
        };
        opened
            .iter()
            .filter_map(Weak::upgrade)
            .map(|f| (name(&f), has_o_direct(&f)))
            .collect()
    }
}

impl IoBackend for Disk {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        self.open_with(path, mode, OpenFlags::default())
    }

    fn open_with(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        let open = || -> OsResult<Arc<dyn IoFile>> {
            let mut file = OsFile::create_with(&path, mode, flags)?;
            if file.direct.is_some() {
                file.direct = Some(Direct::new(self.block, self.block));
            }
            let file = Arc::new(file);
            if file.direct.is_some() {
                self.opened.lock().unwrap().push(Arc::downgrade(&file));
            }
            Ok(Arc::new(StdIoFile { file, path, writes: None }))
        };
        Box::pin(std::future::ready(open()))
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        StdIoBackend.delete(path)
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        StdIoBackend.sync_dir(path)
    }
}

/// Compressed spaces with pages of all sizes. Tasks write neighbouring pages
/// at the same time, again and again, and the file grows meanwhile. No write is
/// lost, and only the files with pages smaller than a block of the disk have
/// left direct I/O, with their first page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compressed_pages_of_all_sizes() {
    const TASKS: u32 = 8;
    const PAGES: u32 = 256;
    let fill = |page_no: u32, round: u8| {
        (page_no * 31) as u8 ^ round.wrapping_mul(67)
    };
    for block in [512, 4096] {
        let dir = tempfile::tempdir().unwrap();
        if direct(dir.path(), block, block).is_none() {
            return;
        }
        let disk = Disk { block, opened: Default::default() };
        let flags = OpenFlags { sync: false, nocache: true };
        let backend = FlaggedBackend::wrap(Arc::new(disk.clone()), flags);
        let config = srv0srv::Config {
            data_home: format!("{}/", dir.path().display()),
            ..Default::default()
        };
        let fil = Fil::with_backend(10, Arc::new(config), backend);
        let fil = Arc::new(fil);
        for kib in [1usize, 2, 4, 8, 16] {
            let size = kib * 1024;
            let name = format!("t{kib}");
            let table_flags =
                ((size / 512).trailing_zeros() << 1 | 1) as usize;
            let id = fil
                .create_new_single_table_space(0, &name, table_flags, 4)
                .await
                .unwrap();
            let pages = PAGES as usize;
            assert!(fil.extend_space_to_desired_size(0, id, pages).await);
            let tasks = (0..TASKS).map(|task| {
                let fil = fil.clone();
                tokio::spawn(async move {
                    for round in 1..=20 {
                        for page_no in (task..PAGES).step_by(TASKS as usize) {
                            let page = vec![fill(page_no, round); size];
                            fil.write(id, page_no, 0, &page).await.unwrap();
                            let back = fil.read(id, page_no, 0, size).await;
                            assert!(back.unwrap() == page, "{size} {page_no}");
                        }
                        if task == 0 {
                            let pages = pages + 64 * round as usize;
                            assert!(
                                fil.extend_space_to_desired_size(0, id, pages)
                                    .await
                            );
                        }
                    }
                })
            });
            for task in tasks.collect::<Vec<_>>() {
                task.await.unwrap();
            }
            let path = dir.path().join(format!("{name}.ibd"));
            let raw = std::fs::read(path).unwrap();
            for page_no in 0..PAGES {
                let page = &raw[page_no as usize * size..][..size];
                let want = fill(page_no, 20);
                assert!(page.iter().all(|b| *b == want), "{size} {page_no}");
            }
            let files = disk.files();
            assert_eq!(files, [(format!("{name}.ibd"), size >= block)]);
            fil.space_free(id);
        }
    }
}

const ROWS: u32 = 5000;

fn text(id: u32) -> Vec<u8> {
    (0..80)
        .flat_map(|i| format!("{:08x}", id * 7919 + i).into_bytes())
        .collect()
}

async fn create_table(e: &Engine) {
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_varchar_col("b", 700).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("a", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

async fn insert(e: &Engine, ids: std::ops::Range<u32>) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for id in ids {
        row.clear();
        row.write_u32(0, id).unwrap();
        row.col_set_value(1, Some(&text(id))).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

async fn check(e: &Engine, rows: u32) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let mut n = 0;
    let mut r = c.first().await;
    while r.is_ok() {
        row.clear();
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.read_u32(0).unwrap(), Some(n));
        assert_eq!(row.col_get_value(1).unwrap().unwrap(), text(n));
        n += 1;
        r = c.next().await;
    }
    assert_eq!(n, rows);
    drop(c);
    trx.commit().await.unwrap();
}

/// The data files in `dir` that this process has open, and whether each is
/// used directly.
fn open_data_files(dir: &Path) -> Vec<(String, bool)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        // Other tests open and close files meanwhile.
        let Ok(entry) = entry else { continue };
        let Ok(path) = std::fs::read_link(entry.path()) else { continue };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.starts_with(dir) && !name.starts_with("ib_logfile") {
            let fd = entry.file_name().into_string().unwrap().parse().unwrap();
            // SAFETY: a descriptor that the engine keeps open, no pointers.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert_ne!(flags, -1);
            files.push((name.into_owned(), flags & libc::O_DIRECT != 0));
        }
    }
    files
}

/// The engine with `flush_method = O_DIRECT`, and a table that is larger than
/// the pool, through a crash. Its data files stay direct all the time.
#[rstest]
fn an_engine_with_o_direct(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(false, true)] with_uring: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    if direct(dir.path(), 4096, 4096).is_none()
        || with_uring && uring_backend().is_err()
    {
        return;
    }
    let disk = Disk { block: 4096, opened: Default::default() };
    let start = async || {
        let mut c = Config::new();
        let home = format!("{}/", dir.path().display());
        c.set_text("data_home_dir", &home).unwrap();
        c.set_text("log_group_home_dir", &home).unwrap();
        c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
        c.set_text("flush_method", "O_DIRECT").unwrap();
        c.set_int("log_file_size", 4 << 20).unwrap();
        c.set_int("buffer_pool_size", 5 << 20).unwrap();
        let io = match with_uring {
            true => uring_backend().unwrap(),
            false => Arc::new(disk.clone()),
        };
        Engine::startup_with_backend(c, None, Some(pool), io).await.unwrap()
    };
    let check_files = || {
        let mut files = match with_uring {
            true => open_data_files(dir.path()),
            false => disk.files(),
        };
        files.sort();
        files.dedup();
        let direct = |name: &str| (name.to_owned(), true);
        let mut all = vec![direct("ibdata1"), direct("t.ibd")];
        if with_uring {
            // The handle that holds the lock.
            all.insert(0, ("ibdata1".to_owned(), false));
        }
        assert_eq!(files, all);
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let e = rt.block_on(async {
        let e = start().await;
        create_table(&e).await;
        insert(&e, 0..ROWS).await;
        check(&e, ROWS).await;
        e
    });
    check_files();
    drop(rt);
    drop(e);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let e = start().await;
        check(&e, ROWS).await;
        insert(&e, ROWS..2 * ROWS).await;
        check_files();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        let e = start().await;
        check(&e, 2 * ROWS).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}

/// The file goes back to the page cache while tasks write and read their pages
/// directly and somebody else reads the file through the cache. No page has an
/// old state, neither in the cache nor on the disk.
#[test]
fn the_change_to_the_cache_loses_no_write() {
    use std::sync::atomic::AtomicBool;
    const PAGE: usize = 16384;
    const PAGES: usize = 64;
    let dir = tempfile::tempdir().unwrap();
    let Some(f) = direct(dir.path(), BLOCK, BLOCK) else { return };
    f.set_size((PAGE * PAGES) as u64).unwrap();
    drop(f);
    for round in 0..40usize {
        let f = OsFile::create_with(
            dir.path().join("f"),
            CreateMode::OsFileOpen,
            OpenFlags { sync: false, nocache: true },
        )
        .unwrap();
        assert!(has_o_direct(&f));
        let cached =
            OsFile::create(dir.path().join("f"), CreateMode::OsFileOpen)
                .unwrap();
        let stop = AtomicBool::new(false);
        let last: Vec<Vec<u8>> = std::thread::scope(|s| {
            let writers: Vec<_> = (0..8usize)
                .map(|t| {
                    let f = &f;
                    s.spawn(move || {
                        let mut last = vec![0u8; PAGES / 8];
                        let mut back = vec![0; PAGE];
                        for i in 0..60usize {
                            let k = (i * 5 + t) % (PAGES / 8);
                            let at = ((k * 8 + t) * PAGE) as u64;
                            let v = (round * 7 + i + t) as u8;
                            f.write_all_at(&vec![v; PAGE], at).unwrap();
                            last[k] = v;
                            f.read_exact_at(&mut back, at).unwrap();
                            assert!(back.iter().all(|b| *b == v), "stale");
                        }
                        last
                    })
                })
                .collect();
            let reader = s.spawn(|| {
                let mut all = vec![0; PAGE * PAGES];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    cached.read_exact_at(&mut all, 0).unwrap();
                }
            });
            std::thread::sleep(std::time::Duration::from_micros(
                round as u64 * 75,
            ));
            assert!(f.leave_direct());
            let last = writers.into_iter().map(|w| w.join().unwrap());
            let last = last.collect();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
            last
        });
        let check = |f: &OsFile, how: &str| {
            let mut back = vec![0; PAGE];
            for (t, pages) in last.iter().enumerate() {
                for (k, v) in pages.iter().enumerate() {
                    let at = ((k * 8 + t) * PAGE) as u64;
                    f.read_exact_at(&mut back, at).unwrap();
                    let n = back.iter().filter(|b| *b != v).count();
                    assert_eq!(n, 0, "round {round}, page {k}/{t}, {how}");
                }
            }
        };
        check(&f, "cache");
        f.fsync().unwrap();
        drop((f, cached));
        let f = OsFile::create_with(
            dir.path().join("f"),
            CreateMode::OsFileOpen,
            OpenFlags { sync: false, nocache: true },
        )
        .unwrap();
        check(&f, "disk");
    }
}

/// A direct write is under way while the file goes back to the page cache, and
/// the page before it is read and written there. The cache can hold both in one
/// large folio, which the kernel couldn't drop if it was dirty when the direct
/// write ends. The cache must not keep the old state of the second page.
#[test]
fn a_direct_write_that_outlives_the_change() {
    use std::sync::Barrier;
    const PAGE: usize = 16384;
    const PAGES: usize = 1024;
    // The direct write starts here, in the middle of a large folio.
    const FIRST: usize = 41;
    let dir = tempfile::tempdir().unwrap();
    let Some(f) = direct(dir.path(), BLOCK, BLOCK) else { return };
    f.write_all_at(&vec![0; PAGES * PAGE], 0).unwrap();
    f.fsync().unwrap();
    drop(f);
    let (mut stale, mut wrong_on_disk) = (0, 0);
    const ROUNDS: usize = 200;
    for round in 0..ROUNDS {
        let open = || {
            OsFile::create_with(
                dir.path().join("f"),
                CreateMode::OsFileOpen,
                OpenFlags { sync: false, nocache: true },
            )
            .unwrap()
        };
        let f = open();
        let v = (round % 250 + 1) as u8;
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                let pages = vec![v; (PAGES - FIRST) * PAGE];
                start.wait();
                f.write_all_at(&pages, (FIRST * PAGE) as u64).unwrap();
            });
            let mut page = vec![0; PAGE];
            start.wait();
            std::thread::sleep(std::time::Duration::from_micros(
                (round as u64 % 20) * 50,
            ));
            f.leave_direct();
            for p in 0..FIRST {
                f.read_exact_at(&mut page, (p * PAGE) as u64).unwrap();
            }
            f.write_all_at(&vec![v; PAGE], ((FIRST - 1) * PAGE) as u64)
                .unwrap();
        });
        let mut back = vec![0; PAGE];
        let at = (FIRST * PAGE) as u64;
        f.read_exact_at(&mut back, at).unwrap();
        stale += usize::from(back.iter().any(|b| *b != v));
        f.fsync().unwrap();
        drop(f);
        // The direct read of a new handle.
        open().read_exact_at(&mut back, at).unwrap();
        wrong_on_disk += usize::from(back.iter().any(|b| *b != v));
        // Without anything in the cache for the next round.
        open().write_all_at(&vec![v; PAGES * PAGE], 0).unwrap();
    }
    assert_eq!((stale, wrong_on_disk), (0, 0), "of {ROUNDS} rounds");
}
