//! The doublewrite buffer: the one implementation, used by the new pool's
//! flusher ([`DoubleWrite`]) and by crash recovery
//! ([`trx_sys_doublewrite_init_or_restore_pages`], [`DblwrArea::write_pages`]).
//! The header layout (`TRX_SYS_DOUBLEWRITE_*`) belongs to
//! [`crate::trx::trx0sys`], which this module reads through
//! [`DoublewriteHeader`]. (The legacy pool's `buf::buf0dblwr` goes away
//! with that pool in P5.)
//!
//! Design 3.5, D9; ON_DISK.md section 7. The area is two blocks of
//! `FSP_EXTENT_SIZE = 64` pages in the system tablespace (on a
//! 1.0.6-created data dir: `BLOCK1 = 64`, `BLOCK2 = 128`, so pages
//! 64..191). A pool flush batch has one block, or both if it has more than 64
//! pages and the other one is free. The batch is written there and space 0 is
//! fsynced once; then the pages go to their home locations and the data files
//! are fsynced; only then can the blocks be reused. Each block has an async
//! mutex held for that whole sequence (the one deliberate lock-across-I/O),
//! so at most two batches are in flight (resolved Q7). Who has a block never
//! waits for the other one.
//!
//! If the disk is full, a home write can leave a torn page, also of a page
//! that was there before, because some file systems never write in place.
//! Then the block keeps the only good copy. The pages of a batch are written
//! at the same time, and neighbours with one write, so there can be several,
//! and after a failed write each of its pages counts as torn. The slot remembers all of them
//! ([`DblwrSlot::keep`]), and the next batch, whichever block it gets, first
//! writes these pages again, or fails too. Hence no newer version of them
//! can have been written before.
//!
//! Creating the area (`trx_sys_create_doublewrite_buf`) allocates two
//! extents through an fseg and needs fsp, so it is not done here:
//! [`DoubleWrite::from_trx_sys`] uses the area only if the trx-sys header
//! magic is present, and [`DoubleWrite::new`] takes the block locations
//! explicitly (tests, or a caller that reserved the pages itself).

use std::cmp::Reverse;

use tracing::{error, info};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    buf::{
        buf0checksum::buf_page_is_corrupted,
        buf0zip::buf_page_is_corrupted_zip, pool::store::FilStore,
    },
    fil::{fil0fil::Fil, fil0types::FilHeader},
    innodb::innodb0types::{
        DbErr, Lsn, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE,
    },
    log::log0store::{PageBuf, PageStore},
    page::page0types::{PageWrite, Unlogged, set},
    trx::trx0sys::{
        DoublewriteHeader, TRX_SYS_DOUBLEWRITE_BLOCK_SIZE,
        TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N, TRX_SYS_PAGE_NO, TRX_SYS_SPACE,
        TrxSysHeader,
    },
    ut::{
        ut0probe::probe,
        ut0sync::{
            AsyncMutex as Mutex, AsyncMutexGuard as MutexGuard, AtomicBool,
            Ordering, select,
        },
        ut0ut::join_all,
    },
};

/// How many pages a batch writes to a block (`TRX_SYS_DOUBLEWRITE_BLOCK_SIZE`).
#[cfg(not(all(test, innodb_shuttle)))]
pub const DBLWR_BLOCK_SIZE: usize = TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize;
/// So few that small batches need both blocks. They stay at their places.
#[cfg(all(test, innodb_shuttle))]
pub const DBLWR_BLOCK_SIZE: usize = 2;
/// First page of block 1 on a 1.0.6-created system tablespace.
pub const DBLWR_DEFAULT_BLOCK1: PageNo = 64;
/// First page of block 2 on a 1.0.6-created system tablespace.
pub const DBLWR_DEFAULT_BLOCK2: PageNo = 128;
/// The system tablespace.
const SYS_SPACE: SpaceId = TRX_SYS_SPACE as SpaceId;

/// Where the doublewrite area is (`trx_doublewrite_t`'s `block1`,
/// `block2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DblwrArea {
    /// First page of block 1.
    pub block1: PageNo,
    /// First page of block 2.
    pub block2: PageNo,
}

