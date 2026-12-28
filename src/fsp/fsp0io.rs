//! What file-space management needs from the buffer pool and `fil`
//! ([`FspIo`]), and an in-memory implementation ([`MemSpaces`]).
//!
//! In 1.0.6 `fsp0fsp.c` reaches pages through `buf_page_get` /
//! `buf_page_create`, file sizes through `fil_space_get_size` /
//! `fil_extend_space_to_desired_size`, the in-memory extent reservations
//! through `fil_space_reserve_free_extents`, and the system tablespace
//! auto-extend settings through `srv_*` globals. [`FspIo`] collects exactly
//! those. It is implemented by the mini-transaction over the buffer pool
//! ([`Mtr`] with an [`MtrEnv`](crate::mtr::mtr0mtr::MtrEnv)) and by [`MemSpaces`] (tests, building a
//! system tablespace image in memory), whose writes are logged and checked
//! against their redo like the mtr's.

use std::{collections::HashMap, future::Future};

use crate::{
    buf::pool::BufferPool,
    fil::fil0types::{FILL_NULL, FilHeader, FilPageType},
    fsp::fsp0types::FSP_EXTENT_SIZE,
    fut::fut0fut::{FilePages, PageLatch},
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{
            Mtr, MtrLog, MtrLogSink, MtrPage, PageState, verify_redo_group,
        },
        mtr0types::MtrLogMode,
    },
    page::{
        page0types::{PageWrite, Unlogged, set},
        page0zip::PageZipDes,
    },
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
    /// ignored, X-latched, with `FIL_PAGE_PREV`/`NEXT` set to `FIL_NULL`,
    /// the page type set to `ALLOCATED` and the file flush LSN zeroed. The
    /// rest of the frame is unspecified (the pool zeroes it; 1.0.6 leaves
    /// whatever the buffer frame held). These writes are not logged, as in
    /// 1.0.6: the caller initializes the page with logged records.
    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> impl Future<Output = Result<MtrPage<'_>, DbErr>> + Send;

    /// `fil_space_get_size`: the size of the space's files in pages.
    fn space_size(
        &mut self,
        space: SpaceId,
    ) -> impl Future<Output = Result<u32, DbErr>> + Send;

    /// `fil_extend_space_to_desired_size`: extends the space's last file to
    /// at least `size_after_extend` pages. Returns whether the full
    /// extension succeeded and the actual size in pages afterwards. For
    /// space 0 it also keeps the last data file size of
    /// [`FspIo::sys_autoextend`] up to date, rounded down to whole MiB.
    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> impl Future<Output = Result<(bool, u32), DbErr>> + Send;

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

    /// `ibuf_free_excess_pages`: called before a segment operation
    /// X-latches the system tablespace when this mini-transaction does not
    /// hold that latch yet (1.0.6: `rw_lock_get_x_lock_count == 1`).
    /// Frees surplus pages of the insert buffer free list in mini-
    /// transactions of its own. Nothing without an insert buffer.
    fn ibuf_free_excess_pages(
        &mut self,
    ) -> impl Future<Output = Result<(), DbErr>> + Send {
        async { Ok(()) }
    }

    /// Notes which pages of the group of `hint` have entries in the insert
    /// buffer, so that [`page_create`](Self::page_create) needn't look. Called
    /// with the space header latched. The entries of a free page can only
    /// become fewer, and no page becomes free while the latch is held. Does
    /// nothing after the first change, because it may fail. Returns whether the
    /// pages are known.
    fn note_buffered_pages(
        &mut self,
        _space: SpaceId,
        _hint: PageNo,
    ) -> impl Future<Output = Result<bool, DbErr>> + Send {
        async { Ok(true) }
    }

    /// Whether this mini-transaction has changed a page.
    fn has_changes(&self) -> bool {
        false
    }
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
    /// Compressed page size (0: uncompressed). Pages of a compressed space
    /// are `zip_size` bytes in the file; in memory each touched page has a
    /// frame and a compressed image, as in the buffer pool.
    zip_size: usize,
    /// The compressed images of the touched pages of a compressed space.
    zips: HashMap<PageNo, PageZipDes>,
    n_reserved_extents: u32,
}

