//! What file-space management needs from the buffer pool and `fil`
//! ([`FspIo`]), and an in-memory implementation ([`MemSpaces`]).
//!
//! In 1.0.6 `fsp0fsp.c` reaches pages through `buf_page_get` /
//! `buf_page_create`, file sizes through `fil_space_get_size` /
//! `fil_extend_space_to_desired_size`, the in-memory extent reservations
//! through `fil_space_reserve_free_extents`, and the system tablespace
//! auto-extend settings through `srv_*` globals. [`FspIo`] collects exactly
//! those, so the fsp algorithms are independent of the buffer pool rewrite:
//! they run unchanged on [`MemSpaces`] (tests, building a system tablespace
//! image) and later on the mini-transaction (`MtrPage`, P4).

use std::collections::HashMap;

use crate::{
    fil::fil0types::{
        FIL_PAGE_FILE_FLUSH_LSN, FIL_PAGE_NEXT, FIL_PAGE_PREV, FIL_PAGE_TYPE,
        FilPageType,
    },
    fsp::fsp0types::FSP_EXTENT_SIZE,
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageNo, SpaceId, UNIV_PAGE_SIZE},
};

/// Settings for auto-extending the last data file of the system tablespace
/// (`srv_auto_extend_last_data_file`, `SRV_AUTO_EXTEND_INCREMENT`,
/// `srv_last_file_size_max`, `srv_data_file_sizes[last]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysAutoExtend {
    /// `SRV_AUTO_EXTEND_INCREMENT` in pages (1.0.6 default: 8 MiB = 512).
    pub increment: u32,
    /// `srv_last_file_size_max` in pages; 0 means unlimited.
    pub last_file_size_max: u32,
    /// `srv_data_file_sizes[srv_n_data_files - 1]` in pages.
    pub last_file_size: u32,
}

impl SysAutoExtend {
    /// The 1.0.6 defaults for a single auto-extending data file of
    /// `size` pages: 8 MiB increments, no maximum.
    pub fn default_for(size: u32) -> Self {
        SysAutoExtend {
            increment: 8 * (1024 * 1024 / UNIV_PAGE_SIZE as u32),
            last_file_size_max: 0,
            last_file_size: size,
        }
    }
}

/// Page, file and reservation access for file-space management.
pub trait FspIo: FilePages {
    /// `buf_page_create`: the frame of a page whose prior contents are to be
    /// ignored, with `FIL_PAGE_PREV`/`NEXT` set to `FIL_NULL`, the page type
    /// set to `ALLOCATED` and the file flush LSN zeroed. The rest of the
    /// frame is unspecified (1.0.6 leaves whatever the buffer frame held).
    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr>;

    /// `fil_space_get_size`: the size of the space's files in pages.
    fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr>;

    /// `fil_extend_space_to_desired_size`: extends the space's last file to
    /// at least `size_after_extend` pages. Returns whether the full
    /// extension succeeded and the actual size in pages afterwards. For
    /// space 0 it also keeps the last data file size of
    /// [`FspIo::sys_autoextend`] up to date, rounded down to whole MiB.
    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr>;

    /// `fil_space_reserve_free_extents`: reserves `n_to_reserve` extents if
    /// the extents reserved so far plus `n_to_reserve` do not exceed
    /// `n_free_now`.
    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool;

    /// `fil_space_release_free_extents`.
    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32);

    /// The auto-extend settings of the system tablespace, or `None` if its
    /// last data file does not auto-extend.
    fn sys_autoextend(&self) -> Option<SysAutoExtend>;
}

/// One tablespace held in memory.
#[derive(Default)]
struct MemSpace {
    /// Size of the space's files, in pages.
    size: u32,
    /// The largest size the files may grow to (simulates a full disk).
    max_size: Option<u32>,
    /// Pages that were touched; untouched pages read as zeros (the file is
    /// zero-filled when it is created or extended).
    pages: HashMap<PageNo, Box<[u8]>>,
    n_reserved_extents: u32,
}

/// Tablespaces held entirely in memory, with zero-filled files and an
/// unbounded buffer pool whose fresh frames are zero. A page created with
/// [`FspIo::page_create`] keeps its previous contents (as a page resident
/// in the 1.0.6 buffer pool does).
#[derive(Default)]
pub struct MemSpaces {
    spaces: HashMap<SpaceId, MemSpace>,
    sys_autoextend: Option<SysAutoExtend>,
}

