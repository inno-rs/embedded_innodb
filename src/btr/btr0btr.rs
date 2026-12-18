use std::{
    collections::VecDeque,
    fmt::Display,
    sync::{Arc, Mutex, RwLock},
};

use tracing::info;

use crate::{
    buf::{
        buf0buf::BufPool,
        buf0types::{BUF_GET_ALWAYS, BufBlock, Request},
    },
    dict::dict0types::{Index, IndexId},
    fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_NEXT, FIL_PAGE_PREV, FILL_NULL},
    fsp::{fsp0fsp::Fsp, fsp0types::Direction},
    innodb::innodb0types::{DbErr, PageId, PageNo, SpaceId},
    lock::lock0lock::LockSys,
    mtr::{
        mtr0mtr::Mtr,
        mtr0types::{
            FixMode, MemoSlot, MlogType, MlogType::MLogPageReorganize,
            MtrLogMode,
        },
    },
    page::{
        page0cur::{BlockRec, with_index_page},
        page0page::{
            IndexPage, PAGE_BTR_SEG_LEAF, PAGE_HEADER, PAGE_INDEX_ID,
            PAGE_INFIMUM, PAGE_LEVEL, PAGE_SUPREMUM, page_copy_rec_list_end,
        },
        page0types::Page,
    },
    rem::rem0rec::Record,
    some_or_panic,
    sync::sync0rw::ReadWriteLatch,
    ut::ut0dbg::{ut_a, ut_ad},
};

/// BTree represents a B-tree data structure used for efficient data storage and retrieval.
///
/// A B-tree is a self-balancing tree data structure that maintains sorted data and allows
/// searches, sequential access, insertions, and deletions in logarithmic time.
pub struct BTree {
    /// BufferPool manager for handling page caching and I/O operations.
    buf_pool: Arc<BufPool>,
    /// File segment manager for handling file space allocation.
    fsp: Arc<Mutex<Fsp>>,
    /// Lock Management system.
    lock_sys: Arc<Mutex<LockSys>>,
    /// Reference to index.
    index: Arc<Index>,
    /// Fill factor for the B-tree. If a page is more than this percentage full, we will split it.
    fill_factor: usize,
}

impl BTree {
    pub fn new(
        buf_pool: Arc<BufPool>,
        fsp: Arc<Mutex<Fsp>>,
        lock_sys: Arc<Mutex<LockSys>>,
        index: Arc<Index>,
        fill_factor: usize,
    ) -> Self {
        BTree { buf_pool, fsp, lock_sys, index, fill_factor }
    }

    pub fn get_index(&self) -> &Arc<Index> {
        &self.index
    }

    pub fn get_fill_factor(&self) -> usize {
        self.fill_factor
    }