/// Tablespaces held entirely in memory, with zero-filled files and an
/// unbounded buffer pool whose fresh frames are zero. A page created with
/// [`FspIo::page_create`] keeps its previous contents (as a page resident
/// in the 1.0.6 buffer pool does).
///
/// It is also a mini-transaction: it records the latches taken
/// ([`FilePages::page_latch`]) and logs every write like
/// [`Mtr`]; at [`FilePages::commit`] (and on drop) the record group is
/// replayed on copies of the pages taken before their first write and
/// must reproduce them (the redo self-check of
/// [`crate::mtr::mtr0mtr`]).
pub struct MemSpaces {
    spaces: HashMap<SpaceId, MemSpace>,
    sys_autoextend: Option<SysAutoExtend>,
    memo: Vec<(PageId, PageLatch)>,
    log: MtrLog,
    states: HashMap<PageId, PageState>,
    /// Record groups committed so far (tests may read and clear them).
    pub committed: Vec<Vec<u8>>,
}

impl Default for MemSpaces {
    fn default() -> Self {
        MemSpaces {
            spaces: HashMap::new(),
            sys_autoextend: None,
            memo: Vec::new(),
            log: MtrLog::new(),
            states: HashMap::new(),
            committed: Vec::new(),
        }
    }
}

impl Drop for MemSpaces {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.check_redo();
        }
    }
}

fn mem_frame(
    spaces: &mut HashMap<SpaceId, MemSpace>,
    space: SpaceId,
    page_no: PageNo,
) -> Result<&mut [u8], DbErr> {
    mem_page(spaces, space, page_no).map(|(f, _)| f)
}