impl MemSpaces {
    /// No spaces.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates `space` with files of `size` zero pages.
    pub fn create_space(&mut self, space: SpaceId, size: u32) {
        self.spaces.insert(space, MemSpace { size, ..MemSpace::default() });
    }

    /// Sets the system tablespace auto-extend settings.
    pub fn set_sys_autoextend(&mut self, autoextend: Option<SysAutoExtend>) {
        self.sys_autoextend = autoextend;
    }

    /// Limits how far `space` can be extended (a full disk).
    pub fn set_max_size(&mut self, space: SpaceId, max_size: Option<u32>) {
        if let Some(s) = self.spaces.get_mut(&space) {
            s.max_size = max_size;
        }
    }

    /// The extents currently reserved in `space`.
    pub fn n_reserved_extents(&self, space: SpaceId) -> u32 {
        self.spaces.get(&space).map_or(0, |s| s.n_reserved_extents)
    }

    /// Creates `space` from a file image (whole pages; a trailing partial
    /// page is ignored), for example an `ibdata1` written by 1.0.6.
    pub fn load_space(&mut self, space: SpaceId, image: &[u8]) {
        let pages = image
            .chunks_exact(UNIV_PAGE_SIZE)
            .enumerate()
            .filter(|(_, p)| p.iter().any(|&b| b != 0))
            .map(|(no, p)| (no as PageNo, Box::<[u8]>::from(p)))
            .collect();
        let size = (image.len() / UNIV_PAGE_SIZE) as u32;
        self.spaces
            .insert(space, MemSpace { size, pages, ..MemSpace::default() });
    }

    /// The file image of `space`: `size` pages, untouched pages zero.
    pub fn image(&self, space: SpaceId) -> Option<Vec<u8>> {
        let s = self.spaces.get(&space)?;
        let mut out = vec![0u8; s.size as usize * UNIV_PAGE_SIZE];
        for (no, p) in &s.pages {
            let start = *no as usize * UNIV_PAGE_SIZE;
            if start < out.len() {
                out[start..start + UNIV_PAGE_SIZE].copy_from_slice(p);
            }
        }
        Some(out)
    }

    fn frame(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        let s = self.spaces.get_mut(&space).ok_or(DbErr::TablespaceDeleted)?;
        if page_no >= s.size {
            return Err(DbErr::IoError);
        }
        Ok(s.pages
            .entry(page_no)
            .or_insert_with(|| vec![0u8; UNIV_PAGE_SIZE].into_boxed_slice()))
    }
}

impl FilePages for MemSpaces {
    fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        self.frame(space, page_no).map(|p| &*p)
    }

    fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        self.frame(space, page_no)
    }
}

impl FspIo for MemSpaces {
    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        let frame = self.frame(space, page_no)?;
        frame[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].fill(0xff);
        frame[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].fill(0xff);
        frame[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            .copy_from_slice(&(FilPageType::Allocated as u16).to_be_bytes());
        frame[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8].fill(0);
        Ok(frame)
    }

    fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        self.spaces.get(&space).map(|s| s.size).ok_or(DbErr::TablespaceDeleted)
    }

    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr> {
        let s = self.spaces.get_mut(&space).ok_or(DbErr::TablespaceDeleted)?;
        if s.size >= size_after_extend {
            return Ok((true, s.size));
        }
        let old = s.size;
        let new = s.max_size.map_or(size_after_extend, |m| {
            size_after_extend.min(m.max(s.size))
        });
        s.size = new;
        let success = new == size_after_extend;
        if space == 0
            && let Some(a) = self.sys_autoextend.as_mut()
        {
            let pages_per_mb = FSP_EXTENT_SIZE as u32;
            let last = a.last_file_size + (new - old);
            a.last_file_size = last / pages_per_mb * pages_per_mb;
        }
        Ok((success, new))
    }

    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        let Some(s) = self.spaces.get_mut(&space) else { return false };
        if s.n_reserved_extents + n_to_reserve > n_free_now {
            false
        } else {
            s.n_reserved_extents += n_to_reserve;
            true
        }
    }

    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32) {
        if let Some(s) = self.spaces.get_mut(&space) {
            s.n_reserved_extents =
                s.n_reserved_extents.saturating_sub(n_reserved);
        }
    }

    fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        self.sys_autoextend
    }
}
