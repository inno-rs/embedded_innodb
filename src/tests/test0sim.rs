//! A simulated machine for tests of the whole engine: one thread, paused
//! time, randomness from a seed, and a disk that can lose power.
//!
//! The disk is [`turmoil_fs`]. A write is only *pending* until the file is
//! fsynced, and a new file name until its directory is. [`Disk::power_off`]
//! drops what is pending, except that a random prefix (whole blocks) of
//! each pending write may survive: writes can be lost, torn and reordered.
//!
//! [`Disk`] is an [`IoBackend`] over it. Every operation runs inline on the
//! simulated thread and takes a random simulated time, so that tasks
//! interleave and the power can fail while an operation is running.
//!
//! The disk reports its writes, syncs and power failures as events, to the
//! recorder of the thread that uses it ([`super::test0event`]). They say
//! what is really durable, whatever the engine believes.
//!
//! # What differs from the files of `turmoil-fs` 0.1
//!
//! * It is kinder than a real disk in the ways of [`Reveal`]. Most of them
//!   hide a bug of the engine, which would otherwise hide all others.
//! * An fsync makes everything written to the file durable, also what was
//!   written after the fsync began.
//! * A rename is durable at once: `turmoil-fs` loses sight of writes to a
//!   file whose rename is still pending.
//! * The deletion of a file becomes durable when a file of the same name is
//!   created: `turmoil-fs` would show the old contents in the new file.
//! * `turmoil-fs` knows an open file by its name. A handle whose file was
//!   deleted no longer reaches a new file of that name.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::Notify;
use turmoil_fs::{Fs, FsConfig, shim::std::fs};

use crate::{
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID as FIL_PAGE_SPACE_ID, FIL_PAGE_LSN,
        FIL_PAGE_OFFSET,
    },
    innodb::innodb0types::{Lsn, PageId, UNIV_PAGE_SIZE},
    log::{
        log0block::{log_block_get_data_len, log_block_get_hdr_no},
        log0types::{LOG_BLOCK_SIZE, LOG_FILE_HDR_SIZE},
    },
    mach::mach0data::{mach_read_from_4, mach_read_from_8},
    os::{
        os0file::{CreateMode, OpenFlags, OsError, OsResult},
        os0io::{IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture},
    },
    tests::{test0event::PageImage, test0rules::Plant},
    ut::ut0probe::probe,
};

// ---------------------------------------------------------------------
// Randomness.

/// splitmix64.
#[derive(Debug, Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `n`.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

thread_local! {
    /// The state of the simulated `getrandom` of this thread.
    static ENTROPY: Cell<Option<u64>> = const { Cell::new(None) };
    /// The state of `page_cur_lcg_prng` of this thread.
    static LCG: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Makes the randomness of this thread a function of `seed`. The thread
/// must be new: std asks for the keys of its hash maps only once.
pub(crate) fn seed_thread(seed: u64) {
    ENTROPY.set(Some(seed));
    LCG.set(Some(seed));
}

/// The next number of `page_cur_lcg_prng` in a simulation (otherwise it is
/// a process-wide generator seeded with the time).
pub(crate) fn lcg_step(step: fn(u64) -> u64) -> Option<u64> {
    let x = LCG.get().map(step);
    LCG.set(x);
    x
}

/// Replaces `getrandom` of the C library in the test binary, which std
/// allows for (`std::sys::random::linux`). The keys of every `HashMap`, and
/// so their iteration order, and the seed of Tokio's `select!` come from
/// it. Threads outside a simulation get the kernel's random bytes.
///
/// # Safety
///
/// As `getrandom(2)`: `buf` must be valid for writes of `len` bytes.
#[cfg(not(miri))]
#[unsafe(no_mangle)]
unsafe extern "C" fn getrandom(
    buf: *mut libc::c_void,
    len: libc::size_t,
    flags: libc::c_uint,
) -> libc::ssize_t {
    let Some(seed) = ENTROPY.get() else {
        // SAFETY: the caller's contract is the system call's.
        return unsafe { libc::syscall(libc::SYS_getrandom, buf, len, flags) }
            as libc::ssize_t;
    };
    let mut rng = Rng(seed);
    // SAFETY: `buf` is valid for writes of `len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut(buf.cast(), len) };
    for b in bytes {
        *b = rng.next() as u8;
    }
    ENTROPY.set(Some(rng.0));
    len as libc::ssize_t
}

/// A fast hash to compare runs with.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hash(pub(crate) u64);

impl Hash {
    pub(crate) fn add(&mut self, x: u64) {
        self.0 =
            (self.0.rotate_left(5) ^ x).wrapping_mul(0x517C_C1B7_2722_0A95);
    }

    pub(crate) fn add_bytes(&mut self, b: &[u8]) {
        self.add(b.len() as u64);
        let (words, rest) = b.as_chunks::<8>();
        for w in words {
            self.add(u64::from_le_bytes(*w));
        }
        for x in rest {
            self.add(u64::from(*x));
        }
    }
}

// ---------------------------------------------------------------------
// The disk.

/// An fsync that a test leaves out, to show that the simulation notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skip {
    /// Of the log files.
    Log,
    /// Of the `.ibd` files.
    Data,
    /// Of `ibdata1` after a write to the doublewrite buffer.
    Doublewrite,
}