/// The frame and, in a compressed space, the compressed image of a page.
fn mem_page(
    spaces: &mut HashMap<SpaceId, MemSpace>,
    space: SpaceId,
    page_no: PageNo,
) -> Result<(&mut [u8], Option<&mut PageZipDes>), DbErr> {
    let s = spaces.get_mut(&space).ok_or(DbErr::TablespaceDeleted)?;
    if page_no >= s.size {
        return Err(DbErr::IoError);
    }
    let frame = s
        .pages
        .entry(page_no)
        .or_insert_with(|| vec![0u8; UNIV_PAGE_SIZE].into_boxed_slice());
    let zip = (s.zip_size != 0).then(|| {
        s.zips.entry(page_no).or_insert_with(|| PageZipDes::new(s.zip_size))
    });
    Ok((frame, zip))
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

    /// Creates the compressed space `space` (pages of `zip_size` bytes)
    /// with files of `size` zero pages.
    pub fn create_space_zip(
        &mut self,
        space: SpaceId,
        size: u32,
        zip_size: usize,
    ) {
        assert!(
            crate::fsp::fsp0types::fsp_zip_size_is_valid(zip_size),
            "bad compressed page size {zip_size}"
        );
        self.spaces
            .insert(space, MemSpace { size, zip_size, ..MemSpace::default() });
    }

    /// Creates the compressed space `space` from a file image of
    /// `zip_size`-byte pages (a trailing partial page is ignored), for
    /// example an `.ibd` written by 1.0.6. Each page gets its image, and a
    /// frame filled from it (`buf_zip_decompress`; a compressed index page
    /// that cannot be decompressed keeps a zero frame).
    pub fn load_space_zip(
        &mut self,
        space: SpaceId,
        image: &[u8],
        zip_size: usize,
    ) {
        let mut s = MemSpace {
            size: (image.len() / zip_size) as u32,
            zip_size,
            ..MemSpace::default()
        };
        for (no, p) in image.chunks_exact(zip_size).enumerate() {
            if p.iter().all(|&b| b == 0) {
                continue;
            }
            let mut zip = PageZipDes::new(zip_size);
            zip.data.copy_from_slice(p);
            let mut frame = vec![0u8; UNIV_PAGE_SIZE].into_boxed_slice();
            if !crate::buf::buf0zip::buf_zip_decompress(
                &mut zip, &mut frame, false,
            ) {
                frame.fill(0);
            }
            s.pages.insert(no as PageNo, frame);
            s.zips.insert(no as PageNo, zip);
        }
        self.spaces.insert(space, s);
    }

    /// The frame of a page that was latched or accessed before and, in a
    /// compressed space, its compressed image.
    pub fn page_and_zip(
        &self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<(&[u8], Option<&PageZipDes>), DbErr> {
        let s = self.spaces.get(&space).ok_or(DbErr::TablespaceDeleted)?;
        let frame = s.pages.get(&page_no).ok_or(DbErr::IoError)?;
        Ok((frame, s.zips.get(&page_no)))
    }

    /// The compressed image of a page of a compressed space (tests).
    pub fn zip(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Option<&PageZipDes> {
        mem_page(&mut self.spaces, space, page_no).ok()?.1.map(|z| &*z)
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
            .as_chunks::<UNIV_PAGE_SIZE>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, p)| p.iter().any(|&b| b != 0))
            .map(|(no, p)| (no as PageNo, Box::<[u8]>::from(p.as_slice())))
            .collect();
        let size = (image.len() / UNIV_PAGE_SIZE) as u32;
        self.spaces
            .insert(space, MemSpace { size, pages, ..MemSpace::default() });
    }

    /// The file image of `space`: `size` pages, untouched pages zero. A
    /// page of a compressed space is the `zip_size`-byte image the buffer
    /// pool would write (the frame's first `zip_size` bytes for a
    /// file-space page, else the compressed image), without the write-time
    /// LSN and checksum stamping.
    pub fn image(&self, space: SpaceId) -> Option<Vec<u8>> {
        let s = self.spaces.get(&space)?;
        if s.zip_size != 0 {
            let z = s.zip_size;
            let mut out = vec![0u8; s.size as usize * z];
            for (no, p) in &s.pages {
                let start = *no as usize * z;
                if start >= out.len() {
                    continue;
                }
                let dst = &mut out[start..start + z];
                match s.zips.get(no) {
                    Some(zip) => {
                        crate::buf::buf0zip::zip_image_for_write(p, zip, dst);
                    }
                    None => dst.copy_from_slice(&p[..z]),
                }
            }
            return Some(out);
        }
        let mut out = vec![0u8; s.size as usize * UNIV_PAGE_SIZE];
        for (no, p) in &s.pages {
            let start = *no as usize * UNIV_PAGE_SIZE;
            if start < out.len() {
                out[start..start + UNIV_PAGE_SIZE].copy_from_slice(p);
            }
        }
        Some(out)
    }

    /// The frame of a page, for reading outside any mini-transaction
    /// (tests).
    pub fn frame(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        mem_frame(&mut self.spaces, space, page_no).map(|p| &*p)
    }

    /// Unlogged write access to a frame (tests that set up or corrupt
    /// pages on purpose).
    pub fn frame_mut_unlogged(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr> {
        let id = PageId { space_id: space, page_no };
        if let Some(st) = self.states.get_mut(&id) {
            st.raw = true;
        }
        mem_frame(&mut self.spaces, space, page_no)
    }

    /// The redo self-check of the records logged since the last commit
    /// (panics on a mismatch), then clears the log and the latches.
    pub fn check_redo(&mut self) -> Vec<u8> {
        let verifiable = self.log.verifiable();
        let group = self.log.take_group();
        if verifiable && !group.is_empty() {
            let spaces = &self.spaces;
            verify_redo_group(
                &group,
                self.states.iter().filter_map(|(id, st)| {
                    let sp = spaces.get(&id.space_id)?;
                    let p = sp.pages.get(&id.page_no)?;
                    Some((*id, st, &**p, sp.zips.get(&id.page_no)))
                }),
            );
        }
        self.states.clear();
        self.memo.clear();
        group
    }

    /// `mtr_commit`: the redo self-check, then the record group is kept
    /// in [`MemSpaces::committed`]. In-memory commits never wait.
    pub fn commit_sync(&mut self) {
        let g = self.check_redo();
        if !g.is_empty() {
            self.committed.push(g);
        }
    }

    /// Logged write access to a page.
    pub(crate) fn mtr_page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        let id = PageId { space_id: space, page_no };
        let (frame, zip) = mem_page(&mut self.spaces, space, page_no)?;
        let st = self.states.entry(id).or_default();
        st.snapshot_zip(frame, zip.as_deref());
        Ok(MtrPage::with_zip(frame, zip, &mut self.log, st, id))
    }

    /// `fil_space_get_zip_size` of an in-memory space.
    pub fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        self.spaces
            .get(&space)
            .map(|s| s.zip_size)
            .ok_or(DbErr::TablespaceDeleted)
    }
}

