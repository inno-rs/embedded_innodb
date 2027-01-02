//! A simulated machine for tests of the whole engine: one thread, paused
//! time, randomness from a seed, and a disk that can lose power.
//!
//! The disk is [`turmoil_fs`]. A write is only *pending* until the file is
//! fsynced, and a new file name until its directory is. [`Disk::power_off`]
//! drops what is pending, except that a random prefix (whole blocks) of
//! each pending write may survive: writes can be lost, torn and reordered.
//! [`Disk::kill`] ends the process only, and keeps it all pending.
//!
//! Operations can also fail ([`Disk::fail`]), and the disk can be full
//! ([`Disk::fill`]). A failed fsync is as on Linux: the error is reported
//! once, and what was written before it counts as clean from then on. It can
//! still be read, and the next fsync succeeds, but some of it never reaches
//! the disk unless it is written again.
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
//! * The size that a file was given is durable after the next fsync of any
//!   file, as with the journal of ext4 or XFS.
//! * An fsync makes everything written to the file durable, also what was
//!   written after the fsync began.
//! * `turmoil-fs` loses sight of writes to a file whose rename is still
//!   pending. So the rename is done at once, and a power failure takes it back
//!   if the directory of the new name was not synced. If the one of the old
//!   name was, the file is lost.
//! * In `turmoil-fs` an fsync of a directory also makes its own name durable.
//!   Here a power failure deletes a directory whose parent was not synced.
//! * The deletion of a file becomes durable when a file of the same name is
//!   created: `turmoil-fs` would show the old contents in the new file.
//! * `turmoil-fs` knows an open file by its name. A handle whose file was
//!   deleted no longer reaches a new file of that name.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};
use turmoil_fs::{Fs, FsConfig, shim::std::fs};

use crate::{
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID as FIL_PAGE_SPACE_ID, FIL_PAGE_LSN,
        FIL_PAGE_OFFSET,
    },
    innodb::innodb0types::{Lsn, PageId, UNIV_PAGE_SIZE},
    log::{
        log0block::{log_block_get_data_len, log_block_get_hdr_no},
        log0types::{
            LOG_BLOCK_SIZE, LOG_CHECKPOINT_1, LOG_CHECKPOINT_2,
            LOG_CHECKPOINT_LSN, LOG_FILE_HDR_SIZE,
        },
    },
    mach::mach0data::{mach_read_from_4, mach_read_from_8},
    os::{
        os0file::{CreateMode, OpenFlags, OsError, OsResult},
        os0io::{IoBackend, IoFile, IoFuture, RawBuf, RawIoFuture},
    },
    srv::PageFormat,
    tests::{
        DBLWR_PAGES,
        test0event::PageImage,
        test0rules::{Plant, is_planted},
    },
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
#[cfg(all(test, not(miri)))]
#[unsafe(no_mangle)]
unsafe extern "C" fn getrandom(
    buf: *mut libc::c_void,
    len: libc::size_t,
    flags: libc::c_uint,
) -> libc::ssize_t {
    // SAFETY: the caller's contract is the same.
    unsafe { simulated_getrandom(buf, len, flags) }
}

/// The body of `getrandom`. (`harness` has a `getrandom` of its own that
/// calls it, because one in this library would also get into programs that
/// are built together with `harness`.)
///
/// # Safety
///
/// As `getrandom(2)`: `buf` must be valid for writes of `len` bytes.
pub(crate) unsafe fn simulated_getrandom(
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

/// The newest checkpoint in `bytes`, written at `offset` to a log file.
fn checkpoint_in(offset: u64, bytes: &[u8]) -> Option<Lsn> {
    let slots = [LOG_CHECKPOINT_1, LOG_CHECKPOINT_2];
    let lsns = slots.iter().filter_map(|slot| {
        let at = slot.checked_sub(offset as usize)? + LOG_CHECKPOINT_LSN;
        let lsn = bytes.get(at..at + 8)?;
        Some(Lsn::from_be_bytes(lsn.try_into().unwrap()))
    });
    lsns.max().filter(|lsn| *lsn > 0)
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
        // The hasher of the standard library is optimised, also in a build
        // of ours without optimisation, and has the same keys in each run.
        let mut h = std::hash::DefaultHasher::new();
        std::hash::Hasher::write(&mut h, b);
        self.add(std::hash::Hasher::finish(&h));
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
    /// Of directories.
    Names,
}

/// How the disk behaves, and what else is special about a run.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Options {
    pub(crate) skip: Option<Skip>,
    /// A bug to switch on in the engine.
    pub(crate) plant: Option<Plant>,
    /// Fail the power at the moment of this run
    /// ([`super::test0moments`]), not at a random step.
    pub(crate) at_moment: bool,
    /// Read in old views during the work.
    pub(crate) readers: bool,
    /// The log has only half the size, the values are larger, and only the
    /// engine itself asks for checkpoints. So the log is often full.
    pub(crate) small_log: bool,
    /// Use the pool that can be resized, and do so during the work.
    pub(crate) resizes: bool,
    /// The tasks that change tables work as C calls do, on threads that may
    /// wait for the disk.
    pub(crate) own_threads: bool,
    /// Between two steps of a statement others run, or the power fails
    /// ([`super::test0sim_engine`], `between_steps`), and steps don't find some
    /// of their pages ([`super::test0missing`]).
    pub(crate) steps: bool,
    /// The work is that of [`super::test0sim_ddl`].
    pub(crate) ddl: bool,
    /// The page format of new indexes. Otherwise the environment decides.
    pub(crate) format: Option<PageFormat>,
    /// New indexes get another page format after each start.
    pub(crate) mixed: bool,
    /// Check only the contents of the tables, not the rules.
    pub(crate) only_contents: bool,
    /// The run has I/O errors.
    pub(crate) errors: Option<Errors>,
    /// The file system can't reserve space: a file that grows takes none
    /// until something is written there.
    pub(crate) sparse: bool,
    /// Print every operation.
    pub(crate) trace: bool,
    /// Leave the files out of the hash, which takes time. For tests that
    /// don't compare runs.
    pub(crate) no_hash: bool,
}