/// What a run is spared unless a test asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reveal {
    /// A new file is only durable after an fsync of its directory, as POSIX
    /// says. Otherwise any fsync will do, as in practice with the journal
    /// of ext4 or XFS. The engine never syncs a directory, as 1.0.6.
    Names,
    /// The size set with `set_len` is only durable after the next fsync of
    /// any file, as with the journal of ext4 or XFS. Otherwise it is at
    /// once.
    Sizes,
    /// An fsync of a log file is only for that file. Otherwise it is for
    /// all log files.
    Logs,
    /// After a power failure the log files still have, behind the end of
    /// the log, what was written there before. Otherwise the disk erases it
    /// when the log goes on. `scan_log_recs` (log0recovery.rs) can read on
    /// into such old blocks when the log has grown up to them: like 1.0.6,
    /// it accepts a checkpoint number lower than the last one. A run with
    /// an earlier version of this disk lost log that way; no seed is known
    /// that does now.
    LogTail,
    /// After a power failure the doublewrite buffer can have an old and a
    /// new copy of a page. Otherwise the disk erases the old one.
    OldCopies,
    /// The engine does not mark the transactions that rename a table as ones
    /// on the dictionary (not a matter of the disk).
    /// Otherwise the test does.
    DictTrx,
}

/// How the disk behaves, and what else is special about a run.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Options {
    pub(crate) skip: Option<Skip>,
    pub(crate) reveal: Option<Reveal>,
    /// A bug to switch on in the engine.
    pub(crate) plant: Option<Plant>,
    /// Check only the contents of the tables, not the rules.
    pub(crate) only_contents: bool,
    /// Print every operation.
    pub(crate) trace: bool,
}

/// How far the log is durable, from the headers of the blocks written.
#[derive(Debug, Default)]
struct LogProgress {
    /// The blocks not synced since they were last written, by the LSN of
    /// their start.
    unsynced: BTreeMap<Lsn, UnsyncedBlock>,
    /// The end of the log in the last block written.
    written: Lsn,
    /// All of the log up to here is durable.
    synced: Lsn,
}

#[derive(Debug)]
struct UnsyncedBlock {
    file: PathBuf,
    /// How much of the block an earlier sync made durable.
    synced: Lsn,
}