impl FilePages for MemSpaces {
    async fn latch_page(
        &mut self,
        page: PageId,
        latch: PageLatch,
    ) -> Result<(), DbErr> {
        // Make sure the page exists in the space.
        mem_frame(&mut self.spaces, page.space_id, page.page_no)?;
        self.memo.push((page, latch));
        Ok(())
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        self.memo.iter().filter_map(|(p, l)| (*p == page).then_some(*l)).max()
    }

    fn release_page(&mut self, page: PageId) {
        self.memo.retain(|(p, _)| *p != page);
    }

    async fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        self.frame(space, page_no)
    }

    async fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        self.mtr_page(space, page_no)
    }

    async fn commit(&mut self) -> Result<(), DbErr> {
        self.commit_sync();
        Ok(())
    }

    fn log_record(&mut self, rec: MlogRecord) {
        let id = PageId { space_id: rec.space, page_no: rec.page_no };
        let mut st = PageState::default();
        MtrPage::new(
            &mut [0u8; UNIV_PAGE_SIZE][..],
            &mut self.log,
            &mut st,
            id,
        )
        .log_only(rec);
    }

    fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        self.log.set_mode(mode)
    }

    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        MemSpaces::space_zip_size(self, space)
    }
}

impl FspIo for MemSpaces {
    async fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        let id = PageId { space_id: space, page_no };
        let (frame, mut zip) = mem_page(&mut self.spaces, space, page_no)?;
        if let Some(z) = zip.as_deref_mut() {
            // A new compressed image, as the pool's create gives.
            z.data.fill(0);
            z.reset_log();
        }
        let mut f = Unlogged(&mut *frame);
        set!(f, FilHeader, prev, FILL_NULL);
        set!(f, FilHeader, next, FILL_NULL);
        set!(f, FilHeader, page_type, FilPageType::Allocated as u16);
        set!(f, FilHeader, file_flush_lsn, 0u64);
        // buf_page_create is not logged: the self-check starts from the
        // created frame. A page re-created after changes in the same mtr is
        // exempt (see `Mtr::create`).
        let st = self.states.entry(id).or_default();
        if st.modified {
            st.raw = true;
        }
        st.before = None;
        st.before_zip = None;
        st.snapshot_zip(frame, zip.as_deref());
        st.modified = true;
        Ok(MtrPage::with_zip(frame, zip, &mut self.log, st, id))
    }

    async fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        self.spaces.get(&space).map(|s| s.size).ok_or(DbErr::TablespaceDeleted)
    }

    async fn extend_space(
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

impl<P: BufferPool, L: MtrLogSink> FspIo for Mtr<'_, P, L> {
    async fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        let id = PageId { space_id: space, page_no };
        let s = self.create(id).await?;
        // buf_page_create: delete the entries a dropped index may have
        // left buffered for the page. The page is latched already, so nobody
        // reads it and merges them meanwhile.
        if let Some(h) = self.env().and_then(|e| e.ibuf_hooks()) {
            let zip_size = FilePages::space_zip_size(self, space)?;
            let bitmap =
                crate::ibuf::ibuf0bitmap::ibuf_bitmap_page_id(zip_size, id);
            let noted = self.buffered.iter().find(|(b, _)| *b == bitmap);
            let has_entries =
                noted.is_none_or(|(_, pages)| pages.contains(&page_no));
            if has_entries && bitmap != id && self.slot_of(bitmap).is_none() {
                // Its own mini-transactions have changed nothing if they fail,
                // but this one has.
                let r = loop {
                    let r = h.clone().page_created(id).await;
                    if !self.waits_on(&r) {
                        break r;
                    }
                };
                self.accessed(r)?;
            }
            // Otherwise this mtr holds the bitmap page: fsp_fill_free_list
            // has just initialized it, so nothing is buffered for the page.
        }
        // A scan of an old state may have stored its position on the page
        // before a truncate freed it.
        self.modify_clock_inc(s);
        Ok(self.page_mut(s))
    }

    async fn space_size(&mut self, space: SpaceId) -> Result<u32, DbErr> {
        let env = self.env_or_err()?;
        env.fil.acquire(space).await?;
        Ok(env.fil.space_get_size(space).await as u32)
    }

    async fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), DbErr> {
        let env = self.env_or_err()?;
        let old = env.fil.space_get_size(space).await as u32;
        if old >= size_after_extend {
            return Ok((true, old));
        }
        // If the pool refuses the pages, the file keeps its size.
        if let Err(e) = self.pool().space_extended(space, size_after_extend) {
            tracing::warn!("space {space} can't grow in the pool: {e}");
            return Ok((false, old));
        }
        let ok = env
            .fil
            .extend_space_to_desired_size(
                old as usize,
                space,
                size_after_extend as usize,
            )
            .await;
        let new = env.fil.space_get_size(space).await as u32;
        if space == 0
            && let Some(a) = env.sys_autoextend()
        {
            let pages_per_mb = FSP_EXTENT_SIZE as u32;
            let last = a.last_file_size + (new - old);
            env.set_sys_last_file_size(last / pages_per_mb * pages_per_mb);
        }
        Ok((ok && new >= size_after_extend, new))
    }

    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        self.env().is_some_and(|e| {
            e.reserve_free_extents(space, n_free_now, n_to_reserve)
        })
    }

    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32) {
        if let Some(e) = self.env() {
            e.release_free_extents(space, n_reserved)
        }
    }

    fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        self.env().and_then(|e| e.sys_autoextend())
    }

    async fn ibuf_free_excess_pages(&mut self) -> Result<(), DbErr> {
        match self.env().and_then(|e| e.ibuf_hooks()) {
            Some(h) => h.free_excess_pages().await,
            None => Ok(()),
        }
    }

    async fn note_buffered_pages(
        &mut self,
        space: SpaceId,
        hint: PageNo,
    ) -> Result<bool, DbErr> {
        let Some(h) = self.env().and_then(|e| e.ibuf_hooks()) else {
            return Ok(true);
        };
        let zip_size = FilePages::space_zip_size(self, space)?;
        let id = PageId { space_id: space, page_no: hint };
        let bitmap =
            crate::ibuf::ibuf0bitmap::ibuf_bitmap_page_id(zip_size, id);
        if self.buffered.iter().any(|(b, _)| *b == bitmap)
            || self.slot_of(bitmap).is_some()
        {
            return Ok(true);
        }
        if self.has_modifications() {
            return Ok(false);
        }
        let pages = h.buffered_pages(bitmap).await?;
        self.buffered.push((bitmap, pages));
        Ok(true)
    }

    fn has_changes(&self) -> bool {
        self.has_modifications()
    }
}
