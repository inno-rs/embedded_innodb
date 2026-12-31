//! A dry run of a change in a tablespace.
//!
//! The functions of the synchronous core may stop only before their first
//! change. An allocation finds out page by page what it needs, while it is
//! changing them. So it runs twice (`ahead!`): first on copies of the pages
//! ([`Ahead`]), where it can stop at any time, and then on the pages
//! themselves. The first run latches all pages that the second one needs, also
//! the new ones, and makes sure that the files are long enough. The space
//! header is latched all the time, so the second run takes the same way.
//!
//! The copies are cheap: nearly always it is page 0 and the page of the inode.

use std::collections::HashMap;

use crate::{
    fil::fil0types::{FIL_PAGE_TYPE, FILL_NULL, FilHeader, FilPageType},
    fsp::fsp0fsp::fsp_init_file_page,
    fsp::fsp0io::{FspIo, SysAutoExtend},
    fut::fut0fut::{FilePages, PageLatch},
    ibuf::ibuf0bitmap::ibuf_bitmap_page_id,
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    log::log0recv::MlogRecord,
    mtr::{
        mtr0mtr::{MtrLog, MtrPage, PageState},
        mtr0stop::Stop,
        mtr0types::MtrLogMode,
    },
    page::{
        page0page::page_is_leaf,
        page0types::{PageWrite, Unlogged, set},
        page0zip::PageZipDes,
    },
};

/// Runs `$run` with `$io` as a dry run, unless this is one, and then really.
/// Only the dry run stops.
macro_rules! ahead {
    ($io:ident, $run:expr) => {{
        let is_ahead = match $crate::fsp::fsp0io::FspIo::beneath($io) {
            None => true,
            Some(beneath) => {
                let mut ahead = $crate::fsp::fsp0ahead::Ahead::new(beneath);
                {
                    let $io = &mut ahead;
                    $run?;
                }
                ahead.finish()?;
                false
            }
        };
        let r = $run;
        debug_assert!(
            is_ahead
                || matches!(
                    r,
                    Ok(_) | Err($crate::mtr::mtr0stop::Stop::Failed(_))
                ),
            "the dry run has missed something"
        );
        r
    }};
}
pub(crate) use ahead;

/// What a dry run needs of the mini-transaction beneath it.
pub trait Beneath: Send {
    /// Latches `page`, exclusively if it isn't latched yet.
    fn latch(&mut self, page: PageId) -> Result<(), Stop>;
    /// The frame of a latched page.
    fn frame(&mut self, page: PageId) -> Result<&[u8], DbErr>;
    /// The compressed image of an exclusively latched page.
    fn zip(&mut self, page: PageId) -> Result<Option<PageZipDes>, DbErr>;
    /// [`FilePages::page_latch`].
    fn latched(&self, page: PageId) -> Option<PageLatch>;
    /// [`FspIo::create_ahead`].
    fn create(&mut self, pages: &[PageId]) -> Result<(), Stop>;
    /// [`FilePages::space_zip_size`].
    fn zip_size(&self, space: SpaceId) -> Result<usize, DbErr>;
    /// [`FspIo::space_size`].
    fn size(&mut self, space: SpaceId) -> Result<u32, Stop>;
    /// [`FspIo::size_ahead`].
    fn size_ahead(&mut self, space: SpaceId, size: u32) -> Result<u32, Stop>;
    /// [`FspIo::sys_autoextend`].
    fn autoextend(&self) -> Option<SysAutoExtend>;
    /// [`FspIo::n_reserved_extents`].
    fn n_reserved(&self, space: SpaceId) -> u32;
    /// [`FspIo::ibuf_has_excess`].
    fn has_excess(&mut self) -> bool;
}

impl<IO: FspIo> Beneath for IO {
    fn latch(&mut self, page: PageId) -> Result<(), Stop> {
        match self.page_latch(page) {
            Some(_) => Ok(()),
            None => self.try_latch(page, PageLatch::X),
        }
    }