impl LogProgress {
    /// Whole blocks were written to `file`.
    fn write(&mut self, file: &Path, blocks: &[u8]) {
        for block in blocks.chunks_exact(LOG_BLOCK_SIZE) {
            // Blocks are numbered from 1. (The number starts again after
            // 2^30 blocks, which no test writes.) An engine that has lost
            // its log can write an empty one.
            let no = Lsn::from(log_block_get_hdr_no(block));
            let Some(n) = no.checked_sub(1) else { continue };
            let start = n * LOG_BLOCK_SIZE as Lsn;
            let end = start + log_block_get_data_len(block) as Lsn;
            let synced = self.synced.clamp(start, end);
            self.unsynced
                .entry(start)
                .or_insert(UnsyncedBlock { file: file.to_owned(), synced });
            self.written = end;
        }
    }

    /// The files for which `is_it` holds were synced.
    fn sync(&mut self, is_it: impl Fn(&Path) -> bool) {
        self.unsynced.retain(|_, b| !is_it(&b.file));
        let first = self.unsynced.values().next();
        self.synced = first.map_or(self.written, |b| b.synced);
    }

    /// Only what was synced is sure to be left.
    fn power_off(&mut self) {
        self.unsynced.clear();
        self.written = self.synced;
    }
}

/// The pages in a write to a data file. Empty ones don't count.
fn pages_in(buf: &[u8]) -> Vec<PageImage> {
    let field = |page: &[u8], at| mach_read_from_4(&page[at..]);
    buf.chunks_exact(UNIV_PAGE_SIZE)
        .map(|page| PageImage {
            page: PageId {
                space_id: field(page, FIL_PAGE_SPACE_ID),
                page_no: field(page, FIL_PAGE_OFFSET),
            },
            lsn: mach_read_from_8(&page[FIL_PAGE_LSN..]),
        })
        .filter(|image| image.lsn > 0)
        .collect()
}

#[derive(Debug)]
struct State {
    rng: Rng,
    /// Operations started and finished so far.
    steps: u64,
    /// The step at which the power fails.
    fail_at: u64,
    failed: bool,
    /// Every operation, and what survived each power failure.
    hash: Hash,
    /// Names created or deleted since their directory was made durable.
    names: BTreeSet<PathBuf>,
    /// The sizes given to files with `set_len`.
    sizes: BTreeMap<PathBuf, u64>,
    /// The ones in the journal of the file system: durable.
    journal: BTreeMap<PathBuf, u64>,
    /// For each name, whether the file it stands for still exists. Shared
    /// with the open handles.
    alive: BTreeMap<PathBuf, Arc<AtomicBool>>,
    /// Whether the log was not written since the last power failure.
    old_tail: bool,
    /// Whether the last write to `ibdata1` was to the doublewrite buffer.
    in_dblwr: bool,
    /// For each data file, the pages written since it was last synced.
    unsynced_pages: BTreeMap<PathBuf, Vec<PageImage>>,
    log: LogProgress,
}

struct Inner {
    fs: Fs,
    opts: Options,
    st: parking_lot::Mutex<State>,
    power: Notify,
}

/// See the module docs. Clones share the disk.
#[derive(Clone)]
pub(crate) struct Disk(Arc<Inner>);

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Disk")
    }
}

/// Pages of the two doublewrite blocks of `ibdata1`.
const DBLWR_PAGES: std::ops::Range<u64> = 64..192;

fn parent(p: &Path) -> &Path {
    p.parent().expect("absolute path")
}

fn name_is(p: &Path, start: &str) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(start))
}

impl Disk {
    /// An empty disk with the directory `home`. The seed also picks how
    /// writes tear, and how likely the disk writes a file back on its own.
    pub(crate) fn new(seed: u64, home: &Path, opts: Options) -> Disk {
        let mut rng = Rng::new(seed ^ 0xD15C);
        let mut cfg = FsConfig::default();
        if let Some(b) = [None, Some(512), Some(4096)][rng.below(3) as usize] {
            cfg.block_size(b);
        }
        cfg.sync_probability([0.0, 0.02][rng.below(2) as usize]);
        let fs = Fs::builder().config(cfg).seed(rng.next()).build();
        {
            let _g = fs.enter();
            fs::create_dir_all(home).unwrap();
            fs::sync_dir(parent(home)).unwrap();
        }
        Disk(Arc::new(Inner {
            fs,
            opts,
            st: parking_lot::Mutex::new(State {
                rng,
                steps: 0,
                fail_at: u64::MAX,
                failed: false,
                hash: Hash(seed),
                names: BTreeSet::new(),
                sizes: BTreeMap::new(),
                journal: BTreeMap::new(),
                alive: BTreeMap::new(),
                old_tail: false,
                in_dblwr: false,
                unsynced_pages: BTreeMap::new(),
                log: LogProgress::default(),
            }),
            power: Notify::new(),
        }))
    }

