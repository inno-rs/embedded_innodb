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
    sync::Arc,
};

use parking_lot::Mutex;

use crate::innodb::innodb0types::{DbErr, UNIV_PAGE_SIZE};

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

    /// Read page `page_no` of `space`. A page past the end of the files
    /// reads as zeros (1.0.6 would fail the read; a zeroed page is what
    /// the file extension that the log describes leaves behind).
    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send;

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
        self.inner
            .lock()
            .durable
            .insert(space, MemSpace { size, pages: HashMap::new() });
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
        let r = if inner.durable.contains_key(&space) {
            inner.n_writes += 1;
            inner.pending.push((space, page_no, Box::new(*page)));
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