impl DblwrArea {
    /// The area recorded in a doublewrite header, `None` if the buffer has
    /// not been created (magic absent).
    pub fn from_header<B: AsRef<[u8]>>(
        h: &DoublewriteHeader<B>,
    ) -> Option<Self> {
        h.is_created().then(|| Self { block1: h.block1(), block2: h.block2() })
    }

    /// The area recorded on a trx-sys page image (page 5 of space 0).
    pub fn from_trx_sys_page(page: &[u8]) -> Result<Option<Self>, DbErr> {
        Ok(Self::from_header(&TrxSysHeader::new_checked(page)?.doublewrite()))
    }

    /// The `i`th page of the area (`0 .. 2 * BLOCK_SIZE`).
    pub fn page_no(&self, i: u32) -> PageNo {
        assert!(i < 2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE);
        if i < TRX_SYS_DOUBLEWRITE_BLOCK_SIZE {
            self.block1 + i
        } else {
            self.block2 + i - TRX_SYS_DOUBLEWRITE_BLOCK_SIZE
        }
    }

    /// Whether `page_no` of `space` is a doublewrite page.
    pub fn contains(&self, space: SpaceId, page_no: PageNo) -> bool {
        let n = TRX_SYS_DOUBLEWRITE_BLOCK_SIZE;
        space == SYS_SPACE
            && ((self.block1..self.block1 + n).contains(&page_no)
                || (self.block2..self.block2 + n).contains(&page_no))
    }

    /// Write `pages` (at most `2 * BLOCK_SIZE` of them) to the area, flush,
    /// then write them to their homes and flush again. Recovery writes its
    /// batches this way. The copies are written at the same time, and so are
    /// the pages. If a write fails, the others have ended when this returns.
    ///
    /// ref: buf/buf0flu.c `buf_flush_buffered_writes`.
    pub async fn write_pages<S: PageStore>(
        &self,
        store: &S,
        pages: &[(SpaceId, PageNo, &[u8; UNIV_PAGE_SIZE])],
    ) -> Result<(), DbErr> {
        assert!(pages.len() <= 2 * DBLWR_BLOCK_SIZE);
        let copies = pages.iter().enumerate().map(|(i, (_, _, page))| {
            store.write_page(SYS_SPACE, self.page_no(i as u32), page)
        });
        join_all(copies).await.into_iter().collect::<Result<(), _>>()?;
        store.flush().await?;
        let homes = pages.iter().map(|(space, page_no, page)| {
            store.write_page(*space, *page_no, page)
        });
        join_all(homes).await.into_iter().collect::<Result<(), _>>()?;
        store.flush().await
    }

    /// The newest intact copy of page `page_no` of the system tablespace in
    /// the area. Changes nothing.
    pub async fn newest_copy<S: PageStore>(
        &self,
        store: &S,
        page_no: PageNo,
        use_checksums: bool,
    ) -> Result<Option<PageBuf>, DbErr> {
        let mut newest: Option<(u64, PageBuf)> = None;
        for i in 0..2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE {
            let page = store.read_page_raw(SYS_SPACE, self.page_no(i)).await?;
            let h = FilHeader::of(&page[..]);
            let (id, lsn) = ((h.space_id.get(), h.page_no.get()), h.lsn.get());
            if id == (SYS_SPACE, page_no)
                && newest.as_ref().is_none_or(|n| lsn > n.0)
                && !buf_page_is_corrupted(&page, use_checksums)
            {
                newest = Some((lsn, page));
            }
        }
        Ok(newest.map(|n| n.1))
    }

