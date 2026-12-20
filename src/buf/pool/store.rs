//! [`PageStore`] adapters, so recovery (which runs over a `PageStore`
//! before the dictionary is booted) can run on the data files the pool
//! uses:
//!
//! * [`FilStore`]: straight to the [`Fil`] tablespaces, no caching (the
//!   doublewrite restore pass uses it).
//! * [`PoolPageStore`]: reads through the new buffer pool (so the pages
//!   recovery touches are cached for what follows; a page that fails the
//!   checksum test is read from the file uncached, so the doublewrite
//!   restore can replace it) and writes through to
//!   the files, keeping a resident frame in step. Writes bypass the flush
//!   list, so it is for a pool that has no dirty pages yet, which is the
//!   case while recovery runs (1.0.6 applies the log before any mtr).

use std::{future::Future, sync::Arc};

use super::{
    api::{BufferPool, GetMode, LatchMode},
    guard::PageGuard,
};
use crate::{
    fil::{fil0fil::Fil, fil0types::FilType},
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
    log::log0store::{PageBuf, PageStore, page_buf_zeroed},
};

/// A [`PageStore`] over the tablespaces of a [`Fil`].
#[derive(Clone)]
pub struct FilStore {
    fil: Arc<Fil>,
}

impl std::fmt::Debug for FilStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilStore").finish_non_exhaustive()
    }
}

impl FilStore {
    /// A store over `fil`.
    pub fn new(fil: Arc<Fil>) -> Self {
        Self { fil }
    }

    fn size(&self, space: u32) -> Option<u32> {
        Some(self.fil.space_get_by_id(space)?.size_in_pages() as u32)
    }
}

async fn fil_read(
    fil: &Fil,
    size: Option<u32>,
    space: u32,
    page_no: u32,
) -> Result<PageBuf, DbErr> {
    let size = size.ok_or(DbErr::TablespaceDeleted)?;
    if page_no >= size {
        return Ok(page_buf_zeroed());
    }
    let v = fil.read(space, page_no, 0, UNIV_PAGE_SIZE).await?;
    Ok(v.into_boxed_slice().try_into().expect("page size"))
}

async fn fil_write(
    fil: &Fil,
    size: Option<u32>,
    space: u32,
    page_no: u32,
    page: &[u8; UNIV_PAGE_SIZE],
) -> Result<(), DbErr> {
    let size = size.ok_or(DbErr::TablespaceDeleted)?;
    if page_no >= size
        && !fil
            .extend_space_to_desired_size(
                size as usize,
                space,
                page_no as usize + 1,
            )
            .await
    {
        return Err(DbErr::OutOfFileSpace);
    }
    fil.write(space, page_no, 0, page).await
}

impl PageStore for FilStore {
    fn space_exists(&self, space: u32) -> bool {
        self.fil.space_get_by_id(space).is_some()
    }

    fn space_size(&self, space: u32) -> Option<u32> {
        self.size(space)
    }

    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        fil_read(&self.fil, self.size(space), space, page_no)
    }

    fn write_page(
        &self,
        space: u32,
        page_no: u32,
        page: &[u8; UNIV_PAGE_SIZE],
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        fil_write(&self.fil, self.size(space), space, page_no, page)
    }

    fn flush(&self) -> impl Future<Output = Result<(), DbErr>> + Send {
        self.fil.flush_file_spaces(FilType::FilTablespace)
    }
}

/// A [`PageStore`] that reads through a buffer pool and writes through to
/// its files (module docs).
pub struct PoolPageStore<'p, P: BufferPool> {
    pool: &'p P,
    files: FilStore,
}

impl<P: BufferPool> std::fmt::Debug for PoolPageStore<'_, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolPageStore").finish_non_exhaustive()
    }
}

impl<'p, P: BufferPool> PoolPageStore<'p, P> {
    /// A store over `pool`, whose pages live in `fil`.
    pub fn new(pool: &'p P, fil: Arc<Fil>) -> Self {
        Self { pool, files: FilStore::new(fil) }
    }
}

impl<P: BufferPool> PageStore for PoolPageStore<'_, P> {
    fn space_exists(&self, space: u32) -> bool {
        self.files.space_exists(space)
    }

    fn space_size(&self, space: u32) -> Option<u32> {
        self.files.space_size(space)
    }

    fn read_page(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        let size = self.files.size(space);
        async move {
            let size = size.ok_or(DbErr::TablespaceDeleted)?;
            if page_no >= size {
                return Ok(page_buf_zeroed());
            }
            let id = PageId { space_id: space, page_no };
            let g = match self
                .pool
                .get(id, LatchMode::Shared, GetMode::Always)
                .await
            {
                Ok(g) => g.ok_or(DbErr::Error)?,
                // A page that fails the checksum test (torn by a crash) is
                // not cached; recovery gets the file's bytes, as 1.0.6's
                // doublewrite restore and `recv_recover_page` read them
                // with `fil_io`, and decides.
                Err(DbErr::Corruption) => {
                    return fil_read(
                        &self.files.fil,
                        Some(size),
                        space,
                        page_no,
                    )
                    .await;
                }
                Err(e) => return Err(e),
            };
            let mut out = page_buf_zeroed();
            out.copy_from_slice(g.as_ref());
            Ok(out)
        }
    }

    fn read_page_raw(
        &self,
        space: u32,
        page_no: u32,
    ) -> impl Future<Output = Result<PageBuf, DbErr>> + Send {
        self.files.read_page(space, page_no)
    }

    fn write_page(
        &self,
        space: u32,
        page_no: u32,
        page: &[u8; UNIV_PAGE_SIZE],
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        let size = self.files.size(space);
        async move {
            let id = PageId { space_id: space, page_no };
            // X on a resident copy keeps readers from seeing the file and
            // the frame disagree.
            let resident = self
                .pool
                .get(id, LatchMode::Exclusive, GetMode::IfInPool)
                .await?;
            fil_write(&self.files.fil, size, space, page_no, page).await?;
            if let Some(g) = resident {
                let PageGuard::Write(mut g) = g else {
                    unreachable!("X requested")
                };
                debug_assert_eq!(
                    g.meta().oldest(),
                    0,
                    "PoolPageStore write over a dirty frame of {id}"
                );
                g.bytes_mut_internal().copy_from_slice(page);
            }
            Ok(())
        }
    }

    fn flush(&self) -> impl Future<Output = Result<(), DbErr>> + Send {
        self.files.flush()
    }
}
