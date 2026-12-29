//! The tablespace and file-node registry.
//!
//! ref: fil/fil0fil.c.
//!
//! `Fil` maps the logical page address space `(space_id, page_no)` onto
//! files. A tablespace ([`FilSpace`]) is a chain of one or more file nodes
//! ([`FilNode`]); page `n` of the space lives in the first node whose
//! cumulative size exceeds `n`.
//!
//! # Concurrency
//!
//! `Fil` is `Send + Sync` and is shared as `Arc<Fil>`. It uses two levels of
//! short-lived locks, always taken in this order:
//!
//! 1. `Fil::state` — the space maps and global counters;
//! 2. `FilSpace::nodes` — the node chain and sizes of one space.
//!
//! Both are synchronous `std::sync::Mutex`es and are **never held across an
//! `.await`**: every async method resolves what it needs (node index, an
//! `Arc<dyn IoFile>`) inside a short scope, drops the guard, and only then
//! awaits the I/O. Opening a file is awaited without a lock; if two tasks
//! race to open the same node, the first one to re-lock installs its handle
//! and the other one's handle is dropped.
//!
//! A third lock, `FilSpace::io`, is held across awaits: shared by all I/O on
//! the pages of a space, and exclusively by a rename.
//!
//! # Open files
//!
//! At most `max_n_open` files are kept open (`open_files`): before a file
//! of a single-table tablespace is opened at the limit, the least recently
//! used open file of such a space that has no I/O or fsync in flight and
//! no unflushed write is closed (`fil_try_to_close_file_in_LRU`). The
//! system tablespace and log files stay open, as in 1.0.6.
//!
//! # Cancellation
//!
//! All async methods are cancellation safe: I/O uses owned buffers (see
//! [`crate::os::os0io`]), the caller's buffer is only touched after the read
//! completed, and the per-node modification counter is bumped both before
//! and after a write so that a dropped write can only make `flush` do an
//! extra fsync, never skip a needed one.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::time::Instant;
use tracing::{error, warn};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::buf0checksum::buf_flush_init_for_writing,
    fil::fil0types::{
        FIL_IBD_FILE_INITIAL_SIZE, FIL_SPACE_MAGIC_N, FilHeader, FilType,
    },
    fsp::{
        fsp0fsp::fsp_header_init_fields,
        fsp0types::{SYS_TABLESPACE, fsp_flags_get_zip_size, fsp_page_size},
    },
    innodb::innodb0types::{
        DbErr, IB_FILE_BLOCK_SIZE, Lsn, PageId, PageNo, SpaceId,
        UNIV_PAGE_SIZE,
    },
    os::{
        os0file::{CreateMode, IORequest, OsError, OsErrorKind, OsResult},
        os0io::{
            IoBackend, IoFile, Pending, RawBuf, default_backend,
            find_ibd_files, is_own_thread,
        },
    },
    page::page0types::{PageWrite, Unlogged, set},
    srv::srv0srv::Config,
    ut::{
        ut0dbg::ut_a,
        ut0sync::{AsyncMutex, AsyncRwLock, OwnedRwLockReadGuard, yield_now},
    },
};

/// The directory of file `path`.
fn dir_of(path: &str) -> PathBuf {
    Path::new(path).parent().unwrap_or(Path::new("")).into()
}

/// Sets [`Fil::failed`] when it is dropped.
pub(crate) struct FailedIfDropped<'a>(&'a AtomicBool);

impl Drop for FailedIfDropped<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Shared hold of [`FilSpace::io`].
type IoGuard = OwnedRwLockReadGuard<()>;

/// A file belonging to a tablespace.
///
/// ref: include/fil0fil.h / fil/fil0fil.c `fil_node_struct`.
#[derive(Debug)]
pub struct FilNode {
    /// Path of the file.
    pub name: String,
    /// Size of the file in pages (0 if not yet known).
    pub size_in_pages: usize,
    /// The open file handle, `None` while closed.
    pub(crate) file: Option<Arc<dyn IoFile>>,
    /// Value of the global modification counter at the last write.
    modification_counter: u64,
    /// Value of `modification_counter` covered by the last fsync.
    flush_counter: u64,
    /// Held during an fsync (see [`Fil::flush`]).
    fsync: Arc<AsyncMutex<()>>,
    /// Value of [`Fil`]'s use clock at the last I/O through this node:
    /// the open-file LRU order (`fil_system->LRU`, most recent first).
    last_use: u64,
}

impl FilNode {
    fn new(name: &str, size_in_pages: usize) -> Self {
        Self {
            name: name.to_string(),
            size_in_pages,
            file: None,
            modification_counter: 0,
            flush_counter: 0,
            fsync: Arc::default(),
            last_use: 0,
        }
    }

    /// True if the file is currently open.
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    /// True if the node has been written since its last fsync.
    pub fn has_unflushed_writes(&self) -> bool {
        self.modification_counter > self.flush_counter
    }
}

/// Mutable part of a tablespace, protected by `FilSpace::nodes`.
#[derive(Debug, Default)]
pub struct SpaceNodes {
    /// The file chain, in page order.
    pub nodes: Vec<FilNode>,
    /// Total size in pages (sum of node sizes, 0 if unknown).
    pub size_in_pages: usize,
    /// How many of these the header of the space doesn't have yet
    /// ([`Fil::grow_ahead`]).
    ahead: usize,
}

impl SpaceNodes {
    /// The size without what was added ahead.
    fn size_in_use(&self) -> usize {
        self.size_in_pages - self.ahead
    }

    /// Find the node holding `page_no` and the page number within it.
    ///
    /// ref: fil/fil0fil.c `fil_io` (the `node->size > block_offset` loop).
    fn locate(&self, page_no: PageNo) -> Option<(usize, usize)> {
        let mut rel = page_no as usize;
        for (i, node) in self.nodes.iter().enumerate() {
            if node.size_in_pages > rel {
                return Some((i, rel));
            }
            rel -= node.size_in_pages;
        }
        None
    }
}

/// A tablespace (or redo log space).
///
/// ref: include/fil0fil.h `fil_space_struct`.
#[derive(Debug)]
pub struct FilSpace {
    /// Space name (the path of the first file).
    pub name: String,
    /// Space id.
    pub id: SpaceId,
    /// Tablespace or log.
    pub fil_type: FilType,
    /// Space flags (`FSP_SPACE_FLAGS`).
    pub flags: usize,
    /// Version, bumped on every create; used to detect a dropped and
    /// re-created space between a read request and its completion.
    pub tablespace_version: i64,
    /// `FIL_SPACE_MAGIC_N`.
    pub magic_n: usize,
    /// Set by [`Fil::start_delete`]: pages can no longer be read.
    is_being_deleted: AtomicBool,
    /// See [`Self::set_dropped`].
    is_dropped: AtomicBool,
    /// Held shared during I/O and by who opens a file, exclusively by a
    /// rename (`stop_ios` and `n_pending` in 1.0.6).
    io: Arc<AsyncRwLock<()>>,
    /// Held while the file grows. A late one that grows it less would cut it.
    growing: Arc<AsyncMutex<()>>,
    /// The node chain.
    nodes: Mutex<SpaceNodes>,
}

impl FilSpace {
    /// Lock and return the node chain.
    pub fn nodes(&self) -> MutexGuard<'_, SpaceNodes> {
        lock(&self.nodes)
    }

    /// Total size of the space in pages, as currently known.
    pub fn size_in_pages(&self) -> usize {
        self.nodes().size_in_pages
    }

    /// `fil_space_get_zip_size`: the compressed page size of the space in
    /// bytes, 0 if it is not compressed. Sizes and offsets of a compressed
    /// space are counted in pages of this size.
    pub fn zip_size(&self) -> usize {
        // Flags with an invalid size code are refused where they are read
        // from a file (`open_ibd_file`, `create_new_single_table_space`).
        fsp_flags_get_zip_size(self.flags as u32).unwrap_or(0)
    }

    /// The size in bytes of one page of this space in its files
    /// (`zip_size`, or `UNIV_PAGE_SIZE` if not compressed).
    pub fn page_size(&self) -> usize {
        fsp_page_size(self.zip_size())
    }

    /// Its table is dropped, and the file goes as soon as nobody uses it.
    /// Until then a new table of the same name has to wait for the name.
    pub(crate) fn set_dropped(&self) {
        self.is_dropped.store(true, Ordering::Release);
    }

    pub(crate) fn is_dropped(&self) -> bool {
        self.is_dropped.load(Ordering::Acquire)
    }
}