    /// Restore every page whose home copy is corrupt (a write torn by a
    /// crash) from its newest intact copy in the area. If
    /// `reset_space_ids`, the copies' space id fields are first zeroed (a
    /// pre-4.1.1 area). Returns the number of pages restored.
    ///
    /// Copies older than `checkpoint` are ignored. The page of such a copy was
    /// durable at the checkpoint, perhaps with later changes: the engine has
    /// run without a doublewrite buffer since. (1.0.6 restores them.)
    ///
    /// The other pages are written again as they are, before recovery reuses
    /// the area: if an fsync has failed before the restart, a page can look
    /// whole in the page cache and be torn on the disk.
    ///
    /// A page corrupt both at home and in the area is fatal in 1.0.6
    /// (`exit(1)`); here it is [`DbErr::Corruption`].
    ///
    /// ref: trx/trx0sys.c `trx_sys_doublewrite_init_or_restore_pages` (the
    /// loop; it takes the first copy, because its area always starts with
    /// the newest batch).
    pub async fn restore_pages<S: PageStore>(
        &self,
        store: &S,
        restore_corrupt_pages: bool,
        reset_space_ids: bool,
        checkpoint: Lsn,
        use_checksums: bool,
    ) -> Result<usize, DbErr> {
        let corrupt = |space_id, p: &[u8; UNIV_PAGE_SIZE]| {
            // A compressed page is the first zip_size bytes of its slot.
            match store.zip_size(space_id) {
                0 => buf_page_is_corrupted(p, use_checksums),
                n => buf_page_is_corrupted_zip(&p[..n], use_checksums),
            }
        };
        let mut copies = Vec::new();
        #[cfg(test)]
        let mut last = None;
        for i in 0..2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE {
            let source_page_no = self.page_no(i);
            // The area's pages are copies of other pages: read them from
            // the file, not through a page cache.
            let mut page =
                store.read_page_raw(SYS_SPACE, source_page_no).await?;
            let page_no = FilHeader::of(&page[..]).page_no.get();
            let space_id = if reset_space_ids {
                set!(Unlogged(&mut page[..]), FilHeader, space_id, 0u32);
                store.write_page(SYS_SPACE, source_page_no, &page).await?;
                0
            } else {
                FilHeader::of(&page[..]).space_id.get()
            };

            if !restore_corrupt_pages || !store.space_exists(space_id) {
                // Shut down cleanly, or a page of a dropped tablespace.
                continue;
            }
            if store.space_size(space_id).is_none_or(|size| page_no >= size) {
                info!(
                    "doublewrite page {i} is for space {space_id} page {page_no} \
                     beyond the end of the space; ignored"
                );
                continue;
            }
            if self.contains(space_id, page_no) {
                // An unwritten doublewrite page.
                continue;
            }
            #[cfg(test)]
            {
                let before = last.replace((space_id, page_no + 1));
                if before == Some((space_id, page_no))
                    && is_planted(Plant::OneOfNeighboursRestored)
                {
                    continue;
                }
            }
            let copy_is_corrupt = corrupt(space_id, &page);
            let lsn = FilHeader::of(&page[..]).lsn.get();
            if !copy_is_corrupt && lsn < checkpoint {
                continue;
            }
            copies.push((
                copy_is_corrupt,
                Reverse(lsn),
                space_id,
                page_no,
                page,
            ));
        }
        // A page can have an older copy in the other block. The newest
        // intact copy comes first; the page is then intact for the others.
        copies.sort_by_key(|c| (c.0, c.1));
        let mut restored = 0;
        for (copy_is_corrupt, _, space_id, page_no, page) in copies {
            let home = store.read_page(space_id, page_no).await?;
            if corrupt(space_id, &home) {
                info!(
                    "restoring space {space_id} page {page_no} from the doublewrite buffer"
                );
                if copy_is_corrupt {
                    error!(
                        "space {space_id} page {page_no} is corrupt in the data file \
                         and in the doublewrite buffer"
                    );
                    return Err(DbErr::Corruption);
                }
                store.write_page(space_id, page_no, &page).await?;
                probe!(TornPageRestored {
                    page: PageId { space_id, page_no }
                });
                restored += 1;
            } else {
                store.write_page(space_id, page_no, &home).await?;
            }
        }
        store.flush().await?;
        Ok(restored)
    }
}

