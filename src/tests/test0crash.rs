//! A crash-simulating I/O backend for end-to-end crash tests.
//!
//! [`CrashIo`] does synchronous positional I/O on real files and counts
//! the writes. When the write count reaches the configured crash point
//! the "power fails": that write is torn (a random prefix of whole
//! 512-byte sectors reaches the file, the rest does not) and every later
//! write, `set_len` and `fsync` only reaches a volatile overlay, like an
//! OS page cache that is never written back. Reads see the overlay, so
//! the engine keeps running on a consistent view until the test drops it;
//! what is left in the files is what a crash at that point leaves on disk.
//! Writes before the crash point reach the files in the order they are
//! issued, which is what the WAL rule and the doublewrite buffer rely on
//! (a write that was issued is durable once it completes; `fsync` is
//! then a no-op).

use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::{
    innodb::innodb0types::UNIV_PAGE_SIZE,
    os::{
        os0file::{CreateMode, OsError, OsErrorKind, OsResult},
        os0io::{IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture},
    },
    tests::DBLWR_PAGES,
};

const SECTOR: u64 = 512;

/// What a [`CrashIo`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CrashStats {
    /// Writes issued (including the torn one and the lost ones).
    pub writes: u64,
    /// Whether the crash point was reached.
    pub crashed: bool,
    /// Bytes of the torn write that reached the file, and its length
    /// (`None` if no write was torn).
    pub torn: Option<(u64, u64)>,
    /// Whether the torn write was to a log file.
    pub torn_log: bool,
    /// Writes that only reached the overlay.
    pub lost: u64,
}

#[derive(Debug, Default)]
struct State {
    writes: AtomicU64,
    /// Writes of whole data pages (not log), for [`CrashIo::crash_after`]
    /// with `data_only`.
    data_writes: AtomicU64,
    data_only: AtomicBool,
    crash_at: AtomicU64,
    crashed: AtomicBool,
    lost: AtomicU64,
    tear_seed: AtomicU64,
    suspends: AtomicBool,
    /// The number of the read that fails, counted down; 0: none.
    fail_read: AtomicU64,
    /// The next read at this offset fails; 0: none.
    fail_read_at: AtomicU64,
    /// So do all later ones.
    fail_reads: AtomicBool,
    /// All reads fail.
    fail_all_reads: AtomicBool,
    /// Writes to the log fail.
    fail_log: AtomicBool,
    /// Writes to the data files fail.
    fail_data: AtomicBool,
    /// How many more times an `.ibd` file can be opened.
    ibd_opens: AtomicU64,
    torn: parking_lot::Mutex<Option<(u64, u64, bool)>>,
    /// Per file: sector -> contents, and the volatile length.
    overlay: parking_lot::Mutex<HashMap<PathBuf, Overlay>>,
}

impl State {
    /// The future of an operation that has been done, with result `r`.
    fn done<T: Send + 'static>(&self, r: OsResult<T>) -> IoFuture<'static, T> {
        let suspends = self.suspends.load(Ordering::SeqCst);
        Box::pin(async move {
            if suspends {
                tokio::task::yield_now().await;
            }
            r
        })
    }
}

tokio::task_local! {
    /// Whether a task waits for the page that this one reads into the buffer
    /// pool. A task whose errors nobody gets sets it to `false` for all that
    /// it does.
    pub(crate) static ASKED_FOR: bool;
}

/// Whether the reads of this task are [`ASKED_FOR`].
pub(crate) fn is_asked_for() -> bool {
    ASKED_FOR.try_with(|a| *a).unwrap_or(true)
}

#[derive(Debug, Default)]
struct Overlay {
    sectors: HashMap<u64, Box<[u8; SECTOR as usize]>>,
    len: Option<u64>,
}

/// The crash-simulating backend (module docs). Clones share the state.
#[derive(Debug, Clone)]
pub struct CrashIo(Arc<State>);

impl Default for CrashIo {
    fn default() -> Self {
        Self::new()
    }
}

impl CrashIo {
    /// A backend that never crashes until [`crash_at`](Self::crash_at)
    /// is set.
    pub fn new() -> Self {
        let s = State::default();
        s.crash_at.store(u64::MAX, Ordering::SeqCst);
        s.ibd_opens.store(u64::MAX, Ordering::SeqCst);
        CrashIo(Arc::new(s))
    }

    /// The backend as an [`IoBackend`].
    pub fn backend(&self) -> Arc<dyn IoBackend> {
        Arc::new(self.clone())
    }