#[derive(Debug, Default)]
struct FilState {
    spaces: HashMap<SpaceId, Arc<FilSpace>>,
    by_name: HashMap<String, SpaceId>,
    tablespace_version: i64,
    max_assigned_id: SpaceId,
}

/// A full disk is reported again after this time.
const DISK_FULL_REPORTED_EVERY: Duration = Duration::from_secs(60);

/// The file-space registry.
///
/// ref: fil/fil0fil.c `fil_system_struct`.
pub struct Fil {
    state: Mutex<FilState>,
    backend: Arc<dyn IoBackend>,
    /// Incremented on every write; nodes remember the value of their last
    /// write so `flush` knows which files need an fsync.
    modification_counter: AtomicU64,
    /// An fsync has failed. What was written before it may be lost, although
    /// it can still be read and the next fsync would succeed. Or a write has
    /// failed and can have left a part of a page. So nothing is
    /// written or fsynced any more: pages stay dirty, no checkpoint passes
    /// them, and their copies in the doublewrite buffer stay. After a
    /// restart, recovery writes them again.
    failed: Arc<AtomicBool>,
    /// When a write was last reported that found the disk full.
    disk_full_reported: Mutex<Option<Instant>>,
    /// The next change of a data file is the first one, see
    /// [`Fil::mark_first_change`].
    unchanged: AtomicBool,
    /// The LSN of the mark, until it is written.
    first_change: AsyncMutex<Option<Lsn>>,
    /// The directories of the last renamed file, the new one first, or that
    /// of the last new directory, until their fsyncs have succeeded. Any
    /// other directory may be synced only after them: the file would be lost
    /// if only its old name is gone durably, and so would the files in the
    /// new directory. Locked while names change.
    unsynced_dirs: AsyncMutex<VecDeque<PathBuf>>,
    /// See [`Fil::keep_locked`].
    data_lock: std::sync::OnceLock<Arc<dyn IoFile>>,
    /// `fil_system->max_n_open`: before a file of a single-table
    /// tablespace is opened while this many files are open, the least
    /// recently used closable file is closed
    /// (`fil_mutex_enter_and_prepare_for_io`).
    max_n_open: usize,
    n_open: AtomicU64,
    /// Held while a file is opened. The writes of a batch run at the same
    /// time, and would pass the limit together.
    opening: AsyncMutex<()>,
    /// `os_n_pending_reads`, of the pages of data files.
    pub(crate) pending_reads: AtomicU64,
    /// `os_n_pending_writes`, of the pages of data files.
    pub(crate) pending_writes: AtomicU64,
    /// `fil_n_pending_tablespace_flushes`.
    pub(crate) pending_fsyncs: Arc<AtomicU64>,
    /// Bumped on every node access: [`FilNode::last_use`].
    use_clock: AtomicU64,
    /// See [`Fil::set_files_unread`].
    files_unread: AtomicBool,
    srv_config: Arc<Config>,
    /// How often the file of a table grew while its header was latched.
    #[cfg(test)]
    pub(crate) n_grown_late: AtomicU64,
}

