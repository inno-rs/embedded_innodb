//! Adapters from buffer blocks to the heap-number interface of
//! [`LockSys`]: they read the record list of a page under its read latch
//! and pass heap numbers on. The caller must not hold a write latch on
//! the blocks.

use crate::{
    innodb::innodb0types::{DbErr, PageId},
    lock::{
        lock0lock::{InsertCheck, LockSys},
        lock0trx::TrxHandle,
        lock0types::{LockIndex, PageRef},
    },
    page::page0page::{
        page_dir_get_n_heap, page_heap_nos, page_rec_get_heap_no,
        page_rec_get_next,
    },
};

/// The [`PageRef`] of page `id` with frame `p`.
pub fn block_page_ref(id: PageId, p: &[u8]) -> Result<PageRef, DbErr> {
    Ok(PageRef::new(id, page_dir_get_n_heap(p)))
}

/// Heap numbers of the records of a page in list order, from the
/// infimum to the supremum.
pub fn block_heap_nos(p: &[u8]) -> Result<Vec<usize>, DbErr> {
    page_heap_nos(p)
}

/// Heap number of the record at offset `rec` and of its successor.
pub fn block_rec_and_next_heap_no(
    p: &[u8],
    rec: usize,
) -> Result<(usize, usize), DbErr> {
    let next = page_rec_get_next(p, rec)?;
    Ok((page_rec_get_heap_no(p, rec), page_rec_get_heap_no(p, next)))
}

impl LockSys {
    /// [`LockSys::move_reorganize_page`] for page `id` (frame `block`),
    /// reorganized from its copy `old_block`.
    // ref: lock/lock0lock.c lock_move_reorganize_page
    pub fn move_reorganize_page_blocks(
        &self,
        id: PageId,
        block: &[u8],
        old_block: &[u8],
    ) -> Result<(), DbErr> {
        let page = block_page_ref(id, block)?;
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
    /// record at offset `rec` of page `id` (frame `block`).
    // ref: lock/lock0lock.c lock_rec_insert_check_and_lock
    pub fn rec_insert_check_and_lock_block(
        &self,
        flags: usize,
        trx: &TrxHandle,
        id: PageId,
        block: &[u8],
        rec: usize,
        index: LockIndex,
    ) -> Result<InsertCheck, DbErr> {
        let page = block_page_ref(id, block)?;
        let (_, next_heap_no) = block_rec_and_next_heap_no(block, rec)?;
        self.rec_insert_check_and_lock(flags, trx, page, next_heap_no, index)
    }
}