    /// Enters the disk's file system on this thread.
    pub(crate) fn enter(&self) -> turmoil_fs::FsEnterGuard {
        self.0.fs.enter()
    }

    pub(crate) fn backend(&self) -> Arc<dyn IoBackend> {
        Arc::new(self.clone())
    }

    /// Fails the power `n` steps from now: every operation from then on
    /// never finishes. An operation has two steps, its start and its end.
    pub(crate) fn fail_after(&self, n: u64) {
        let mut st = self.0.st.lock();
        st.fail_at = st.steps + n;
    }

    /// Fails the power now.
    pub(crate) fn cut_power(&self) {
        self.0.st.lock().failed = true;
        self.0.power.notify_waiters();
    }

    /// Waits for the power to fail.
    pub(crate) async fn failed(&self) {
        let failed = self.0.power.notified();
        if !self.0.st.lock().failed {
            failed.await;
        }
    }

    /// Drops what was not durable, and powers on again.
    pub(crate) fn power_off(&self) {
        self.0.fs.crash();
        self.replay_journal();
        if !self.reveals(Reveal::OldCopies) {
            self.erase_old_copies();
        }
        let hash = self.hash_files();
        let mut st = self.0.st.lock();
        st.hash.add(hash);
        st.fail_at = u64::MAX;
        st.failed = false;
        st.names.clear();
        st.alive.clear();
        st.old_tail = !self.reveals(Reveal::LogTail);
        st.unsynced_pages.clear();
        st.log.power_off();
        probe!(locked, PowerOff {});
        if self.0.opts.trace {
            println!("{} power off, files {hash:016x}", st.steps);
        }
    }

    /// Gives the files that lost their size the one in the journal.
    fn replay_journal(&self) {
        let _g = self.0.fs.enter();
        let mut st = self.0.st.lock();
        st.journal.retain(|path, size| {
            let file = fs::OpenOptions::new().write(true).open(path);
            let Ok(file) = file else { return false };
            if file.metadata().unwrap().len() < *size {
                file.set_len(*size).unwrap();
                file.sync_all().unwrap();
            }
            true
        });
        st.sizes = st.journal.clone();
    }

    /// Erases each copy of a page in the doublewrite buffer that has a
    /// newer one there: makes it an unused page of the buffer.
    fn erase_old_copies(&self) {
        let _g = self.0.fs.enter();
        let mut files = Vec::new();
        self.walk(|path, _| {
            if name_is(path, "ibdata") {
                files.push(path.to_owned());
            }
        });
        for path in files {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut newest = BTreeMap::new();
            for n in DBLWR_PAGES {
                let mut page = vec![0; UNIV_PAGE_SIZE];
                let at = n * UNIV_PAGE_SIZE as u64;
                if file.read_exact_at(&mut page, at).is_err() {
                    return;
                }
                let lsn = mach_read_from_8(&page[FIL_PAGE_LSN..]);
                // A torn copy does not count.
                let end = UNIV_PAGE_SIZE - 4;
                if lsn as u32 != mach_read_from_4(&page[end..]) {
                    continue;
                }
                let id = (
                    mach_read_from_4(&page[FIL_PAGE_SPACE_ID..]),
                    mach_read_from_4(&page[FIL_PAGE_OFFSET..]),
                );
                let Some((old_lsn, old)) = newest.insert(id, (lsn, n)) else {
                    continue;
                };
                let old = if old_lsn > lsn {
                    newest.insert(id, (old_lsn, old));
                    n
                } else {
                    old
                };
                let at = old * UNIV_PAGE_SIZE as u64;
                let unused = |field: usize, x: u32| {
                    file.write_all_at(&x.to_be_bytes(), at + field as u64)
                        .unwrap();
                };
                unused(FIL_PAGE_SPACE_ID, 0);
                unused(FIL_PAGE_OFFSET, old as u32);
            }
            file.sync_all().unwrap();
        }
    }