/// Which operations can fail in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Errors {
    /// Any but reads.
    NoReads,
    /// Any.
    All,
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
    /// Which log is at each place of the files: the end of the block.
    places: BTreeMap<(PathBuf, u64), Lsn>,
    /// The file with the checkpoints, and the newest one that was written to
    /// it since its last sync.
    checkpoint: Option<(PathBuf, Lsn)>,
}

#[derive(Debug)]
struct UnsyncedBlock {
    file: PathBuf,
    /// How much of the block an earlier sync made durable.
    synced: Lsn,
    /// An fsync has failed since: a later one does not help.
    lost: bool,
}

impl LogProgress {
    /// Whole blocks were written to `file`. Returns the end of the older
    /// log that was there.
    fn write(
        &mut self,
        file: &Path,
        offset: u64,
        blocks: &[u8],
    ) -> Option<Lsn> {
        let mut overwritten = None;
        let blocks = blocks.as_chunks::<LOG_BLOCK_SIZE>().0;
        for (i, block) in blocks.iter().enumerate() {
            // Blocks are numbered from 1. (The number starts again after
            // 2^30 blocks, which no test writes.) An engine that has lost
            // its log can write an empty one.
            let no = Lsn::from(log_block_get_hdr_no(block));
            let Some(n) = no.checked_sub(1) else { continue };
            let start = n * LOG_BLOCK_SIZE as Lsn;
            let end = start + log_block_get_data_len(block) as Lsn;
            let place = offset + (i * LOG_BLOCK_SIZE) as u64;
            let block_end = start + LOG_BLOCK_SIZE as Lsn;
            let old = self.places.insert((file.to_owned(), place), block_end);
            overwritten = overwritten.max(old.filter(|old| *old < block_end));
            if end <= self.synced {
                // Recovery writes the same again.
                continue;
            }
            let synced = self.synced.clamp(start, end);
            let file = file.to_owned();
            self.unsynced
                .entry(start)
                .or_insert(UnsyncedBlock { file, synced, lost: false })
                .lost = false;
            self.written = end;
        }
        overwritten
    }

    /// The start of a log file was written, where the checkpoints are.
    fn write_checkpoint(&mut self, file: &Path, offset: u64, bytes: &[u8]) {
        if let Some(lsn) = checkpoint_in(offset, bytes) {
            self.checkpoint = Some((file.to_owned(), lsn));
        }
    }

    /// `file` was synced. Returns the checkpoint that is durable now, if it
    /// is a new one.
    fn sync_checkpoint(&mut self, file: &Path) -> Option<Lsn> {
        Some(self.checkpoint.take_if(|(f, _)| f == file)?.1)
    }

    /// `file` was synced.
    fn sync(&mut self, file: &Path) {
        self.unsynced.retain(|_, b| b.file != file || b.lost);
        let first = self.unsynced.values().next();
        self.synced = first.map_or(self.written, |b| b.synced);
    }

