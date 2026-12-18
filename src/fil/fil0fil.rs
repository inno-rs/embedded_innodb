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
//! # Cancellation
//!
//! All async methods are cancellation safe: I/O uses owned buffers (see
//! [`crate::os::os0io`]), the caller's buffer is only touched after the read
//! completed, and the per-node modification counter is bumped both before
//! and after a write so that a dropped write can only make `flush` do an
//! extra fsync, never skip a needed one.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use tracing::{error, warn};

use crate::{
    buf::buf0checksum::buf_flush_init_for_writing,
    fil::fil0types::{
        FIL_IBD_FILE_INITIAL_SIZE, FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID,
        FIL_SPACE_MAGIC_N, FilType,
    },
    fsp::{fsp0fsp::fsp_header_init_fields, fsp0types::SYS_TABLESPACE},
    innodb::innodb0types::{
        DbErr, IB_FILE_BLOCK_SIZE, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE,
    },
    mach::mach0data::mach_write_to_4,
    os::{
        os0file::{CreateMode, IORequest},
        os0io::{IoBackend, IoFile, RawBuf, default_backend},
    },
    srv::srv0srv::Config,
    ut::ut0dbg::ut_a,
};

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
    file: Option<Arc<dyn IoFile>>,
    /// Value of the global modification counter at the last write.
    modification_counter: u64,
    /// Value of `modification_counter` covered by the last fsync.
    flush_counter: u64,
}

