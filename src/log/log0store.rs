//! The page access recovery needs: [`PageStore`], and an in-memory
//! implementation, [`MemPageStore`].
//!
//! Recovery in 1.0.6 reads and writes pages through the buffer pool and
//! `fil_io`. This port keeps recovery independent of the buffer pool: it
//! reads every page it recovers straight from the data files, applies the
//! hashed records and writes the page back (through the doublewrite
//! buffer), as `recv_apply_hashed_log_recs(FALSE)` followed by a flush
//! does. A `PageStore` is the data files: the system tablespace and the
//! single-table tablespaces of `fil_load_single_table_tablespaces`.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::Path,
    sync::Arc,
};

use parking_lot::Mutex;
use tracing::{error, warn};

use crate::{
    fil::fil0types::FilHeader,
    fsp::{
        fsp0fsp::{FSP_HEADER_OFFSET, FSP_SPACE_FLAGS, FSP_SPACE_ID},
        fsp0types::{fsp_flags_get_zip_size, fsp_page_size},
    },
    innodb::innodb0types::{DbErr, Lsn, UNIV_PAGE_SIZE},
    mach::mach0data::mach_read_from_4,
    os::{
        os0file::{CreateMode, OsError},
        os0io::{IoBackend, IoFile, find_ibd_files},
    },
    page::page0zip::PAGE_ZIP_MIN_SIZE,
};

/// A database page.
pub type PageBuf = Box<[u8; UNIV_PAGE_SIZE]>;

/// A zero-filled page.
pub fn page_buf_zeroed() -> PageBuf {
    vec![0u8; UNIV_PAGE_SIZE].into_boxed_slice().try_into().expect("page size")
}

/// The data files, as recovery sees them.
pub trait PageStore: Send + Sync {
    /// Whether tablespace `space` exists. Records for a space that does
    /// not exist are not hashed (`fil_tablespace_deleted_or_being_deleted_in_mem`).
    fn space_exists(&self, space: u32) -> bool;

    /// Size of tablespace `space` in pages, `None` if it does not exist
    /// (`fil_space_get_size`).
    fn space_size(&self, space: u32) -> Option<u32>;

    /// Compressed page size of `space` (`fil_space_get_zip_size`), 0 if
    /// it is not compressed or does not exist. A page of a compressed
    /// space is read as its `zip_size`-byte file image followed by zeros,
    /// and only the first `zip_size` bytes of a written page reach the
    /// file.
    fn zip_size(&self, _space: u32) -> usize {
        0
    }

    /// Read page `page_no` of `space`. A page past the end of the files
    /// reads as zeros (1.0.6 would fail the read; a zeroed page is what
    /// the file extension that the log describes leaves behind).
    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send;

    /// Read page `page_no` of `space` from the file, bypassing any page
    /// cache, as 1.0.6 reads the doublewrite area with `fil_io`: its pages
    /// are copies of other pages and are never cached. The default is
    /// [`read_page`](Self::read_page) (stores without a cache).
    fn read_page_raw(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        self.read_page(space, page_no)
    }

    /// Write page `page_no` of `space`, extending the space if needed.
    fn write_page(
        &self,
        space: u32,
        page_no: u32,
        page: &[u8; UNIV_PAGE_SIZE],
    ) -> impl Future<Output = Result<(), DbErr>> + Send;

    /// Make all writes durable (`fil_flush_file_spaces`).
    fn flush(&self) -> impl Future<Output = Result<(), DbErr>> + Send;
}

#[derive(Debug, Default)]
struct MemSpace {
    size: u32,
    /// Compressed page size, 0 if not compressed.
    zip_size: usize,
    pages: HashMap<u32, PageBuf>,
}

/// An in-memory [`PageStore`]. Clones share the same pages. Writes made
/// since the last [`flush`](PageStore::flush) can be discarded with
/// [`crash`](Self::crash), to model a crash before the data files were
/// synced.
#[derive(Debug, Clone, Default)]
pub struct MemPageStore {
    inner: Arc<Mutex<MemInner>>,
}

#[derive(Debug, Default)]
struct MemInner {
    durable: BTreeMap<u32, MemSpace>,
    /// Writes not yet flushed, in order.
    pending: Vec<(u32, u32, PageBuf)>,
    /// Number of `write_page` calls.
    n_writes: usize,
}

