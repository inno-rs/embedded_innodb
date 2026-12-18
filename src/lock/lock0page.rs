//! Adapters from buffer blocks to the heap-number interface of
//! [`LockSys`]: they read the record list of a page under its read latch
//! and pass heap numbers on. The caller must not hold a write latch on
//! the blocks.

use std::sync::{Arc, RwLock};

use crate::{
    buf::buf0types::BufBlock,
    innodb::innodb0types::DbErr,
    lock::{
        lock0lock::{InsertCheck, LockSys},
        lock0trx::TrxHandle,
        lock0types::{LockIndex, PageRef},
    },
    page::{
        page0cur::with_index_page, page0page::PAGE_HEAP_NO_SUPREMUM,
        page0page::PAGE_INFIMUM,
    },
};

/// The [`PageRef`] of a block.
pub fn block_page_ref(
    block: &Arc<RwLock<BufBlock>>,
) -> Result<PageRef, DbErr> {
    let page_id = block.read().unwrap().get_page_id();
    let n_heap = with_index_page(block, |p| Ok(p.page_dir_get_n_heap()))?;
    Ok(PageRef::new(page_id, n_heap))
}

/// Heap numbers of the records of a page in list order, from the
/// infimum to the supremum.
pub fn block_heap_nos(
    block: &Arc<RwLock<BufBlock>>,
) -> Result<Vec<usize>, DbErr> {
    with_index_page(block, |p| {
        let mut heap_nos = Vec::new();
        let mut rec = PAGE_INFIMUM;
        loop {
            let heap_no = p.rec(rec)?.rec_get_heap_no();
            heap_nos.push(heap_no);
            if heap_no == PAGE_HEAP_NO_SUPREMUM {
                return Ok(heap_nos);
            }
            rec = p.next_some(rec)?;
        }
    })
}

/// Heap number of the record at offset `rec` and of its successor.
pub fn block_rec_and_next_heap_no(
    block: &Arc<RwLock<BufBlock>>,
    rec: usize,
) -> Result<(usize, usize), DbErr> {
    with_index_page(block, |p| {
        let heap_no = p.rec(rec)?.rec_get_heap_no();
        let next = p.rec(p.next_some(rec)?)?.rec_get_heap_no();
        Ok((heap_no, next))
    })
}

impl LockSys {
    /// [`LockSys::move_reorganize_page`] for `block`, reorganized from
    /// its copy `old_block`.
    // ref: lock/lock0lock.c lock_move_reorganize_page
    pub fn move_reorganize_page_blocks(
        &self,
        block: &Arc<RwLock<BufBlock>>,
        old_block: &Arc<RwLock<BufBlock>>,
    ) -> Result<(), DbErr> {
        let page = block_page_ref(block)?;
        if self.rec_locks(page.page_id).is_empty() {
            return Ok(());
        }
        let new = block_heap_nos(block)?;
        let old = block_heap_nos(old_block)?;
        if new.len() != old.len() {
            return Err(DbErr::Corruption);
        }
        let map: Vec<(usize, usize)> = old.into_iter().zip(new).collect();
        self.move_reorganize_page(page, &map);
        Ok(())
    }

    /// [`LockSys::rec_insert_check_and_lock`] for an insert after the
    /// record at offset `rec` of `block`.
    // ref: lock/lock0lock.c lock_rec_insert_check_and_lock
    pub fn rec_insert_check_and_lock_block(
        &self,
        flags: usize,
        trx: &TrxHandle,
        block: &Arc<RwLock<BufBlock>>,
        rec: usize,
        index: LockIndex,
    ) -> Result<InsertCheck, DbErr> {
        let page = block_page_ref(block)?;
        let (_, next_heap_no) = block_rec_and_next_heap_no(block, rec)?;
        self.rec_insert_check_and_lock(flags, trx, page, next_heap_no, index)
    }
}