/// Read the doublewrite header from the trx sys page and, if
/// `restore_corrupt_pages`, restore torn pages from the area
/// ([`DblwrArea::restore_pages`]). `None` if the database has no
/// doublewrite buffer.
///
/// ref: trx/trx0sys.c `trx_sys_doublewrite_init_or_restore_pages`.
pub async fn trx_sys_doublewrite_init_or_restore_pages<S: PageStore>(
    store: &S,
    restore_corrupt_pages: bool,
    checkpoint: Lsn,
    use_checksums: bool,
) -> Result<Option<DblwrArea>, DbErr> {
    if !store.space_exists(SYS_SPACE) {
        return Ok(None);
    }
    let sys = store.read_page(SYS_SPACE, TRX_SYS_PAGE_NO).await?;
    let hdr = TrxSysHeader::new_checked(&sys[..])?;
    let hdr = hdr.doublewrite();
    let Some(area) = DblwrArea::from_header(&hdr) else {
        return Ok(None);
    };
    let reset = hdr.space_id_stored() != TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N;
    if reset {
        info!("resetting space id's in the doublewrite buffer");
    }
    area.restore_pages(
        store,
        restore_corrupt_pages,
        reset,
        checkpoint,
        use_checksums,
    )
    .await?;
    Ok(Some(area))
}

/// The pool's doublewrite area and its two block locks.
#[derive(Debug)]
pub struct DoubleWrite {
    area: DblwrArea,
    locks: [Mutex<Vec<TornPage>>; 2],
    /// Whether the block has [`TornPage`]s.
    torn: [AtomicBool; 2],
}

/// A page whose home write failed, and its image in the block.
pub type TornPage = (PageId, Vec<u8>);

/// A reserved block. Hold it until the batch's home writes are fsynced.
#[derive(Debug)]
pub struct DblwrSlot<'a> {
    g: MutexGuard<'a, Vec<TornPage>>,
    torn: &'a AtomicBool,
    /// First page (in space 0) of the block.
    pub first_page: PageNo,
}

impl DblwrSlot<'_> {
    /// Gives the block back. The home writes of the pages `torn` have failed.
    /// Call it before anybody else can write these pages.
    pub fn keep(mut self, torn: Vec<TornPage>) {
        #[cfg(all(test, innodb_shuttle))]
        let torn = match bug_is_planted(super::shuttle_tests::KEEP_ONE) {
            true => torn.into_iter().take(1).collect(),
            false => torn,
        };
        self.torn.store(!torn.is_empty(), Ordering::Release);
        *self.g = torn;
    }
}

impl DoubleWrite {
    /// An area whose blocks start at `block1` and `block2` of space 0
    /// (each [`DBLWR_BLOCK_SIZE`] pages). The caller guarantees these
    /// pages are reserved for doublewrite.
    pub fn new(block1: PageNo, block2: PageNo) -> Self {
        Self::from_area(DblwrArea { block1, block2 })
    }

    /// The pool's handle on `area`.
    pub fn from_area(area: DblwrArea) -> Self {
        Self { area, locks: Default::default(), torn: Default::default() }
    }

    /// The area described by the trx-sys page header of space 0, or `None`
    /// if the doublewrite magic is absent (area not created yet: the pool
    /// then runs with doublewrite off, like 1.0.6 before creation).
    pub async fn from_trx_sys(fil: &Fil) -> Result<Option<Self>, DbErr> {
        let page =
            fil.read(SYS_SPACE, TRX_SYS_PAGE_NO, 0, UNIV_PAGE_SIZE).await?;
        Ok(DblwrArea::from_trx_sys_page(&page)?.map(Self::from_area))
    }

    /// The area.
    pub fn area(&self) -> DblwrArea {
        self.area
    }

    /// First pages of the two blocks.
    pub fn blocks(&self) -> [PageNo; 2] {
        [self.area.block1, self.area.block2]
    }

    /// Space-0 page number of area slot `i` (0..128).
    pub fn slot_page_no(&self, i: usize) -> PageNo {
        self.area.page_no(i as u32)
    }

    /// True if `id` lies inside the area.
    pub fn contains(&self, id: PageId) -> bool {
        self.area.contains(id.space_id, id.page_no)
    }