impl MemPageStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create tablespace `space` with `size` zero pages.
    pub fn create_space(&self, space: u32, size: u32) {
        self.inner.lock().durable.insert(
            space,
            MemSpace { size, zip_size: 0, pages: HashMap::new() },
        );
    }

    /// Create compressed tablespace `space` with `size` zero pages of
    /// `zip_size` bytes: only the first `zip_size` bytes of a written page
    /// are kept.
    pub fn create_zip_space(&self, space: u32, size: u32, zip_size: usize) {
        self.inner
            .lock()
            .durable
            .insert(space, MemSpace { size, zip_size, pages: HashMap::new() });
    }

    /// Remove tablespace `space`.
    pub fn drop_space(&self, space: u32) {
        let mut inner = self.inner.lock();
        inner.durable.remove(&space);
        inner.pending.retain(|w| w.0 != space);
    }

    /// Store `page` durably, bypassing the write path.
    pub fn put_page(&self, space: u32, page_no: u32, page: &[u8]) {
        let mut inner = self.inner.lock();
        let s = inner.durable.entry(space).or_default();
        s.size = s.size.max(page_no + 1);
        s.pages.insert(
            page_no,
            page.to_vec().into_boxed_slice().try_into().expect("page size"),
        );
    }

    /// The current (durable or pending) contents of a page.
    pub fn page(&self, space: u32, page_no: u32) -> Option<PageBuf> {
        let inner = self.inner.lock();
        if let Some(w) =
            inner.pending.iter().rev().find(|w| w.0 == space && w.1 == page_no)
        {
            return Some(w.2.clone());
        }
        let s = inner.durable.get(&space)?;
        if page_no >= s.size {
            return None;
        }
        Some(s.pages.get(&page_no).cloned().unwrap_or_else(page_buf_zeroed))
    }

    /// The ids of all tablespaces.
    pub fn spaces(&self) -> Vec<u32> {
        self.inner.lock().durable.keys().copied().collect()
    }

    /// Discard the writes since the last flush, except that the first
    /// `keep` of them reach the files and, if `torn` is set, the next one
    /// reaches them half-written (its first 8 KiB only).
    pub fn crash(&self, keep: usize, torn: bool) {
        let mut inner = self.inner.lock();
        let pending = std::mem::take(&mut inner.pending);
        for (i, (space, page_no, page)) in pending.into_iter().enumerate() {
            let Some(s) = inner.durable.get_mut(&space) else { continue };
            if i < keep {
                s.size = s.size.max(page_no + 1);
                s.pages.insert(page_no, page);
            } else if i == keep && torn {
                s.size = s.size.max(page_no + 1);
                let old =
                    s.pages.entry(page_no).or_insert_with(page_buf_zeroed);
                old[..UNIV_PAGE_SIZE / 2]
                    .copy_from_slice(&page[..UNIV_PAGE_SIZE / 2]);
            }
        }
    }

    /// Number of `write_page` calls so far.
    pub fn n_writes(&self) -> usize {
        self.inner.lock().n_writes
    }

    /// Number of writes not yet flushed.
    pub fn n_pending(&self) -> usize {
        self.inner.lock().pending.len()
    }
}

impl PageStore for MemPageStore {
    fn space_exists(&self, space: u32) -> bool {
        self.inner.lock().durable.contains_key(&space)
    }

    fn zip_size(&self, space: u32) -> usize {
        self.inner.lock().durable.get(&space).map_or(0, |s| s.zip_size)
    }

    fn space_size(&self, space: u32) -> Option<u32> {
        let inner = self.inner.lock();
        let s = inner.durable.get(&space)?;
        let pending = inner
            .pending
            .iter()
            .filter(|w| w.0 == space)
            .map(|w| w.1 + 1)
            .max();
        Some(s.size.max(pending.unwrap_or(0)))
    }

    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        let r = if self.space_exists(space) {
            Ok(self.page(space, page_no).unwrap_or_else(page_buf_zeroed))
        } else {
            Err(DbErr::TablespaceDeleted)
        };
        std::future::ready(r)
    }

    fn write_page(
        &self,
        space: u32,
        page_no: u32,
        page: &[u8; UNIV_PAGE_SIZE],
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        let mut inner = self.inner.lock();
        let r = if let Some(s) = inner.durable.get(&space) {
            let mut page = Box::new(*page);
            if s.zip_size != 0 {
                page[s.zip_size..].fill(0);
            }
            inner.n_writes += 1;
            inner.pending.push((space, page_no, page));
            Ok(())
        } else {
            Err(DbErr::TablespaceDeleted)
        };
        std::future::ready(r)
    }

    fn flush(&self) -> impl Future<Output = Result<(), DbErr>> + Send {
        let mut inner = self.inner.lock();
        let pending = std::mem::take(&mut inner.pending);
        for (space, page_no, page) in pending {
            if let Some(s) = inner.durable.get_mut(&space) {
                s.size = s.size.max(page_no + 1);
                s.pages.insert(page_no, page);
            }
        }
        std::future::ready(Ok(()))
    }
}

