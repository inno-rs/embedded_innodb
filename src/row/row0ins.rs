//! Inserting rows (`row/row0ins.c`, driven as `ib_cursor_insert_row` /
//! `ib_execute_insert_query_graph` of `api/api0api.c` drive it).
//!
//! A row is inserted into the clustered index and then into each
//! secondary index. Unique indexes are checked for duplicates under
//! shared record locks (next-key locks in a unique secondary index,
//! because it may hold several delete-marked entries with the same key);
//! a delete-marked record with the same key is turned back into a live
//! record by an update (`row_ins_*_index_entry_by_modify`). Each index
//! entry is tried with an optimistic insert under `BTR_MODIFY_LEAF`, then
//! a pessimistic one under `BTR_MODIFY_TREE`. A clustered index record
//! too big for a page gets its longest columns stored externally.
//!
//! Foreign keys: the 1.0.6 embedded API has no way to create them, and
//! the dictionary does not expose the constraint objects to the row
//! layer; a table with foreign keys is rejected with
//! [`DbErr::Unsupported`].

use std::sync::Arc;

use crate::{
    btr::{
        btr0blob::{
            btr_store_big_rec_extern_fields, dtuple_convert_back_big_rec,
        },
        btr0btr::frame_mut,
        btr0cur::{
            BtrCur, BtrTrx, InsertResult, UpdateResult,
            btr_cur_optimistic_insert, btr_cur_optimistic_update,
            btr_cur_pessimistic_insert, btr_cur_pessimistic_update,
            btr_cur_search_to_nth_level,
        },
        btr0io::BtrIo,
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_INSERT, BTR_KEEP_SYS_FLAG, BTR_MODIFY_LEAF, BTR_MODIFY_TREE,
            BTR_SEARCH_LEAF,
        },
    },
    data::data0types::{BigRec, DATA_ROW_ID, DATA_TRX_ID, DTuple},
    innodb::innodb0types::{DbErr, UNIV_SQL_NULL},
    lock::lock0types::{LOCK_ORDINARY, LOCK_REC_NOT_GAP, LockMode},
    page::{
        page0cur::{PAGE_CUR_GE, PAGE_CUR_LE},
        page0page::{
            page_rec_get_next, page_rec_is_infimum, page_rec_is_supremum,
        },
    },
    rem::{
        rem0cmp::{cmp_dtuple_rec, cmp_dtuple_rec_with_match},
        rem0rec::rec_get_offsets,
    },
    row::{
        row0env::RowEnv,
        row0lock::set_rec_lock,
        row0row::{row_build_index_entry, row_set_sys_col},
        row0trx::{RowTrx, lock_status, trx_handle},
        row0types::{RecCopy, RowIndex, RowTable},
        row0upd::{
            row_upd_build_difference_binary,
            row_upd_build_sec_rec_difference_binary,
        },
    },
    trx::trx0trx::Trx,
};

/// `ins_node_t::state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsState {
    /// `INS_NODE_SET_IX_LOCK`.
    SetIxLock,
    /// `INS_NODE_ALLOC_ROW_ID`.
    AllocRowId,
    /// `INS_NODE_INSERT_ENTRIES`: inserting into index `index_pos`.
    InsertEntries,
}

/// `ins_node_t` (`INS_DIRECT`): the insert of rows into one table.
#[derive(Debug)]
pub struct InsNode {
    /// The table.
    pub table: Arc<RowTable>,
    /// The row to insert: all columns, by column number.
    pub row: DTuple,
    /// The step.
    pub state: InsState,
    /// The index being inserted into.
    pub index_pos: usize,
    /// The transaction that last set the table IX lock.
    pub trx_id: u64,
}

impl InsNode {
    /// `row_ins_node_create` + `row_ins_node_set_new_row`.
    pub fn new(table: Arc<RowTable>) -> Self {
        let row = table.row_template();
        InsNode {
            table,
            row,
            state: InsState::SetIxLock,
            index_pos: 0,
            trx_id: 0,
        }
    }
}