impl FilNode {
    fn new(name: &str, size_in_pages: usize) -> Self {
        Self {
            name: name.to_string(),
            size_in_pages,
            file: None,
            modification_counter: 0,
            flush_counter: 0,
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
}

impl SpaceNodes {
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
}

#[derive(Debug, Default)]
struct FilState {
    spaces: HashMap<SpaceId, Arc<FilSpace>>,
    by_name: HashMap<String, SpaceId>,
    tablespace_version: i64,
    max_assigned_id: SpaceId,
}

/// The file-space registry.
///
/// ref: fil/fil0fil.c `fil_system_struct`.
pub struct Fil {
    state: Mutex<FilState>,
    backend: Arc<dyn IoBackend>,
    /// Incremented on every write; nodes remember the value of their last
    /// write so `flush` knows which files need an fsync.
    modification_counter: AtomicU64,
    /// Soft limit on simultaneously open files (not yet enforced by closing
    /// files; a warning is logged when exceeded).
    max_n_open: usize,
    n_open: AtomicU64,
    srv_config: Arc<Config>,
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
            max_n_open,
            n_open: AtomicU64::new(0),
            srv_config,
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

    /// Look up a space by id.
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

    /// Type of a space, `None` if it does not exist.
    ///
    /// ref: fil/fil0fil.c `fil_space_get_type`.
    pub fn space_get_type(&self, space_id: SpaceId) -> Option<FilType> {
        self.space_get_by_id(space_id).map(|s| s.fil_type)
    }

    /// True if the space does not exist, or exists with a different version
    /// than `version` (a version of `-1` matches any version).
    ///
    /// ref: fil/fil0fil.c `fil_tablespace_deleted_or_being_deleted_in_mem`.
    pub fn tablespace_deleted_or_being_deleted(
        &self,
        space_id: SpaceId,
        version: i64,
    ) -> bool {
        match self.space_get_by_id(space_id) {
            None => true,
            Some(s) => version != -1 && s.tablespace_version != version,
        }
    }

    /// Size of the space in pages. For a single-table space whose size is
    /// not yet known, the file is opened to find out.
    ///
    /// ref: fil/fil0fil.c `fil_space_get_size`.
    pub async fn space_get_size(&self, space_id: SpaceId) -> usize {
        let Some(space) = self.space_get_by_id(space_id) else {
            return 0;
        };
        let needs_open = {
            let nodes = space.nodes();
            nodes.size_in_pages == 0
                && space.fil_type == FilType::FilTablespace
                && nodes.nodes.len() == 1
        };
        if needs_open && let Err(e) = self.node_file(&space, 0).await {
            error!("space_get_size: cannot open space {space_id}: {e}");
        }
        space.size_in_pages()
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
        let name = {
            let nodes = space.nodes();
            let node = &nodes.nodes[idx];
            if let Some(f) = &node.file {
                return Ok(f.clone());
            }
            node.name.clone()
        };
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
        if let Some(existing) = &nodes.nodes[idx].file {
            // Another task opened it while we were waiting; use theirs.
            return Ok(existing.clone());
        }
        if nodes.nodes[idx].size_in_pages == 0 {
            let pages = (bytes / UNIV_PAGE_SIZE as u64) as usize;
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

    /// Resolve `(space_id, page_no, byte_offset, len)` to a node index, an
    /// open file and an absolute byte offset within it.
    async fn resolve(
        &self,
        space_id: SpaceId,
        page_no: PageNo,
        byte_offset: usize,
        len: usize,
    ) -> Result<(Arc<FilSpace>, usize, Arc<dyn IoFile>, u64), DbErr> {
        let Some(space) = self.space_get_by_id(space_id) else {
            error!(
                space_id,
                page_no,
                "trying to do i/o to a tablespace which does not exist"
            );
            return Err(DbErr::TablespaceDeleted);
        };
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
            let node_bytes = nodes.nodes[idx].size_in_pages * UNIV_PAGE_SIZE;
            if rel_page * UNIV_PAGE_SIZE + byte_offset + len > node_bytes {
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
        let offset = (rel_page * UNIV_PAGE_SIZE + byte_offset) as u64;
        Ok((space, idx, file, offset))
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
        ut_a!(byte_offset % IB_FILE_BLOCK_SIZE == 0);
        ut_a!(len % IB_FILE_BLOCK_SIZE == 0);
        let (_space, _idx, file, offset) =
            self.resolve(space_id, page_no, byte_offset, len).await?;
        file.read_exact_at(vec![0u8; len], offset).await.map_err(|e| {
            error!("{e}");
            DbErr::from(e)
        })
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
        ut_a!(byte_offset % IB_FILE_BLOCK_SIZE == 0);
        ut_a!(buf.len() % IB_FILE_BLOCK_SIZE == 0);
        let (space, idx, file, offset) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        // Mark the node modified before the write is issued (and again after
        // it completes): a write that is cancelled mid-way can then only
        // cause a redundant fsync, and a write still in flight while `flush`
        // runs leaves the node marked unflushed.
        self.mark_modified(&space, idx);
        file.write_all_at(buf.to_vec(), offset).await.map_err(|e| {
            error!("{e}");
            DbErr::from(e)
        })?;
        self.mark_modified(&space, idx);
        Ok(())
    }

    /// Read `buf.len()` bytes of page `page_no` of `space_id` (starting
    /// `byte_offset` into the page) directly into caller memory, e.g. a
    /// frame in a buffer pool's reserved virtual-memory region.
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
    ) -> Result<(), DbErr> {
        ut_a!(byte_offset % IB_FILE_BLOCK_SIZE == 0);
        ut_a!(buf.len() % IB_FILE_BLOCK_SIZE == 0);
        let (_space, _idx, file, offset) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        // SAFETY: forwarded from this function's contract.
        let fut = unsafe { file.read_exact_at_raw(buf, offset) };
        fut.await.map_err(|e| {
            error!("{e}");
            DbErr::from(e)
        })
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
        ut_a!(byte_offset % IB_FILE_BLOCK_SIZE == 0);
        ut_a!(buf.len() % IB_FILE_BLOCK_SIZE == 0);
        let (space, idx, file, offset) =
            self.resolve(space_id, page_no, byte_offset, buf.len()).await?;
        self.mark_modified(&space, idx);
        // SAFETY: forwarded from this function's contract.
        let fut = unsafe { file.write_all_at_raw(buf, offset) };
        fut.await.map_err(|e| {
            error!("{e}");
            DbErr::from(e)
        })?;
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

    /// fsync every file of `space_id` that has been written since its last
    /// fsync. A missing space is not an error (it may have been dropped).
    ///
    /// ref: fil/fil0fil.c `fil_flush`.
    pub async fn flush(&self, space_id: SpaceId) -> Result<(), DbErr> {
        let Some(space) = self.space_get_by_id(space_id) else {
            return Ok(());
        };
        // Snapshot the files to sync, then fsync without holding the lock.
        let todo: Vec<(usize, u64, Arc<dyn IoFile>)> = {
            let nodes = space.nodes();
            nodes
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.has_unflushed_writes())
                .filter_map(|(i, n)| {
                    n.file.clone().map(|f| (i, n.modification_counter, f))
                })
                .collect()
        };
        for (idx, counter, file) in todo {
            file.fsync().await.map_err(|e| {
                error!("{e}");
                DbErr::from(e)
            })?;
            let mut nodes = space.nodes();
            if let Some(n) = nodes.nodes.get_mut(idx) {
                n.flush_counter = n.flush_counter.max(counter);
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
        ut_a!(flags == 0);
        ut_a!(size >= FIL_IBD_FILE_INITIAL_SIZE);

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
        // file to its space before the buffer pool writes anything.
        let mut page = vec![0u8; UNIV_PAGE_SIZE];
        {
            let frame: &mut [u8; UNIV_PAGE_SIZE] =
                page.as_mut_slice().try_into().expect("page sized");
            fsp_header_init_fields(frame, space_id, flags as u32);
            mach_write_to_4(
                &mut frame[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..],
                space_id,
            );
            buf_flush_init_for_writing(frame, 0, true);
        }
        let result = async {
            file.set_len((size * UNIV_PAGE_SIZE) as u64).await?;
            file.write_all_at(page, 0).await?;
            file.fsync().await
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
        let Some(space) = self.space_get_by_id(space_id) else {
            return false;
        };
        let last = {
            let nodes = space.nodes();
            if nodes.size_in_pages >= size_after_extend {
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
        // publish the size. Concurrent extenders of one space are serialized
        // by the caller (fsp holds the space header X-latched).
        let node_pages = {
            let nodes = space.nodes();
            if nodes.size_in_pages >= size_after_extend {
                return true;
            }
            nodes.nodes[last].size_in_pages
                + (size_after_extend - nodes.size_in_pages)
        };
        if let Err(e) =
            file.set_len((node_pages * UNIV_PAGE_SIZE) as u64).await
        {
            error!("extend: {e}");
            return false;
        }
        let mut nodes = space.nodes();
        if nodes.size_in_pages < size_after_extend {
            nodes.nodes[last].size_in_pages = node_pages;
            nodes.size_in_pages = size_after_extend;
        }
        true
    }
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