    /// An fsync of `file` has failed.
    fn lose(&mut self, file: &Path) {
        for b in self.unsynced.values_mut().filter(|b| b.file == file) {
            b.lost = true;
        }
        self.checkpoint.take_if(|(f, _)| f == file);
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
    buf.as_chunks::<UNIV_PAGE_SIZE>()
        .0
        .iter()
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

/// Operations that fail: the `times` ones after the next `skip`.
#[derive(Debug)]
struct Fault {
    /// Its name, as in [`Disk::begin`].
    op: &'static str,
    /// A part of the path.
    file: String,
    skip: u64,
    times: u64,
}

/// The size of a page of the page cache.
const BLOCK: usize = 4096;

/// How the page cache differs from the disk, for one file. Only kept if the
/// disk can fail. Blocks are numbered from the start of the file.
#[derive(Debug, Default)]
struct Cached {
    /// The blocks that were written or reserved. The others take no space.
    used: BTreeSet<u64>,
    /// Those written since the last fsync, as they were before.
    dirty: BTreeMap<u64, Vec<u8>>,
    /// Those that a failed fsync has lost.
    lost: BTreeMap<u64, LostBlock>,
}

#[derive(Debug)]
struct LostBlock {
    on_disk: Vec<u8>,
    in_cache: Vec<u8>,
    /// Written again since.
    dirty: bool,
}

/// Block `n` of `file`; zeros after the end of the file.
fn read_block(file: &fs::File, n: u64) -> Vec<u8> {
    let start = n * BLOCK as u64;
    let len = file.metadata().unwrap().len().saturating_sub(start);
    let mut block = vec![0; BLOCK];
    let len = BLOCK.min(len as usize);
    file.read_exact_at(&mut block[..len], start).unwrap();
    block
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
    /// The renames since the directory of the new name was made durable.
    renames: Vec<(PathBuf, PathBuf)>,
    /// The new names of those whose old name is gone durably.
    homeless: BTreeSet<PathBuf>,
    /// What was in the files deleted since then, with `replaced`.
    deleted: Files,
    /// The sizes given to files with `set_len`.
    sizes: BTreeMap<PathBuf, u64>,
    /// The ones in the journal of the file system: durable.
    journal: BTreeMap<PathBuf, u64>,
    /// For each name, whether the file it stands for still exists. Shared
    /// with the open handles.
    alive: BTreeMap<PathBuf, Arc<AtomicBool>>,
    /// Whether the last write to `ibdata1` was to the doublewrite buffer.
    in_dblwr: bool,
    /// For each data file, the pages written since it was last synced.
    unsynced_pages: BTreeMap<PathBuf, Vec<PageImage>>,
    log: LogProgress,
    /// For each file, what the writes since its last sync have replaced, if
    /// a test wants [`Disk::files_after_power_failure`].
    replaced: Option<BTreeMap<PathBuf, Vec<Replaced>>>,
    faults: Vec<Fault>,
    /// How many operations have failed since the last restart.
    n_errors: u64,
    /// When a write or fsync of the log failed first since then.
    log_failed_at: Option<Instant>,
    /// The files that get no more space after so many blocks.
    full: Option<(String, u64)>,
    /// Then an old block needs space too, as on a file system that never
    /// writes in place.
    copies_on_write: bool,
    /// The error of an operation that finds no space.
    full_error: libc::c_int,
    cached: BTreeMap<PathBuf, Cached>,
}

/// What a write has replaced.
#[derive(Debug)]
struct Replaced {
    offset: usize,
    old: Vec<u8>,
}

impl State {
    fn error(
        &mut self,
        op: &'static str,
        path: &Path,
        code: libc::c_int,
    ) -> OsError {
        self.n_errors += 1;
        if name_is(path, "ib_logfile") && op != "read" {
            self.log_failed_at.get_or_insert_with(Instant::now);
        }
        println!("{} {op} {} fails: {code}", self.steps, path.display());
        OsError::new(op, path, std::io::Error::from_raw_os_error(code))
    }

    /// What is known about `from` is true for `to` now.
    fn rename(&mut self, from: &Path, to: &Path) {
        for m in [&mut self.sizes, &mut self.journal] {
            if let Some(size) = m.remove(from) {
                m.insert(to.to_owned(), size);
            }
        }
        if let Some(pages) = self.unsynced_pages.remove(from) {
            self.unsynced_pages.insert(to.to_owned(), pages);
        }
        if let Some(c) = self.cached.remove(from) {
            self.cached.insert(to.to_owned(), c);
        }
        if self.homeless.remove(from) {
            self.homeless.insert(to.to_owned());
        }
    }
}

struct Inner {
    fs: Fs,
    opts: Options,
    st: parking_lot::Mutex<State>,
    power: Notify,
}

/// The contents of all files.
pub(crate) type Files = BTreeMap<PathBuf, Vec<u8>>;

/// See the module docs. Clones share the disk.
#[derive(Clone)]
pub(crate) struct Disk(Arc<Inner>);

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Disk")
    }
}

fn parent(p: &Path) -> &Path {
    p.parent().expect("absolute path")
}