/// `row_ins_dupl_error_with_rec`: would inserting `entry` violate the
/// uniqueness of `index` because of `rec` (which the caller has locked)?
fn dupl_error_with_rec(
    index: &RowIndex,
    entry: &DTuple,
    rec: &RecCopy,
) -> bool {
    let n_unique = index.n_unique();
    let (mut mf, mut mb) = (0, 0);
    cmp_dtuple_rec_with_match(
        index.def.cmp,
        entry,
        &rec.buf,
        rec.origin,
        &rec.offsets,
        &mut mf,
        &mut mb,
    );
    if mf < n_unique {
        return false;
    }
    if !index.is_clust()
        && entry.fields[..n_unique].iter().any(|f| f.len == UNIV_SQL_NULL)
    {
        return false;
    }
    !rec.is_deleted()
}

async fn rec_at<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    page: crate::innodb::innodb0types::PageId,
    rec: usize,
) -> Result<RecCopy, DbErr> {
    let p = io.page(page.space_id, page.page_no).await?;
    RecCopy::from_buf(p, rec, &index.def)
}

/// `row_ins_duplicate_error_in_clust`.
async fn duplicate_error_in_clust<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    cur: &BtrCur,
    entry: &DTuple,
) -> Result<(), DbErr> {
    let n_unique = index.n_unique();
    if cur.low_match >= n_unique && !page_rec_is_infimum(cur.rec) {
        set_rec_lock(
            io,
            rt,
            index,
            cur.page,
            cur.rec,
            LockMode::S,
            LOCK_REC_NOT_GAP,
        )
        .await?;
        let rec = rec_at(io, index, cur.page, cur.rec).await?;
        if dupl_error_with_rec(index, entry, &rec) {
            return Err(DbErr::DuplicateKey);
        }
    }
    if cur.up_match >= n_unique {
        let next = {
            let p = io.page(cur.page.space_id, cur.page.page_no).await?;
            page_rec_get_next(p, cur.rec)?
        };
        if !page_rec_is_supremum(next) {
            set_rec_lock(
                io,
                rt,
                index,
                cur.page,
                next,
                LockMode::S,
                LOCK_REC_NOT_GAP,
            )
            .await?;
            let rec = rec_at(io, index, cur.page, next).await?;
            if dupl_error_with_rec(index, entry, &rec) {
                return Err(DbErr::DuplicateKey);
            }
        }
    }
    Ok(())
}

/// `row_ins_scan_sec_index_for_duplicate`: next-key S-locks every record
/// with the key of `entry` in the unique secondary index, and checks that
/// none of them is a live duplicate. Commits the mini-transaction.
async fn scan_sec_index_for_duplicate<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Result<(), DbErr> {
    let n_unique = index.n_unique();
    if entry.fields[..n_unique].iter().any(|f| f.len == UNIV_SQL_NULL) {
        return Ok(());
    }
    let saved = entry.n_fields_cmp;
    entry.n_fields_cmp = n_unique;
    let r = async {
        let mut pcur = BtrPcur::new(&index.def);
        pcur.open(io, &index.def, entry, PAGE_CUR_GE, BTR_SEARCH_LEAF).await?;
        loop {
            let (page, rec) = (pcur.page(), pcur.rec());
            if !page_rec_is_infimum(rec) {
                set_rec_lock(
                    io,
                    rt,
                    index,
                    page,
                    rec,
                    LockMode::S,
                    LOCK_ORDINARY,
                )
                .await?;
                if !page_rec_is_supremum(rec) {
                    let r = rec_at(io, index, page, rec).await?;
                    let cmp = cmp_dtuple_rec(
                        index.def.cmp,
                        entry,
                        &r.buf,
                        r.origin,
                        &r.offsets,
                    );
                    if cmp == 0 && dupl_error_with_rec(index, entry, &r) {
                        return Err(DbErr::DuplicateKey);
                    }
                    if cmp < 0 {
                        return Ok(());
                    }
                }
            }
            if !pcur.move_to_next(io).await? {
                return Ok(());
            }
        }
    }
    .await;
    io.commit().await?;
    entry.n_fields_cmp = saved;
    r
}

