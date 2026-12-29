//! Long values as a whole, for tests that work on a tree without statements.
//!
//! The engine stores, frees and copies a long value in steps, and releases its
//! latches between them. Most functions here run all steps of a value while the
//! caller keeps its latches, so they are only for tests in which nobody waits
//! for these pages.

use crate::{
    btr::{
        btr0blob::{
            BigStored, RbCtx, ValueCopy, btr_rec_free_next_page,
            btr_store_next_page,
        },
        btr0btr::frame,
        btr0io::BtrIo,
    },
    data::data0types::BigRec,
    fut::fut0fut::waiting,
    innodb::innodb0types::{DbErr, PageId},
    rem::{
        rem0rec::{BTR_EXTERN_FIELD_REF_SIZE, RecOffsets},
        rem0types::IndexDef,
    },
};
#[cfg(test)]
use crate::{
    btr::{
        btr0cur::{BtrCur, btr_cur_try_search},
        btr0types::BTR_MODIFY_LEAF,
        btr0upd::Upd,
    },
    data::data0types::DTuple,
    page::{
        page0cur::PAGE_CUR_LE, page0key::page_rec_get_offsets,
        page0page::page_rec_is_user_rec,
    },
};

/// `btr_store_big_rec_extern_fields`: stores the values `big_rec` of the record
/// `rec`, with a commit after each page.
pub async fn btr_store_big_rec_extern_fields<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    big_rec: &BigRec,
) -> Result<(), DbErr> {
    let savepoint = io.savepoint();
    let mut at = BigStored::new();
    loop {
        let is_done = waiting(io, |io| {
            btr_store_next_page(
                io, index, rec_page, rec, offsets, big_rec, &mut at,
            )
        })
        .await?;
        io.commit_to_savepoint(savepoint).await?;
        if is_done {
            return Ok(());
        }
    }
}

/// `btr_rec_free_externally_stored_fields`: frees the long values of the record
/// `rec`, with a commit after each page.
pub async fn btr_rec_free_externally_stored_fields<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    rec_page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    rb_ctx: RbCtx,
) -> Result<(), DbErr> {
    let savepoint = io.savepoint();
    while waiting(io, |io| {
        btr_rec_free_next_page(io, index, rec_page, rec, offsets, None, rb_ctx)
    })
    .await?
    {
        io.commit_to_savepoint(savepoint).await?;
        // A value can have many pages, all of them in the pool.
        tokio::task::coop::consume_budget().await;
    }
    Ok(())
}

/// Frees the long values of the row `search` as the statements do before they
/// remove it, or change it with `update`: they search for it again for each
/// page, and hold nothing while they wait. So the caller holds nothing either.
/// Without such a row, there is nothing to free.
#[cfg(test)]
pub(crate) async fn btr_free_values_before<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    search: &DTuple,
    update: Option<&Upd>,
) -> Result<(), DbErr> {
    loop {
        let r = waiting(io, |io| {
            let mut cur = BtrCur::for_index(index);
            let (mode, latch) = (PAGE_CUR_LE, BTR_MODIFY_LEAF);
            btr_cur_try_search(io, index, search, mode, latch, &mut cur)?;
            let (page, rec) = (cur.page, cur.rec);
            if !page_rec_is_user_rec(rec)
                || cur.low_match < search.n_fields_cmp
            {
                return Ok(false);
            }
            let p = frame(io, page)?;
            let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
            let rb_ctx = RbCtx::Normal;
            btr_rec_free_next_page(
                io, index, page, rec, &offsets, update, rb_ctx,
            )
        })
        .await;
        io.commit().await?;
        if !r? {
            return Ok(());
        }
        // A value can have many pages, all of them in the pool.
        tokio::task::coop::consume_budget().await;
    }
}

/// `btr_copy_externally_stored_field_prefix`: up to `len` bytes of the value
/// whose local part (with the reference) is `data`.
pub async fn btr_copy_externally_stored_field_prefix<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    len: usize,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    let mut copy = ValueCopy::prefix(data, len)?;
    waiting(io, |io| copy.go_on(io, index)).await?;
    Ok(copy.into_value())
}

/// `btr_copy_externally_stored_field`: the whole value whose local part (with
/// the reference) is `data`.
pub async fn btr_copy_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    data: &[u8],
) -> Result<Vec<u8>, DbErr> {
    let mut copy = ValueCopy::whole(data)?;
    waiting(io, |io| copy.go_on(io, index)).await?;
    if !copy.is_whole() {
        return Err(DbErr::Corruption);
    }
    Ok(copy.into_value())
}

/// `btr_rec_copy_externally_stored_field`: the field `no` of `rec` in `page`,
/// with the part that is stored externally.
pub async fn btr_rec_copy_externally_stored_field<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    rec: usize,
    offsets: &RecOffsets,
    no: usize,
) -> Result<Vec<u8>, DbErr> {
    let (start, len) = offsets.nth_on_page(no)?;
    let len = len.ok_or(DbErr::Corruption)?;
    let data = frame(io, page)?[rec + start..rec + start + len].to_vec();
    if !offsets.nth_extern(no) {
        return Ok(data);
    }
    // The value of an insert that isn't committed may not be stored yet.
    if data[data.len() - BTR_EXTERN_FIELD_REF_SIZE..].iter().all(|&b| b == 0) {
        return Err(DbErr::Corruption);
    }
    btr_copy_externally_stored_field(io, index, &data).await
}
