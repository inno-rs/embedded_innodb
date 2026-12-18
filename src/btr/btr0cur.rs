use std::{
    cmp::Ordering,
    sync::{Arc, Mutex, RwLock},
};

use tracing::info;

use crate::{
    btr::{
        btr0btr::BTree,
        btr0types::{BTR_ESTIMATE, BtrLatchMode::ContModifyTree},
    },
    buf::{
        buf0buf::BufPool,
        buf0types::{BUF_GET_ALWAYS, BufBlock, Request},
    },
    data::data0types::DTuple,
    dict::dict0types::Index,
    fil::fil0types::FILL_NULL,
    fsp::fsp0types::Direction,
    innodb::innodb0types::{
        DbErr,
        DbErr::{Fail, TooBigRecord},
        PageId, PageNo,
    },
    lock::{
        lock0lock::{LockStatus, LockSys},
        lock0trx::TrxHandle,
        lock0types::LockIndex,
    },
    mtr::{
        mtr0mtr::Mtr,
        mtr0types::{FixMode, MemoSlot},
    },
    page::{
        page0cur::{
            BlockRec, MatchCache, PAGE_CUR_L, PAGE_CUR_LE, PageCur,
            with_index_page, with_index_page_mut,
        },
        page0page::{
            IndexPage, PAGE_INFIMUM, page_dir_calc_reserved_space,
            page_get_free_space_of_empty, page_move_rec_list_end,
            page_rec_needs_ext,
        },
        page0types::Page,
    },
    rem::rem0cmp::cmp_dtuple_rec,
    some_or_panic,
    sync::sync0rw::ReadWriteLatch,
    trx::trx0trx::Trx,
    ut::ut0dbg::ut_ad,
    ut_panic,
};

/// Flag indicating that undo logging should be skipped for this operation.
pub const BTR_NO_UNDO_LOG: usize = 1;

/// Flag indicating that record lock checking should be skipped for this operation.
pub const BTR_NO_LOCKING_FLAG: usize = 2;

/// Flag indicating that system fields should be preserved during the operation.
pub const BTR_KEEP_SYS_FLAG: usize = 4;

/// Represents a path in the B-tree traversal.
///
/// This struct keeps track of the position within a page during B-tree traversal.
pub struct Path {
    /// Index of the record where the page cursor stopped on this level (index in alphabetical order).
    /// usize::MAX denotes the end.
    pub nth_rec: usize,
    /// Number of records on the page.
    pub n_recs: usize,
    /// Page of the page containing the record.
    pub page_no: PageNo,
    /// Level of the page, if later we fetch the page with page_no, and its page_no is not different, then we know that the page not been re-organized.
    pub page_level: usize,
}

/// A cursor for navigating and manipulating B-tree structures.
///
/// BTreeCursor provides methods for traversing, searching, and modifying records
/// within a B-tree index structure. It maintains the current position within the
/// B-tree and provides operations relative to that position.
pub struct BTreeCursor {
    /// Height of the tree.
    tree_height: usize,
    /// Reference to the B-tree being traversed.
    btree: Arc<BTree>,
    /// Current page cursor position.
    page_cur: Option<PageCur>,
    /// The current buffer block being accessed.
    buf_block: Option<Arc<RwLock<BufBlock>>>,
    /// Reference to the index,
    index: Arc<Index>,
    /// Reference to the buffer pool.
    buf_pool: Arc<BufPool>,
    /// Reference to LockSys.
    lock_sys: Arc<Mutex<LockSys>>,
    /// Path vector to remember the path to the current page from root.
    paths: Vec<Path>,
}