/// `row_ins_index_entry_low` under `mode`. `Ok(false)` is `DB_FAIL`:
/// retry with `BTR_MODIFY_TREE`.
async fn index_entry_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
    mode: usize,
) -> Result<bool, DbErr> {
    let mut big: Option<BigRec> = None;
    let mut modify = false;
    let r =
        index_entry_low_mtr(io, rt, index, entry, mode, &mut big, &mut modify)
            .await;
    io.commit().await?;
    let ok = r?;
    if let Some(big) = big {
        let def = &index.def;
        let mut cur = BtrCur::for_index(def);
        let r = async {
            btr_cur_search_to_nth_level(
                io,
                def,
                0,
                entry,
                PAGE_CUR_LE,
                BTR_MODIFY_TREE,
                &mut cur,
            )
            .await?;
            let offsets = {
                let p = io.page(cur.page.space_id, cur.page.page_no).await?;
                rec_get_offsets(p, cur.rec, def, usize::MAX)?
            };
            btr_store_big_rec_extern_fields(
                io, def, cur.page, cur.rec, &offsets, &big,
            )
            .await
        }
        .await;
        io.commit().await?;
        r?;
        if !modify {
            dtuple_convert_back_big_rec(entry, big);
        }
    }
    Ok(ok)
}

#[allow(clippy::too_many_arguments)]
async fn index_entry_low_mtr<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
    mode: usize,
    big: &mut Option<BigRec>,
    modify: &mut bool,
) -> Result<bool, DbErr> {
    let def = &index.def;
    let mut cur = BtrCur::for_index(def);
    cur.thr_trx_id = Some(rt.trx_id());
    btr_cur_search_to_nth_level(
        io,
        def,
        0,
        entry,
        PAGE_CUR_LE,
        mode | BTR_INSERT,
        &mut cur,
    )
    .await?;
    if cur.flag == crate::btr::btr0types::BtrCurFlag::InsertToIbuf {
        // Buffered in the insert buffer: merged when the leaf is read.
        return Ok(true);
    }
    let n_unique = index.n_unique();
    if index.is_unique()
        && (cur.up_match >= n_unique || cur.low_match >= n_unique)
    {
        if index.is_clust() {
            duplicate_error_in_clust(io, rt, index, &cur, entry).await?;
        } else {
            io.commit().await?;
            scan_sec_index_for_duplicate(io, rt, index, entry).await?;
            btr_cur_search_to_nth_level(
                io,
                def,
                0,
                entry,
                PAGE_CUR_LE,
                mode | BTR_INSERT,
                &mut cur,
            )
            .await?;
        }
    }
    // row_ins_must_modify
    *modify = cur.low_match >= index.n_unique_in_tree()
        && !page_rec_is_infimum(cur.rec);
    let trx_id = rt.trx_id();
    let n_ext = entry.fields.iter().filter(|f| f.ext).count();
    let mut thr: Option<&mut dyn BtrTrx> = Some(rt);
    if *modify {
        let rec = rec_at(io, index, cur.page, cur.rec).await?;
        let (flags, upd) = if index.is_clust() {
            let pos = def
                .fields
                .iter()
                .position(|f| {
                    f.mtype as usize == crate::data::data0types::DATA_SYS
                        && f.prtype as usize
                            & crate::data::data0types::DATA_CLIENT_TYPE_MASK
                            == DATA_TRX_ID
                })
                .ok_or(DbErr::Corruption)?;
            (0, row_upd_build_difference_binary(pos, entry, &rec))
        } else {
            (
                BTR_KEEP_SYS_FLAG,
                row_upd_build_sec_rec_difference_binary(entry, &rec),
            )
        };
        if mode == BTR_MODIFY_LEAF {
            let r = btr_cur_optimistic_update(
                io, flags, &mut cur, def, &upd, 0, &mut thr,
            )
            .await?;
            return Ok(r == UpdateResult::Success);
        }
        btr_cur_pessimistic_update(
            io, flags, &mut cur, def, &upd, 0, &mut thr, big,
        )
        .await?;
        return Ok(true);
    }
    let rec = if mode == BTR_MODIFY_LEAF {
        match btr_cur_optimistic_insert(
            io, 0, &mut cur, def, entry, n_ext, &mut thr, big,
        )
        .await?
        {
            InsertResult::Inserted(rec) => rec,
            InsertResult::Fail => return Ok(false),
        }
    } else {
        btr_cur_pessimistic_insert(
            io, 0, &mut cur, def, entry, n_ext, &mut thr, big,
        )
        .await?
    };
    let _ = rec;
    if !index.is_clust() {
        // lock_rec_insert_check_and_lock updates PAGE_MAX_TRX_ID of a
        // secondary index leaf on a granted insert.
        frame_mut(io, cur.page).await?.redo(|p, r| {
            crate::page::page0page::page_update_max_trx_id_logged(p, trx_id, r)
        });
    }
    Ok(true)
}