    /// Crash at the `n`-th write from now (1 = the next write; with
    /// `data_only`, the `n`-th write of whole data-file pages). `seed`
    /// picks how much of the torn write reaches the file.
    pub fn crash_after(&self, n: u64, seed: u64, data_only: bool) {
        let counter =
            if data_only { &self.0.data_writes } else { &self.0.writes };
        let now = counter.load(Ordering::SeqCst);
        self.0.tear_seed.store(seed, Ordering::SeqCst);
        self.0.data_only.store(data_only, Ordering::SeqCst);
        self.0.crash_at.store(now + n.max(1), Ordering::SeqCst);
    }

    /// From now on the future of every operation returns `Pending` once,
    /// after the operation is done.
    pub fn suspend(&self) {
        self.0.suspends.store(true, Ordering::SeqCst);
    }

    /// One read fails, after `n` more. Reads that nobody waits for don't
    /// count, like those of read-ahead and of the background merge of the
    /// insert buffer: their errors are nothing to the statement that a test
    /// looks at.
    pub fn fail_read(&self, n: u64) {
        self.0.fail_read.store(n.saturating_add(1), Ordering::SeqCst);
    }

    /// The next read of page `page_no` of the first data file fails, or of
    /// that page of another file, if it comes first.
    pub fn fail_read_of(&self, page_no: u32) {
        let offset = u64::from(page_no) * (UNIV_PAGE_SIZE as u64);
        self.0.fail_read_at.store(offset, Ordering::SeqCst);
    }

    /// All reads as in [`CrashIo::fail_read_of`] fail, until `None`.
    pub fn fail_reads_of(&self, page_no: Option<u32>) {
        self.0.fail_reads.store(page_no.is_some(), Ordering::SeqCst);
        self.fail_read_of(page_no.unwrap_or(0));
    }

    /// Whether the read of [`CrashIo::fail_read_of`] has failed.
    pub fn read_of_failed(&self) -> bool {
        self.0.fail_read_at.load(Ordering::SeqCst) == 0
    }

    /// Whether the read of [`CrashIo::fail_read`] has failed.
    pub fn read_failed(&self) -> bool {
        self.0.fail_read.load(Ordering::SeqCst) == 0
    }

    /// Whether all reads fail from now on.
    pub fn fail_all_reads(&self, on: bool) {
        self.0.fail_all_reads.store(on, Ordering::SeqCst);
    }

    /// Whether writes to the log fail from now on.
    pub fn fail_log(&self, on: bool) {
        self.0.fail_log.store(on, Ordering::SeqCst);
    }

    /// After `n` more, no `.ibd` file can be opened (`EMFILE`).
    pub fn fail_ibd_opens(&self, n: u64) {
        self.0.ibd_opens.store(n, Ordering::SeqCst);
    }

    /// Whether writes to the data files fail from now on.
    pub fn fail_data(&self, on: bool) {
        self.0.fail_data.store(on, Ordering::SeqCst);
    }

    /// Crash now: every later write is lost (nothing is torn).
    pub fn crash_now(&self) {
        self.0.crashed.store(true, Ordering::SeqCst);
    }

    /// Whether the crash point has been reached.
    pub fn crashed(&self) -> bool {
        self.0.crashed.load(Ordering::SeqCst)
    }

    /// Writes issued so far.
    pub fn writes(&self) -> u64 {
        self.0.writes.load(Ordering::SeqCst)
    }

    /// What happened.
    pub fn stats(&self) -> CrashStats {
        let torn = *self.0.torn.lock();
        CrashStats {
            writes: self.writes(),
            crashed: self.crashed(),
            torn: torn.map(|(d, l, _)| (d, l)),
            torn_log: torn.is_some_and(|t| t.2),
            lost: self.0.lost.load(Ordering::SeqCst),
        }
    }
}

fn err(op: &'static str, path: &Path, e: std::io::Error) -> OsError {
    let kind = match e.kind() {
        std::io::ErrorKind::NotFound => OsErrorKind::NotFound,
        std::io::ErrorKind::AlreadyExists => OsErrorKind::AlreadyExists,
        std::io::ErrorKind::UnexpectedEof => OsErrorKind::ShortRead,
        _ => OsErrorKind::Other,
    };
    OsError { kind, op, path: path.to_path_buf(), source: e }
}

#[derive(Debug)]
struct CrashFile {
    file: File,
    path: PathBuf,
    st: Arc<State>,
}

impl CrashFile {
    fn is_log(&self) -> bool {
        self.name_is("ib_logfile")
    }