    /// Erases what follows the log, whose next write is at `offset` of
    /// `path`.
    fn erase_old_tail(&self, path: &Path, offset: u64) {
        // More than one mini-transaction or write has, and less than the
        // engine keeps free.
        let mut left = 512 << 10;
        let mut path = path.to_owned();
        // The first block can have the end of the log.
        let mut at = offset + LOG_BLOCK_SIZE as u64;
        while left > 0 {
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            let len = file.metadata().unwrap().len();
            let n = left.min(len.saturating_sub(at));
            file.write_all_at(&vec![0; n as usize], at).unwrap();
            file.sync_all().unwrap();
            left -= n;
            at = LOG_FILE_HDR_SIZE as u64;
            let other = if name_is(&path, "ib_logfile0") { 1 } else { 0 };
            path.set_file_name(format!("ib_logfile{other}"));
        }
    }

    /// Commits the changes of names and sizes to the journal.
    fn commit_journal(&self) {
        if !self.reveals(Reveal::Names) {
            let dirs: BTreeSet<PathBuf> = {
                let st = self.0.st.lock();
                st.names.iter().map(|p| parent(p).to_owned()).collect()
            };
            for dir in dirs {
                self.sync_dir(&dir);
            }
        }
        let mut st = self.0.st.lock();
        st.journal = st.sizes.clone();
    }

    pub(crate) fn reveals(&self, r: Reveal) -> bool {
        self.0.opts.reveal == Some(r)
    }

    /// Steps so far.
    pub(crate) fn steps(&self) -> u64 {
        self.0.st.lock().steps
    }

    /// A hash of every operation so far, and of the files that were left
    /// after each power failure.
    pub(crate) fn hash(&self) -> u64 {
        self.0.st.lock().hash.0
    }

    /// Calls `f` for every file, in name order; returns the directories.
    fn walk(&self, mut f: impl FnMut(&Path, &fs::File)) -> Vec<PathBuf> {
        let mut dirs = vec![PathBuf::from("/")];
        let mut i = 0;
        while i < dirs.len() {
            let mut names: Vec<_> =
                fs::read_dir(&dirs[i]).unwrap().map(|e| e.unwrap()).collect();
            names.sort_by_key(|e| e.path());
            for e in names {
                if e.file_type().unwrap().is_dir() {
                    dirs.push(e.path());
                } else {
                    f(&e.path(), &fs::File::open(e.path()).unwrap());
                }
            }
            i += 1;
        }
        dirs
    }

    fn hash_files(&self) -> u64 {
        let _g = self.0.fs.enter();
        let mut h = Hash(0);
        self.walk(|path, _| {
            h.add_bytes(path.as_os_str().as_encoded_bytes());
            h.add_bytes(&fs::read(path).unwrap());
        });
        h.0
    }

    /// One step. Never returns once the power has failed.
    async fn step(&self) {
        let failed = {
            let mut st = self.0.st.lock();
            st.steps += 1;
            if st.steps >= st.fail_at && !st.failed {
                st.failed = true;
                self.0.power.notify_waiters();
            }
            st.failed
        };
        if failed {
            std::future::pending::<()>().await;
        }
    }

    /// The start of operation `op` on `path`; `x` is a number that tells it
    /// from others.
    async fn begin(&self, op: &'static str, path: &Path, x: u64) {
        self.step().await;
        let mut st = self.0.st.lock();
        st.hash.add_bytes(op.as_bytes());
        st.hash.add_bytes(path.as_os_str().as_encoded_bytes());
        st.hash.add(x);
        if self.0.opts.trace {
            println!("{} {op} {} {x:x}", st.steps, path.display());
        }
    }