/// Lock a std mutex, recovering the data if a previous holder panicked.
/// Every critical section in this module leaves the protected data
/// consistent before any operation that can panic, so the data is valid.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Fil {
    /// Create an empty registry with the default server configuration.
    pub fn new(max_n_open: usize) -> Self {
        Self::new_with_config(max_n_open, Arc::new(Config::default()))
    }

    /// Create an empty registry using `srv_config` (e.g. for `data_home`).
    pub fn new_with_config(
        max_n_open: usize,
        srv_config: Arc<Config>,
    ) -> Self {
        Self::with_backend(max_n_open, srv_config, default_backend())
    }

    /// Create an empty registry doing its I/O through `backend`.
    pub fn with_backend(
        max_n_open: usize,
        srv_config: Arc<Config>,
        backend: Arc<dyn IoBackend>,
    ) -> Self {
        Fil {
            state: Mutex::new(FilState::default()),
            backend,
            modification_counter: AtomicU64::new(0),
            failed: Arc::default(),
            disk_full_reported: Mutex::default(),
            unchanged: AtomicBool::new(false),
            first_change: AsyncMutex::new(None),
            unsynced_dirs: AsyncMutex::default(),
            data_lock: Default::default(),
            max_n_open,
            n_open: AtomicU64::new(0),
            opening: AsyncMutex::new(()),
            pending_reads: AtomicU64::new(0),
            pending_writes: AtomicU64::new(0),
            pending_fsyncs: Arc::default(),
            use_clock: AtomicU64::new(0),
            files_unread: AtomicBool::new(false),
            srv_config,
            #[cfg(test)]
            n_grown_late: AtomicU64::new(0),
        }
    }

    /// Create a space memory object. Returns false if a space with the same
    /// name or id already exists.
    ///
    /// ref: fil/fil0fil.c `fil_space_create`.
    pub fn space_create(
        &self,
        name: &str,
        space_id: SpaceId,
        flags: usize,
        fil_type: FilType,
    ) -> bool {
        if space_id == 0
            && fil_type == FilType::FilTablespace
            && fsp_flags_get_zip_size(flags as u32).is_ok_and(|z| z != 0)
        {
            // The system tablespace is never compressed.
            error!(name, flags, "space_create: compressed system tablespace");
            return false;
        }
        let mut st = lock(&self.state);
        if st.by_name.contains_key(name) || st.spaces.contains_key(&space_id) {
            warn!(name, space_id, "space_create: space already exists");
            return false;
        }
        st.tablespace_version += 1;
        let space = Arc::new(FilSpace {
            name: name.to_string(),
            id: space_id,
            fil_type,
            flags,
            tablespace_version: st.tablespace_version,
            magic_n: FIL_SPACE_MAGIC_N,
            is_being_deleted: AtomicBool::new(false),
            is_dropped: AtomicBool::new(false),
            io: Arc::default(),
            growing: Arc::default(),
            nodes: Mutex::new(SpaceNodes::default()),
        });
        st.by_name.insert(name.to_string(), space_id);
        st.spaces.insert(space_id, space);
        if fil_type == FilType::FilTablespace
            && space_id > st.max_assigned_id
            && space_id < SRV_LOG_SPACE_FIRST_ID
        {
            st.max_assigned_id = space_id;
        }
        true
    }

    /// Append a file of `size` pages to the chain of space `space_id`.
    /// The file is not opened. Returns false if the space does not exist.
    ///
    /// ref: fil/fil0fil.c `fil_node_create`.
    pub fn node_create(
        &self,
        name: &str,
        size: usize,
        space_id: SpaceId,
        _is_raw: bool,
    ) -> bool {
        let Some(space) = self.space_get_by_id(space_id) else {
            return false;
        };
        let mut nodes = space.nodes();
        nodes.nodes.push(FilNode::new(name, size));
        nodes.size_in_pages += size;
        true
    }

    /// The start could not read some file, and went on because of
    /// `force_recovery`. Nobody knows which space it has, so from now on no
    /// space counts as dropped.
    pub fn set_files_unread(&self) {
        self.files_unread.store(true, Ordering::Relaxed);
    }

    /// Whether [`set_files_unread`](Self::set_files_unread) was called.
    pub fn files_unread(&self) -> bool {
        self.files_unread.load(Ordering::Relaxed)
    }

    /// The error for a space that isn't in the registry.
    fn not_found(&self) -> DbErr {
        if self.files_unread() {
            DbErr::IoError
        } else {
            DbErr::TablespaceDeleted
        }
    }

    /// Space `space_id`, for whoever is going to work with it.
    ///
    /// `DbErr::TablespaceDeleted` only if it is really gone, so its undo
    /// records and buffered entries may be thrown away. Any other error says
    /// that it could not be loaded, and nothing about whether it exists.
    ///
    /// Every space is in memory for now. Loading one is only to find out its
    /// size, if it was registered without. A rename replaces the object, and
    /// the old one then has no files.
    pub async fn acquire(
        &self,
        space_id: SpaceId,
    ) -> Result<Arc<FilSpace>, DbErr> {
        let space =
            self.space_get_by_id(space_id).ok_or_else(|| self.not_found())?;
        if space.size_in_pages() != 0 {
            return Ok(space);
        }
        let space = self.space_for_io(space_id).await;
        let (space, _io) = space.ok_or_else(|| self.not_found())?;
        self.open_for_size(&space).await?;
        Ok(space)
    }

    /// Space `space_id`, for code that can't wait. The caller knows that
    /// somebody has [acquired](Self::acquire) it, or can do without it:
    /// `None` doesn't mean that the space was dropped.
    pub fn loaded(&self, space_id: SpaceId) -> Option<Arc<FilSpace>> {
        self.space_get_by_id(space_id)
    }

    /// Look up a space by id in the registry. Outside of this module, use
    /// [`acquire`](Self::acquire) or [`loaded`](Self::loaded).
    pub fn space_get_by_id(&self, space_id: SpaceId) -> Option<Arc<FilSpace>> {
        lock(&self.state).spaces.get(&space_id).cloned()
    }

    /// Look up a space by name.
    pub fn space_get_by_name(&self, name: &str) -> Option<Arc<FilSpace>> {
        let st = lock(&self.state);
        st.by_name.get(name).and_then(|id| st.spaces.get(id)).cloned()
    }

    /// Number of file nodes in a space (0 if the space does not exist).
    pub fn space_get_file_node_count(&self, space_id: SpaceId) -> usize {
        self.space_get_by_id(space_id).map_or(0, |s| s.nodes().nodes.len())
    }

    /// Version of a space, `None` if it does not exist.
    ///
    /// ref: fil/fil0fil.c `fil_space_get_version`.
    pub fn space_get_version(&self, space_id: SpaceId) -> Option<i64> {
        self.space_get_by_id(space_id).map(|s| s.tablespace_version)
    }

    /// `fil_space_get_zip_size`: the compressed page size of a space in
    /// bytes (0 if not compressed), `None` if it is not
    /// [`loaded`](Self::loaded).
    pub fn space_zip_size(&self, space_id: SpaceId) -> Option<usize> {
        self.loaded(space_id).map(|s| s.zip_size())
    }

    /// Type of a space, `None` if it does not exist.
    ///
    /// ref: fil/fil0fil.c `fil_space_get_type`.
    pub fn space_get_type(&self, space_id: SpaceId) -> Option<FilType> {
        self.space_get_by_id(space_id).map(|s| s.fil_type)
    }

    /// True if the space does not exist or is being deleted, or exists with
    /// a different version than `version` (a version of `-1` matches any
    /// version).
    ///
    /// ref: fil/fil0fil.c `fil_tablespace_deleted_or_being_deleted_in_mem`.
    pub fn tablespace_deleted_or_being_deleted(
        &self,
        space_id: SpaceId,
        version: i64,
    ) -> bool {
        match self.space_get_by_id(space_id) {
            None => true,
            Some(s) => {
                s.is_being_deleted.load(Ordering::SeqCst)
                    || (version != -1 && s.tablespace_version != version)
            }
        }
    }

    /// Marks space `id` as being deleted (the first step of
    /// `fil_delete_tablespace`): from now on reading its pages fails with
    /// `DbErr::TablespaceDeleted`. Otherwise a page could be read again
    /// after the buffer pool dropped it, without the changes that were
    /// never written to the file.
    pub fn start_delete(&self, id: SpaceId) {
        if let Some(s) = self.space_get_by_id(id) {
            s.is_being_deleted.store(true, Ordering::SeqCst);
        }
    }

    /// `DbErr::TablespaceDeleted` if space `id` is being deleted.
    pub(crate) fn check_not_deleting(&self, id: SpaceId) -> Result<(), DbErr> {
        match self.space_get_by_id(id) {
            Some(s) if s.is_being_deleted.load(Ordering::SeqCst) => {
                Err(DbErr::TablespaceDeleted)
            }
            _ => Ok(()),
        }
    }

    /// Size of the space in pages. For a single-table space whose size is
    /// not yet known, the file is opened to find out.
    ///
    /// ref: fil/fil0fil.c `fil_space_get_size`.
    pub async fn space_get_size(&self, space_id: SpaceId) -> usize {
        let Some((space, _io)) = self.space_for_io(space_id).await else {
            return 0;
        };
        self.open_for_size(&space).await.unwrap_or(0)
    }

    /// [`Self::space_get_size`] without the pages that were added
    /// [ahead](Self::grow_ahead): the size as 1.0.6 has it.
    pub(crate) async fn space_size_in_use(&self, space_id: SpaceId) -> usize {
        self.space_get_size(space_id).await;
        self.loaded(space_id).map_or(0, |s| s.nodes().size_in_use())
    }

    async fn open_for_size(&self, space: &FilSpace) -> Result<usize, DbErr> {
        let needs_open = {
            let nodes = space.nodes();
            nodes.size_in_pages == 0
                && space.fil_type == FilType::FilTablespace
                && nodes.nodes.len() == 1
        };
        if needs_open {
            self.node_file(space, 0).await.inspect_err(|e| {
                error!("cannot open space {} for its size: {e}", space.id);
            })?;
        }
        Ok(space.size_in_pages())
    }

    /// The space `space_id`, which is not renamed as long as the guard is
    /// held.
    async fn space_for_io(
        &self,
        space_id: SpaceId,
    ) -> Option<(Arc<FilSpace>, IoGuard)> {
        let io = self.space_get_by_id(space_id)?.io.clone();
        let guard = io.read_owned().await;
        // A rename that we waited for has replaced the object.
        Some((self.space_get_by_id(space_id)?, guard))
    }

    /// Return the open handle of node `idx` of `space`, opening the file if
    /// needed. A node of unknown size (0) gets its size from the file.
    ///
    /// ref: fil/fil0fil.c `fil_node_open_file`.
    async fn node_file(
        &self,
        space: &FilSpace,
        idx: usize,
    ) -> Result<Arc<dyn IoFile>, DbErr> {
        let stamp = self.use_clock.fetch_add(1, Ordering::Relaxed) + 1;
        let name = {
            let mut nodes = space.nodes();
            let node = &mut nodes.nodes[idx];
            node.last_use = stamp;
            if let Some(f) = &node.file {
                return Ok(f.clone());
            }
            node.name.clone()
        };
        let _opening = self.opening.lock().await;
        if let Some(f) = &space.nodes().nodes[idx].file {
            // Another task opened it while we were waiting.
            return Ok(f.clone());
        }
        if Self::closable_space(space) {
            self.prepare_for_open().await;
        }
        let file = self
            .backend
            .open(name.into(), CreateMode::OsFileOpen)
            .await
            .map_err(|e| {
                error!("{e}");
                DbErr::from(e)
            })?;
        let bytes = file.size().await.map_err(DbErr::from)?;

        let mut nodes = space.nodes();
        if nodes.nodes[idx].size_in_pages == 0 {
            // A compressed space counts its size in compressed pages
            // (fil_node_open_file).
            let pages = (bytes / space.page_size() as u64) as usize;
            nodes.nodes[idx].size_in_pages = pages;
            nodes.size_in_pages += pages;
        }
        nodes.nodes[idx].file = Some(file.clone());
        drop(nodes);
        let n = self.n_open.fetch_add(1, Ordering::Relaxed) + 1;
        if n as usize > self.max_n_open + 5 {
            warn!("open files {} exceed the limit {}", n, self.max_n_open);
        }
        Ok(file)
    }

    /// Whether the files of `space` may be closed to respect the open-file
    /// limit: those of single-table tablespaces. 1.0.6 keeps the system
    /// tablespace and the log files always open (a read completion may
    /// read the insert buffer in space 0).
    fn closable_space(space: &FilSpace) -> bool {
        space.id != SYS_TABLESPACE as SpaceId
            && space.fil_type == FilType::FilTablespace
    }

    /// Number of files currently open.
    pub fn n_open(&self) -> usize {
        self.n_open.load(Ordering::Relaxed) as usize
    }

    /// `fil_try_to_close_file_in_LRU`: closes the least recently used open
    /// file of a single-table tablespace that has no I/O or fsync in
    /// flight (nobody else holds its handle: every read, write and fsync
    /// holds a clone of it for its duration) and no write since its last
    /// fsync. Returns whether a file was closed.
    pub fn try_to_close_file_in_lru(&self) -> bool {
        let spaces: Vec<Arc<FilSpace>> = lock(&self.state)
            .spaces
            .values()
            .filter(|s| Self::closable_space(s))
            .cloned()
            .collect();
        let is_dirty = FilNode::has_unflushed_writes;
        #[cfg(test)]
        let is_dirty =
            |n: &_| is_dirty(n) && !is_planted(Plant::DirtyFileClosed);
        let mut best: Option<(u64, Arc<FilSpace>, usize)> = None;
        for s in &spaces {
            let nodes = s.nodes();
            for (i, n) in nodes.nodes.iter().enumerate() {
                let idle =
                    n.file.as_ref().is_some_and(|f| Arc::strong_count(f) == 1);
                if idle
                    && !is_dirty(n)
                    && best.as_ref().is_none_or(|b| n.last_use < b.0)
                {
                    best = Some((n.last_use, s.clone(), i));
                }
            }
        }
        let Some((_, space, idx)) = best else { return false };
        let mut nodes = space.nodes();
        let n = &mut nodes.nodes[idx];
        // Re-check under the lock: handles are only cloned under it.
        if n.file.as_ref().is_some_and(|f| Arc::strong_count(f) == 1)
            && !is_dirty(n)
        {
            n.file = None;
            drop(nodes);
            self.n_open.fetch_sub(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// `fil_mutex_enter_and_prepare_for_io`: before a file of a
    /// single-table tablespace is opened, closes files while `max_n_open`
    /// are open; if none can be closed, fsyncs the tablespaces (a file
    /// written since its last fsync is not closed) and retries, and after
    /// two rounds warns and opens beyond the limit.
    async fn prepare_for_open(&self) {
        for count in 0.. {
            while self.n_open() >= self.max_n_open
                && self.try_to_close_file_in_lru()
            {}
            if self.n_open() < self.max_n_open {
                return;
            }
            if count >= 2 {
                warn!(
                    "too many ({}) files stay open while the maximum allowed \
                     value would be {}; you may need to raise open_files",
                    self.n_open(),
                    self.max_n_open
                );
                return;
            }
            // Let pending I/O complete, then flush so that modified files
            // become closable.
            let pause = std::time::Duration::from_millis(20);
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::time::sleep(pause).await;
            } else {
                std::thread::sleep(pause);
            }
            if let Err(e) =
                self.flush_file_spaces(FilType::FilTablespace).await
            {
                warn!("flushing tablespaces to close files: {e:?}");
            }
        }
    }

    /// Resolve `(space_id, page_no, byte_offset, len)` to a node index, an
    /// open file and an absolute byte offset within it.
    async fn resolve(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        len: usize,
    ) -> Result<(Arc<FilSpace>, usize, Arc<dyn IoFile>, u64, IoGuard), DbErr>
    {
        let Some((space, io)) = self.space_for_io(space_id).await else {
            error!(
                space_id,
                page_no,
                "trying to do i/o to a tablespace which does not exist"
            );
            return Err(self.not_found());
        };
        if space.size_in_pages() == 0 {
            // A single-table space registered with an unknown size: open
            // it to learn the size (fil_node_prepare_for_io).
            self.open_for_size(&space).await?;
        }
        let page_size = space.page_size();
        let (idx, rel_page) = {
            let nodes = space.nodes();
            let Some((idx, rel_page)) = nodes.locate(page_no) else {
                error!(
                    space_id,
                    page_no,
                    size = nodes.size_in_pages,
                    "trying to access a page outside the tablespace bounds"
                );
                return Err(DbErr::Error);
            };
            // A request may span several pages (the doublewrite buffer
            // writes a whole block at once) but must stay within one file.
            // Pages of a compressed space are zip_size bytes (fil_io).
            let node_bytes = nodes.nodes[idx].size_in_pages * page_size;
            if rel_page * page_size + byte_offset + len > node_bytes {
                error!(
                    space_id,
                    page_no,
                    byte_offset,
                    len,
                    "i/o extends past the end of the file"
                );
                return Err(DbErr::Error);
            }
            (idx, rel_page)
        };
        let file = self.node_file(&space, idx).await?;
        let offset = (rel_page * page_size + byte_offset) as u64;
        Ok((space, idx, file, offset, io))
    }

    /// Read `len` bytes from page `page_no` of `space_id`, starting
    /// `byte_offset` bytes into the page, into a new buffer.
    ///
    /// ref: fil/fil0fil.c `fil_io` with `OS_FILE_READ`.
    pub async fn read(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        len: usize,
    ) -> Result<Vec<u8>, DbErr> {
        ut_a!(byte_offset.is_multiple_of(IB_FILE_BLOCK_SIZE));
        ut_a!(len.is_multiple_of(IB_FILE_BLOCK_SIZE));
        self.check_not_deleting(space_id)?;
        let (_space, _idx, file, offset, _io) =
            self.resolve(space_id, page_no, byte_offset, len).await?;
        let _pending = Pending::new(&self.pending_reads);
        let r = file.read_exact_at(vec![0u8; len], offset).await;
        r.map_err(|e| e.report("a page can't be read"))
    }

    /// Like [`Fil::read`], copying into `buf`. `buf` is only written after
    /// the read completed, so dropping the future leaves it untouched.
    pub async fn read_into(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: &mut [u8],
    ) -> Result<(), DbErr> {
        let data =
            self.read(space_id, page_no, byte_offset, buf.len()).await?;
        buf.copy_from_slice(&data);
        Ok(())
    }

    /// Write `buf` to page `page_no` of `space_id`, starting `byte_offset`
    /// bytes into the page. The write is not fsynced; see [`Fil::flush`].
    ///
    /// ref: fil/fil0fil.c `fil_io` with `OS_FILE_WRITE` and
    /// `fil_node_complete_io`.
    pub async fn write(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: &[u8],
    ) -> Result<(), DbErr> {
        self.before_change().await?;
        self.write_low(space_id, page_no, byte_offset, buf).await
    }

    async fn write_low(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: &[u8],
    ) -> Result<(), DbErr> {
        ut_a!(byte_offset.is_multiple_of(IB_FILE_BLOCK_SIZE));
        ut_a!(buf.len().is_multiple_of(IB_FILE_BLOCK_SIZE));
        self.check_not_failed()?;
        let (space, idx, file, offset, _io) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        // Mark the node modified before the write is issued (and again after
        // it completes): a write that is cancelled mid-way can then only
        // cause a redundant fsync, and a write still in flight while `flush`
        // runs leaves the node marked unflushed.
        self.mark_modified(&space, idx);
        let _pending = Pending::new(&self.pending_writes);
        let r = file.write_all_at(buf.to_vec(), offset).await;
        r.map_err(|e| self.write_failed(e))?;
        self.mark_modified(&space, idx);
        Ok(())
    }

    /// Read `buf.len()` bytes of page `page_no` of `space_id` (starting
    /// `byte_offset` into the page) directly into caller memory, e.g. a
    /// frame in a buffer pool's reserved virtual-memory region.
    ///
    /// `awaited`: somebody waits for the page, so it is read on this thread if
    /// that may wait ([`is_own_thread`]), or if the system has it in its cache.
    /// If not, this begins the ordinary read and then yields once, so that
    /// whoever has polled it can give it to a task. Without that, a scan on a
    /// runtime with one thread could go on when the read is over at once, and
    /// overtake its read-ahead.
    ///
    /// Cancellation: dropping the future waits for an in-flight read to
    /// finish (see [`crate::os::os0io::RawIoFuture`]); the buffer contents are then undefined.
    ///
    /// # Safety
    ///
    /// `buf` must be valid for writes of `buf.len()` bytes and must not be
    /// accessed by other code until the returned future has completed or
    /// been dropped.
    pub async unsafe fn read_raw(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: RawBuf,
        awaited: bool,
    ) -> Result<(), DbErr> {
        ut_a!(byte_offset.is_multiple_of(IB_FILE_BLOCK_SIZE));
        ut_a!(buf.len().is_multiple_of(IB_FILE_BLOCK_SIZE));
        self.check_not_deleting(space_id)?;
        let (_space, _idx, file, offset, _io) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        let _pending = Pending::new(&self.pending_reads);
        if awaited
            && is_own_thread()
            // SAFETY: forwarded from this function's contract.
            && let Some(r) = unsafe { file.read_here_raw(buf, offset) }
        {
            return r.map_err(|e| e.report("a page can't be read"));
        }
        // SAFETY: as above.
        if awaited && unsafe { file.read_cached_raw(buf, offset) } {
            return Ok(());
        }
        // SAFETY: as above.
        let fut = unsafe { file.read_exact_at_raw(buf, offset) };
        if awaited {
            yield_now().await;
        }
        fut.await.map_err(|e| e.report("a page can't be read"))
    }

    /// Write `buf.len()` bytes from caller memory to page `page_no` of
    /// `space_id`, starting `byte_offset` bytes into the page. Not fsynced.
    ///
    /// # Safety
    ///
    /// `buf` must be valid for reads of `buf.len()` bytes and must not be
    /// written by other code until the returned future has completed or
    /// been dropped.
    pub async unsafe fn write_raw(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: RawBuf,
    ) -> Result<(), DbErr> {
        ut_a!(byte_offset.is_multiple_of(IB_FILE_BLOCK_SIZE));
        ut_a!(buf.len().is_multiple_of(IB_FILE_BLOCK_SIZE));
        self.before_change().await?;
        self.check_not_failed()?;
        let (space, idx, file, offset, _io) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        self.mark_modified(&space, idx);
        let _pending = Pending::new(&self.pending_writes);
        // SAFETY: forwarded from this function's contract.
        let fut = unsafe { file.write_all_at_raw(buf, offset) };
        fut.await.map_err(|e| self.write_failed(e))?;
        self.mark_modified(&space, idx);
        Ok(())
    }

    fn mark_modified(&self, space: &FilSpace, idx: usize) {
        let counter =
            self.modification_counter.fetch_add(1, Ordering::AcqRel) + 1;
        let mut nodes = space.nodes();
        if let Some(node) = nodes.nodes.get_mut(idx) {
            node.modification_counter = node.modification_counter.max(counter);
        }
    }

    /// Read a whole page into `frame`.
    pub async fn read_page(
        &self,
        page_id: PageId,
        frame: &mut [u8; UNIV_PAGE_SIZE],
    ) -> Result<(), DbErr> {
        self.read_into(page_id.space_id, page_id.page_no, 0, frame).await
    }

    /// Write a whole page.
    pub async fn write_page(
        &self,
        page_id: PageId,
        frame: &[u8; UNIV_PAGE_SIZE],
    ) -> Result<(), DbErr> {
        self.write(page_id.space_id, page_id.page_no, 0, frame).await
    }

    /// Compatibility wrapper taking the reference's `fil_io` argument list.
    /// `Async*` and `Sync*` requests behave the same (the call is async).
    #[allow(clippy::too_many_arguments)]
    pub async fn io(
        &self,
        io_request: IORequest,
        _batched: bool,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        buf: &mut [u8],
        len: usize,
    ) -> Result<(), DbErr> {
        ut_a!(len > 0 && len <= buf.len());
        if io_request.is_read() {
            self.read_into(space_id, page_no, byte_offset, &mut buf[..len])
                .await
        } else if io_request.is_write() {
            self.write(space_id, page_no, byte_offset, &buf[..len]).await
        } else {
            Err(DbErr::Error)
        }
    }

    /// Keeps `file`, and so its lock, as long as anybody can write a data
    /// file. The tasks of an engine that is dropped without a shutdown finish
    /// what they do, and no other engine may open the database before.
    pub(crate) fn keep_locked(&self, file: Arc<dyn IoFile>) {
        let _ = self.data_lock.set(file);
    }

    /// Nothing is written to a data file any more, until the restart.
    pub(crate) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    /// For work whose end must be known: [`Self::fail`] if the guard is
    /// dropped and not forgotten.
    pub(crate) fn fail_if_dropped(&self) -> FailedIfDropped<'_> {
        FailedIfDropped(&self.failed)
    }

    /// From now on, page 0 of the system tablespace gets `lsn` as its flushed
    /// LSN, durably, right before a data file is changed for the first time.
    pub(crate) async fn mark_first_change(&self, lsn: Lsn) {
        *self.first_change.lock().await = Some(lsn);
        self.unchanged.store(true, Ordering::Release);
    }

    /// Every change of a data file, its size or its name begins with this.
    pub(crate) async fn before_change(&self) -> Result<(), DbErr> {
        if !self.unchanged.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut mark = self.first_change.lock().await;
        if let Some(lsn) = *mark {
            self.write_flushed_lsn(0, lsn).await?;
            self.flush(0).await?;
            *mark = None;
            self.unchanged.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Writes `lsn` to `FIL_PAGE_FILE_FLUSH_LSN` of page `page_no` of the
    /// system tablespace. That is outside the checksummed range, so the page
    /// checksum stays valid.
    pub(crate) async fn write_flushed_lsn(
        &self,
        page_no: PageNo,
        lsn: Lsn,
    ) -> Result<(), DbErr> {
        let mut page = self.read(0, page_no, 0, UNIV_PAGE_SIZE).await?;
        set!(Unlogged(&mut page), FilHeader, file_flush_lsn, lsn);
        self.write_low(0, page_no, 0, &page).await
    }

    /// Notes that a write has failed. 1.0.6 stops the process. A full disk is
    /// no reason to stop writing: there can be space again later.
    fn write_failed(&self, e: OsError) -> DbErr {
        if e.kind != OsErrorKind::DiskFull {
            self.fail();
            return e.report("a page can't be written");
        }
        // The pool tries again and again to write its pages.
        let now = Instant::now();
        let mut last = self.disk_full_reported.lock().unwrap();
        if last.is_some_and(|t| now - t < DISK_FULL_REPORTED_EVERY) {
            return e.into();
        }
        *last = Some(now);
        e.report("a page can't be written")
    }

    /// Whether nothing is written to a data file any more ([`Fil::fail`]).
    pub(crate) fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// An error once a write or an fsync has failed.
    fn check_not_failed(&self) -> Result<(), DbErr> {
        if self.has_failed() {
            return Err(DbErr::IoError);
        }
        Ok(())
    }

    /// fsync every file of `space_id` that has been written since its last
    /// fsync. A missing space is not an error (it may have been dropped).
    /// If an fsync fails, this and all later ones do. The same goes for one
    /// that is dropped because its runtime ends: nobody learns of its error.
    ///
    /// ref: fil/fil0fil.c `fil_flush`.
    pub async fn flush(&self, space_id: SpaceId) -> Result<(), DbErr> {
        self.check_not_failed()?;
        let Some(space) = self.space_get_by_id(space_id) else {
            return Ok(());
        };
        // Snapshot the files to sync, then fsync without holding the lock.
        let todo: Vec<_> = {
            let nodes = space.nodes();
            nodes
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.has_unflushed_writes())
                .filter_map(|(i, n)| {
                    n.file.clone().map(|f| (i, f, n.fsync.clone()))
                })
                .collect()
        };
        for (idx, file, lock) in todo {
            let (space, failed) = (space.clone(), self.failed.clone());
            let pending = self.pending_fsyncs.clone();
            let fsync = async move {
                // One at a time, as 1.0.6. Of two at once only one gets the
                // error, although it can be about what the other wrote.
                let _one = lock.lock().await;
                if failed.load(Ordering::Acquire) {
                    return Err(DbErr::IoError);
                }
                let counter = match space.nodes().nodes.get(idx) {
                    Some(n) if !n.has_unflushed_writes() => return Ok(()),
                    n => n.map_or(0, |n| n.modification_counter),
                };
                let _pending = Pending::new(&pending);
                let unfinished = FailedIfDropped(&failed);
                if let Err(e) = file.fsync().await {
                    return Err(e.report(
                        "no data file is written any more until the engine \
                         is started again",
                    ));
                }
                std::mem::forget(unfinished);
                if let Some(n) = space.nodes().nodes.get_mut(idx) {
                    n.flush_counter = n.flush_counter.max(counter);
                }
                Ok(())
            };
            // Without a result, the runtime has ended, perhaps before the task
            // began.
            let no_result = || {
                self.fail();
                DbErr::Panic
            };
            // In a task, so that the error is not lost with the caller.
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => rt.spawn(fsync).await.map_err(|_| no_result())??,
                #[cfg(all(test, innodb_shuttle))]
                Err(_) => crate::ut::ut0sync::spawn(fsync)
                    .await
                    .map_err(|_| no_result())??,
                #[cfg(not(all(test, innodb_shuttle)))]
                Err(_) => fsync.await?,
            }
        }
        Ok(())
    }

    /// Flush every space of type `fil_type`.
    ///
    /// ref: fil/fil0fil.c `fil_flush_file_spaces`.
    pub async fn flush_file_spaces(
        &self,
        fil_type: FilType,
    ) -> Result<(), DbErr> {
        let ids: Vec<SpaceId> = lock(&self.state)
            .spaces
            .values()
            .filter(|s| s.fil_type == fil_type)
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.flush(id).await?;
        }
        Ok(())
    }

    /// Number of spaces with at least one written-but-not-fsynced file.
    pub fn unflushed_space_list_len(&self) -> usize {
        let spaces: Vec<Arc<FilSpace>> =
            lock(&self.state).spaces.values().cloned().collect();
        spaces
            .iter()
            .filter(|s| {
                s.nodes().nodes.iter().any(|n| n.has_unflushed_writes())
            })
            .count()
    }

    /// Remove a space from the registry. Open files are closed once the
    /// last in-flight I/O drops its handle. Files are not deleted.
    ///
    /// ref: fil/fil0fil.c `fil_space_free`.
    pub fn space_free(&self, space_id: SpaceId) -> bool {
        let mut st = lock(&self.state);
        match st.spaces.remove(&space_id) {
            None => false,
            Some(space) => {
                st.by_name.remove(&space.name);
                drop(st);
                let mut nodes = space.nodes();
                for n in nodes.nodes.iter_mut() {
                    if n.file.take().is_some() {
                        self.n_open.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                true
            }
        }
    }

    /// Create a new single-table tablespace file `<data_home><table>.ibd`
    /// of `size` pages, write its page 0 and register it. A `space_id` of 0
    /// asks for a newly assigned id. Returns the id of the new space.
    ///
    /// ref: fil/fil0fil.c `fil_create_new_single_table_tablespace`.
    pub async fn create_new_single_table_space(
        &self,
        space_id: SpaceId,
        table_name: &str,
        flags: usize,
        size: usize,
    ) -> Result<SpaceId, DbErr> {
        // FSP_SPACE_FLAGS is 0 for REDUNDANT and COMPACT, else the table
        // flags (DICT_TF_COMPACT plus the compressed page size code).
        ut_a!(flags != 1); // DICT_TF_COMPACT
        ut_a!(flags & !0x3f == 0); // DICT_TF_BITS
        let zip_size = fsp_flags_get_zip_size(flags as u32)?;
        ut_a!(size >= FIL_IBD_FILE_INITIAL_SIZE);
        self.before_change().await?;

        let path = self.make_ibd_filename(table_name);
        let file = self
            .backend
            .open(path.clone().into(), CreateMode::OsFileCreate)
            .await
            .map_err(|e| {
                error!("cannot create single-table space: {e}");
                DbErr::from(e)
            })?;

        let space_id = if space_id == SYS_TABLESPACE as SpaceId {
            self.assign_new_space_id()
        } else {
            space_id
        };

        // Write the space id immediately so that crash recovery can map the
        // file to its space before the buffer pool writes anything. The file
        // is `size * UNIV_PAGE_SIZE` bytes even when compressed, as in
        // 1.0.6; page 0 of a compressed space is its zip_size-byte image.
        let page = fil_initial_page0(space_id, flags as u32, zip_size);
        let result = async {
            file.set_len((size * UNIV_PAGE_SIZE) as u64).await?;
            file.write_all_at(page, 0).await?;
            file.fsync().await?;
            self.sync_dir_of(&path).await
        }
        .await;

        if let Err(e) = result {
            error!("cannot initialize single-table space: {e}");
            drop(file);
            if let Err(e2) = self.backend.delete(path.clone().into()).await {
                warn!("cannot remove {path}: {e2}");
            }
            return Err(DbErr::from(e));
        }
        drop(file);

        if !self.space_create(&path, space_id, flags, FilType::FilTablespace) {
            return Err(DbErr::Error);
        }
        let created = self.node_create(&path, size, space_id, false);
        ut_a!(created);
        Ok(space_id)
    }

    /// Assign a new, unused space id.
    ///
    /// ref: fil/fil0fil.c `fil_assign_new_space_id`.
    pub fn assign_new_space_id(&self) -> SpaceId {
        let mut st = lock(&self.state);
        loop {
            st.max_assigned_id += 1;
            if !st.spaces.contains_key(&st.max_assigned_id) {
                return st.max_assigned_id;
            }
        }
    }

    /// Makes the name `path` durable, or that there is no such file.
    async fn sync_dir_of(&self, path: &str) -> OsResult<()> {
        self.sync_unsynced(&mut *self.unsynced_dirs.lock().await).await?;
        self.backend.sync_dir(dir_of(path)).await
    }

    /// Repeats the fsyncs of directories that have failed.
    pub(crate) async fn sync_names(&self) -> Result<(), DbErr> {
        let mut unsynced = self.unsynced_dirs.lock().await;
        self.sync_unsynced(&mut unsynced).await.map_err(DbErr::from)
    }

    /// Syncs [`Self::unsynced_dirs`]. Those that are left after an error stay
    /// there.
    async fn sync_unsynced(
        &self,
        unsynced: &mut VecDeque<PathBuf>,
    ) -> OsResult<()> {
        while let Some(dir) = unsynced.front() {
            match self.backend.sync_dir(dir.clone()).await {
                // Its database was dropped.
                Err(e) if e.kind == OsErrorKind::NotFound => {}
                r => r?,
            }
            unsynced.pop_front();
        }
        Ok(())
    }

    /// Whether there is a directory for the file of table `table_name`.
    pub async fn database_exists(&self, table_name: &str) -> bool {
        let path = self.make_ibd_filename(table_name);
        let dir = Path::new(&path).parent().unwrap_or(Path::new(""));
        let dir =
            if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        self.backend.read_dir(dir.into()).await.is_ok()
    }

    /// The name of the table whose file is called `path`, the reverse of
    /// [`Self::make_ibd_filename`]; `path` itself if it isn't such a name.
    pub fn table_name_of<'p>(&self, path: &'p str) -> &'p str {
        path.strip_prefix(&self.srv_config.data_home)
            .and_then(|n| n.strip_suffix(".ibd"))
            .unwrap_or(path)
    }

    /// `<data_home><file_name>.ibd`.
    pub fn make_ibd_filename(&self, file_name: &str) -> String {
        format!("{}{}.ibd", self.srv_config.data_home, file_name)
    }

    /// Extend the last file of `space_id` so that the space has
    /// `size_after_extend` pages. Returns false on error.
    ///
    /// ref: fil/fil0fil.c `fil_extend_space_to_desired_size`.
    pub async fn extend_space_to_desired_size(
        &self,
        _actual_size: usize,
        space_id: SpaceId,
        size_after_extend: usize,
    ) -> bool {
        self.extend(space_id, size_after_extend, false).await
    }

    /// Makes the files of a space longer before anybody needs it, so that
    /// [`Self::extend_space_to_desired_size`] finds the pages there and doesn't
    /// wait for the disk with latches held. Until then
    /// [`Self::space_size_in_use`] doesn't count them. A crash can leave
    /// a longer file, too, so nothing has to be undone if nobody needs them.
    pub(crate) async fn grow_ahead(
        &self,
        space_id: SpaceId,
        size_after_extend: usize,
    ) -> bool {
        self.extend(space_id, size_after_extend, true).await
    }

    /// The rest of [`Self::extend_space_to_desired_size`] if the files are
    /// long enough: these pages are in use now.
    pub(crate) fn use_grown(&self, space_id: SpaceId, size: usize) {
        if let Some(space) = self.loaded(space_id) {
            let mut nodes = space.nodes();
            let n = nodes.size_in_pages.checked_sub(size);
            debug_assert!(n.is_some(), "space {space_id} has no {size} pages");
            nodes.ahead = nodes.ahead.min(n.unwrap_or(0));
        }
    }

    /// The pages in the files of a space, and how many of them are
    /// [in use](Self::space_size_in_use). 0 if nobody has asked for its size
    /// yet.
    pub(crate) fn sizes(&self, space_id: SpaceId) -> Option<(usize, usize)> {
        let space = self.loaded(space_id)?;
        let nodes = space.nodes();
        Some((nodes.size_in_pages, nodes.size_in_use()))
    }

    async fn extend(
        &self,
        space_id: SpaceId,
        size_after_extend: usize,
        is_ahead: bool,
    ) -> bool {
        let is_there = |nodes: &mut SpaceNodes| {
            let n_more = nodes.size_in_pages.checked_sub(size_after_extend);
            if let Some(n) = n_more.filter(|_| !is_ahead) {
                nodes.ahead = nodes.ahead.min(n);
            }
            n_more.is_some()
        };
        if let Some(space) = self.loaded(space_id)
            && is_there(&mut space.nodes())
        {
            return true;
        }
        if let Err(e) = self.before_change().await {
            error!("extend: {e}");
            return false;
        }
        let Some((space, _io)) = self.space_for_io(space_id).await else {
            return false;
        };
        let _growing = space.growing.lock().await;
        let last = {
            let mut nodes = space.nodes();
            // Somebody else may have done it meanwhile.
            if is_there(&mut nodes) {
                return true;
            }
            match nodes.nodes.len().checked_sub(1) {
                Some(last) => last,
                None => return false,
            }
        };
        let file = match self.node_file(&space, last).await {
            Ok(f) => f,
            Err(e) => {
                error!("extend: {e}");
                return false;
            }
        };
        // Compute the new node size under the lock, extend without it, then
        // publish the size. A compressed space is extended in pages of
        // zip_size bytes.
        #[cfg(test)]
        if !is_ahead && space_id != 0 {
            self.n_grown_late.fetch_add(1, Ordering::Relaxed);
        }
        let page_size = space.page_size();
        let node_pages = {
            let mut nodes = space.nodes();
            // It can also have been opened just now, which tells its size.
            if is_there(&mut nodes) {
                return true;
            }
            nodes.nodes[last].size_in_pages
                + (size_after_extend - nodes.size_in_pages)
        };
        // 1.0.6 writes zeros from the current size on, so a file that is
        // already longer (a new compressed .ibd is created with
        // `size * UNIV_PAGE_SIZE` bytes) is never shortened.
        let want = (node_pages * page_size) as u64;
        // The caller logs the new size: it must be durable before that, or
        // after a power failure the log has pages that the file has not.
        let res = async {
            if file.size().await? < want {
                file.set_len(want).await?;
            }
            #[cfg(test)]
            if is_planted(Plant::ExtensionNotSynced) {
                return Ok(());
            }
            self.mark_modified(&space, last);
            self.flush(space_id).await
        };
        if let Err(e) = res.await {
            error!("extend: {e}");
            return false;
        }
        let mut nodes = space.nodes();
        if is_ahead {
            nodes.ahead += size_after_extend - nodes.size_in_pages;
        } else {
            nodes.ahead = 0;
        }
        nodes.nodes[last].size_in_pages = node_pages;
        nodes.size_in_pages = size_after_extend;
        true
    }
}