    fn frame(&mut self, page: PageId) -> Result<&[u8], DbErr> {
        self.held(page)
    }

    fn zip(&mut self, page: PageId) -> Result<Option<PageZipDes>, DbErr> {
        Ok(self.held_mut(page)?.zip().cloned())
    }

    fn latched(&self, page: PageId) -> Option<PageLatch> {
        self.page_latch(page)
    }

    fn create(&mut self, pages: &[PageId]) -> Result<(), Stop> {
        self.create_ahead(pages)
    }

    fn zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        self.space_zip_size(space)
    }

    fn size(&mut self, space: SpaceId) -> Result<u32, Stop> {
        self.space_size(space)
    }

    fn size_ahead(&mut self, space: SpaceId, size: u32) -> Result<u32, Stop> {
        FspIo::size_ahead(self, space, size)
    }

    fn autoextend(&self) -> Option<SysAutoExtend> {
        self.sys_autoextend()
    }

    fn n_reserved(&self, space: SpaceId) -> u32 {
        self.n_reserved_extents(space)
    }

    fn has_excess(&mut self) -> bool {
        self.ibuf_has_excess()
    }
}

/// The copy of a page that the dry run has changed.
struct Copy {
    frame: Box<[u8]>,
    /// For a compressed space. Only a change of a tree reads the image of such a
    /// page here. Otherwise it is empty.
    zip: Option<PageZipDes>,
}

/// Pages as a dry run has left them.
pub(crate) type PageCopies = Vec<(PageId, Box<[u8]>)>;

/// The mini-transaction of a dry run.
pub struct Ahead<'a> {
    io: &'a mut (dyn Beneath + 'a),
    copies: HashMap<PageId, Copy>,
    /// The new pages. They get their copy when something reads or changes them:
    /// the page that an allocation returns often stays without one.
    created: Vec<PageId>,
    /// The sizes of the spaces that have grown in the dry run.
    sizes: HashMap<SpaceId, u32>,
    autoextend: Option<SysAutoExtend>,
    reserved: HashMap<SpaceId, u32>,
    log: MtrLog,
    state: PageState,
    /// Whether this is the change of a tree ([`Ahead::begin_tree`]).
    is_tree: bool,
}