    /// Writes `pages` (stamped images of `UNIV_PAGE_SIZE` bytes each) to a free
    /// block, and fsyncs space 0. If they don't fit, those behind them go to the
    /// other block, with the same fsync, but only if it is free, too: nobody
    /// waits while they have a block. Otherwise they aren't written.
    ///
    /// The first slot has the first [`DBLWR_BLOCK_SIZE`] pages, and a second one
    /// the next. Hold them until the home writes are durable.
    pub async fn write_blocks<'a>(
        &'a self,
        fil: &Fil,
        pages: &[u8],
    ) -> Result<Vec<DblwrSlot<'a>>, DbErr> {
        const BLOCK: usize = DBLWR_BLOCK_SIZE * UNIV_PAGE_SIZE;
        assert!(pages.len().is_multiple_of(UNIV_PAGE_SIZE));
        assert!(pages.len() <= 2 * BLOCK);
        let slot = |g, i: usize| DblwrSlot {
            g,
            torn: &self.torn[i],
            first_page: self.blocks()[i],
        };
        for i in 0..2 {
            if self.torn[i].load(Ordering::Acquire) {
                let mut g = self.locks[i].lock().await;
                self.write_torn(fil, i, &mut g).await?;
            }
        }
        let (mut g, i) = match self.locks[0].try_lock() {
            Ok(g) => (g, 0),
            Err(_) => match self.locks[1].try_lock() {
                Ok(g) => (g, 1),
                Err(_) => {
                    // Both blocks busy: queue on either, whichever frees
                    // first.
                    #[cfg(all(test, innodb_shuttle))]
                    if bug_is_planted(super::shuttle_tests::ONE_BLOCK) {
                        let g = self.locks[0].lock().await;
                        return Ok(vec![slot(g, 0)]);
                    }
                    select! {
                        g = self.locks[0].lock() => (g, 0),
                        g = self.locks[1].lock() => (g, 1),
                    }
                }
            },
        };
        // Of a batch that has failed since then.
        self.write_torn(fil, i, &mut g).await?;
        let mut slots = vec![slot(g, i)];
        if pages.len() > BLOCK
            && let Ok(mut g) = self.locks[1 - i].try_lock()
        {
            self.write_torn(fil, 1 - i, &mut g).await?;
            slots.push(slot(g, 1 - i));
        }
        // If this is dropped, the blocks can be written in part. Nobody needs
        // them: the pages of the batch before are durable, and those of this
        // one are not written yet.
        let writes = slots
            .iter()
            .zip(pages.chunks(BLOCK))
            .map(|(s, pages)| fil.write(SYS_SPACE, s.first_page, 0, pages));
        #[cfg(test)]
        if is_planted(Plant::SecondBlockLate) {
            for (i, write) in writes.enumerate() {
                write.await?;
                if i == 0 {
                    fil.flush(SYS_SPACE).await?;
                }
            }
            return Ok(slots);
        }
        join_all(writes).await.into_iter().collect::<Result<(), _>>()?;
        fil.flush(SYS_SPACE).await?;
        Ok(slots)
    }

    /// Writes the pages again that block `i` keeps, if any. It keeps all of
    /// them until every one is durable. Until then nobody writes a newer
    /// version, so one that is whole already can be written once more.
    async fn write_torn(
        &self,
        fil: &Fil,
        i: usize,
        torn: &mut Vec<TornPage>,
    ) -> Result<(), DbErr> {
        if torn.is_empty() {
            return Ok(());
        }
        // Nobody needs a page if its tablespace was dropped, maybe just now.
        let unless_dropped = |id: &PageId, r: Result<(), DbErr>| {
            r.or_else(|e| match fil.space_get_by_id(id.space_id) {
                Some(_) => Err(e),
                None => Ok(()),
            })
        };
        for (id, image) in torn.iter() {
            let r = fil.write(id.space_id, id.page_no, 0, image).await;
            unless_dropped(id, r)?;
        }
        // Only the first page of a tablespace costs an fsync.
        for (id, _) in torn.iter() {
            unless_dropped(id, fil.flush(id.space_id).await)?;
        }
        torn.clear();
        self.torn[i].store(false, Ordering::Release);
        Ok(())
    }

    /// Repair torn pages of the spaces known to `fil` from the area (the
    /// restore pass of [`trx_sys_doublewrite_init_or_restore_pages`] over
    /// [`FilStore`]). Returns the number of pages restored.
    pub async fn restore(
        &self,
        fil: &std::sync::Arc<Fil>,
        use_checksums: bool,
    ) -> Result<usize, DbErr> {
        self.area
            .restore_pages(
                &FilStore::new(fil.clone()),
                true,
                false,
                0,
                use_checksums,
            )
            .await
    }
}