/// The single-table tablespace operations of DDL (`fil_delete_tablespace`,
/// `fil_rename_tablespace`, `fil_open_single_table_tablespace`, ...). The
/// redo log records of these operations (`MLOG_FILE_*`) and the buffer
/// pool invalidation are the caller's: the registry knows neither the log
/// nor the pool (see `dict::dict0adapt`).
impl Fil {
    /// `fil_set_max_space_id_if_bigger`: new spaces get ids above `max_id`.
    pub fn set_max_space_id_if_bigger(&self, max_id: SpaceId) {
        let mut st = lock(&self.state);
        if max_id < SRV_LOG_SPACE_FIRST_ID && st.max_assigned_id < max_id {
            st.max_assigned_id = max_id;
        }
    }

    /// The largest space id assigned so far.
    pub fn max_assigned_space_id(&self) -> SpaceId {
        lock(&self.state).max_assigned_id
    }

    /// The data directory (`srv_data_home`) this registry puts `.ibd`
    /// files in.
    pub fn data_home(&self) -> &str {
        &self.srv_config.data_home
    }

    /// `fil_space_for_table_exists_in_mem` (without the name check):
    /// whether space `id` is in the registry.
    pub fn space_exists_in_mem(&self, id: SpaceId) -> bool {
        lock(&self.state).spaces.contains_key(&id)
    }