pub(crate) fn name_is(p: &Path, start: &str) -> bool {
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
                renames: Vec::new(),
                homeless: BTreeSet::new(),
                deleted: Files::new(),
                sizes: BTreeMap::new(),
                journal: BTreeMap::new(),
                alive: BTreeMap::new(),
                in_dblwr: false,
                unsynced_pages: BTreeMap::new(),
                log: LogProgress::default(),
                faults: Vec::new(),
                n_errors: 0,
                log_failed_at: None,
                full: None,
                full_error: libc::ENOSPC,
                copies_on_write: false,
                cached: BTreeMap::new(),
                replaced: None,
            }),
            power: Notify::new(),
        }))
    }

    pub(crate) fn options(&self) -> Options {
        self.0.opts
    }

    /// The files, as they are now.
    pub(crate) fn files(&self) -> Files {
        let _g = self.0.fs.enter();
        let mut files = Files::new();
        self.walk(|path, _| {
            files.insert(path.to_owned(), fs::read(path).unwrap());
        });
        files
    }

    /// From now on the disk remembers what
    /// [`Disk::files_after_power_failure`] needs. What was written before
    /// counts as durable.
    pub(crate) fn remember_replaced(&self) {
        self.0.st.lock().replaced = Some(BTreeMap::new());
    }

    /// The files that a power failure would leave now. The disk goes on
    /// meanwhile, unlike after [`Disk::power_off`], so that one run can have
    /// many power failures. Of each write that is not synced, any part of
    /// the sectors can be there, which `rng` chooses, and any of the names
    /// that are not synced.
    pub(crate) fn files_after_power_failure(&self, rng: &mut Rng) -> Files {
        self.files_after(rng, false)
    }

    /// The same, but nothing is there of any write that is not synced. A start
    /// repairs a page that is there in part from its copy, so this shows best
    /// that an fsync is missing.
    pub(crate) fn files_without_unsynced_writes(
        &self,
        rng: &mut Rng,
    ) -> Files {
        self.files_after(rng, true)
    }

    fn files_after(&self, rng: &mut Rng, no_unsynced: bool) -> Files {
        const SECTOR: usize = 512;
        let mut files = self.files();
        let st = self.0.st.lock();
        files.retain(|path, _| !st.names.contains(path) || rng.below(4) == 0);
        for (path, writes) in st.replaced.as_ref().unwrap() {
            let Some(file) = files.get_mut(path) else { continue };
            // Sectors for which a newer write is there.
            let mut there = BTreeSet::new();
            for Replaced { offset, old } in writes.iter().rev() {
                // All of it, nothing, or some.
                let of_4 = match no_unsynced {
                    true => 0,
                    false => [0, 4, 1, 2, 3][rng.below(5) as usize],
                };
                for (i, old) in old.chunks(SECTOR).enumerate() {
                    let at = offset + i * SECTOR;
                    if rng.below(4) < of_4 {
                        there.insert(at);
                    } else if !there.contains(&at) {
                        file[at..at + old.len()].copy_from_slice(old);
                    }
                }
            }
        }
        for (path, size) in &st.sizes {
            if st.journal.get(path) != Some(size)
                && let Some(file) = files.get_mut(path)
            {
                file.truncate(st.journal.get(path).map_or(0, |s| *s as usize));
            }
        }
        for (from, to) in st.renames.iter().rev() {
            if rng.below(4) > 0
                && !files.contains_key(from)
                && let Some(file) = files.remove(to)
            {
                files.insert(from.clone(), file);
            }
        }
        for (path, contents) in &st.deleted {
            if rng.below(4) > 0 {
                files.entry(path.clone()).or_insert_with(|| contents.clone());
            }
        }
        files
    }

    /// The names of all files.
    pub(crate) fn file_names(&self) -> Vec<PathBuf> {
        let _g = self.0.fs.enter();
        let mut names = Vec::new();
        self.walk(|path, _| names.push(path.to_owned()));
        names
    }

    /// A new disk with `files`, all of them durable.
    pub(crate) fn with_files(
        home: &Path,
        files: &Files,
        opts: Options,
    ) -> Disk {
        let opts = Options { no_hash: true, ..opts };
        let disk = Disk::new(1, home, opts);
        let _g = disk.enter();
        for (path, contents) in files {
            fs::create_dir_all(parent(path)).unwrap();
            let file = fs::File::create(path).unwrap();
            file.set_len(contents.len() as u64).unwrap();
            // Most of it was never written.
            let empty = [0; UNIV_PAGE_SIZE];
            for (i, page) in contents.chunks(UNIV_PAGE_SIZE).enumerate() {
                if page != &empty[..page.len()] {
                    let at = (i * UNIV_PAGE_SIZE) as u64;
                    file.write_all_at(page, at).unwrap();
                }
            }
            file.sync_all().unwrap();
            for dir in path.ancestors().skip(1) {
                fs::sync_dir(dir).unwrap();
            }
            let mut st = disk.0.st.lock();
            st.sizes.insert(path.clone(), contents.len() as u64);
            st.journal = st.sizes.clone();
        }
        disk.clone()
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

    /// Lets operations `op` on files with `file` in their path fail, `times`
    /// of them after the next `skip`. Needs [`Options::errors`].
    pub(crate) fn fail(
        &self,
        op: &'static str,
        file: &str,
        skip: u64,
        times: u64,
    ) {
        assert!(self.0.opts.errors.is_some());
        let file = file.to_owned();
        self.0.st.lock().faults.push(Fault { op, file, skip, times });
    }

    /// From now on there is only space for `n` more blocks of files with
    /// `file` in their path, and for what was written or reserved before.
    pub(crate) fn fill(&self, file: &str, n: u64) {
        assert!(self.0.opts.errors.is_some());
        let mut st = self.0.st.lock();
        st.full = Some((file.to_owned(), n));
        st.copies_on_write = false;
    }

    /// The same, but what was written before needs space again.
    pub(crate) fn fill_with_copies(&self, file: &str, n: u64) {
        self.fill(file, n);
        self.0.st.lock().copies_on_write = true;
    }

    /// From now on a full disk fails as if the quota of the user were
    /// exceeded.
    pub(crate) fn full_by_quota(&self) {
        self.0.st.lock().full_error = libc::EDQUOT;
    }

    /// Lets a few random operations fail, or the disk be full for a while.
    pub(crate) fn fail_at_random(&self) {
        let mut st = self.0.st.lock();
        let reads = self.0.opts.errors == Some(Errors::All);
        let ops = [
            "write", "fsync", "write", "fsync", "set_len", "delete", "rename",
            "sync_dir", "open", "read", "read",
        ];
        for _ in 0..1 + st.rng.below(3) {
            let op = ops[st.rng.below(if reads { 11 } else { 9 }) as usize];
            let file = ["", "", "ib_logfile", "ibdata", ".ibd"]
                [st.rng.below(5) as usize];
            let skip = 1 << st.rng.below(10);
            let skip = st.rng.below(skip);
            let times = [1, 1, 5, u64::MAX][st.rng.below(4) as usize];
            st.faults.push(Fault { op, file: file.into(), skip, times });
        }
        let left = st.rng.below(50);
        st.full = (st.rng.below(8) == 0).then(|| (String::new(), left));
        st.copies_on_write = st.rng.below(2) == 0;
    }

    /// Deletes `path` for good, as somebody does while the engine is off.
    pub(crate) fn remove(&self, path: &Path) {
        let _g = self.enter();
        fs::remove_file(path).unwrap();
        self.unlink_handles(path);
        let mut st = self.0.st.lock();
        st.cached.remove(path);
        st.sizes.remove(path);
        st.unsynced_pages.remove(path);
        drop(st);
        self.sync_dir(parent(path)).unwrap();
    }

    /// The names of the files in `dir`.
    pub(crate) fn names_in(&self, dir: &Path) -> BTreeSet<String> {
        let _g = self.enter();
        let name = |e: std::io::Result<fs::DirEntry>| {
            e.unwrap().file_name().to_string_lossy().into_owned()
        };
        fs::read_dir(dir).unwrap().map(name).collect()
    }

    /// From now on nothing fails, and there is space.
    pub(crate) fn repair(&self) {
        let mut st = self.0.st.lock();
        st.faults.clear();
        st.full = None;
    }

    /// How many operations have failed since the last restart.
    pub(crate) fn n_errors(&self) -> u64 {
        self.0.st.lock().n_errors
    }

    /// When the log of this engine failed. It writes nothing after that.
    pub(crate) fn log_failed_at(&self) -> Option<Instant> {
        self.0.st.lock().log_failed_at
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

    /// Runs `work` and everything it starts until it ends, or until the power
    /// fails, which gives the time of that. Then all of it stops where it is.
    pub(crate) fn live<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> Result<T, Instant> {
        // Dropping it would run code that a machine without power does not.
        self.run(work, std::mem::forget)
    }

    /// [`Disk::live`], but frees the memory once `off` has switched the
    /// machine off. What the destructors do then no longer reaches the disk.
    #[cfg(test)]
    pub(crate) fn live_and_free<T>(
        &self,
        work: impl Future<Output = T>,
        off: impl FnOnce(),
    ) -> Result<T, Instant> {
        self.run(work, |left| {
            off();
            // The work can have stopped in the middle of a change. Destructors
            // don't complain of that while the thread unwinds.
            let unwind = std::panic::AssertUnwindSafe(|| {
                let _left = left;
                std::panic::resume_unwind(Box::new(()));
            });
            crate::tests::test0event::unheard(|| {
                std::panic::catch_unwind(unwind).unwrap_err();
            });
        })
    }

    /// Runs `work`, and gives the runtime to `end`, with what is left in it.
    fn run<T, F: Future<Output = T>>(
        &self,
        work: F,
        end: impl FnOnce((tokio::runtime::Runtime, Pin<Box<F>>)),
    ) -> Result<T, Instant> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _files = self.enter();
        let mut work = Box::pin(work);
        let result = rt.block_on(async {
            tokio::select! {
                biased;
                _ = self.failed() => Err(Instant::now()),
                result = &mut work => Ok(result),
                // Everything waits for something that never comes.
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {
                    panic!("the engine hangs")
                }
            }
        });
        end((rt, work));
        result
    }

    /// Drops what was not durable, and powers on again.
    pub(crate) fn power_off(&self) {
        self.0.fs.crash();
        self.lose_names();
        self.undo_renames();
        self.replay_journal();
        self.forget_cached();
        {
            let mut st = self.0.st.lock();
            st.names.clear();
            st.unsynced_pages.clear();
            st.deleted.clear();
            st.log.power_off();
            // An unsynced checkpoint may have reached the disk or not.
            if let Some((file, _)) = st.log.checkpoint.take() {
                let _g = self.0.fs.enter();
                let bytes = fs::read(file).unwrap_or_default();
                if let Some(lsn) = checkpoint_in(0, &bytes) {
                    probe!(locked, CheckpointSynced { lsn });
                }
            }
        }
        self.restart(false);
    }

    /// Kills the process instead: all that it wrote is still there, but no
    /// more durable than before.
    pub(crate) fn kill(&self) {
        self.restart(true);
    }

    /// Without power nothing is left of blocks that never reached the disk.
    fn forget_cached(&self) {
        let _g = self.0.fs.enter();
        for (path, c) in &mut self.0.st.lock().cached {
            c.dirty.clear();
            let lost = std::mem::take(&mut c.lost);
            let file =
                fs::OpenOptions::new().read(true).write(true).open(path);
            let Ok(file) = file else { continue };
            for (n, block) in lost {
                // (Or something was written over it, and has survived.)
                if read_block(&file, n) == block.in_cache {
                    let start = n * BLOCK as u64;
                    file.write_all_at(&block.on_disk, start).unwrap();
                }
            }
            file.sync_all().unwrap();
        }
    }

    fn restart(&self, killed: bool) {
        self.repair();
        let hash = if self.0.opts.no_hash { 0 } else { self.hash_files() };
        let mut st = self.0.st.lock();
        st.hash.add(hash);
        st.fail_at = u64::MAX;
        st.failed = false;
        st.n_errors = 0;
        st.log_failed_at = None;
        st.alive.clear();
        let unsynced_log = !st.log.unsynced.is_empty();
        let unsynced_pages = st.unsynced_pages.values().any(|p| !p.is_empty());
        probe!(locked, EngineDied { unsynced_log, unsynced_pages });
        if self.0.opts.trace {
            let why = if killed { "kill" } else { "power off" };
            println!("{} {why}, files {hash:016x}", st.steps);
        }
    }

    /// Deletes the directories that no fsync made durable, and the files of
    /// [`State::homeless`].
    fn lose_names(&self) {
        let _g = self.0.fs.enter();
        let mut st = self.0.st.lock();
        for path in std::mem::take(&mut st.homeless) {
            if fs::exists(&path) {
                println!("the power failure loses {}", path.display());
                fs::remove_file(&path).unwrap();
                fs::sync_dir(parent(&path)).unwrap();
            }
        }
        for path in &st.names {
            if fs::read_dir(path).is_ok() {
                println!("the power failure loses {}", path.display());
                fs::remove_dir_all(path).unwrap();
                fs::sync_dir(parent(path)).unwrap();
            }
        }
    }

    /// Takes the renames back whose directory was not synced, or some of them.
    fn undo_renames(&self) {
        let _g = self.0.fs.enter();
        let mut st = self.0.st.lock();
        for (from, to) in std::mem::take(&mut st.renames).into_iter().rev() {
            if st.rng.below(4) > 0 && fs::exists(&to) && !fs::exists(&from) {
                fs::rename(&to, &from).unwrap();
                fs::sync_dir(parent(&from)).unwrap();
                fs::sync_dir(parent(&to)).unwrap();
                st.rename(&to, &from);
            }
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

    /// Commits the changes of sizes to the journal.
    fn commit_journal(&self) {
        let mut st = self.0.st.lock();
        st.journal = st.sizes.clone();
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
    /// from others. An error if the operation is to fail.
    async fn begin(
        &self,
        op: &'static str,
        path: &Path,
        x: u64,
    ) -> OsResult<()> {
        self.step().await;
        let mut st = self.0.st.lock();
        st.hash.add_bytes(op.as_bytes());
        st.hash.add_bytes(path.as_os_str().as_encoded_bytes());
        st.hash.add(x);
        if self.0.opts.trace {
            println!("{} {op} {} {x:x}", st.steps, path.display());
        }
        let mut fails = false;
        for f in &mut st.faults {
            if f.op != op || !path.to_string_lossy().contains(&f.file) {
                continue;
            }
            if f.skip > 0 {
                f.skip -= 1;
            } else if f.times > 0 {
                f.times -= 1;
                fails = true;
            }
        }
        if fails {
            // Only here a file gets more space on its own.
            let full = op == "set_len";
            let code = if full { libc::ENOSPC } else { libc::EIO };
            return Err(st.error(op, path, code));
        }
        Ok(())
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
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        fs::sync_dir(dir)?;
        let mut st = self.0.st.lock();
        st.names.retain(|p| parent(p) != dir);
        st.renames.retain(|(_, to)| parent(to) != dir);
        st.homeless.retain(|to| parent(to) != dir);
        let State { renames, homeless, .. } = &mut *st;
        let gone = renames.iter().filter(|(from, _)| parent(from) == dir);
        homeless.extend(gone.map(|(_, to)| to.clone()));
        st.deleted.retain(|p, _| parent(p) != dir);
        Ok(())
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
                self.sync_dir(parent(&path)).unwrap();
            }
            self.0.st.lock().names.insert(path.clone());
            probe!(locked, FileCreated { file: path.clone() });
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
            d.begin("open", &path, mode as u64).await?;
            let r = d.open_now(path, mode, flags);
            probe!(stop);
            d.end(0).await;
            r
        })
    }

    fn delete(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("delete", &path, 0).await?;
            let contents = d.0.st.lock().replaced.is_some();
            let contents = contents.then(|| fs::read(&path).ok()).flatten();
            // `turmoil-fs` would give what isn't durable, such as the length,
            // to the next file of this name.
            let r = fs::File::open(&path)
                .and_then(|f| f.sync_all())
                .and_then(|()| fs::remove_file(&path))
                .map_err(|e| OsError::new("delete", &path, e));
            if r.is_ok() {
                d.unlink_handles(&path);
                let mut st = d.0.st.lock();
                st.cached.remove(&path);
                st.sizes.remove(&path);
                st.unsynced_pages.remove(&path);
                if let Some(replaced) = &mut st.replaced {
                    replaced.remove(&path);
                }
                if !st.names.contains(&path)
                    && let Some(contents) = contents
                {
                    st.deleted.insert(path.clone(), contents);
                }
                st.names.insert(path);
            }
            d.end(0).await;
            r
        })
    }

    fn sync_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("sync_dir", &path, 0).await?;
            d.end(6).await;
            if d.0.opts.skip == Some(Skip::Names)
                || is_planted(Plant::NamesNotSynced)
            {
                return Ok(());
            }
            // (The error of `turmoil-fs` has no kind.)
            let r = match fs::exists(&path) {
                true => d.sync_dir(&path),
                false => Err(std::io::ErrorKind::NotFound.into()),
            };
            r.map_err(|e| OsError::new("sync_dir", &path, e))
        })
    }

    fn read_dir(
        &self,
        path: PathBuf,
    ) -> IoFuture<'static, Vec<(PathBuf, bool)>> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("read_dir", &path, 0).await?;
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
            d.begin("rename", &from, 0).await?;
            fs::rename(&from, &to)
                .map_err(|e| OsError::new("rename", &from, e))?;
            // (`turmoil-fs` keeps the new name only in this order.)
            fs::sync_dir(parent(&to)).unwrap();
            fs::sync_dir(parent(&from)).unwrap();
            d.unlink_handles(&from);
            d.unlink_handles(&to);
            {
                let mut st = d.0.st.lock();
                st.rename(&from, &to);
                if let Some(replaced) = &mut st.replaced
                    && let Some(writes) = replaced.remove(&from)
                {
                    replaced.insert(to.clone(), writes);
                }
                st.renames.push((from, to));
            }
            probe!(FileRenamed {});
            d.end(0).await;
            Ok(())
        })
    }

    fn create_dir(&self, path: PathBuf) -> IoFuture<'static, ()> {
        let d = self.clone();
        Box::pin(async move {
            d.begin("create_dir", &path, 0).await?;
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
            d.begin("remove_dir", &path, 0).await?;
            let r = fs::remove_dir(&path);
            if r.is_ok() {
                // The directory can't be synced any more.
                let mut st = d.0.st.lock();
                st.names.retain(|p| parent(p) != path);
                st.names.insert(path.clone());
            }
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
        let r = self.disk.begin("read", &self.path, offset).await;
        self.disk.end(1).await;
        r?;
        self.err("read", self.file.read_exact_at(buf, offset))
    }

    /// The bytes are pending from the start of the write.
    async fn write(&self, buf: &[u8], offset: u64) -> OsResult<()> {
        let mut h = Hash(offset);
        h.add_bytes(buf);
        probe!(WriteAsked { file: self.path.clone() });
        let mut result = self.disk.begin("write", &self.path, h.0).await;
        // With `O_SYNC` it can also be the sync that fails.
        let sync_fails = result.is_err() && self.sync;
        if result.is_err() && !self.sync {
            // Some of it can have been written, and of several pages some of
            // each.
            let is_log = name_is(&self.path, "ib_logfile");
            let len = if is_log { buf.len() } else { UNIV_PAGE_SIZE };
            for (i, part) in buf.chunks(len).enumerate() {
                let mut n = part.len();
                n = self.disk.0.st.lock().rng.below(n as u64) as usize;
                n -= n % BLOCK;
                let _ =
                    self.store(&part[..n], offset + (i * len) as u64).await?;
            }
        } else {
            result = result.and(self.store(buf, offset).await?);
        }
        self.disk.end(2).await;
        if sync_fails {
            self.lose();
        }
        result?;
        if self.sync {
            self.sync_now()?;
            probe!(stop);
        }
        Ok(())
    }

    /// The outer error is one of the simulation, the inner one a full disk.
    async fn store(&self, buf: &[u8], offset: u64) -> OsResult<OsResult<()>> {
        let mut buf = buf;
        let mut result = Ok(());
        if self.alive() && self.disk.0.opts.errors.is_some() {
            let (fits, full) = self.cache(buf, offset);
            buf = &buf[..fits];
            result = full;
        }
        if self.alive() && !buf.is_empty() {
            self.remember_replaced(buf.len(), offset)?;
            // `turmoil-fs` keeps the beginning of a torn write. But the disk can
            // write the pages of a long one in any order.
            for (i, page) in buf.chunks(UNIV_PAGE_SIZE).enumerate() {
                let at = offset + (i * UNIV_PAGE_SIZE) as u64;
                self.err("write", self.file.write_all_at(page, at))?;
            }
            if name_is(&self.path, "ibdata") {
                let page = offset / UNIV_PAGE_SIZE as u64;
                self.disk.0.st.lock().in_dblwr = DBLWR_PAGES.contains(&page);
            }
            self.report_write(buf, offset);
            probe!(stop);
        }
        Ok(result)
    }

    /// Reserves the space from `len` to `size`. Returns up to where there is
    /// some, and an error if that is not all.
    fn reserve(&self, len: u64, size: u64) -> (u64, OsResult<()>) {
        let opts = self.disk.0.opts;
        if opts.sparse || opts.errors.is_none() {
            return (size, Ok(()));
        }
        let mut st = self.disk.0.st.lock();
        let path = self.path.to_string_lossy();
        let State { cached, full, .. } = &mut *st;
        let mut space = full.as_mut().filter(|(f, _)| path.contains(&**f));
        let c = cached.entry(self.path.clone()).or_default();
        for n in len / BLOCK as u64..size.div_ceil(BLOCK as u64) {
            if c.used.contains(&n) {
                continue;
            }
            if let Some((_, left)) = &mut space {
                if *left == 0 {
                    let code = st.full_error;
                    let e = st.error("set_len", &self.path, code);
                    return (len.max(n * BLOCK as u64), Err(e));
                }
                *left -= 1;
            }
            c.used.insert(n);
        }
        (size, Ok(()))
    }

    /// Notes what a write changes in the page cache. Returns how many bytes
    /// there is space for, and an error if that is not all.
    fn cache(&self, buf: &[u8], offset: u64) -> (usize, OsResult<()>) {
        let mut st = self.disk.0.st.lock();
        let path = self.path.to_string_lossy();
        let State { cached, full, copies_on_write, .. } = &mut *st;
        let mut space = full.as_mut().filter(|(f, _)| path.contains(&**f));
        let c = cached.entry(self.path.clone()).or_default();
        let end = offset + buf.len() as u64;
        for n in offset / BLOCK as u64..end.div_ceil(BLOCK as u64) {
            if (*copies_on_write || !c.used.contains(&n))
                && let Some((_, left)) = &mut space
            {
                if *left == 0 {
                    let fits = (n * BLOCK as u64).saturating_sub(offset);
                    let code = st.full_error;
                    let e = st.error("write", &self.path, code);
                    return (fits as usize, Err(e));
                }
                *left -= 1;
            }
            c.used.insert(n);
            if let Some(b) = c.lost.get_mut(&n) {
                b.dirty = true;
            } else {
                let now = || read_block(&self.file, n);
                c.dirty.entry(n).or_insert_with(now);
            }
        }
        (buf.len(), Ok(()))
    }

    /// An fsync fails: some of the blocks written before it are lost.
    fn lose(&self) {
        if !self.alive() {
            return;
        }
        let mut st = self.disk.0.st.lock();
        let State { rng, cached, log, unsynced_pages, .. } = &mut *st;
        let c = cached.entry(self.path.clone()).or_default();
        for (n, on_disk) in std::mem::take(&mut c.dirty) {
            if rng.below(4) > 0 {
                let in_cache = read_block(&self.file, n);
                let b = LostBlock { on_disk, in_cache, dirty: false };
                c.lost.insert(n, b);
            }
        }
        for (n, b) in c.lost.iter_mut().filter(|(_, b)| b.dirty) {
            b.dirty = false;
            b.in_cache = read_block(&self.file, *n);
        }
        log.lose(&self.path);
        unsynced_pages.remove(&self.path);
        // For `turmoil-fs` it is all there: `Disk::forget_cached` takes it
        // away.
        self.file.sync_all().unwrap();
    }

    fn remember_replaced(&self, len: usize, offset: u64) -> OsResult<()> {
        let mut st = self.disk.0.st.lock();
        let Some(replaced) = &mut st.replaced else { return Ok(()) };
        let mut old = vec![0; len];
        self.err("read", self.file.read_exact_at(&mut old, offset))?;
        let offset = offset as usize;
        let writes = replaced.entry(self.path.clone()).or_default();
        writes.push(Replaced { offset, old });
        Ok(())
    }

    fn report_write(&self, buf: &[u8], offset: u64) {
        let mut st = self.disk.0.st.lock();
        let mut pages = Vec::new();
        if name_is(&self.path, "ib_logfile") {
            if offset < LOG_FILE_HDR_SIZE as u64 {
                st.log.write_checkpoint(&self.path, offset, buf);
            } else if let Some(up_to) = st.log.write(&self.path, offset, buf) {
                probe!(locked, LogOverwritten { up_to });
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
        if let Some(replaced) = &mut st.replaced {
            replaced.remove(&self.path);
        }
        probe!(locked, FileSynced { file: self.path.clone(), pages });
        if name_is(&self.path, "ib_logfile") {
            if let Some(lsn) = st.log.sync_checkpoint(&self.path) {
                probe!(locked, CheckpointSynced { lsn });
            }
            st.log.sync(&self.path);
            probe!(locked, LogSynced { up_to: st.log.synced });
        }
    }

    async fn fsync(&self) -> OsResult<()> {
        let failed = self.disk.begin("fsync", &self.path, 0).await;
        self.disk.end(6).await;
        if failed.is_err() {
            self.lose();
            return failed;
        }
        self.sync_now()?;
        probe!(stop);
        Ok(())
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
            Some(Skip::Names) | None => false,
        };
        if skipped || !self.alive() {
            return Ok(());
        }
        self.err("fsync", self.file.sync_all())?;
        if let Some(c) = self.disk.0.st.lock().cached.get_mut(&self.path) {
            c.dirty.clear();
            c.lost.retain(|_, b| !b.dirty);
        }
        self.disk.commit_journal();
        self.report_sync();
        Ok(())
    }

    async fn set_len(&self, size: u64) -> OsResult<()> {
        probe!(FileExtended { file: self.path.clone(), size });
        probe!(stop);
        self.disk.begin("set_len", &self.path, size).await?;
        let mut result = Ok(());
        if self.alive() {
            let len = self.err("size", self.file.metadata())?.len();
            // `turmoil-fs` would show the old bytes again after a file
            // that was cut grows.
            assert!(size >= len, "a file is cut: not simulated");
            // Without space for all of it, a file can grow in part.
            let (size, full) = self.reserve(len, size);
            result = full;
            self.err("set_len", self.file.set_len(size))?;
            let mut st = self.disk.0.st.lock();
            st.sizes.insert(self.path.clone(), size);
        }
        self.disk.end(0).await;
        result
    }
}

#[derive(Debug)]
struct SimFile(Arc<Handle>);

impl IoFile for SimFile {
    fn path(&self) -> &Path {
        &self.0.path
    }

    fn runs_here(&self) -> bool {
        true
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