/// One file of a tablespace.
#[derive(Debug, Clone)]
struct SpaceFile {
    file: Arc<dyn IoFile>,
    /// Size in pages of the tablespace.
    n_pages: u32,
}

/// A tablespace.
#[derive(Debug)]
struct FileSpace {
    /// Compressed page size, 0 if not compressed.
    zip_size: usize,
    files: Vec<SpaceFile>,
}

/// A [`PageStore`] over data files: the system tablespace (one or more
/// `ibdata` files, the last of which grows) and single-table tablespaces
/// (one `.ibd` file each).
#[derive(Debug, Default)]
pub struct FilePageStore {
    spaces: Mutex<BTreeMap<u32, FileSpace>>,
}

impl FilePageStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add tablespace `space` made of `files`, in order, with the
    /// compressed page size `zip_size` (0 if it is not compressed). Each
    /// file's size is read from the file.
    pub async fn add_space(
        &self,
        space: u32,
        zip_size: usize,
        files: Vec<Arc<dyn IoFile>>,
    ) -> Result<(), DbErr> {
        let page_size = fsp_page_size(zip_size) as u64;
        let mut v = Vec::new();
        for file in files {
            let n_pages = (file.size().await? / page_size) as u32;
            v.push(SpaceFile { file, n_pages });
        }
        self.spaces.lock().insert(space, FileSpace { zip_size, files: v });
        Ok(())
    }

    /// Open the system tablespace files `system_files` (names relative to
    /// `data_dir`) and every other `*.ibd` file (`find_ibd_files`),
    /// whose space id and compressed page size are read from its FSP header.
    ///
    /// ref: fil/fil0fil.c `fil_load_single_table_tablespaces`,
    /// `fil_load_single_table_tablespace`.
    pub async fn open_dir(
        backend: &dyn IoBackend,
        data_dir: &Path,
        system_files: &[&str],
    ) -> Result<Self, DbErr> {
        Self::open_dir_or_skip(backend, data_dir, system_files, false).await
    }

    /// [`open_dir`](Self::open_dir). With `skip_unreadable`, `.ibd` files
    /// that can't be read are left out, and their log is not applied, as in
    /// 1.0.6 with `force_recovery`.
    pub async fn open_dir_or_skip(
        backend: &dyn IoBackend,
        data_dir: &Path,
        system_files: &[&str],
        skip_unreadable: bool,
    ) -> Result<Self, DbErr> {
        let failed = |e: OsError| {
            error!("recovery needs all data files: {e}");
            DbErr::IoError
        };
        let store = Self::new();
        let mut sys = Vec::new();
        for name in system_files {
            let path = data_dir.join(name);
            let file = backend.open(path, CreateMode::OsFileOpen).await;
            sys.push(file.map_err(failed)?);
        }
        store.add_space(0, 0, sys).await?;
        for path in find_ibd_files(backend, data_dir, skip_unreadable)
            .await
            .map_err(failed)?
        {
            let file =
                match backend.open(path.clone(), CreateMode::OsFileOpen).await
                {
                    Err(e) if skip_unreadable => {
                        warn!("the log of an unreadable file is lost: {e}");
                        continue;
                    }
                    r => r.map_err(failed)?,
                };
            let size = file.size().await.map_err(failed)?;
            if size < PAGE_ZIP_MIN_SIZE as u64 {
                warn!(
                    "{} is too small to be a tablespace; ignored",
                    path.display()
                );
                continue;
            }
            let page = match file
                .read_exact_at(vec![0; PAGE_ZIP_MIN_SIZE], 0)
                .await
            {
                Err(e) if skip_unreadable => {
                    warn!("the log of an unreadable file is lost: {e}");
                    continue;
                }
                r => r.map_err(failed)?,
            };
            let space =
                mach_read_from_4(&page[FSP_HEADER_OFFSET + FSP_SPACE_ID..]);
            if space == 0 || space == u32::MAX {
                warn!(
                    "{} has an invalid space id {space}; ignored",
                    path.display()
                );
                continue;
            }
            let flags =
                mach_read_from_4(&page[FSP_HEADER_OFFSET + FSP_SPACE_FLAGS..]);
            let Ok(zip_size) = fsp_flags_get_zip_size(flags) else {
                warn!(
                    "{} has invalid flags {flags:#x}; ignored",
                    path.display()
                );
                continue;
            };
            if size < fsp_page_size(zip_size) as u64 {
                warn!(
                    "{} is too small to be a tablespace; ignored",
                    path.display()
                );
                continue;
            }
            if store.space_exists(space) {
                warn!(
                    "{} has the space id {space} of another tablespace; ignored",
                    path.display()
                );
                continue;
            }
            store.add_space(space, zip_size, vec![file]).await?;
        }
        Ok(store)
    }

    /// [`open_dir`](Self::open_dir) with the default (std) I/O backend.
    pub async fn open_dir_default(
        data_dir: &Path,
        system_files: &[&str],
    ) -> Result<Self, DbErr> {
        Self::open_dir(
            &*crate::os::os0io::default_backend(),
            data_dir,
            system_files,
        )
        .await
    }

    /// The smallest and largest `FIL_PAGE_FILE_FLUSH_LSN` on the first
    /// pages of the system tablespace files.
    ///
    /// ref: fil/fil0fil.c `fil_read_flushed_lsn_and_arch_log_no`.
    pub async fn system_flushed_lsn_range(&self) -> Result<(Lsn, Lsn), DbErr> {
        let files = match self.spaces.lock().get(&0) {
            Some(s) => s.files.clone(),
            None => Vec::new(),
        };
        let (mut min, mut max) = (Lsn::MAX, 0);
        for f in files {
            let page =
                f.file.read_exact_at(vec![0; UNIV_PAGE_SIZE], 0).await?;
            let lsn = FilHeader::of(&page).file_flush_lsn.get();
            min = min.min(lsn);
            max = max.max(lsn);
        }
        if max == 0 && min == Lsn::MAX {
            return Err(DbErr::Error);
        }
        Ok((min, max))
    }

    /// The file, offset and size of a page; past the end, the last file
    /// (which grows).
    fn locate(
        &self,
        space: u32,
        page_no: u32,
    ) -> Option<(Arc<dyn IoFile>, u64, usize, bool)> {
        let spaces = self.spaces.lock();
        let FileSpace { zip_size, files } = spaces.get(&space)?;
        let page_size = fsp_page_size(*zip_size);
        let mut first = 0u32;
        for (i, f) in files.iter().enumerate() {
            if page_no < first + f.n_pages || i + 1 == files.len() {
                let in_file = page_no - first;
                return Some((
                    f.file.clone(),
                    u64::from(in_file) * page_size as u64,
                    page_size,
                    in_file >= f.n_pages,
                ));
            }
            first += f.n_pages;
        }
        None
    }
}