    /// `fil_delete_tablespace` (the file part): removes single-table space
    /// `id` from the registry and deletes its file. Returns the file path
    /// (the name the `MLOG_FILE_DELETE` record carries), or `None` if the
    /// space is not in the registry or the file cannot be deleted. The
    /// caller first discards the space's pages from the buffer pool
    /// (`buf_LRU_invalidate_tablespace`).
    pub async fn delete_tablespace(&self, id: SpaceId) -> Option<String> {
        ut_a!(id != 0);
        if let Err(e) = self.before_change().await {
            error!("cannot delete tablespace {id}: {e}");
            return None;
        }
        // A rename may be running, and it is the new name that has to go.
        let io = self.space_get_by_id(id).map(|s| s.io.clone());
        let _no_rename = match io {
            Some(io) => Some(io.write_owned().await),
            None => None,
        };
        let path = match self.space_get_by_id(id) {
            Some(space) => space.name.clone(),
            None => {
                error!(
                    id,
                    "cannot delete tablespace: not found in the tablespace \
                     memory cache"
                );
                return None;
            }
        };
        if !self.space_free(id) {
            return None;
        }
        match self.backend.delete(path.clone().into()).await {
            Ok(()) => {
                // The file is gone. Should it come back after a power
                // failure, no table has its space.
                if let Err(e) = self.sync_dir_of(&path).await {
                    warn!("{e}");
                }
                Some(path)
            }
            Err(e) => {
                // os_file_delete_if_exists
                if e.kind == OsErrorKind::NotFound {
                    Some(path)
                } else {
                    error!("cannot delete {path}: {e}");
                    None
                }
            }
        }
    }