    /// The time operation takes, up to `max_ms`, and its end.
    async fn end(&self, max_ms: u64) {
        let ms = self.0.st.lock().rng.below(max_ms + 1);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        self.step().await;
    }

    /// Makes the names in `dir` durable.
    fn sync_dir(&self, dir: &Path) {
        fs::sync_dir(dir).unwrap();
        let mut st = self.0.st.lock();
        st.names.retain(|p| parent(p) != dir);
    }

    /// Makes the log files in `dir` durable.
    fn sync_logs(&self, dir: &Path) {
        for e in fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if name_is(&path, "ib_logfile") {
                fs::File::open(path).unwrap().sync_all().unwrap();
            }
        }
    }

    /// `path` stands for another file, or none, from now on.
    fn unlink_handles(&self, path: &Path) {
        if let Some(a) = self.0.st.lock().alive.remove(path) {
            a.store(false, Ordering::Relaxed);
        }
    }

    fn open_now(
        &self,
        path: PathBuf,
        mode: CreateMode,
        flags: OpenFlags,
    ) -> OsResult<Arc<dyn IoFile>> {
        let mut o = fs::OpenOptions::new();
        o.read(true).write(true);
        match mode {
            CreateMode::OsFileOpen | CreateMode::OsFileRaw => {}
            CreateMode::OsFileCreate => {
                o.create_new(true);
            }
            // The engine does not use these.
            CreateMode::OsFileCreatePath | CreateMode::OsFileOverwrite => {
                unimplemented!("{mode:?}")
            }
        }
        if mode == CreateMode::OsFileCreate && !fs::exists(&path) {
            // (An earlier file of this name is one that was deleted.)
            if self.0.st.lock().names.contains(&path) {
                self.sync_dir(parent(&path));
            }
            self.0.st.lock().names.insert(path.clone());
        }
        let file =
            o.open(&path).map_err(|e| OsError::new("open", &path, e))?;
        let mut st = self.0.st.lock();
        let alive = st
            .alive
            .entry(path.clone())
            .or_insert_with(|| Arc::new(AtomicBool::new(true)));
        Ok(Arc::new(SimFile(Arc::new(Handle {
            file,
            path,
            sync: flags.sync,
            alive: alive.clone(),
            disk: self.clone(),
        }))))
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
        let d = self.clone();
        Box::pin(async move {
            d.begin("open", &path, mode as u64).await;
            let r = d.open_now(path, mode, flags);
            d.end(0).await;
            r
        })
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("delete", &path, 0).await;
            let r = fs::remove_file(&path)
                .map_err(|e| OsError::new("delete", &path, e));
            if r.is_ok() {
                d.unlink_handles(&path);
                let mut st = d.0.st.lock();
                st.sizes.remove(&path);
                st.unsynced_pages.remove(&path);
                st.names.insert(path);
            }
            d.end(0).await;
            r
        })
    }

    fn read_dir(
        &self,
        path: PathBuf,
    ) -> IoFuture<'static, Vec<(PathBuf, bool)>> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("read_dir", &path, 0).await;
            fs::read_dir(&path)
                .and_then(|dir| {
                    dir.map(|e| {
                        let e = e?;
                        Ok((e.path(), e.file_type()?.is_dir()))
                    })
                    .collect()
                })
                .map_err(|e| OsError::new("read_dir", &path, e))
        })
    }

    fn rename(&self, from: PathBuf, to: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("rename", &from, 0).await;
            fs::rename(&from, &to)
                .map_err(|e| OsError::new("rename", &from, e))?;
            d.sync_dir(parent(&from));
            d.sync_dir(parent(&to));
            d.unlink_handles(&from);
            d.unlink_handles(&to);
            {
                let mut st = d.0.st.lock();
                let State { sizes, journal, .. } = &mut *st;
                for m in [sizes, journal] {
                    if let Some(size) = m.remove(&from) {
                        m.insert(to.clone(), size);
                    }
                }
                if let Some(pages) = st.unsynced_pages.remove(&from) {
                    st.unsynced_pages.insert(to, pages);
                }
            }
            d.end(0).await;
            Ok(())
        })
    }

    fn create_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("create_dir", &path, 0).await;
            // (The error of `turmoil-fs` has no kind.)
            let r = if fs::exists(&path) {
                Err(std::io::ErrorKind::AlreadyExists.into())
            } else {
                fs::create_dir(&path)
            };
            if r.is_ok() {
                d.0.st.lock().names.insert(path.clone());
            }
            d.end(0).await;
            r.map_err(|e| OsError::new("create_dir", &path, e))
        })
    }

    fn remove_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("remove_dir", &path, 0).await;
            let r = fs::remove_dir(&path);
            d.end(0).await;
            r.map_err(|e| OsError::new("remove_dir", &path, e))
        })
    }
}