impl<'a> Ahead<'a> {
    /// Nothing is changed yet.
    pub fn new(io: &'a mut (dyn Beneath + 'a)) -> Self {
        let autoextend = io.autoextend();
        let mut log = MtrLog::new();
        log.set_mode(MtrLogMode::MtrLogNone);
        Ahead {
            io,
            copies: HashMap::new(),
            created: Vec::new(),
            sizes: HashMap::new(),
            autoextend,
            reserved: HashMap::new(),
            log,
            state: PageState::default(),
            is_tree: false,
        }
    }

    /// From here on, this is the change of a tree, which is X-latched. It begins
    /// with `pages`, which are X-latched, too. It doesn't change the insert
    /// buffer bitmap: whoever has the pages knows the bitmap pages.
    pub(crate) fn begin_tree(
        &mut self,
        pages: impl IntoIterator<Item = PageId>,
    ) -> Result<(), DbErr> {
        self.is_tree = true;
        for page in pages {
            self.copy(page)?;
        }
        Ok(())
    }

    /// The pages that have been created.
    pub(crate) fn created(&self) -> &[PageId] {
        &self.created
    }

    /// The copy of a page in the change of a tree.
    pub(crate) fn copy_of(
        &self,
        page: PageId,
    ) -> Option<(&[u8], Option<&PageZipDes>)> {
        self.copies.get(&page).map(|c| (&*c.frame, c.zip.as_ref()))
    }

    /// [`Self::finish`], and the copies of all pages that this has changed or
    /// read, but not those of the insert buffer bitmap.
    pub(crate) fn finish_with_pages(mut self) -> Result<PageCopies, Stop> {
        let mut pages = Vec::new();
        for (page, copy) in std::mem::take(&mut self.copies) {
            if !self.is_left_out(page)? {
                pages.push((page, copy.frame));
            }
        }
        self.finish()?;
        Ok(pages)
    }

    /// Whether `page` is a page of the insert buffer bitmap that this doesn't
    /// change. An empty page takes its place, which says that there is no
    /// bitmap.
    fn is_left_out(&self, page: PageId) -> Result<bool, DbErr> {
        let zip_size = self.io.zip_size(page.space_id)?;
        Ok(self.is_tree && ibuf_bitmap_page_id(zip_size, page) == page)
    }

    /// Latches the pages that have been created. They come last, so that an
    /// allocation that stops leaves none in the pool.
    pub fn finish(self) -> Result<(), Stop> {
        self.io.create(&self.created)
    }

    fn copy(&mut self, id: PageId) -> Result<MtrPage<'_>, DbErr> {
        if !self.copies.contains_key(&id) {
            let is_new = self.created.contains(&id);
            let (mut frame, zip) = if is_new || self.is_left_out(id)? {
                let frame = vec![0; UNIV_PAGE_SIZE].into_boxed_slice();
                (frame, self.empty_zip(id.space_id)?)
            } else if self.is_tree {
                (self.io.frame(id)?.into(), self.io.zip(id)?)
            } else {
                (self.io.frame(id)?.into(), self.empty_zip(id.space_id)?)
            };
            if is_new {
                let mut f = Unlogged(&mut frame);
                set!(f, FilHeader, prev, FILL_NULL);
                set!(f, FilHeader, next, FILL_NULL);
                set!(f, FilHeader, page_type, FilPageType::Allocated as u16);
            }
            self.copies.insert(id, Copy { frame, zip });
            if is_new {
                fsp_init_file_page(&mut self.copy(id)?);
            }
        }
        let Copy { frame, zip } =
            self.copies.get_mut(&id).ok_or(DbErr::Error)?;
        let (log, st) = (&mut self.log, &mut self.state);
        Ok(MtrPage::with_zip(frame, zip.as_mut(), log, st, id))
    }

    /// Whether this has changed, read or created `page`.
    fn has(&self, page: PageId) -> bool {
        self.copies.contains_key(&page) || self.created.contains(&page)
    }

    fn empty_zip(&self, space: SpaceId) -> Result<Option<PageZipDes>, DbErr> {
        let zip_size = self.io.zip_size(space)?;
        Ok((zip_size != 0).then(|| PageZipDes::new(zip_size)))
    }
}

/// What still waits is not for a dry run.
pub(crate) fn no_wait() -> DbErr {
    debug_assert!(false, "a dry run doesn't wait");
    DbErr::Error
}