    /// `fil_rename_tablespace`: renames the file of single-table space
    /// `id`, whatever it is called, to `<data_home><new_name>.ibd`, closing
    /// it first, and makes the new name durable. Returns the table name that
    /// the file had, or `None` on failure. If only the fsync of a directory
    /// fails, that is no failure: the file has the new name, and the fsync is
    /// repeated before other names become durable. The caller logs
    /// `MLOG_FILE_RENAME`.
    pub async fn rename_tablespace(
        &self,
        id: SpaceId,
        new_name: &str,
    ) -> Option<String> {
        ut_a!(id != 0);
        if let Err(e) = self.before_change().await {
            error!("cannot rename tablespace {id}: {e}");
            return None;
        }
        // Waits for running I/O: a page write that ended after the flush
        // below would never be synced.
        let io = self.space_get_by_id(id).map(|s| s.io.clone());
        let _no_io = match io {
            Some(io) => Some(io.write_owned().await),
            None => None,
        };
        let Some(space) = self.space_get_by_id(id) else {
            error!(id, "cannot find space id in the tablespace memory cache");
            return None;
        };
        let old_path = space.name.clone();
        let old_name = self.table_name_of(&old_path).to_owned();
        let path = self.make_ibd_filename(new_name);
        if Path::new(&path) == Path::new(&old_path) {
            return Some(old_name);
        }
        if let Err(e) = self.flush(id).await {
            error!("rename: cannot flush space {id}: {e}");
            return None;
        }
        if self.space_get_by_name(&path).is_some() {
            return None;
        }
        // A file that belongs to no table, which a rename would replace.
        match self
            .backend
            .open(path.clone().into(), CreateMode::OsFileOpen)
            .await
        {
            Err(e) if e.kind == OsErrorKind::NotFound => {}
            _ => {
                error!("cannot rename {old_path}: {path} exists");
                return None;
            }
        }
        // Close the file: some file systems cannot rename an open file.
        {
            let mut nodes = space.nodes();
            if nodes.nodes.len() != 1 {
                return None;
            }
            if nodes.nodes[0].file.take().is_some() {
                self.n_open.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let mut unsynced = self.unsynced_dirs.lock().await;
        if let Err(e) = self.sync_unsynced(&mut unsynced).await {
            error!("cannot rename {old_path} to {path}: {e}");
            return None;
        }
        unsynced.extend([dir_of(&path), dir_of(&old_path)]);
        if unsynced[0] == unsynced[1] {
            unsynced.pop_back();
        }
        if let Err(e) = self
            .backend
            .rename(old_path.clone().into(), path.clone().into())
            .await
        {
            error!("cannot rename {old_path} to {path}: {e}");
            return None;
        }
        self.rename_tablespace_in_mem(id, path.clone())?;
        if let Err(e) = self.sync_unsynced(&mut unsynced).await {
            warn!(
                "{old_path} is called {path} now, but a power failure may \
                 take that back: {e}"
            );
        }
        Some(old_name)
    }

    /// `fil_rename_tablespace_in_mem`: a new space object under the new
    /// name, with the node chain moved over.
    fn rename_tablespace_in_mem(
        &self,
        id: SpaceId,
        path: String,
    ) -> Option<()> {
        let mut st = lock(&self.state);
        let old = st.spaces.get(&id).cloned()?;
        let mut nodes = std::mem::take(&mut *old.nodes());
        for n in nodes.nodes.iter_mut() {
            n.name = path.clone();
        }
        let new = Arc::new(FilSpace {
            name: path.clone(),
            id,
            fil_type: old.fil_type,
            flags: old.flags,
            tablespace_version: old.tablespace_version,
            magic_n: old.magic_n,
            is_being_deleted: AtomicBool::new(
                old.is_being_deleted.load(Ordering::SeqCst),
            ),
            is_dropped: AtomicBool::new(old.is_dropped()),
            io: old.io.clone(),
            growing: old.growing.clone(),
            nodes: Mutex::new(nodes),
        });
        st.by_name.remove(&old.name);
        st.by_name.insert(path, id);
        st.spaces.insert(id, new);
        Some(())
    }

    /// `fil_open_single_table_tablespace` (with `check_space_id`): opens
    /// `<data_home><name>.ibd`, checks that its page 0 belongs to space
    /// `id` and registers it with the flags stored there and the size of the file. `false` if the
    /// file is missing or belongs to another space, an error if that is not
    /// known because the file cannot be read.
    pub async fn open_single_table_tablespace(
        &self,
        id: SpaceId,
        name: &str,
    ) -> Result<bool, DbErr> {
        let path = self.make_ibd_filename(name);
        Ok(self.open_ibd_file(&path, Some(id)).await?.is_some())
    }

    /// Opens the `.ibd` file `path`, reads the space id and flags from its
    /// page 0 and registers it with the size of the file. With
    /// `expect`, it must have this space id. Returns the space id, or `None`
    /// if there is no such file or it is not a (new) tablespace.
    async fn open_ibd_file(
        &self,
        path: &str,
        expect: Option<SpaceId>,
    ) -> Result<Option<SpaceId>, DbErr> {
        let file =
            match self.backend.open(path.into(), CreateMode::OsFileOpen).await
            {
                Ok(f) => f,
                Err(e) => {
                    warn!("cannot open tablespace {path}: {e}");
                    return match e.kind {
                        OsErrorKind::NotFound => Ok(None),
                        _ => Err(e.into()),
                    };
                }
            };
        let bytes = file.size().await?;
        // Page 0 of a compressed space is only zip_size bytes, and a new
        // 1K or 2K compressed space (4 pages) is smaller than
        // UNIV_PAGE_SIZE: the header fields are in its first bytes.
        let len = (bytes as usize).min(UNIV_PAGE_SIZE);
        let page = file.read_exact_at(vec![0u8; len], 0).await;
        drop(file);
        let page = match page {
            Ok(p) => p,
            Err(e) => {
                warn!("cannot read {path}: {e}");
                return Err(e.into());
            }
        };
        let Some(id) = crate::fsp::fsp0fsp::fsp_header_get_space_id(&page)
        else {
            return Ok(None);
        };
        if expect.is_some_and(|e| e != id) || id == 0 {
            error!(
                "tablespace id {id} in file {path} is not as expected \
                 ({expect:?})"
            );
            return Ok(None);
        }
        let Some(flags) = crate::fsp::fsp0fsp::fsp_header_get_flags(&page)
        else {
            return Ok(None);
        };
        let Ok(zip_size) = fsp_flags_get_zip_size(flags) else {
            error!("tablespace {path} has invalid flags {flags:#x}");
            return Ok(None);
        };
        // The size of a compressed space is counted in compressed pages
        // (fil_node_open_file).
        let size = bytes / fsp_page_size(zip_size) as u64;
        if !self.space_create(path, id, flags as usize, FilType::FilTablespace)
        {
            return Ok(None);
        }
        let created = self.node_create(path, size as usize, id, false);
        ut_a!(created);
        Ok(Some(id))
    }

    /// `fil_load_single_table_tablespaces`: registers every
    /// `<data_home><db>/<table>.ibd` file that is not registered yet (crash
    /// recovery needs them before the log is applied). Returns the number
    /// of spaces registered.
    pub async fn load_single_table_tablespaces(&self) -> usize {
        let home = if self.srv_config.data_home.is_empty() {
            "./".to_owned()
        } else {
            self.srv_config.data_home.clone()
        };
        let files = find_ibd_files(&*self.backend, home.as_ref(), true)
            .await
            .unwrap_or_default();
        let mut n = 0;
        for file in files {
            let Ok(name) = file.strip_prefix(&home) else { continue };
            let name = name.with_extension("");
            let path = self.make_ibd_filename(&name.to_string_lossy());
            if self.space_get_by_name(&path).is_some() {
                continue;
            }
            if let Ok(Some(id)) = self.open_ibd_file(&path, None).await {
                self.set_max_space_id_if_bigger(id);
                n += 1;
            }
        }
        n
    }

    /// `fil_write_flushed_lsn_to_data_files`: stamps `lsn` in
    /// `FIL_PAGE_FILE_FLUSH_LSN` of the first page of every file of the
    /// system tablespace and fsyncs them (at a clean shutdown, after the
    /// last checkpoint). The field is outside the page checksums.
    pub async fn write_flushed_lsn_to_data_files(
        &self,
        lsn: u64,
    ) -> Result<(), DbErr> {
        let Some(space) = self.space_get_by_id(0) else {
            return Err(DbErr::TablespaceDeleted);
        };
        let n = space.nodes().nodes.len();
        for idx in 0..n {
            let file = self.node_file(&space, idx).await?;
            let mut page =
                file.read_exact_at(vec![0u8; UNIV_PAGE_SIZE], 0).await?;
            set!(Unlogged(&mut page), FilHeader, file_flush_lsn, lsn);
            file.write_all_at(page, 0).await?;
            file.fsync().await?;
        }
        Ok(())
    }

    /// `fil_mkdir`: creates database directory `<data_home><db>`; an
    /// existing one is fine.
    pub async fn mkdir(&self, db: &str) -> bool {
        let path = format!("{}{db}", self.srv_config.data_home);
        let created = async {
            let mut unsynced = self.unsynced_dirs.lock().await;
            self.sync_unsynced(&mut unsynced).await?;
            unsynced.push_back(dir_of(&path));
            match self.backend.create_dir(path.clone().into()).await {
                Err(e) if e.kind != OsErrorKind::AlreadyExists => Err(e),
                // Whoever created it may not have come to the sync.
                _ => self.sync_unsynced(&mut unsynced).await,
            }
        };
        if let Err(e) = created.await {
            error!("cannot create directory {path}: {e}");
            return false;
        }
        true
    }

    /// Deletes database directory `<data_home><db>` if it is empty. Whether
    /// it is gone.
    pub async fn rmdir(&self, db: &str) -> bool {
        let path = format!("{}{db}", self.srv_config.data_home);
        match self.backend.remove_dir(path.clone().into()).await {
            Err(e) => e.kind == OsErrorKind::NotFound,
            Ok(()) => {
                if let Err(e) = self.sync_dir_of(&path).await {
                    warn!("{e}");
                }
                true
            }
        }
    }
}

/// How the names of files begin that have not got the name of a table yet.
pub const DDL_FILE_PREFIX: &str = "#ddl-";

/// The name, like that of a table, for the file of space `space` until its
/// table is committed, in the directory of `table_name`. Not in 1.0.6.
pub fn ddl_file_name(table_name: &str, space: SpaceId) -> String {
    let db = table_name.rfind('/').map_or("", |i| &table_name[..=i]);
    format!("{db}{DDL_FILE_PREFIX}{space}")
}

/// The space in the name of `path`, if it is one of [`ddl_file_name`].
pub fn ddl_file_space(path: &Path) -> Option<SpaceId> {
    let name = path.file_name()?.to_str()?;
    let id = name.strip_prefix(DDL_FILE_PREFIX)?.strip_suffix(".ibd")?;
    id.parse().ok().filter(|s: &SpaceId| s.to_string() == id)
}

/// Page 0 as `fil_create_new_single_table_tablespace` writes it: a zeroed
/// page with the space id and flags in the space header and the space id
/// in the FIL header, stamped by `buf_flush_init_for_writing` with LSN 0
/// and checksums on. For a compressed space this is the zip_size-byte
/// image of the (`FIL_PAGE_TYPE_ALLOCATED`) page with the compressed page
/// checksum; otherwise the whole `UNIV_PAGE_SIZE` page.
pub fn fil_initial_page0(
    space_id: SpaceId,
    flags: u32,
    zip_size: usize,
) -> Vec<u8> {
    let mut page = vec![0u8; UNIV_PAGE_SIZE];
    fsp_header_init_fields(&mut page, space_id, flags);
    set!(Unlogged(&mut page), FilHeader, space_id, space_id);
    if zip_size == 0 {
        let frame: &mut [u8; UNIV_PAGE_SIZE] =
            page.as_mut_slice().try_into().expect("page sized");
        buf_flush_init_for_writing(frame, 0, true);
    } else {
        page.truncate(zip_size);
        crate::buf::buf0zip::buf_flush_init_for_writing_zip(
            &mut page, 0, true,
        );
    }
    page
}

/// First id reserved for redo log spaces; data space ids stay below it.
/// ref: include/fil0fil.h `SRV_LOG_SPACE_FIRST_ID`.
pub const SRV_LOG_SPACE_FIRST_ID: SpaceId = 0xFFFF_FFF0;

#[cfg(test)]
mod send_sync {
    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn fil_is_send_and_sync() {
        assert_send_sync::<super::Fil>();
        assert_send_sync::<super::FilSpace>();
    }
}