impl PageStore for FilePageStore {
    fn space_exists(&self, space: u32) -> bool {
        self.spaces.lock().contains_key(&space)
    }

    fn space_size(&self, space: u32) -> Option<u32> {
        let spaces = self.spaces.lock();
        Some(spaces.get(&space)?.files.iter().map(|f| f.n_pages).sum())
    }

    fn zip_size(&self, space: u32) -> usize {
        self.spaces.lock().get(&space).map_or(0, |s| s.zip_size)
    }

    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        let loc = self.locate(space, page_no);
        async move {
            let (file, offset, page_size, beyond) =
                loc.ok_or(DbErr::TablespaceDeleted)?;
            if beyond {
                return Ok(page_buf_zeroed());
            }
            let mut v = file.read_exact_at(vec![0; page_size], offset).await?;
            v.resize(UNIV_PAGE_SIZE, 0);
            Ok(v.into_boxed_slice().try_into().expect("page size"))
        }
    }

    fn write_page(
        &self,
        space: u32,
        page_no: u32,
        page: &[u8; UNIV_PAGE_SIZE],
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        let loc = self.locate(space, page_no);
        let mut bytes = page.to_vec();
        async move {
            let (file, offset, page_size, beyond) =
                loc.ok_or(DbErr::TablespaceDeleted)?;
            bytes.truncate(page_size);
            file.write_all_at(bytes, offset).await?;
            if beyond {
                let mut spaces = self.spaces.lock();
                if let Some(last) =
                    spaces.get_mut(&space).and_then(|s| s.files.last_mut())
                {
                    let n = (offset / page_size as u64) as u32 + 1;
                    last.n_pages = last.n_pages.max(n);
                }
            }
            Ok(())
        }
    }

    fn flush(&self) -> impl Future<Output = Result<(), DbErr>> + Send {
        let files: Vec<_> = self
            .spaces
            .lock()
            .values()
            .flat_map(|s| s.files.iter().map(|f| f.file.clone()))
            .collect();
        async move {
            for f in files {
                f.fsync().await?;
            }
            Ok(())
        }
    }
}

/// Whether `page` fails the 1.0.6 page check (LSN fields or checksums;
/// `buf_page_is_corrupted`). An all-zero page passes.
pub fn page_is_corrupted(page: &[u8], use_checksums: bool) -> bool {
    let page: &[u8; UNIV_PAGE_SIZE] = page.try_into().expect("page size");
    crate::buf::buf0checksum::buf_page_is_corrupted(page, use_checksums)
}