#[derive(Debug)]
struct Handle {
    file: fs::File,
    path: PathBuf,
    /// Opened with `O_SYNC`.
    sync: bool,
    /// Whether the file still has its name.
    alive: Arc<AtomicBool>,
    disk: Disk,
}

impl Handle {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn err<T>(&self, op: &'static str, r: std::io::Result<T>) -> OsResult<T> {
        r.map_err(|e| OsError::new(op, &self.path, e))
    }

    async fn read(&self, buf: &mut [u8], offset: u64) -> OsResult<()> {
        self.disk.begin("read", &self.path, offset).await;
        self.disk.end(1).await;
        self.err("read", self.file.read_exact_at(buf, offset))
    }

    /// The bytes are pending from the start of the write.
    async fn write(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        let mut h = Hash(offset);
        h.add_bytes(buf);
        self.disk.begin("write", &self.path, h.0).await;
        if self.alive() {
            if name_is(&self.path, "ib_logfile")
                && offset >= LOG_FILE_HDR_SIZE as u64
                && std::mem::take(&mut self.disk.0.st.lock().old_tail)
            {
                self.disk.erase_old_tail(&self.path, offset);
            }
            self.err("write", self.file.write_all_at(buf, offset))?;
            if name_is(&self.path, "ibdata") {
                let page = offset / UNIV_PAGE_SIZE as u64;
                self.disk.0.st.lock().in_dblwr = DBLWR_PAGES.contains(&page);
            }
            self.report_write(buf, offset);
        }
        self.disk.end(2).await;
        if self.sync {
            self.sync_now()?;
        }
        Ok(())
    }

    fn report_write(&self, buf: &[u8], offset: u64) {
        let mut st = self.disk.0.st.lock();
        let mut pages = Vec::new();
        if name_is(&self.path, "ib_logfile") {
            if offset >= LOG_FILE_HDR_SIZE as u64 {
                st.log.write(&self.path, buf);
            }
        } else {
            pages = pages_in(buf);
            // In `ibdata1` they can also be copies, in the doublewrite
            // buffer.
            let first = (offset / UNIV_PAGE_SIZE as u64) as u32;
            let places = first..first + (buf.len() / UNIV_PAGE_SIZE) as u32;
            let copies = name_is(&self.path, "ibdata");
            let at_home = pages.iter().filter(|image| {
                let PageId { space_id, page_no } = image.page;
                places.contains(&page_no) && (!copies || space_id == 0)
            });
            let file = self.path.clone();
            st.unsynced_pages.entry(file).or_default().extend(at_home);
        }
        probe!(
            locked,
            DiskWrite {
                file: self.path.clone(),
                offset,
                len: buf.len(),
                pages
            }
        );
    }

    fn report_sync(&self) {
        let mut st = self.disk.0.st.lock();
        let pages = st.unsynced_pages.remove(&self.path).unwrap_or_default();
        probe!(locked, FileSynced { file: self.path.clone(), pages });
        if name_is(&self.path, "ib_logfile") {
            // See `Reveal::Logs`.
            let all = !self.disk.reveals(Reveal::Logs);
            st.log.sync(|file| all || file == self.path);
            probe!(locked, LogSynced { up_to: st.log.synced });
        }
    }