impl BTreeCursor {
    /// Creates a new BTreeCursor instance.
    ///
    /// # Arguments
    /// * `index` - A reference to the index being accessed
    /// * `fsp` - A reference to the file space manager
    /// * `btree` - A reference to the B-tree being traversed
    ///
    /// # Returns
    /// A new BTreeCursor instance initialized with the provided references
    pub fn new(
        btree: Arc<BTree>,
        index: Arc<Index>,
        buf_pool: Arc<BufPool>,
        lock_sys: Arc<Mutex<LockSys>>,
    ) -> Self {
        BTreeCursor {
            tree_height: 0,
            btree,
            page_cur: None,
            buf_block: None,
            index,
            buf_pool,
            lock_sys,
            paths: vec![],
        }
    }

    pub fn page_is_leaf(page: &Page<impl AsRef<[u8]>>) -> bool {
        BTree::page_get_level(page) == 0
    }

    /// Tries to insert `dtuple` on the current page without splitting.
    pub fn optimistic_insert(
        &mut self,
        flags: usize,
        dtuple: &mut DTuple,
        n_ext: usize,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        let buf_block = some_or_panic!(self.buf_block.clone());

        let mut rec_size = dtuple.rec_get_converted_size(n_ext);
        if page_rec_needs_ext(rec_size) {
            match dtuple.dtuple_convert_big_rec(n_ext) {
                None => return Err(TooBigRecord),
                Some(_) => rec_size = dtuple.rec_get_converted_size(n_ext),
            }
        }

        let (data_size, fill, n_recs, _is_leaf, max_insert) =
            with_index_page(&buf_block, |p| {
                Ok((
                    p.page_get_data_size(),
                    p.page_get_current_fill_factor(),
                    p.page_n_get_recs(),
                    p.page_is_leaf(),
                    p.page_get_max_insert_size(1),
                ))
            })?;

        let is_clustered = self.index.is_clustered();
        info!(
            "fill_factor: {}, rec_size: {}, page size: {}, current fill factor: {}",
            self.btree.get_fill_factor(),
            rec_size,
            data_size,
            fill
        );

        let too_full =
            max_insert < rec_size || fill >= self.btree.get_fill_factor();
        if is_clustered && n_recs >= 2 && too_full {
            return Err(Fail(format!(
                "Optimistic insert failed: too many records on the page, btree_fill_factor={}, current_fill_factor={}",
                self.btree.get_fill_factor(),
                fill
            )));
        }

        let insert_rec = match &self.page_cur {
            None => {
                ut_ad!(false, "page cursor should not be None");
                None
            }
            Some(cur) => {
                cur.page_cur_tuple_insert(dtuple, &self.index, n_ext, mtr)?
            }
        };

        if insert_rec.is_none() {
            let _success = self.page_reorganize(mtr);
            return Err(Fail("no space left on page".to_string()));
        }

        Ok(())
    }

    pub fn pessimistic_insert(
        &mut self,
        flags: usize,
        dtuple: &mut DTuple,
        n_ext: usize,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        ut_ad!(dtuple.dtuple_type_checked());

        match self.optimistic_insert(flags, dtuple, n_ext, mtr) {
            Ok(_) => return Ok(()),
            Err(e) if !matches!(e, Fail(_)) => return Err(e),
            Err(_) => {}
        }

        let page_no = some_or_panic!(&self.buf_block)
            .read()
            .unwrap()
            .get_page_id()
            .page_no;
        if self.index.page_id().page_no == page_no {
            self.root_raise_and_insert(dtuple, n_ext, mtr)?;
        } else {
            self.page_split_and_insert(dtuple, n_ext, mtr)?;
        }

        Ok(())
    }

    pub fn get_block(&self) -> Option<Arc<RwLock<BufBlock>>> {
        self.buf_block.clone()
    }

    pub fn get_page_cur(&self) -> Option<&PageCur> {
        self.page_cur.as_ref()
    }

    pub fn get_page_cur_mut(&mut self) -> Option<&mut PageCur> {
        self.page_cur.as_mut()
    }

    /// The offset of the record the cursor is on.
    pub fn get_rec(&self) -> Option<usize> {
        self.page_cur.as_ref().map(|cur| cur.page_cur_get_rec())
    }