    /// The user record before `rec`, on this page or the previous one.
    pub fn get_prev_user_rec(
        &self,
        rec: &BlockRec,
        mtr: Option<Mtr>,
    ) -> Option<BlockRec> {
        let off = rec.off;
        let (prev, prev_page_no, space_id) =
            with_index_page(&rec.block, |p| {
                let prev = if p.page_rec_is_infimum(off) {
                    None
                } else {
                    p.prev(off)?.filter(|&o| !p.page_rec_is_infimum(o))
                };
                Ok((prev, p.get_prev_page(), p.page_get_space_id()))
            })
            .ok()?;

        if let Some(prev) = prev {
            return Some(BlockRec { block: rec.block.clone(), off: prev });
        }

        if prev_page_no == FILL_NULL {
            return None;
        }

        let mut mtr = mtr.unwrap_or_default();
        let block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::SLatch,
            page_id: PageId { space_id, page_no: prev_page_no },
            mode: 0,
            mtr: &mut mtr,
        })?;
        let last =
            with_index_page(&block, |p| p.prev(PAGE_SUPREMUM)).ok()??;
        Some(BlockRec { block, off: last })
    }

    /// The user record after `rec`, on this page or the next one.
    pub fn get_next_user_rec(
        &self,
        rec: &BlockRec,
        mtr: Option<Mtr>,
    ) -> Option<BlockRec> {
        let off = rec.off;
        let (next, next_page_no, space_id) =
            with_index_page(&rec.block, |p| {
                let next = if p.page_rec_is_supremum(off) {
                    None
                } else {
                    p.next(off)?.filter(|&o| !p.page_rec_is_supremum(o))
                };
                Ok((next, p.get_next_page(), p.page_get_space_id()))
            })
            .ok()?;

        if let Some(next) = next {
            return Some(BlockRec { block: rec.block.clone(), off: next });
        }

        if next_page_no == FILL_NULL {
            return None;
        }

        let mut mtr = mtr.unwrap_or_default();
        let block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::SLatch,
            page_id: PageId { space_id, page_no: next_page_no },
            mode: 0,
            mtr: &mut mtr,
        })?;
        let first = with_index_page(&block, |p| {
            Ok(p.next(PAGE_INFIMUM)?.filter(|&o| !p.page_rec_is_supremum(o)))
        })
        .ok()??;
        Some(BlockRec { block, off: first })
    }

    /// `PAGE_INDEX_ID` of an index page.
    pub fn page_get_index_id(page: &Page<impl AsRef<[u8]>>) -> IndexId {
        IndexId(
            page.u64_at(PAGE_HEADER + PAGE_INDEX_ID)
                .expect("page header fields lie inside the page"),
        )
    }

    pub fn page_set_index_id(
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        index_id: IndexId,
        mtr: &mut Mtr,
    ) {
        mtr.write_uint64(page, PAGE_HEADER + PAGE_INDEX_ID, index_id.0);
    }

    /// `PAGE_LEVEL` of an index page (0 for a leaf).
    pub fn page_get_level(page: &Page<impl AsRef<[u8]>>) -> usize {
        page.u16_at(PAGE_HEADER + PAGE_LEVEL)
            .expect("page header fields lie inside the page") as usize
    }

    pub fn page_set_level(
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        level: usize,
        mtr: &mut Mtr,
    ) {
        ut_ad!(level < 16);
        mtr.write_u32(
            page,
            PAGE_HEADER + PAGE_LEVEL,
            level as u32,
            MlogType::MLog2Bytes,
        );
        ut_ad!(Self::page_get_level(page) == level);
    }

    /// The child page number stored in the last field of a node pointer.
    pub fn node_ptr_get_child_page_no(
        rec: &Record<impl AsRef<[u8]>>,
    ) -> Result<PageNo, DbErr> {
        let n_fields = rec.rec_get_n_fields();
        let field = rec
            .rec_get_nth_field_bytes(n_fields - 1)
            .ok_or(DbErr::Corruption)?;
        let bytes: [u8; 4] =
            field.try_into().map_err(|_| DbErr::Corruption)?;
        Ok(node_ptr_decode_page_no(bytes))
    }

    /// Allocates a page for the tree at `level` and creates it as an empty
    /// index page.
    pub fn page_alloc(
        &self,
        hint: PageNo,
        direction: Direction,
        level: usize,
        mtr: &mut Mtr,
    ) -> Option<Arc<RwLock<BufBlock>>> {
        let root_block = self.root_get(mtr);
        let space_id = root_block.read().unwrap().page().space_id();

        info!(
            "page_alloc: Allocating page for index {} at level {}",
            self.index.get_index_id(),
            level
        );

        let new_page_no =
            self.fsp.lock().unwrap().fseg_alloc_free_page_general(
                space_id, hint, direction, true, mtr,
            );

        if new_page_no == FILL_NULL {
            return None;
        }

        info!(
            "page_alloc: Allocating page for index {} at level {}, page_no {}",
            self.index.get_index_id(),
            level,
            new_page_no
        );

        let buf_block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch,
            page_id: PageId { space_id, page_no: new_page_no },
            mode: BUF_GET_ALWAYS,
            mtr,
        })?;

        {
            let mut g = buf_block.write().unwrap();
            let mut page =
                IndexPage::page_create(g.page_mut(), &self.index).ok()?;
            Self::page_set_index_id(
                page.page_mut(),
                self.index.get_index_id(),
                mtr,
            );
            Self::page_set_level(page.page_mut(), level, mtr);
        }

        Some(buf_block)
    }

    pub fn page_set_next(
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        next: PageNo,
        mtr: &mut Mtr,
    ) {
        mtr.write_u32(page, FIL_PAGE_NEXT, next, MlogType::MLog4Bytes);
    }

    pub fn page_get_next(page: &Page<impl AsRef<[u8]>>) -> PageNo {
        page.next()
    }

    pub fn page_get_prev(page: &Page<impl AsRef<[u8]>>) -> PageNo {
        page.prev()
    }

    pub fn page_set_prev(
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        prev: PageNo,
        mtr: &mut Mtr,
    ) {
        mtr.write_u32(page, FIL_PAGE_PREV, prev, MlogType::MLog4Bytes);
    }

    /// Creates an empty index page of this tree at `level` in `buf_block`.
    pub fn page_create(
        &self,
        buf_block: Arc<RwLock<BufBlock>>,
        level: usize,
        mtr: &mut Mtr,
    ) {
        let mut g = buf_block.write().unwrap();
        ut_ad!(mtr.memo_contains(&MemoSlot::PageFix(
            g.get_page_id(),
            FixMode::Exclusive
        )));
        let mut page = some_or_panic!(
            IndexPage::page_create(g.page_mut(), &self.index).ok()
        );
        let page = page.page_mut();
        BTree::page_set_level(page, level, mtr);
        BTree::page_set_index_id(page, self.index.get_index_id(), mtr);
        BTree::page_set_next(page, FILL_NULL, mtr);
        BTree::page_set_prev(page, FILL_NULL, mtr);
    }

    /// Empties `buf_block` (recreates it at `level`), keeping its index id.
    pub fn page_empty(
        &self,
        buf_block: Arc<RwLock<BufBlock>>,
        level: usize,
        mtr: &mut Mtr,
    ) {
        let mut g = buf_block.write().unwrap();
        ut_ad!(mtr.memo_contains(&MemoSlot::PageFix(
            g.get_page_id(),
            FixMode::Exclusive
        )));
        let mut page = some_or_panic!(
            IndexPage::page_create(g.page_mut(), &self.index).ok()
        );
        let page = page.page_mut();
        Self::page_set_level(page, level, mtr);
        BTree::page_set_next(page, FILL_NULL, mtr);
        BTree::page_set_prev(page, FILL_NULL, mtr);
    }

    pub fn root_get(&self, mtr: &mut Mtr) -> Arc<RwLock<BufBlock>> {
        let root_page_id = self.index.get_page_id();
        let block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch, /*todo: use x latch*/
            page_id: root_page_id,
            mode: BUF_GET_ALWAYS,
            mtr,
        });
        let block = some_or_panic!(block);
        ut_ad!(self.root_fseg_validate(
            &block.read().unwrap().page(),
            root_page_id.space_id
        ));
        block
    }

    fn root_fseg_validate(
        &self,
        page: &Page<&[u8]>,
        space_id: SpaceId,
    ) -> bool {
        let fseg_header_offset = FIL_PAGE_DATA + PAGE_BTR_SEG_LEAF;
        ut_ad!(page.u32_at(fseg_header_offset).ok() == Some(space_id));
        true
    }

    /// The child page number of the node-pointer record `rec`.
    pub fn inner_node_get_child_page_no(
        &self,
        rec: &Record<impl AsRef<[u8]>>,
    ) -> PageNo {
        ut_a!(rec.rec_get_n_fields() == self.index.get_n_unique_in_tree() + 1);
        some_or_panic!(Self::node_ptr_get_child_page_no(rec).ok())
    }

    /// Reorganizes the page of `buf_block`: rebuilds it with its records
    /// packed. Returns whether the free space changed.
    pub fn page_reorganize(
        &self,
        buf_block: Arc<RwLock<BufBlock>>,
        mtr: &mut Mtr,
    ) -> bool {
        let (page_id, old_page_size, is_leaf) = some_or_panic!(
            with_index_page(&buf_block, |p| Ok((
                p.page_get_page_id(),
                p.page_get_max_insert_size(1),
                p.page_is_leaf()
            )))
            .ok()
        );

        ut_ad!(
            mtr.memo_contains(&MemoSlot::PageFix(page_id, FixMode::Exclusive))
        );

        // 1. Write the log record.
        mtr.open_and_write_index(
            &buf_block.read().unwrap().page(),
            MLogPageReorganize,
            0,
        );

        // Turn logging off
        let mtr_log_mode = mtr.set_log_mode(MtrLogMode::MtrLogNone);

        // 2. Copy the page to a temporary block.
        let temp_buf_block = some_or_panic!(self.buf_pool.block_alloc());
        {
            let src = buf_block.read().unwrap().bytes().to_vec();
            temp_buf_block.write().unwrap().bytes_mut().copy_from_slice(&src);
        }

        // 3. Recreate the page and copy the records back.
        {
            let mut g = buf_block.write().unwrap();
            let t = temp_buf_block.read().unwrap();
            let temp = some_or_panic!(IndexPage::new_checked(t.bytes()).ok());
            let mut page = some_or_panic!(
                IndexPage::page_create(g.page_mut(), &self.index).ok()
            );
            some_or_panic!(
                page_copy_rec_list_end(
                    &temp,
                    &mut page,
                    PAGE_INFIMUM,
                    &self.index
                )
                .ok()
            );

            if !self.index.is_clustered() && is_leaf {
                page.page_set_max_trx_id(temp.page_get_max_trx_id());
            }
        }

        let lock_sys = self.lock_sys.lock().unwrap().clone();
        some_or_panic!(
            lock_sys
                .move_reorganize_page_blocks(&buf_block, &temp_buf_block)
                .ok()
        );

        let new_page_size = some_or_panic!(
            with_index_page(&buf_block, |p| Ok(p.page_get_max_insert_size(1)))
                .ok()
        );

        self.buf_pool.block_free(temp_buf_block);

        let old_log_mode = mtr.set_log_mode(mtr_log_mode);
        ut_ad!(old_log_mode == MtrLogMode::MtrLogNone);

        new_page_size != old_page_size
    }

    pub fn validate_index(&self) -> bool {
        let mut mtr = Mtr::new();
        mtr.start();

        let root = self.root_get(&mut mtr);
        let root_level = Self::page_get_level(&root.read().unwrap().page());

        for level in (0..root_level).rev() {
            if !self.level_validate(level, &mut mtr) {
                info!("BTree validation failed at level {}", level);
                return false;
            }
        }

        true
    }

    /// Checks that the first page of `level` (reached through the leftmost
    /// node pointers) has its records sorted.
    pub fn level_validate(&self, level: usize, mtr: &mut Mtr) -> bool {
        let root_block = self.root_get(mtr);
        let space_id = root_block.read().unwrap().page().space_id();
        let mut block = root_block;

        loop {
            let step = with_index_page(&block, |p| {
                if BTree::page_get_level(p.page()) == level {
                    return Ok(None);
                }
                let first = p.next_some(PAGE_INFIMUM)?;
                ut_ad!(p.page_rec_is_user_rec(first));
                Ok(Some(self.inner_node_get_child_page_no(&p.rec(first)?)))
            });
            let Ok(step) = step else { return false };
            let Some(child_page_no) = step else { break };

            let Some(child) = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no: child_page_no },
                mode: BUF_GET_ALWAYS,
                mtr,
            }) else {
                return false;
            };
            block = child;
        }

        let records = with_index_page(&block, |p| {
            p.page_get_user_records()?
                .into_iter()
                .map(|off| {
                    Ok(p.rec(off)?
                        .rec_get_nth_field_bytes(0)
                        .map(<[u8]>::to_vec))
                })
                .collect::<Result<Vec<_>, DbErr>>()
        });
        matches!(records, Ok(r) if r.is_sorted())
    }

    fn print_non_leaf_block(
        &self,
        buf_block: Arc<RwLock<BufBlock>>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> Result<Vec<PageNo>, std::fmt::Error> {
        writeln!(f, "{:-^80}", "Start Non-Leaf Page")?;

        let mut child_page_nos = Vec::new();
        let g = buf_block.read().unwrap();
        let page =
            IndexPage::new_checked(g.bytes()).map_err(|_| std::fmt::Error)?;

        writeln!(f, "BTree Page: {}", g.get_page_id())?;
        writeln!(f, "Level: {}", Self::page_get_level(page.page()))?;
        writeln!(f, "Next Page: {}", page.get_next_page() as u64)?;
        writeln!(f, "Previous Page: {}", page.get_prev_page() as u64)?;
        writeln!(f, "{:-^80}", "Start Elements In Page")?;

        for off in page.page_get_user_records().map_err(|_| std::fmt::Error)? {
            let rec = page.rec(off).map_err(|_| std::fmt::Error)?;
            writeln!(f, "Record: ")?;
            writeln!(
                f,
                "Key: {}",
                rec.rec_get_data(0)
                    .map(|d| d.data_or_panic())
                    .unwrap_or_default()
            )?;
            let child_page_no = self.inner_node_get_child_page_no(&rec);
            writeln!(f, "Child Page No(Value): {}", child_page_no)?;
            child_page_nos.push(child_page_no);
        }

        writeln!(f, "{:-^80}", "End Elements In The Page")?;
        writeln!(f, "{:-^80}", "End Non-Leaf Page")?;

        Ok(child_page_nos)
    }

    fn print_leaf_block(
        &self,
        buf_block: Arc<RwLock<BufBlock>>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        writeln!(f, "{:-^80}", "Start Leaf Page")?;

        let g = buf_block.read().unwrap();
        let page =
            IndexPage::new_checked(g.bytes()).map_err(|_| std::fmt::Error)?;

        writeln!(f, "BTree Page: {}", g.get_page_id())?;
        writeln!(f, "Level: {}", Self::page_get_level(page.page()))?;
        writeln!(f, "Next Page: {}", page.get_next_page() as u64)?;
        writeln!(f, "Previous Page: {}", page.get_prev_page() as u64)?;
        writeln!(f, "{:-^80}", "Start Elements In The Page")?;

        for off in page.page_get_user_records().map_err(|_| std::fmt::Error)? {
            let rec = page.rec(off).map_err(|_| std::fmt::Error)?;
            writeln!(f, "Record >> {}", rec)?;
        }

        writeln!(f, "{:-^80}", "End Elements In The Page")?;
        writeln!(f, "{:-^80}", "End Leaf Page")
    }

    pub fn print_index(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "\n{:-^80}\n", "Start Index")?;
        writeln!(f, "Index ID: {}", self.index.get_index_id())?;
        writeln!(
            f,
            "Number of Unique Fields in Tree: {}",
            self.index.get_n_unique_in_tree()
        )?;
        writeln!(f, "Fill Factor: {}", self.fill_factor)?;

        let mut mtr = Mtr::new();
        mtr.start();

        let root_block = self.root_get(&mut mtr);
        let space_id = root_block.read().unwrap().page().space_id();

        let mut pages: VecDeque<PageNo> =
            VecDeque::from(vec![self.index.get_root_page_no()]);
        let mut next_level_pages: Vec<PageNo> = vec![];

        while let Some(page_no) = pages.pop_front() {
            let buf_block = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no },
                mode: BUF_GET_ALWAYS,
                mtr: &mut mtr,
            });

            let buf_block = some_or_panic!(buf_block);
            let is_leaf =
                Self::page_get_level(&buf_block.read().unwrap().page()) == 0;
            if is_leaf {
                self.print_leaf_block(buf_block, f)?;
            } else {
                let child_page_nos =
                    self.print_non_leaf_block(buf_block.clone(), f)?;
                next_level_pages.extend(child_page_nos);
            }

            if pages.is_empty() && !next_level_pages.is_empty() {
                pages.extend(next_level_pages.drain(..));
            }
        }

        writeln!(f, "{:-^80}", "End Index")
    }
}

/// Decodes the 4-byte child page number of a node pointer: big-endian
/// (`btr_node_ptr_get_child_page_no` uses `mach_read_from_4`).
pub fn node_ptr_decode_page_no(bytes: [u8; 4]) -> PageNo {
    u32::from_be_bytes(bytes)
}

/// Encodes the 4-byte child page number of a node pointer; see
/// [`node_ptr_decode_page_no`].
pub fn node_ptr_encode_page_no(page_no: PageNo) -> [u8; 4] {
    page_no.to_be_bytes()
}

impl Display for BTree {
    /// Formats the BTree for display.
    ///
    /// # Arguments
    ///
    /// * `f` - The formatter to write the output to
    ///
    /// # Returns
    ///
    /// A Result indicating success or a formatting error
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.print_index(f)
    }
}