    async fn fsync(&self) -> OsResult<()> {
        self.disk.begin("fsync", &self.path, 0).await;
        self.disk.end(6).await;
        self.sync_now()
    }

    fn sync_now(&self) -> OsResult<()> {
        let is_log = name_is(&self.path, "ib_logfile");
        let skipped = match self.disk.0.opts.skip {
            Some(Skip::Log) => is_log,
            Some(Skip::Data) => {
                self.path.extension().is_some_and(|e| e == "ibd")
            }
            Some(Skip::Doublewrite) => {
                name_is(&self.path, "ibdata") && self.disk.0.st.lock().in_dblwr
            }
            None => false,
        };
        if skipped || !self.alive() {
            return Ok(());
        }
        self.err("fsync", self.file.sync_all())?;
        if is_log && !self.disk.reveals(Reveal::Logs) {
            self.disk.sync_logs(parent(&self.path));
        }
        self.disk.commit_journal();
        self.report_sync();
        Ok(())
    }

    async fn set_len(&self, size: u64) -> OsResult<()> {
        self.disk.begin("set_len", &self.path, size).await;
        if self.alive() {
            let len = self.err("size", self.file.metadata())?.len();
            // `turmoil-fs` would show the old bytes again after a file
            // that was cut grows.
            assert!(size >= len, "a file is cut: not simulated");
            self.err("set_len", self.file.set_len(size))?;
            let mut st = self.disk.0.st.lock();
            st.sizes.insert(self.path.clone(), size);
            if !self.disk.reveals(Reveal::Sizes) {
                st.journal.insert(self.path.clone(), size);
            }
        }
        self.disk.end(0).await;
        Ok(())
    }
}

#[derive(Debug)]
struct SimFile(Arc<Handle>);

impl IoFile for SimFile {
    fn path(&self) -> &Path {
        &self.0.path
    }

    fn read_exact_at(
        &self,
        mut buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let h = self.0.clone();
        Box::pin(async move {
            h.read(&mut buf, offset).await?;
            Ok(buf)
        })
    }

    fn write_all_at(
        &self,
        buf: Vec<u8>,
        offset: u64,
    ) -> IoFuture<'static, Vec<u8>> {
        let h = self.0.clone();
        Box::pin(async move {
            h.write(&buf, offset).await?;
            Ok(buf)
        })
    }

    unsafe fn read_exact_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let h = self.0.clone();
        RawIoFuture::from_polled(Box::pin(async move {
            let mut bytes = vec![0; buf.len()];
            h.read(&mut bytes, offset).await?;
            // SAFETY: the caller guarantees that `buf` is valid for writes
            // and not used by others until this future completes; it is
            // only written here, while the future is polled.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    buf.as_ptr(),
                    bytes.len(),
                );
            }
            Ok(())
        }))
    }

    unsafe fn write_all_at_raw(
        &self,
        buf: RawBuf,
        offset: u64,
    ) -> RawIoFuture {
        let h = self.0.clone();
        // SAFETY: the caller guarantees that `buf` is valid for reads.
        let bytes =
            unsafe { std::slice::from_raw_parts(buf.as_ptr(), buf.len()) }
                .to_vec();
        RawIoFuture::from_polled(Box::pin(async move {
            h.write(&bytes, offset).await
        }))
    }

    fn size(&self) -> IoFuture<'static, u64> {
        let h = self.0.clone();
        Box::pin(async move { Ok(h.err("size", h.file.metadata())?.len()) })
    }

    fn set_len(&self, size: u64) -> IoFuture<'static, ()> {
        let h = self.0.clone();
        Box::pin(async move { h.set_len(size).await })
    }

    fn fsync(&self) -> IoFuture<'static, ()> {
        let h = self.0.clone();
        Box::pin(async move { h.fsync().await })
    }
}