/// `row_ins_index_entry`: optimistic, then pessimistic.
pub async fn row_ins_index_entry<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Result<(), DbErr> {
    if index_entry_low(io, rt, index, entry, BTR_MODIFY_LEAF).await? {
        return Ok(());
    }
    if index_entry_low(io, rt, index, entry, BTR_MODIFY_TREE).await? {
        Ok(())
    } else {
        Err(DbErr::Corruption)
    }
}

/// `row_ins_step` (one attempt): sets the table IX lock, allocates the
/// row id and inserts the index entries from `node.index_pos` on.
pub async fn row_ins_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut InsNode,
) -> (Result<(), DbErr>, Option<crate::lock::lock0lock::LockWait>) {
    let table = node.table.clone();
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), &table);
    let r = async {
        trx.start_if_not_started().await?;
        row_set_sys_col(&table, &mut node.row, DATA_TRX_ID, trx.id());
        if node.state == InsState::SetIxLock {
            if node.trx_id != trx.id() {
                let st = env.sys.lock_sys().lock_table(
                    0,
                    &trx_handle(trx),
                    table.id(),
                    LockMode::IX,
                )?;
                lock_status(st, &mut rt.wait)?;
                node.trx_id = trx.id();
            }
            node.state = InsState::AllocRowId;
        }
        if node.state == InsState::AllocRowId {
            if !table.clust().is_unique() {
                let id = env.row_ids.next()?;
                row_set_sys_col(&table, &mut node.row, DATA_ROW_ID, id);
            }
            node.index_pos = 0;
            node.state = InsState::InsertEntries;
        }
        while node.index_pos < table.indexes.len() {
            let index = &table.indexes[node.index_pos];
            let mut entry = row_build_index_entry(&node.row, None, index)
                .ok_or(DbErr::Corruption)?;
            row_ins_index_entry(io, &mut rt, index, &mut entry).await?;
            node.index_pos += 1;
        }
        node.state = InsState::AllocRowId;
        Ok(())
    }
    .await;
    let r = r.and(io.commit().await);
    (r, rt.wait.take())
}

/// `ib_cursor_insert_row` after the tuple copy: inserts `node.row` as one
/// statement, retrying after lock waits; on an error the statement (or,
/// for a deadlock, the transaction) is rolled back as by
/// `ib_handle_errors`.
pub async fn row_insert_for_client(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut InsNode,
) -> Result<(), DbErr> {
    if node.table.has_foreign_keys() {
        // INTERIM(dict-fk): row_ins_check_foreign_constraints.
        return Err(DbErr::Unsupported);
    }
    trx.start_if_not_started().await?;
    let savept = trx.savept_take();
    node.state = InsState::SetIxLock;
    loop {
        let (r, wait) = {
            let mut io = env.io.mtr().await?;
            row_ins_step(&mut io, env, trx, node).await
        };
        match r {
            Ok(()) => return Ok(()),
            Err(DbErr::LockWait) => {
                if let Err(e) = RowEnv::wait_lock(wait).await {
                    return Err(env.handle_error(trx, e, Some(savept)).await);
                }
            }
            Err(e) => {
                return Err(env.handle_error(trx, e, Some(savept)).await);
            }
        }
    }
}