    /// The block and offset of the record the cursor is on.
    pub fn get_block_rec(&self) -> Option<BlockRec> {
        let cur = self.page_cur.as_ref()?;
        Some(BlockRec {
            block: cur.page_cur_get_block(),
            off: cur.page_cur_get_rec(),
        })
    }

    pub fn get_block_using_page_no(
        &self,
        page_no: PageNo,
        mtr: &mut Mtr,
    ) -> Option<Arc<RwLock<BufBlock>>> {
        let PageId { space_id, .. } = self.index.get_page_id();
        self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch,
            page_id: PageId { space_id, page_no },
            mode: BUF_GET_ALWAYS,
            mtr,
        })
    }

    /// Lock check of an insert (`btr_cur_ins_lock_and_undo`, lock part).
    /// A `LockStatus::Waiting` result is `DB_LOCK_WAIT`: the caller
    /// releases its latches and awaits it.
    pub fn ins_lock_and_undo(
        &self,
        flags: usize,
        dtuple: &DTuple,
        trx: Arc<Trx>,
        mtr: &mut Mtr,
    ) -> Result<LockStatus, DbErr> {
        let rec = self.get_rec().unwrap();
        let lock_sys = self.lock_sys.lock().unwrap().clone();
        let buf_block = self.buf_block.as_ref().unwrap();
        let index = LockIndex {
            table_id: self.index.get_table().get_id().0,
            index_id: self.index.get_index_id().0,
        };
        let trx_id = trx.trx_get_id();
        let trx: TrxHandle = trx;
        let check = lock_sys.rec_insert_check_and_lock_block(
            flags, &trx, buf_block, rec, index,
        )?;
        if check.status.is_granted() && !self.index.is_clustered() {
            with_index_page_mut(buf_block, |p| {
                p.page_update_max_trx_id(trx_id);
                Ok(())
            })?;
        }
        Ok(check.status)
    }

    pub fn page_reorganize(&self, mtr: &mut Mtr) -> bool {
        let buf_block = some_or_panic!(&self.buf_block).clone();
        self.btree.page_reorganize(buf_block, mtr)
    }

    /// Positions the cursor on `level` by searching for `dtuple`.
    pub fn search_to_nth_level(
        &mut self,
        level: usize,
        dtuple: &DTuple,
        mode: usize,
        latch_mode: usize,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        ut_ad!(dtuple.dtuple_type_checked());

        let mut height: Option<usize> = None;
        let _estimate = latch_mode & BTR_ESTIMATE;
        let PageId { space_id, mut page_no } = self.index.get_page_id();
        let mut match_cache: MatchCache = Default::default();

        loop {
            let Some(block) = self.buf_pool.get(Request {
                rw_latch: ReadWriteLatch::NoLatch,
                page_id: PageId { space_id, page_no },
                mode: BUF_GET_ALWAYS,
                mtr,
            }) else {
                continue;
            };

            let page_level = with_index_page(&block, |p| {
                ut_ad!(p.page_validate());
                ut_ad!(
                    BTree::page_get_index_id(p.page())
                        == self.index.get_index_id()
                );
                Ok(BTree::page_get_level(p.page()))
            })?;

            if height.is_none() {
                self.tree_height = page_level + 1;
            }
            height.replace(page_level);
            let found = page_level == level;

            let mut page_cur = PageCur::new(None, block.clone());
            page_cur.page_cur_search_with_match(
                dtuple,
                mode,
                &mut match_cache,
            )?;
            let rec = page_cur.page_cur_get_rec();
            self.position(rec, block.clone());

            if found {
                return Ok(());
            }

            page_no = with_index_page(&block, |p| {
                Ok(self.btree.inner_node_get_child_page_no(&p.rec(rec)?))
            })?;
        }
    }

    pub fn position(&mut self, rec: usize, buf_block: Arc<RwLock<BufBlock>>) {
        self.buf_block = Some(buf_block.clone());
        self.page_cur = Some(PageCur::new(Some(rec), buf_block))
    }

    /// The record to split the current page at before inserting `dtuple`.
    pub fn page_get_split_rec(
        &self,
        dtuple: &DTuple,
        n_ext: usize,
    ) -> Result<Option<usize>, DbErr> {
        let block = some_or_panic!(&self.buf_block);
        let insert_rec = some_or_panic!(&self.page_cur).page_cur_get_rec();
        let insert_size = dtuple.rec_get_converted_size(n_ext);
        let fill_factor = self.btree.get_fill_factor();

        with_index_page(block, |page| {
            let free_space = page_get_free_space_of_empty();
            let total_data = insert_size + page.page_get_data_size();
            let total_n_recs = page.page_get_n_recs() + 1;
            let total_space =
                total_data + page_dir_calc_reserved_space(total_n_recs);

            let mut incl_data = 0;
            let mut rec = Some(PAGE_INFIMUM);
            let mut dtuple_included = false;

            while (incl_data + page_dir_calc_reserved_space(total_n_recs)
                < total_space / 2)
                || (page.page_get_fill_factor_after_insert(
                    incl_data + page_dir_calc_reserved_space(total_n_recs),
                ) < fill_factor)
            {
                let Some(record) = rec else { break };
                if record == insert_rec && !dtuple_included {
                    incl_data += insert_size;
                    dtuple_included = true;
                } else if page.page_rec_is_user_rec(record) {
                    incl_data += page.rec(record)?.rec_offs_size();
                    rec = page.next(record)?;
                } else {
                    rec = page.next(record)?;
                }
            }

            if let Some(split_rec) = rec
                && incl_data + insert_size < free_space
            {
                if split_rec == insert_rec
                    && let Some(next) = page.next(split_rec)?
                    && !page.page_rec_is_supremum(next)
                {
                    return Ok(Some(next));
                }
                return Ok(Some(split_rec));
            }

            Ok(rec)
        })
    }

    /// Whether `dtuple` sorts before the first user record of the page.
    pub fn page_tuple_smaller(&self, dtuple: &DTuple, _n_uniq: usize) -> bool {
        let block =
            some_or_panic!(self.page_cur.as_ref()).page_cur_get_block();
        let ord = with_index_page(&block, |p| {
            let first = p.next_some(PAGE_INFIMUM)?;
            ut_ad!(p.page_rec_is_user_rec(first));
            Ok(cmp_dtuple_rec(dtuple, &p.rec(first)?))
        });
        matches!(ord, Ok(Ordering::Less))
    }

    /// Splits the current page: moves the records from the split record
    /// on to a new page and links it in.
    pub fn page_split_and_insert(
        &mut self,
        dtuple: &DTuple,
        n_ext: usize,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        let split_rec = self
            .page_get_split_rec(dtuple, n_ext)?
            .ok_or(DbErr::Corruption)?;
        let buf_block = some_or_panic!(self.buf_block.clone());
        let level = BTree::page_get_level(&buf_block.read().unwrap().page());

        let hint_page_no: PageNo = 1;
        let direction = Direction::FspDown;
        let Some(new_block) =
            self.btree.page_alloc(hint_page_no, direction, level, mtr)
        else {
            return Ok(());
        };

        let new_page_id = new_block.read().unwrap().get_page_id();
        mtr.memo_push(MemoSlot::PageFix(new_page_id, FixMode::Exclusive));
        self.btree.page_create(new_block.clone(), level, mtr);

        {
            let mut src_g = buf_block.write().unwrap();
            let mut dst_g = new_block.write().unwrap();
            let mut src = IndexPage::new_checked(src_g.bytes_mut())?;
            let mut dst = IndexPage::new_checked(dst_g.bytes_mut())?;
            page_move_rec_list_end(
                &mut src,
                &mut dst,
                split_rec,
                &self.index,
            )?;
        }

        self.attach_half_pages(buf_block, new_block, direction, mtr)
    }

    /// Raises the tree by one level: moves the root's records to a new
    /// page, leaves a single node pointer in the root, then splits.
    pub fn root_raise_and_insert(
        &mut self,
        dtuple: &DTuple,
        n_ext: usize,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        let PageId { space_id, page_no } = self.index.get_page_id();
        let root_block = some_or_panic!(self.buf_block.clone());

        ut_ad!(mtr.memo_contains(&MemoSlot::PageFix(
            PageId { space_id, page_no },
            FixMode::Exclusive,
        )));

        let level = BTree::page_get_level(&root_block.read().unwrap().page());
        BTree::page_set_level(
            &mut root_block.write().unwrap().page_mut(),
            level + 1,
            mtr,
        );

        let dest_block = some_or_panic!(self.btree.page_alloc(
            0,
            Direction::FspDown,
            level,
            mtr
        ));
        let dest_page_id = dest_block.read().unwrap().get_page_id();

        let (root_next, root_prev) = {
            let mut root_g = root_block.write().unwrap();
            let mut dest_g = dest_block.write().unwrap();

            let mut dest =
                IndexPage::page_create(dest_g.page_mut(), &self.index)?;
            BTree::page_set_index_id(
                dest.page_mut(),
                self.index.get_index_id(),
                mtr,
            );
            BTree::page_set_level(dest.page_mut(), level, mtr);
            ut_ad!(BTree::page_get_level(dest.page()) == level);

            let mut root = IndexPage::new_checked(root_g.bytes_mut())?;
            ut_ad!(root.page_get_n_recs() > 0);
            page_move_rec_list_end(
                &mut root,
                &mut dest,
                PAGE_INFIMUM,
                &self.index,
            )?;
            ut_ad!(root.page_get_n_recs() == 0);

            let (next, prev) = (root.get_next_page(), root.get_prev_page());
            BTree::page_set_next(dest.page_mut(), next, mtr);
            BTree::page_set_prev(dest.page_mut(), prev, mtr);
            (next, prev)
        };

        self.btree.page_empty(root_block.clone(), level + 1, mtr);

        let smallest =
            self.index.build_smallest_inner_node(dest_page_id.page_no);
        let root_page_cur =
            PageCur::new(Some(PAGE_INFIMUM), root_block.clone());
        root_page_cur.page_cur_tuple_insert(&smallest, &self.index, 0, mtr)?;

        self.position(PAGE_INFIMUM, dest_block.clone());
        self.page_cur.as_mut().unwrap().page_cur_search_with_match(
            dtuple,
            PAGE_CUR_L,
            &mut MatchCache::default(),
        )?;
        ut_ad!(self.page_cur.as_ref().unwrap().positioned_at_user_rec());

        BTree::page_set_level(
            &mut dest_block.write().unwrap().page_mut(),
            level,
            mtr,
        );

        self.page_split_and_insert(dtuple, n_ext, mtr)?;

        ut_ad!(root_next == FILL_NULL);
        ut_ad!(root_prev == FILL_NULL);
        Ok(())
    }

    /// Links `new_block` (the upper half) after `buf_block` and inserts its
    /// node pointer on the parent level.
    pub fn attach_half_pages(
        &mut self,
        buf_block: Arc<RwLock<BufBlock>>,
        new_block: Arc<RwLock<BufBlock>>,
        direction: Direction,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        match direction {
            Direction::FspUp => {
                todo!("Implement FspUp direction logic");
            }
            Direction::FspDown => {
                let lower_page_id = buf_block.read().unwrap().get_page_id();
                let lower_page_no = lower_page_id.page_no;
                let upper_page_no =
                    new_block.read().unwrap().get_page_id().page_no;

                // The node pointer to the upper half: its first record.
                let mut dtuple = with_index_page(&new_block, |p| {
                    let first = p.next_some(PAGE_INFIMUM)?;
                    Ok(self
                        .index
                        .build_inner_node(&p.rec(first)?, upper_page_no))
                })?;

                let parent_block =
                    some_or_panic!(self.page_get_parent_block(mtr)?);
                let level = BTree::page_get_level(
                    &parent_block.read().unwrap().page(),
                );
                self.insert_on_non_leaf_level(level, &mut dtuple, mtr)?;

                let next_page_no = buf_block.read().unwrap().page().next();
                {
                    let mut g = new_block.write().unwrap();
                    let mut upper = g.page_mut();
                    BTree::page_set_next(&mut upper, next_page_no, mtr);
                    BTree::page_set_prev(&mut upper, lower_page_no, mtr);
                }
                BTree::page_set_next(
                    &mut buf_block.write().unwrap().page_mut(),
                    upper_page_no,
                    mtr,
                );

                if next_page_no != FILL_NULL
                    && let Some(next_block) = self.buf_pool.get(Request {
                        rw_latch: ReadWriteLatch::NoLatch,
                        page_id: PageId {
                            space_id: lower_page_id.space_id,
                            page_no: next_page_no,
                        },
                        mode: BUF_GET_ALWAYS,
                        mtr,
                    })
                {
                    BTree::page_set_prev(
                        &mut next_block.write().unwrap().page_mut(),
                        upper_page_no,
                        mtr,
                    );
                }
                Ok(())
            }
            _ => {
                ut_panic!("Unsupported direction for attaching half pages");
            }
        }
    }

    fn position_on_root(&mut self, mtr: &mut Mtr) {
        let root_block = self.buf_pool.get(Request {
            rw_latch: ReadWriteLatch::NoLatch,
            page_id: self.index.get_page_id(),
            mode: BUF_GET_ALWAYS,
            mtr,
        });
        let root_block = some_or_panic!(root_block);
        self.position(PAGE_INFIMUM, root_block);
    }

    /// Positions the cursor on the parent of the current page and returns
    /// its block.
    pub fn page_get_parent_block(
        &mut self,
        mtr: &mut Mtr,
    ) -> Result<Option<Arc<RwLock<BufBlock>>>, DbErr> {
        let block = some_or_panic!(self.buf_block.clone());
        let rec = self.page_cur.as_ref().unwrap().page_cur_get_rec();
        let (level, dtuple) = with_index_page(&block, |p| {
            Ok((
                BTree::page_get_level(p.page()),
                self.index.build_inner_node(&p.rec(rec)?, 0),
            ))
        })?;
        self.position_on_root(mtr);
        self.search_to_nth_level(level + 1, &dtuple, PAGE_CUR_LE, 0, mtr)?;
        Ok(self.buf_block.clone())
    }

    pub fn insert_on_non_leaf_level(
        &mut self,
        level: usize,
        dtuple: &mut DTuple,
        mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        ut_ad!(level > 0);
        self.search_to_nth_level(
            level,
            dtuple,
            PAGE_CUR_LE,
            ContModifyTree as usize,
            mtr,
        )?;
        let flag = BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG;
        self.pessimistic_insert(flag, dtuple, 0, mtr)
    }

    /// Sets the delete mark of the clustered-index record under the cursor.
    pub fn del_mark_set_cluster_rec(
        &self,
        _flags: usize,
        _mtr: &mut Mtr,
    ) -> Result<(), DbErr> {
        ut_ad!(self.index.is_clustered());
        let rec = some_or_panic!(self.get_rec());
        let block = some_or_panic!(self.buf_block.clone());
        with_index_page_mut(&block, |p| {
            let mut r = p.rec_mut(rec)?;
            ut_ad!(!r.rec_get_deleted_flag());
            r.rec_set_deleted_flag(true);
            Ok(())
        })
    }
}