    fn name_is(&self, start: &str) -> bool {
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(start))
    }

    fn disk_len(&self) -> OsResult<u64> {
        self.file
            .metadata()
            .map(|m| m.len())
            .map_err(|e| err("size", &self.path, e))
    }

    fn len(&self) -> OsResult<u64> {
        let disk = self.disk_len()?;
        let ov = self.st.overlay.lock();
        Ok(match ov.get(&self.path) {
            Some(o) => {
                let top =
                    o.sectors.keys().max().map_or(0, |s| (s + 1) * SECTOR);
                o.len.unwrap_or(disk).max(top)
            }
            None => disk,
        })
    }

    fn read(&self, buf: &mut [u8], offset: u64) -> OsResult<()> {
        let order = Ordering::SeqCst;
        let next = match self.st.fail_reads.load(order) {
            true => offset,
            false => 0,
        };
        if offset > 0
            && !self.is_log()
            && self
                .st
                .fail_read_at
                .compare_exchange(offset, next, order, order)
                .is_ok()
        {
            let e = std::io::Error::from_raw_os_error(5);
            return Err(err("read", &self.path, e));
        }
        if self.st.fail_all_reads.load(order) {
            let e = std::io::Error::from_raw_os_error(5);
            return Err(err("read", &self.path, e));
        }
        let left = self.st.fail_read.load(Ordering::SeqCst);
        if left > 0 && is_asked_for() {
            self.st.fail_read.store(left - 1, Ordering::SeqCst);
            if left == 1 {
                return Err(err(
                    "read",
                    &self.path,
                    std::io::Error::from_raw_os_error(5),
                ));
            }
        }
        let end = offset + buf.len() as u64;
        if end > self.len()? {
            return Err(err(
                "read",
                &self.path,
                std::io::ErrorKind::UnexpectedEof.into(),
            ));
        }
        // The part that is on disk (a file the overlay extended reads
        // zeros past the disk end).
        let disk = self.disk_len()?;
        buf.fill(0);
        if offset < disk {
            let n = (disk.min(end) - offset) as usize;
            self.file
                .read_exact_at(&mut buf[..n], offset)
                .map_err(|e| err("read", &self.path, e))?;
        }
        let ov = self.st.overlay.lock();
        if let Some(o) = ov.get(&self.path) {
            for s in offset / SECTOR..end.div_ceil(SECTOR) {
                let Some(data) = o.sectors.get(&s) else { continue };
                let (lo, hi) = (s * SECTOR, (s + 1) * SECTOR);
                let (a, b) = (lo.max(offset), hi.min(end));
                buf[(a - offset) as usize..(b - offset) as usize]
                    .copy_from_slice(
                        &data[(a - lo) as usize..(b - lo) as usize],
                    );
            }
        }
        Ok(())
    }

    fn write_overlay(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        let end = offset + buf.len() as u64;
        // Partial sectors are completed from the current contents.
        let first = offset / SECTOR;
        let last = end.div_ceil(SECTOR);
        let mut cur = vec![0u8; ((last - first) * SECTOR) as usize];
        let base = first * SECTOR;
        let avail = self.len()?.saturating_sub(base).min(cur.len() as u64);
        if avail > 0 {
            self.read(&mut cur[..avail as usize], base)?;
        }
        cur[(offset - base) as usize..(end - base) as usize]
            .copy_from_slice(buf);
        let mut ov = self.st.overlay.lock();
        let o = ov.entry(self.path.clone()).or_default();
        for (i, chunk) in
            cur.as_chunks::<{ SECTOR as usize }>().0.iter().enumerate()
        {
            o.sectors.insert(first + i as u64, Box::new(*chunk));
        }
        Ok(())
    }

    /// Each page of a table counts as a write, also if several are written
    /// together: the crash can come between them.
    fn write(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        let page = offset / UNIV_PAGE_SIZE as u64;
        let is_dblwr = self.name_is("ibdata") && DBLWR_PAGES.contains(&page);
        if self.is_log() || is_dblwr {
            return self.write_one(buf, offset);
        }
        for (i, page) in buf.chunks(UNIV_PAGE_SIZE).enumerate() {
            self.write_one(page, offset + (i * UNIV_PAGE_SIZE) as u64)?;
        }
        Ok(())
    }

    fn write_one(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        let fails =
            if self.is_log() { &self.st.fail_log } else { &self.st.fail_data };
        if fails.load(Ordering::SeqCst) {
            let e = std::io::Error::from_raw_os_error(5);
            return Err(err("write", &self.path, e));
        }
        let mut n = self.st.writes.fetch_add(1, Ordering::SeqCst) + 1;
        let page = !self.is_log() && buf.len() >= UNIV_PAGE_SIZE;
        let dn = if page {
            self.st.data_writes.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            0
        };
        if self.st.data_only.load(Ordering::SeqCst) {
            n = if page { dn } else { 0 };
        }
        if self.st.crashed.load(Ordering::SeqCst) {
            self.st.lost.fetch_add(1, Ordering::SeqCst);
            return self.write_overlay(buf, offset);
        }
        if n > 0 && n >= self.st.crash_at.load(Ordering::SeqCst) {
            self.st.crashed.store(true, Ordering::SeqCst);
            // Torn: a prefix of whole sectors (possibly none) is durable.
            let len = buf.len() as u64;
            let seed = self.st.tear_seed.load(Ordering::SeqCst);
            // Small seeds must differ in the upper bits, too.
            let mut x = (seed << 32 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            x ^= x >> 31;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 29;
            let sectors = len / SECTOR;
            let durable = if sectors > 1 { (x % sectors) * SECTOR } else { 0 };
            if durable > 0 {
                self.file
                    .write_all_at(&buf[..durable as usize], offset)
                    .map_err(|e| err("write", &self.path, e))?;
            }
            *self.st.torn.lock() = Some((durable, len, self.is_log()));
            return self.write_overlay(buf, offset);
        }
        self.file
            .write_all_at(buf, offset)
            .map_err(|e| err("write", &self.path, e))
    }
}