impl FilePages for Ahead<'_> {
    async fn latch_page(
        &mut self,
        _: PageId,
        _: PageLatch,
    ) -> Result<(), DbErr> {
        Err(no_wait())
    }

    fn try_latch(&mut self, page: PageId, _: PageLatch) -> Result<(), Stop> {
        if self.has(page) {
            return Ok(());
        }
        let is_new = self.io.latched(page).is_none();
        if !self.is_left_out(page)? {
            self.io.latch(page)?;
        }
        if self.is_tree {
            let p = self.copy(page)?;
            let page_type = &p.as_ref()[FIL_PAGE_TYPE..][..2];
            let is_leaf = page_type
                == (FilPageType::Index as u16).to_be_bytes()
                && page_is_leaf(p.as_ref());
            // With the tree X-latched, nobody waits for a page of the space
            // while holding an inner page, but others can hold a leaf. The free
            // pages of the insert buffer aren't in its tree.
            debug_assert!(
                !is_new || !is_leaf || page.space_id == 0,
                "the leaf {page} isn't in the plan"
            );
        }
        Ok(())
    }

    fn held(&mut self, page: PageId) -> Result<&[u8], DbErr> {
        if self.is_tree || self.created.contains(&page) {
            self.copy(page)?;
        }
        match self.copies.get(&page) {
            Some(copy) => Ok(&copy.frame),
            None => self.io.frame(page),
        }
    }

    fn held_mut(&mut self, page: PageId) -> Result<MtrPage<'_>, DbErr> {
        self.copy(page)
    }

    fn page_latch(&self, page: PageId) -> Option<PageLatch> {
        match self.has(page) {
            true => Some(PageLatch::X),
            false => self.io.latched(page),
        }
    }

    fn release_page(&mut self, _: PageId) {}

    fn savepoint(&self) -> usize {
        0
    }

    fn release_since(&mut self, _: usize) {}

    async fn page(
        &mut self,
        space_id: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr> {
        let page = PageId { space_id, page_no };
        if self.is_left_out(page)? {
            return self.held(page);
        }
        Err(no_wait())
    }

    async fn page_mut(
        &mut self,
        _: SpaceId,
        _: PageNo,
    ) -> Result<MtrPage<'_>, DbErr> {
        Err(no_wait())
    }

    async fn commit(&mut self) -> Result<(), DbErr> {
        Err(no_wait())
    }

    fn log_record(&mut self, _: MlogRecord) {}

    fn set_log_mode(&mut self, _: MtrLogMode) -> MtrLogMode {
        MtrLogMode::MtrLogNone
    }

    fn space_zip_size(&self, space: SpaceId) -> Result<usize, DbErr> {
        self.io.zip_size(space)
    }
}

impl FspIo for Ahead<'_> {
    fn beneath(&mut self) -> Option<&mut dyn Beneath> {
        None
    }

    fn page_create(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<MtrPage<'_>, Stop> {
        self.page_create_init(space, page_no)?;
        Ok(self.copy(PageId { space_id: space, page_no })?)
    }

    fn page_create_init(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<(), Stop> {
        let id = PageId { space_id: space, page_no };
        self.copies.remove(&id);
        if !self.created.contains(&id) {
            self.created.push(id);
        }
        Ok(())
    }

    fn create_ahead(&mut self, _: &[PageId]) -> Result<(), Stop> {
        Ok(())
    }

    fn space_size(&mut self, space: SpaceId) -> Result<u32, Stop> {
        match self.sizes.get(&space) {
            Some(&size) => Ok(size),
            None => self.io.size(space),
        }
    }

    fn size_ahead(&mut self, space: SpaceId, size: u32) -> Result<u32, Stop> {
        self.io.size_ahead(space, size)
    }

    fn extend_space(
        &mut self,
        space: SpaceId,
        size_after_extend: u32,
    ) -> Result<(bool, u32), Stop> {
        let old = self.space_size(space)?;
        if old >= size_after_extend {
            return Ok((true, old));
        }
        let new = self.io.size_ahead(space, size_after_extend)?;
        self.sizes.insert(space, new);
        if space == 0
            && let Some(a) = self.autoextend.as_mut()
        {
            a.grow(new - old);
        }
        Ok((new >= size_after_extend, new))
    }

    fn reserve_free_extents(
        &mut self,
        space: SpaceId,
        n_free_now: u32,
        n_to_reserve: u32,
    ) -> bool {
        let n = self.n_reserved_extents(space);
        let ok = n + n_to_reserve <= n_free_now;
        if ok {
            *self.reserved.entry(space).or_default() += n_to_reserve;
        }
        ok
    }

    fn release_free_extents(&mut self, space: SpaceId, n_reserved: u32) {
        let n = self.reserved.entry(space).or_default();
        *n = n.saturating_sub(n_reserved);
    }

    fn n_reserved_extents(&self, space: SpaceId) -> u32 {
        let n = self.reserved.get(&space).copied();
        self.io.n_reserved(space) + n.unwrap_or(0)
    }

    fn sys_autoextend(&self) -> Option<SysAutoExtend> {
        self.autoextend
    }

    fn ibuf_has_excess(&mut self) -> bool {
        self.io.has_excess()
    }
}