impl IoFile for CrashFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn read_exact_at(
        &self,
        mut buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let r = self.read(&mut buf, offset).map(|()| buf);
        self.st.done(r)
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let r = self.write(&buf, offset).map(|()| buf);
        self.st.done(r)
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: the raw-read contract: `buf` is valid for writes and
        // unaliased until the returned future completes or is dropped;
        // the operation completes here, before the future exists.
        let s =
            unsafe { std::slice::from_raw_parts_mut(buf.as_ptr(), buf.len()) };
        let r = self.read(s, offset);
        RawIoFuture::from_polled(self.st.done(r))
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        // SAFETY: the raw-write contract: `buf` is valid for reads until
        // the returned future completes; the write completes here.
        let s = unsafe { std::slice::from_raw_parts(buf.as_ptr(), buf.len()) };
        let r = self.write(s, offset);
        RawIoFuture::from_polled(self.st.done(r))
    }

    fn size(&self) -> IoFuture<'static, u64> {
        let r = self.len();
        self.st.done(r)
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        let r = if self.st.crashed.load(Ordering::SeqCst) {
            let mut ov = self.st.overlay.lock();
            let o = ov.entry(self.path.clone()).or_default();
            o.len = Some(size);
            o.sectors.retain(|s, _| s * SECTOR < size);
            Ok(())
        } else {
            self.file.set_len(size).map_err(|e| err("set_len", &self.path, e))
        };
        self.st.done(r)
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        self.st.done(Ok(()))
    }
}

impl IoBackend for CrashIo {
    fn open(
        &self,
        path: PathBuf,
        mode: CreateMode,
    ) -> IoFuture<'static, Arc<dyn IoFile>> {
        if path.extension().is_some_and(|e| e == "ibd") {
            let left = &self.0.ibd_opens;
            if left.load(Ordering::SeqCst) == 0 {
                let e = std::io::Error::from_raw_os_error(libc::EMFILE);
                return self.0.done(Err(err("open", &path, e)));
            }
            left.fetch_sub(1, Ordering::SeqCst);
        }
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true);
        match mode {
            CreateMode::OsFileCreate => {
                o.create_new(true);
            }
            CreateMode::OsFileCreatePath => {
                if let Some(d) = path.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                o.create_new(true);
            }
            CreateMode::OsFileOverwrite => {
                o.create(true).truncate(true);
            }
            _ => {}
        }
        let r = o.open(&path).map_err(|e| err("open", &path, e)).map(|file| {
            Arc::new(CrashFile { file, path, st: self.0.clone() })
                as Arc<dyn IoFile>
        });
        self.0.done(r)
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let r =
            std::fs::remove_file(&path).map_err(|e| err("delete", &path, e));
        self.0.done(r)
    }

    /// Nothing to do, as for `fsync`: names reach the file system at once,
    /// also after the crash point.
    fn sync_dir(&self, _: PathBuf) -> IoFuture<'static, ()> {
        self.0.done(Ok(()))
    }
}
