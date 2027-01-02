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
//! Foreign keys (`row_ins_check_foreign_constraint`): before an entry of
//! the foreign index of a constraint is inserted, the referenced index
//! must hold a matching row ([`DbErr::NoReferencedRow`] otherwise); when
//! an update or delete removes a referenced value (see `row0updn`), the
//! child rows block it ([`DbErr::RowIsReferenced`]) or get the `ON
//! DELETE` / `ON UPDATE` action (`CASCADE`, `SET NULL`) through a
//! cascaded update node, to a depth of 15. The checks set shared locks on
//! the records found (or the gap where a referenced row is missing) and
//! wait for locks themselves; they take the constraints from the
//! dictionary of the environment ([`RowEnv::dict`]).

use std::{future::Future, ops::Deref, sync::Arc};

#[cfg(any(test, feature = "test-hooks"))]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(test)]
use crate::tests::test0stop::stop_after_step;
use crate::{
    btr::{
        btr0blink::{UnfinishedSplit, btr_blink_finish_all},
        btr0blob::{BigStored, btr_store_next_page},
        btr0btr::frame_mut,
        btr0cur::{
            BtrCur, BtrTrx, InsertResult, LastLeaf, UpdateResult,
            btr_cur_has_room, btr_cur_optimistic_insert,
            btr_cur_optimistic_update, btr_cur_pessimistic_insert,
            btr_cur_pessimistic_update, btr_cur_sizes_without_ext,
            btr_cur_try_last_leaf, btr_cur_try_search,
        },
        btr0io::BtrIo,
        btr0pcur::BtrPcur,
        btr0types::{
            BTR_INSERT, BTR_KEEP_SYS_FLAG, BTR_MODIFY_LEAF, BTR_MODIFY_SPLIT,
            BTR_MODIFY_TREE, BTR_SEARCH_LEAF, BtrCurFlag,
        },
        btr0upd::row_upd_index_entry_sys_field,
    },
    data::data0types::{
        BigRec, DATA_ROLL_PTR, DATA_ROW_ID, DATA_TRX_ID, DTuple,
    },
    dict::{
        dict0dict::dict_foreign_find_index,
        dict0mem::{
            DICT_FOREIGN_ON_DELETE_CASCADE, DICT_FOREIGN_ON_DELETE_SET_NULL,
            DICT_FOREIGN_ON_UPDATE_CASCADE, DICT_FOREIGN_ON_UPDATE_SET_NULL,
            DictForeign, DictTable, TableShared, page_free_space_of_empty,
        },
        dict0rec::DATA_CLIENT_BINARY_CHARSET_COLL,
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageId, TrxId, UNIV_SQL_NULL},
    lock::lock0types::{LOCK_GAP, LOCK_ORDINARY, LOCK_REC_NOT_GAP, LockMode},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{
        mtr0env::{PageEnv, Waits},
        mtr0mtr::{Mtr, MtrLogSink},
        mtr0stop::Stop,
    },
    page::{
        page0cur::{PAGE_CUR_GE, PAGE_CUR_LE, page_cur_tuple_insert_sized},
        page0key::page_rec_get_offsets,
        page0page::{
            page_rec_get_heap_no, page_rec_get_next, page_rec_is_infimum,
            page_rec_is_supremum,
        },
    },
    rem::{
        rem0cmp::{
            cmp_dtuple_rec, cmp_dtuple_rec_with_match, dtype_get_charset_coll,
        },
        rem0rec::{
            REC_N_OLD_EXTRA_BYTES, REC_NODE_PTR_SIZE,
            rec_get_converted_size_comp_prefix,
        },
        rem0types::PREFIX_MAX_NODE_PTR_SIZE,
    },
    row::{
        row0env::{RowDict, RowEnv},
        row0ext::BtrExtern,
        row0key::SearchKey,
        row0lock::try_set_rec_lock,
        row0row::{
            dtype_get_at_most_n_mbchars, entry_ref_undo_fields,
            row_build_index_entry, row_build_row_ref, row_get_rec_trx_id,
            row_set_index_entry_of, row_set_sys_col, try_row_build,
            try_search_index_entry,
        },
        row0sel::{sel_restore_position, wait_for},
        row0trx::{ExtPrefixes, RowTrx, lock_status, trx_handle},
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, dfield_bytes, null_field,
        },
        row0upd::{
            Upd, UpdField, dfield_datas_are_binary_equal,
            row_upd_build_difference_binary,
            row_upd_build_sec_rec_difference_binary,
        },
        row0updn::UpdNode,
    },
    trx::{trx0trx::Trx, trx0types::TrxSavept},
    ut::ut0probe::probe,
};
#[cfg(all(test, innodb_shuttle))]
use crate::{row::row0shuttle_tests, tests::test0shuttle::bug_is_planted};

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

/// What is still to be done for one index entry of a statement. It moves on
/// directly after each commit, before the statement can stop for anything. So
/// whatever it stops for, it goes on here, and does nothing twice.
#[derive(Debug)]
pub enum EntryStep {
    /// An update or a delete: the old entry has to be changed or
    /// delete-marked.
    Old,
    /// The old entry, which is this record, is delete-marked. The foreign keys
    /// that reference it are still to be checked.
    References(RecCopy),
    /// The foreign keys of the new entry are to be checked.
    New,
    /// The new entry is to be inserted.
    Insert,
    /// The row is in the clustered index, but of these long values only what
    /// [`BigStored`] says.
    Store(BigRec, BigStored),
    /// Nothing.
    Done,
}

impl EntryStep {
    /// What is left after the row has got its entry in the clustered index.
    pub(crate) fn after_change(big: Option<BigRec>) -> Self {
        match big {
            Some(big) => EntryStep::Store(big, BigStored::new()),
            None => EntryStep::Done,
        }
    }
}

#[cfg(test)]
impl EntryStep {
    /// The mistakes that a statement can make when it goes on. `first` is the
    /// first step of its entries.
    pub(crate) fn plant_mistake(&mut self, first: EntryStep) {
        if is_planted(Plant::EntryBeginsAgain) {
            *self = first;
        } else if is_planted(Plant::LongValuesForgotten)
            && matches!(self, EntryStep::Store(..))
        {
            *self = EntryStep::Done;
        }
    }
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
    /// How far its entry is.
    pub step: EntryStep,
    /// The transaction that last set the table IX lock.
    pub trx_id: u64,
    /// The row id, if the caller has got one. Otherwise it comes from
    /// [`RowEnv::row_ids`].
    pub row_id: Option<u64>,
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
            step: EntryStep::New,
            trx_id: 0,
            row_id: None,
        }
    }

    /// The node of a statement of `trx_id` that has inserted `row` into the
    /// indexes before `index_pos` ([`row_try_insert`]).
    pub(crate) fn rest(
        table: Arc<RowTable>,
        row: DTuple,
        index_pos: usize,
        trx_id: u64,
    ) -> Self {
        InsNode {
            table,
            row,
            state: InsState::InsertEntries,
            index_pos,
            step: EntryStep::New,
            trx_id,
            row_id: None,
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
        && (0..n_unique).any(|i| index.is_null(i, &entry.fields[i]))
    {
        return false;
    }
    !rec.is_deleted()
}

/// The record `rec` of `page`, which is latched.
fn rec_at<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
    page: PageId,
    rec: usize,
) -> Result<RecCopy, DbErr> {
    RecCopy::from_buf(io.held(page)?, rec, &index.def)
}

/// `row_ins_duplicate_error_in_clust`.
fn duplicate_error_in_clust<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    cur: &BtrCur,
    entry: &DTuple,
) -> Result<(), Stop> {
    let n_unique = index.n_unique();
    let page = cur.page;
    let next = page_rec_get_next(io.held(page)?, cur.rec)?;
    let mut recs = Vec::with_capacity(2);
    if cur.low_match >= n_unique && !page_rec_is_infimum(cur.rec) {
        recs.push(cur.rec);
    }
    if cur.up_match >= n_unique && !page_rec_is_supremum(next) {
        recs.push(next);
    }
    for rec in recs {
        let (mode, gap_mode) = (LockMode::S, LOCK_REC_NOT_GAP);
        try_set_rec_lock(io, rt, index, page, rec, mode, gap_mode)?;
        let rec = rec_at(io, index, page, rec)?;
        if dupl_error_with_rec(index, entry, &rec) {
            return Err(DbErr::DuplicateKey.into());
        }
    }
    Ok(())
}

/// `row_ins_scan_sec_index_for_duplicate`: next-key S-locks every record
/// with the key of `entry` in the unique secondary index, and checks that
/// none of them is a live duplicate.
///
/// If it has to wait, it begins again. The locks stay, and there is hardly
/// ever more than one page of such records.
async fn scan_sec_index_for_duplicate(
    env: &PageEnv,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Result<(), DbErr> {
    let n_unique = index.n_unique();
    if (0..n_unique).any(|i| index.is_null(i, &entry.fields[i])) {
        return Ok(());
    }
    let saved = std::mem::replace(&mut entry.n_fields_cmp, n_unique);
    let r = env.read_step(|io| scan_for_duplicate(io, rt, index, entry)).await;
    entry.n_fields_cmp = saved;
    r
}

fn scan_for_duplicate<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &DTuple,
) -> Result<(), Stop> {
    let def = &index.def;
    let mut pcur = BtrPcur::new(def);
    pcur.try_open(io, def, entry, PAGE_CUR_GE, BTR_SEARCH_LEAF)?;
    loop {
        let (page, rec) = (pcur.page(), pcur.rec());
        if !page_rec_is_infimum(rec) {
            let (mode, gap_mode) = (LockMode::S, LOCK_ORDINARY);
            try_set_rec_lock(io, rt, index, page, rec, mode, gap_mode)?;
            if !page_rec_is_supremum(rec) {
                let r = rec_at(io, index, page, rec)?;
                let cmp = cmp_dtuple_rec(entry, &r.buf, r.origin, &r.offsets);
                if cmp == 0 && dupl_error_with_rec(index, entry, &r) {
                    return Err(DbErr::DuplicateKey.into());
                }
                if cmp < 0 {
                    return Ok(());
                }
            }
        }
        if !pcur.try_move_to_next(io)? {
            return Ok(());
        }
    }
}

/// What [`index_entry_step`] has done.
enum Low {
    /// The entry is in the index. The split is still to be finished.
    Done(Option<UnfinishedSplit>),
    /// `DB_FAIL`: retry with the next mode.
    Fail,
    /// There are entries with the key in a unique secondary index, which are
    /// still to be looked at.
    Duplicates,
}

/// `row_ins_index_entry_low` under `mode`, without the long values. If it is
/// `DB_FAIL`, `step` stays: retry with the next mode. `is_checked`: a unique
/// secondary index has no duplicate, and the locks keep it so.
async fn index_entry_low(
    env: &PageEnv,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
    mode: usize,
    is_checked: &mut bool,
    step: &mut EntryStep,
) -> Result<(), DbErr> {
    loop {
        let mut big: Option<BigRec> = None;
        let checked = *is_checked;
        let low = env.step(|io| {
            index_entry_step(io, rt, index, entry, mode, checked, &mut big)
        });
        match low.await? {
            Low::Done(split) => {
                *step = EntryStep::after_change(big);
                // In both modes: the search may have met a split that was left
                // behind.
                if let Some(split) = split {
                    Box::pin(finish_split(env, index, split)).await?;
                }
                return Ok(());
            }
            Low::Fail => return Ok(()),
            Low::Duplicates => {
                Box::pin(scan_sec_index_for_duplicate(env, rt, index, entry))
                    .await?;
                probe!(NoDuplicateFound { trx: rt.trx.id() });
                *is_checked = true;
            }
        }
    }
}

/// Gives the page that `split` has made its node pointer. If this is dropped,
/// or the database crashes before, somebody else does it who meets the split.
async fn finish_split(
    env: &PageEnv,
    index: &RowIndex,
    split: UnfinishedSplit,
) -> Result<(), DbErr> {
    let mut io = env.mtr().await?;
    let r = btr_blink_finish_all(&mut io, &index.def, split).await;
    io.commit_after(&r).await?;
    r
}

/// Stores the long values of the row of the clustered index on which `pcur` has
/// its stored position, if `step` still has some. Each page is a
/// mini-transaction of its own.
pub(crate) async fn store_long_values(
    env: &PageEnv,
    index: &RowIndex,
    pcur: &mut BtrPcur,
    step: &mut EntryStep,
) -> Result<(), DbErr> {
    if !matches!(step, EntryStep::Store(..)) {
        return Ok(());
    }
    // The tests with Shuttle wait for others who see the row now.
    #[cfg(all(test, innodb_shuttle))]
    crate::tests::test0shuttle_disk::pause(100).await;
    let def = &index.def;
    while let EntryStep::Store(big, at) = step {
        let r = env.step(|io| {
            // The row can have moved since the last page.
            if pcur.try_restore_position(io, def, BTR_MODIFY_LEAF)?.is_some() {
                return Err(DbErr::Corruption.into());
            }
            let (page, rec) = (pcur.page(), pcur.rec());
            pcur.detach();
            let offsets =
                page_rec_get_offsets(io.held(page)?, rec, def, usize::MAX)?;
            btr_store_next_page(io, def, page, rec, &offsets, big, at)
        });
        if r.await? {
            *step = EntryStep::Done;
        }
        probe!(step);
        #[cfg(test)]
        stop_after_step()?;
        // A value can have many pages, all of them in the pool.
        tokio::task::coop::consume_budget().await;
    }
    Ok(())
}

/// Where the row of `entry` is in the clustered index.
async fn position_on_entry(
    env: &PageEnv,
    index: &RowIndex,
    entry: &DTuple,
) -> Result<BtrPcur, DbErr> {
    let def = &index.def;
    let r = env.read_step(|io| {
        let (mode, mut pcur) = (BTR_SEARCH_LEAF, BtrPcur::new(def));
        if !try_search_index_entry(io, def, entry, mode, &mut pcur)? {
            return Err(DbErr::Corruption.into());
        }
        pcur.store_position(io, def)?;
        Ok(pcur)
    });
    r.await
}

/// The mini-transaction of [`index_entry_low`], with the undo record. The
/// insert buffer can take the entry of a secondary index.
///
/// With [`RowTrx::only_now`], it is [`Low::Fail`] if it meets a split that is
/// still to be finished, because that can have to wait.
#[allow(clippy::too_many_arguments)]
fn index_entry_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
    mode: usize,
    is_checked: bool,
    big: &mut Option<BigRec>,
) -> Result<Low, Stop> {
    let def = &index.def;
    let mut cur = BtrCur::for_index(def);
    cur.thr_trx_id = Some(TrxId(rt.trx.id()));
    let buffers = mode == BTR_MODIFY_LEAF && !index.is_clust();
    let latch_mode = if buffers { mode | BTR_INSERT } else { mode };
    btr_cur_try_search(io, def, entry, PAGE_CUR_LE, latch_mode, &mut cur)?;
    if cur.flag == BtrCurFlag::InsertToIbuf {
        return Ok(Low::Done(None));
    }
    let n_unique = index.n_unique();
    if index.is_unique()
        && !is_checked
        && (cur.up_match >= n_unique || cur.low_match >= n_unique)
    {
        if !index.is_clust() {
            return Ok(Low::Duplicates);
        }
        duplicate_error_in_clust(io, rt, index, &cur, entry)?;
    }
    // row_ins_must_modify
    let modify = cur.low_match >= index.n_unique_in_tree()
        && !page_rec_is_infimum(cur.rec);
    let trx_id = BtrTrx::<IO>::trx_id(rt);
    if modify && mode == BTR_MODIFY_SPLIT {
        // An update can also merge pages.
        return Ok(Low::Fail);
    }
    if rt.only_now && cur.split.is_some() {
        return Ok(Low::Fail);
    }
    if modify {
        let rec = rec_at(io, index, cur.page, cur.rec)?;
        // The undo log record needs the beginnings of indexed columns only
        // if this transaction deleted the row. The off-page columns of
        // another one may be gone.
        if index.is_clust() && row_get_rec_trx_id(rt.table, &rec)? == trx_id.0
        {
            let mut x = BtrExtern { io: &mut *io, index: def };
            let (row, ext) = try_row_build(rt.table, &rec, Some(&mut x))?;
            rt.ext = ExtPrefixes::of_row(&row, ext.as_ref());
        }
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
        let thr: &mut Option<&mut dyn BtrTrx<_>> = &mut Some(rt);
        if mode == BTR_MODIFY_LEAF {
            let r = btr_cur_optimistic_update(
                io, flags, &mut cur, def, &upd, 0, thr,
            )?;
            return Ok(match r {
                UpdateResult::Success => Low::Done(None),
                _ => Low::Fail,
            });
        }
        btr_cur_pessimistic_update(
            io, flags, &mut cur, def, &upd, 0, thr, big,
        )?;
        return Ok(Low::Done(None));
    }
    let n_ext = entry.fields.iter().filter(|f| f.ext).count();
    let thr: &mut Option<&mut dyn BtrTrx<_>> = &mut Some(rt);
    if mode == BTR_MODIFY_LEAF {
        let r = btr_cur_optimistic_insert(
            io, 0, &mut cur, def, entry, n_ext, thr, big,
        )?;
        if matches!(r, InsertResult::Fail) {
            return Ok(Low::Fail);
        }
    } else {
        btr_cur_pessimistic_insert(
            io, 0, &mut cur, def, entry, n_ext, thr, big,
        )?;
    }
    if !index.is_clust() {
        // lock_rec_insert_check_and_lock updates PAGE_MAX_TRX_ID of a
        // secondary index leaf on a granted insert.
        #[cfg(all(test, innodb_shuttle))]
        let trx_id = match bug_is_planted(row0shuttle_tests::OLD_MAX_TRX_ID) {
            true => crate::innodb::innodb0types::TrxId(0),
            false => trx_id,
        };
        frame_mut(io, cur.page)?.redo_zip(|p, z, r| {
            crate::page::page0page::page_update_max_trx_id_zip(p, z, trx_id, r)
        });
    }
    Ok(Low::Done(cur.split.take()))
}

/// Two node pointers must fit on a page. `dict_index_too_big_for_tree`
/// ensures it for the column values, but escaping can make an encoding
/// longer than its value. (`btr_cur_optimistic_insert` checks compressed
/// pages.) In an index with `DICT_PREFIX_PAGES`, a node pointer has at most
/// [`PREFIX_MAX_NODE_PTR_SIZE`] bytes.
fn check_key_size(index: &RowIndex, entry: &DTuple) -> Result<(), DbErr> {
    if !index.def.is_normalized() {
        return Ok(());
    }
    let key = &entry.fields[..index.n_unique_in_tree()];
    if index.def.has_prefix_pages() {
        let (size, _) = rec_get_converted_size_comp_prefix(&index.def, key)?;
        if size + REC_NODE_PTR_SIZE > PREFIX_MAX_NODE_PTR_SIZE {
            return Err(DbErr::TooBigRecord);
        }
        return Ok(());
    }
    // At most 2 bytes for each length.
    let size = REC_N_OLD_EXTRA_BYTES
        + REC_NODE_PTR_SIZE
        + key.iter().map(|f| f.len + 2).sum::<usize>();
    if size >= page_free_space_of_empty(index.def.comp) / 2 {
        return Err(DbErr::TooBigRecord);
    }
    Ok(())
}

/// `row_ins_index_entry`: the foreign key constraints of the index (with
/// `fk`), then an optimistic and a pessimistic insert. In the prefix format,
/// a full page is split without the exclusive index latch ([`RowIndex::in_steps`]).
/// It goes on from `step`, which is [`EntryStep::New`] at first.
pub async fn row_ins_index_entry(
    env: &PageEnv,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
    fk: Option<&FkCtx<'_>>,
    step: &mut EntryStep,
) -> Result<(), DbErr> {
    if matches!(step, EntryStep::New) {
        check_key_size(index, entry)?;
        if let Some(ctx) = fk {
            row_ins_check_foreign_constraints(ctx, rt.table, index, entry)
                .await?;
        }
        *step = EntryStep::Insert;
        #[cfg(test)]
        stop_after_step()?;
    }
    if matches!(step, EntryStep::Insert) {
        let modes = [
            (BTR_MODIFY_LEAF, true),
            (BTR_MODIFY_SPLIT, index.in_steps(rt.page_split)),
            (BTR_MODIFY_TREE, true),
        ];
        let mut is_checked = false;
        for (mode, _) in modes.into_iter().filter(|&(_, use_it)| use_it) {
            let checked = &mut is_checked;
            index_entry_low(env, rt, index, entry, mode, checked, step)
                .await?;
            if !matches!(step, EntryStep::Insert) {
                break;
            }
        }
        probe!(step);
        #[cfg(test)]
        stop_after_step()?;
    }
    if matches!(step, EntryStep::Store(..)) {
        Box::pin(async {
            let mut pcur = position_on_entry(env, index, entry).await?;
            store_long_values(env, index, &mut pcur, step).await
        })
        .await?;
    }
    match step {
        EntryStep::Done => Ok(()),
        _ => Err(DbErr::Corruption),
    }
}

/// `row_ins_step` (one attempt): sets the table IX lock, allocates the
/// row id and inserts the index entries from `node.index_pos` on.
pub async fn row_ins_step(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut InsNode,
) -> (Result<(), DbErr>, Option<crate::lock::lock0lock::LockWait>) {
    let mut wait = None;
    let locked = async {
        trx.start_if_not_started().await?;
        if node.state == InsState::SetIxLock {
            if node.trx_id != trx.id() {
                env.lock_table_ix(trx, &mut node.table, &mut wait)?;
                node.trx_id = trx.id();
            }
            node.state = InsState::AllocRowId;
        }
        Ok(())
    }
    .await;
    if locked.is_err() {
        return (locked, wait);
    }
    #[cfg(test)]
    node.step.plant_mistake(EntryStep::New);
    let table = node.table.clone();
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), &table);
    rt.page_split = env.page_split;
    let r = async {
        row_set_sys_col(&table, &mut node.row, DATA_TRX_ID, trx.id());
        // row_ins_alloc_sys_fields: DB_ROLL_PTR has its 7 bytes from the
        // start (the undo log fills them in), so the size the B-tree
        // checks before the insert is the size of the record it inserts.
        row_set_sys_col(&table, &mut node.row, DATA_ROLL_PTR, 0);
        if node.state == InsState::AllocRowId {
            if !table.clust().is_unique() {
                let id = match node.row_id.take() {
                    Some(id) => id,
                    None => env.row_ids.next()?,
                };
                row_set_sys_col(&table, &mut node.row, DATA_ROW_ID, id);
            }
            node.index_pos = 0;
            node.step = EntryStep::New;
            node.state = InsState::InsertEntries;
        }
        while node.index_pos < table.indexes.len() {
            let index = &table.indexes[node.index_pos];
            if index.is_dropped() {
                node.index_pos += 1;
                node.step = EntryStep::New;
                continue;
            }
            probe!(NextIndex { pos: node.index_pos });
            probe!(step);
            let mut entry = row_build_index_entry(&node.row, None, index)
                .ok_or(DbErr::Corruption)?;
            let ctx = FkCtx { env, trx, node: None };
            row_ins_index_entry(
                &env.io,
                &mut rt,
                index,
                &mut entry,
                Some(&ctx),
                &mut node.step,
            )
            .await?;
            node.index_pos += 1;
            node.step = EntryStep::New;
        }
        node.state = InsState::AllocRowId;
        Ok(())
    }
    .await;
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
    trx.start_if_not_started().await?;
    let savept = trx.savept_take();
    node.state = InsState::SetIxLock;
    row_insert_from(env, trx, node, savept).await
}

/// [`row_insert_for_client`] from where `node` is. `savept` is from before the
/// statement.
pub(crate) async fn row_insert_from(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut InsNode,
    savept: TrxSavept,
) -> Result<(), DbErr> {
    loop {
        let (r, wait) = row_ins_step(env, trx, node).await;
        match r {
            Ok(()) => return Ok(()),
            Err(DbErr::LockWait) => {
                probe!(step);
                if let Err(e) = env.suspend(trx, wait).await {
                    return Err(env.handle_error(trx, e, Some(savept)).await);
                }
                #[cfg(all(test, innodb_shuttle))]
                if bug_is_planted(row0shuttle_tests::INDEX_SKIPPED)
                    && node.index_pos > 0
                {
                    node.index_pos += 1;
                    node.step = EntryStep::New;
                }
            }
            Err(e) => {
                return Err(env.handle_error(trx, e, Some(savept)).await);
            }
        }
    }
}

/// A change of a row that isn't in all indexes yet.
pub(crate) struct Rest {
    /// The first index that is still to be changed.
    pub(crate) index_pos: usize,
    /// From before the statement.
    pub(crate) savept: TrxSavept,
}

/// [`row_insert_for_client`] into `table`, if that takes no waiting and no
/// read. `value` returns the value of each column (for a system column, any
/// one), or `None` if the row can't be inserted this way. `None`: it has to wait, or it is one of the rarer cases. Then
/// no page has changed, and the caller goes the ordinary way. The transaction
/// may have got its id and the IX lock, which that needs, too. The entries
/// are made in `entries`, which has those of the last row or none. After an
/// error, the caller has to roll back to the savepoint
/// ([`RowEnv::handle_error`]).
///
/// First this decides, and may return `None`. Then it changes pages, and
/// never waits. If another index than the clustered one would have to wait,
/// the row is in the indexes before it, and the caller has to go on with the
/// [`Rest`], before anybody else can use the transaction. The caller has the
/// turn of `trx`. The design is in `docs/design/insert-without-waiting.md`.
pub(crate) fn row_try_insert<V: Deref<Target = [u8]>>(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    value: impl Fn(usize) -> Option<Option<V>>,
    entries: &mut Vec<DTuple>,
    last: &mut Option<LastLeaf>,
) -> Option<Result<Option<Rest>, (DbErr, TrxSavept)>> {
    let index = table.clust();
    let def = &index.def;
    // The check for duplicates in another index can have to wait.
    if table.indexes[1..].iter().any(|i| i.is_unique())
        || !index.is_unique()
        || index.is_dropped()
        || table.dict.zip_size() != 0
        || table.has_foreign_keys()
        || env.sys.dml_needed_delay() != 0
    {
        return None;
    }
    let stack = env.io.pool_stack()?;
    if entries.is_empty() {
        entries.push(index.entry_template());
    }
    let entry = &mut entries[0];
    row_set_index_entry_of(index, entry, |i| Some((value(i)?, false)))?;
    row_upd_index_entry_sys_field(entry, def, DATA_TRX_ID, trx.id());
    row_upd_index_entry_sys_field(entry, def, DATA_ROLL_PTR, 0);
    // The ordinary way refuses a key that is too long.
    check_key_size(index, entry).ok()?;
    // They stay the same when the system columns get other values.
    let sizes = btr_cur_sizes_without_ext(def, entry).ok()??;
    let n_unique = index.n_unique();
    // It is given back at the end.
    let log_room = stack.log.try_log_room(LOG_ROOM_PER_TASK)?;
    // The first change of a transaction. It has passed all checks, because an
    // id stays also after `None`, as the lock does.
    if trx.get_undo_no() == 0 {
        if !trx.try_get_id() {
            return None;
        }
        let trx_id = trx.id();
        row_upd_index_entry_sys_field(entry, def, DATA_TRX_ID, trx_id);
        let locks = env.sys.lock_sys();
        if !locks.try_lock_table(&trx_handle(trx), table.id(), LockMode::IX) {
            return None;
        }
    }

    #[cfg(all(test, innodb_shuttle))]
    let early = row0shuttle_tests::looks_early(env, trx, table, entry);
    let mut mtr = Mtr::with_env(&stack.pool, &stack.log, &stack.env);
    let mut cur = BtrCur::for_index(def);
    let leaf = btr_cur_try_last_leaf(&mut mtr, def, entry, *last, &mut cur);
    let leaf = match leaf.ok()? {
        Some(leaf) => leaf,
        None => {
            let (mode, latch) = (PAGE_CUR_LE, BTR_MODIFY_LEAF);
            btr_cur_try_search(&mut mtr, def, entry, mode, latch, &mut cur)
                .ok()?;
            mtr.slot_of(cur.page)?
        }
    };
    // The ordinary way finishes a split that it meets.
    if cur.split.is_some() {
        return None;
    }
    // The search ends behind a record with the same key.
    if cur.low_match >= n_unique {
        return None;
    }
    let p = mtr.bytes(leaf);
    if !btr_cur_has_room(p, def, cur.rec, sizes.size).ok()? {
        return None;
    }
    let next = page_rec_get_next(p, cur.rec).ok()?;
    let next_heap_no = page_rec_get_heap_no(p, next);
    // Locks on this page can't change as long as it is latched. With the IX
    // lock, the definition of the table can't change either.
    let (id, trx_id) = (table.id(), trx.trx_get_id());
    let locks = env.sys.lock_sys();
    let may_insert = locks.may_insert(trx_id, id, cur.page, next_heap_no);
    #[cfg(all(test, innodb_shuttle))]
    let may_insert = early.unwrap_or(may_insert);
    if !may_insert {
        return None;
    }
    if !env.is_current(table) {
        return None;
    }
    let savept = trx.savept_take();
    let undo = {
        let key: Vec<_> = entry_ref_undo_fields(entry, n_unique).collect();
        trx.undo_insert(&mut mtr, id, &key)?
    };

    // From here on there is no `None` any more.
    let change = || {
        let roll_ptr = undo.inspect_err(|e| mtr.stop_if_changed(e))?;
        #[cfg(any(test, feature = "test-hooks"))]
        if is_planted(Plant::ChangeFailsAfterUndo) {
            return Err(DbErr::Corruption);
        }
        #[cfg(test)]
        assert!(!is_planted(Plant::ChangePanicsAfterUndo));
        row_upd_index_entry_sys_field(
            entry,
            def,
            DATA_ROLL_PTR,
            roll_ptr.to_u64(),
        );
        // The table isn't compressed.
        let ins = mtr.page_mut(leaf).insert_zip(|p, _, r| {
            let (rec, sizes) = (cur.rec, Some(sizes));
            page_cur_tuple_insert_sized(p, rec, def, entry, 0, sizes, r)
        });
        let ins = ins?;
        debug_assert!(ins.is_some(), "btr_cur_has_room was wrong");
        ins.map(|_| ()).ok_or(DbErr::Corruption)
    };
    let r = change();
    match &r {
        Ok(()) => LastLeaf::note(last, &mtr, leaf),
        Err(e) if mtr.has_changed(leaf) => mtr.stop_if_changed(e),
        Err(_) => {}
    }
    // After an error, the undo record is there
    // without its row, and the rollback doesn't find one.
    let committed = mtr.commit_now().map(|_| ());
    drop(log_room);
    let mut done = r.and(committed).map(|()| 1);
    if done.is_ok() && table.indexes.len() > 1 {
        done = try_further_entries(env, trx, table, value, entries);
    }
    Some(match done {
        Ok(n) if n == table.indexes.len() => Ok(None),
        Ok(index_pos) => Ok(Some(Rest { index_pos, savept })),
        Err(e) => Err((e, savept)),
    })
}

/// The part of [`row_try_insert`] after the clustered index. As in the
/// ordinary way, each entry has a mini-transaction of its own. Returns the
/// first index that doesn't have its entry, or the number of indexes.
fn try_further_entries<V: Deref<Target = [u8]>>(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    value: impl Fn(usize) -> Option<Option<V>>,
    entries: &mut Vec<DTuple>,
) -> Result<usize, DbErr> {
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), table);
    rt.only_now = true;
    for (pos, index) in table.indexes.iter().enumerate().skip(1) {
        if entries.len() == pos {
            entries.push(index.entry_template());
        }
        if index.is_dropped() {
            continue;
        }
        probe!(locked, NextIndex { pos });
        let entry = &mut entries[pos];
        let set =
            row_set_index_entry_of(index, entry, |i| Some((value(i)?, false)));
        // The ordinary way returns the error.
        if set.is_none() {
            return Ok(pos);
        }
        if !try_further_entry(env, &mut rt, index, entry)? {
            return Ok(pos);
        }
    }
    Ok(table.indexes.len())
}

/// Inserts `entry` into `index`, which isn't the clustered one, or returns
/// `false` if that has to wait. `rt` is [`RowTrx::only_now`].
pub(crate) fn try_further_entry(
    env: &RowEnv,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Result<bool, DbErr> {
    // The ordinary way returns the error.
    if check_key_size(index, entry).is_err() {
        return Ok(false);
    }
    let r = env.io.try_step(|io| {
        let (mode, big) = (BTR_MODIFY_LEAF, &mut None);
        index_entry_step(io, rt, index, entry, mode, false, big)
    });
    match r {
        Some(Ok(Low::Done(split))) => {
            debug_assert!(split.is_none());
            Ok(true)
        }
        Some(Err(e)) if e != DbErr::LockWait => Err(e),
        _ => Ok(false),
    }
}

// ---------------------------------------------------------------------------
// Foreign key constraints (`row_ins_check_foreign_constraint` and its
// callers, `row_upd_check_references_constraints` of `row0upd.c`).

/// `upd_node_t` as the foreign key code sees it: the update node that is
/// running (`thr->run_node`) and, for a cascaded operation, the update
/// node whose constraint check started it (`que_node_get_parent`).
#[derive(Clone, Copy)]
pub struct FkNode<'a> {
    /// The update node.
    pub node: &'a UpdNode,
    /// The parent update node of a cascade node.
    pub parent: Option<&'a FkNode<'a>>,
}

/// What a row operation needs for foreign key checks: the environment
/// (with the dictionary), the transaction and, for an update or delete,
/// the update node (`None`: an insert node).
#[derive(Clone, Copy)]
pub struct FkCtx<'a> {
    /// The row environment.
    pub env: &'a RowEnv,
    /// The transaction.
    pub trx: &'a Arc<Trx>,
    /// The update node running, if the operation is an update.
    pub node: Option<FkNode<'a>>,
}

/// `row_ins_cascade_n_ancestors` + 1 for a node whose parent is `node`:
/// the number of update nodes from `node` up.
fn fk_n_ancestors(node: Option<&FkNode<'_>>) -> usize {
    std::iter::successors(node, |n| n.parent).count()
}

/// `row_ins_cascade_ancestor_updates_table` for a cascade node whose
/// parent is `node`: an update node from `node` up updates (not deletes
/// from) table `table_id`.
fn fk_ancestor_updates_table(
    node: Option<&FkNode<'_>>,
    table_id: u64,
) -> bool {
    std::iter::successors(node, |n| n.parent)
        .any(|n| n.node.table.id() == table_id && !n.node.is_delete)
}

/// Keeps `n_foreign_key_checks_running` of a table raised while a check
/// on it runs (it stops the table from being dropped).
struct FkCheckRunning(Arc<TableShared>);

impl FkCheckRunning {
    fn new(t: &DictTable) -> Self {
        t.shared.inc_foreign_key_checks();
        FkCheckRunning(t.shared.clone())
    }
}

impl Drop for FkCheckRunning {
    fn drop(&mut self) {
        self.0.dec_foreign_key_checks();
    }
}

/// `dict_freeze_data_dictionary` if neither the transaction nor its owner
/// holds the dictionary latch (`trx->dict_operation_lock_mode == 0`), so
/// that it never waits for itself; `true` if it was frozen here (to be
/// undone with [`fk_unfreeze`]).
async fn fk_freeze(ctx: &FkCtx<'_>, dict: &RowDict) -> Result<bool, DbErr> {
    if ctx.trx.holds_dict_latch() {
        return Ok(false);
    }
    let give_up = ctx.env.sys.no_latch_any_more(false);
    let l = dict.sys.freeze_data_dictionary_or(give_up).await?;
    ctx.trx.set_dict_latch(Some(l));
    Ok(true)
}

/// `dict_unfreeze_data_dictionary` after [`fk_freeze`].
fn fk_unfreeze(trx: &Trx, frozen: bool) {
    if frozen {
        trx.set_dict_latch(None);
    }
}

/// The dictionary and the current dictionary object of `table`, if the
/// table may take part in foreign key constraints. A table with
/// constraints in an environment without a dictionary is an error.
fn fk_dict<'e>(
    env: &'e RowEnv,
    table: &RowTable,
) -> Result<Option<(&'e RowDict, Arc<DictTable>)>, DbErr> {
    match &env.dict {
        Some(d) => {
            let t = d
                .sys
                .table_get_on_id_in_cache(table.id())
                .unwrap_or_else(|| table.dict.clone());
            if t.foreign_list.is_empty() && t.referenced_list.is_empty() {
                Ok(None)
            } else {
                Ok(Some((d, t)))
            }
        }
        None if table.has_foreign_keys() => {
            tracing::error!(
                table = %table.dict.name,
                "a table with foreign keys needs the dictionary (RowEnv::dict)"
            );
            Err(DbErr::Error)
        }
        None => Ok(None),
    }
}

/// A constraint to check, and the id of the other table; `None` if there is no
/// such table. While this exists, that table is neither dropped nor truncated,
/// but it can get another name.
struct FkCheck {
    foreign: DictForeign,
    table: Option<(u64, FkCheckRunning)>,
}

/// The checks of `foreigns` in their referenced tables (`check_ref`) or their
/// foreign ones. The dictionary latch must be held; a check gives it back to
/// wait for a lock, so the tables of all are looked up before the first one.
async fn fk_checks(
    dict: &RowDict,
    trx: &Trx,
    check_ref: bool,
    foreigns: Vec<DictForeign>,
) -> Result<Vec<FkCheck>, DbErr> {
    let mut checks = Vec::with_capacity(foreigns.len());
    for mut foreign in foreigns {
        let name = if check_ref {
            &foreign.referenced_table_name
        } else {
            &foreign.foreign_table_name
        };
        // Loading the table links the constraint.
        let table = dict.table_get(trx, name.as_bytes()).await?;
        if let Some(f) = dict.sys.foreign_get(foreign.id.as_bytes()) {
            foreign = f;
        }
        let table = table.map(|t| (t.id, FkCheckRunning::new(&t)));
        checks.push(FkCheck { foreign, table });
    }
    Ok(checks)
}

/// `row_ins_check_foreign_constraints`: the constraints of `table`
/// whose foreign index is `index` must find a referenced row for `entry`
/// (an entry of `index`). Shared locks on the referenced records (or the
/// gap where one is missing) keep the result valid.
pub async fn row_ins_check_foreign_constraints(
    ctx: &FkCtx<'_>,
    table: &RowTable,
    index: &RowIndex,
    entry: &mut DTuple,
) -> Result<(), DbErr> {
    let Some((dict, t)) = fk_dict(ctx.env, table)? else { return Ok(()) };
    if t.foreign_list.is_empty() {
        return Ok(());
    }
    let of_index =
        |f: &DictForeign| f.foreign_index.as_ref() == Some(&index.dict.name);
    if !dict.sys.table_foreigns(&t).0.iter().any(of_index) {
        return Ok(());
    }
    let frozen = fk_freeze(ctx, dict).await?;
    let r = async {
        let (mut foreigns, _) = dict.sys.table_foreigns(&t);
        foreigns.retain(of_index);
        for c in &fk_checks(dict, ctx.trx, true, foreigns).await? {
            let mut values = index.value_tuple(c.foreign.n_fields, |i| {
                dfield_bytes(&entry.fields[i])
            })?;
            check_foreign_constraint_boxed(ctx, true, c, table, &mut values)
                .await?;
        }
        Ok(())
    }
    .await;
    fk_unfreeze(ctx.trx, frozen);
    r
}

/// `row_upd_index_is_referenced`: `index` of `table` is the referenced
/// index of a constraint.
pub fn row_upd_index_is_referenced(
    env: &RowEnv,
    table: &RowTable,
    index: &RowIndex,
) -> Result<bool, DbErr> {
    let Some((dict, t)) = fk_dict(env, table)? else { return Ok(false) };
    let (_, referenced) = dict.sys.table_foreigns(&t);
    Ok(referenced
        .iter()
        .any(|f| f.referenced_index.as_ref() == Some(&index.dict.name)))
}

/// `row_upd_changes_first_fields_binary`: the update changes one of the
/// first `n` fields of `entry` (the column values of an entry of `index`,
/// without column prefixes in those fields).
fn row_upd_changes_first_fields_binary(
    table: &RowTable,
    entry: &DTuple,
    index: &RowIndex,
    update: &Upd,
    n: usize,
) -> bool {
    (0..n).any(|i| {
        let col_pos = table.clust_pos(index.col_no(i));
        update.fields.iter().any(|u| {
            Some(u.field_no) == col_pos
                && !dfield_datas_are_binary_equal(&entry.fields[i], &u.new_val)
        })
    })
}

/// `row_upd_check_references_constraints`: after the record `rec` of
/// `index` (the referenced index of constraints) was delete-marked by
/// the update node of `ctx`, the constraints whose referenced columns the
/// operation removes or changes must find no child row, or act on the
/// child rows (`ON DELETE` / `ON UPDATE`). The caller has committed the
/// mini-transaction.
pub async fn row_upd_check_references_constraints(
    ctx: &FkCtx<'_>,
    table: &RowTable,
    index: &RowIndex,
    rec: &RecCopy,
) -> Result<(), DbErr> {
    let Some((dict, t)) = fk_dict(ctx.env, table)? else { return Ok(()) };
    let node = ctx.node.ok_or(DbErr::Error)?.node;
    let frozen = fk_freeze(ctx, dict).await?;
    let r = async {
        let (_, mut referenced) = dict.sys.table_foreigns(&t);
        referenced
            .retain(|f| f.referenced_index.as_ref() == Some(&index.dict.name));
        for c in &fk_checks(dict, ctx.trx, false, referenced).await? {
            let n = c.foreign.n_fields;
            let mut entry = index.value_tuple(n, |i| rec.field(i))?;
            if node.is_delete
                || row_upd_changes_first_fields_binary(
                    table,
                    &entry,
                    index,
                    &node.update,
                    n,
                )
            {
                check_foreign_constraint_boxed(
                    ctx, false, c, table, &mut entry,
                )
                .await?;
            }
        }
        Ok(())
    }
    .await;
    fk_unfreeze(ctx.trx, frozen);
    r
}

/// Whether the update node of `ctx` runs the action of the constraint of
/// `check`, which is checked for a row of `table`. Its id and the names of the
/// tables don't tell that, because a rename during a lock wait changes them.
///
/// Both directions count, as in 1.0.6: with `check_ref`, `table` is the child.
/// Without, it is the referenced table, and then only a table that references
/// itself has such a node (`self_reference_of_three_rows`).
fn fk_runs_action_of(
    ctx: &FkCtx<'_>,
    check_ref: bool,
    check: &FkCheck,
    table: &RowTable,
) -> bool {
    let Some(FkNode { node, parent: Some(parent) }) = ctx.node else {
        return false;
    };
    let (Some(f), Some((other, _))) = (&node.foreign, &check.table) else {
        return false;
    };
    let (child, referenced) =
        if check_ref { (table.id(), *other) } else { (*other, table.id()) };
    !node.is_delete
        && (child, referenced) == (node.table.id(), parent.node.table.id())
        && f.foreign_col_names == check.foreign.foreign_col_names
        && f.referenced_col_names == check.foreign.referenced_col_names
        && f.type_ == check.foreign.type_
}

/// Takes a table lock for a foreign key check; a wait is left in `wait`.
fn fk_lock_table(
    ctx: &FkCtx<'_>,
    table_id: u64,
    mode: LockMode,
    wait: &mut Option<crate::lock::lock0lock::LockWait>,
) -> Result<(), DbErr> {
    let st = ctx.env.sys.lock_sys().lock_table(
        0,
        &trx_handle(ctx.trx),
        table_id,
        mode,
    )?;
    lock_status(st, wait)
}

/// `row_ins_check_foreign_constraint`: with `check_ref`, a row matching
/// the first `n_fields` fields of `entry` (the column values of an entry
/// of the foreign index, of `table`) must exist in the referenced index;
/// otherwise (`entry` is from the referenced index of `table` and being
/// removed or changed) no child row may match, or the `ON DELETE` / `ON UPDATE`
/// action of the constraint is applied to each one. Sets shared locks
/// that keep the result valid, waiting (and retrying) for them here.
/// Returns `DB_NO_REFERENCED_ROW`, `DB_ROW_IS_REFERENCED` or the error of
/// a cascaded operation (`DB_FOREIGN_DUPLICATE_KEY` for a duplicate key
/// there).
async fn row_ins_check_foreign_constraint(
    ctx: &FkCtx<'_>,
    check_ref: bool,
    check: &FkCheck,
    table: &RowTable,
    entry: &mut DTuple,
) -> Result<(), DbErr> {
    let env = ctx.env;
    let dict = env.dict.as_ref().ok_or(DbErr::Error)?;
    let foreign = &check.foreign;
    let mut waits = Waits::new(&env.io);
    let mut scan = None;
    loop {
        if !ctx.trx.check_foreigns() {
            return Ok(());
        }
        // A NULL in the key: no check (as Oracle does).
        if entry.fields[..foreign.n_fields]
            .iter()
            .any(|f| f.len == UNIV_SQL_NULL)
        {
            return Ok(());
        }
        // The child row of an ON UPDATE CASCADE is updated before its
        // parent row: its own constraint is not checked.
        if fk_runs_action_of(ctx, check_ref, check, table) {
            return Ok(());
        }
        let (index_name, cols) = if check_ref {
            (&foreign.referenced_index, &foreign.referenced_col_names)
        } else {
            (&foreign.foreign_index, &foreign.foreign_col_names)
        };
        // As it is now, after a wait. The index is looked for by its columns,
        // because another one can have taken over meanwhile.
        let check_table = check
            .table
            .as_ref()
            .and_then(|(id, _)| dict.sys.table_get_on_id_in_cache(*id))
            .filter(|t| !t.ibd_file_missing)
            .map(|t| env.row_table(&t));
        let found = match check_table {
            Some(rt) => index_name
                .as_ref()
                .and_then(|_| {
                    let cols = &cols[..foreign.n_fields];
                    dict_foreign_find_index(&rt.dict, cols, None, true, false)
                })
                .and_then(|n| {
                    rt.indexes.iter().position(|i| i.dict.id == n.id)
                })
                .map(|pos| (rt, pos)),
            None => None,
        };
        let Some((check_table, pos)) = found else {
            if check_ref {
                tracing::warn!(
                    constraint = %foreign.id.to_string_lossy(),
                    "foreign key constraint fails: the parent table or \
                     its .ibd file does not exist"
                );
                return Err(DbErr::NoReferencedRow);
            }
            return Ok(());
        };
        let check_index = &check_table.indexes[pos];
        // Another index begins from the start.
        let same = |s: &FkScan| s.index == check_index.dict.id;
        let at = scan.take().filter(same);
        let at = scan.insert(at.unwrap_or_else(|| FkScan::new(check_index)));
        let mut rt =
            RowTrx::new(ctx.trx, &env.sys, env.sys.lock_sys(), &check_table);
        let mut io = env.io.read().await?;
        io.take_from(&mut waits);
        let mut wait = None;
        let r = if check_table.id() != table.id() {
            fk_lock_table(ctx, check_table.id(), LockMode::IS, &mut wait)
        } else {
            Ok(())
        };
        let r = r.map_err(Stop::from).and_then(|()| {
            let saved = entry.n_fields_cmp;
            entry.n_fields_cmp = foreign.n_fields;
            let r = fk_scan(
                &mut io,
                &mut rt,
                ctx,
                check_ref,
                foreign,
                &check_table,
                check_index,
                entry,
                at,
            );
            entry.n_fields_cmp = saved;
            r
        });
        let wait = wait.or(rt.wait.take());
        io.commit().await?;
        drop(io);
        match r {
            Ok(None) => return Ok(()),
            Ok(Some(cascade)) => {
                run_cascade(ctx, *cascade).await.map_err(|e| match e {
                    DbErr::DuplicateKey => DbErr::ForeignDuplicateKey,
                    e => e,
                })?;
            }
            Err(Stop::Failed(DbErr::LockWait)) => {
                scan = None;
                env.suspend(ctx.trx, wait).await?;
            }
            Err(stop) => {
                wait_for(env, check_index, &mut waits, stop).await?;
            }
        }
    }
}

/// The scan of a foreign key check, between its steps.
struct FkScan {
    /// The id of its index.
    index: u64,
    pcur: BtrPcur,
    at: FkAt,
}

/// Where an [`FkScan`] goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FkAt {
    /// At the beginning.
    Key,
    /// At the record of the cursor.
    Rec,
    /// At the one after it.
    Next,
}

impl FkScan {
    fn new(index: &RowIndex) -> Self {
        let pcur = BtrPcur::new(&index.def);
        FkScan { index: index.dict.id, pcur, at: FkAt::Key }
    }
}

/// A step of the scan of [`row_ins_check_foreign_constraint`] over
/// `check_index` of `check_table`, in one mini-transaction. It never waits,
/// and has changed no page if it stops. `None`: the check has passed. Otherwise
/// the scan has come to a child row that has to be changed first, and the
/// result does that. Whatever it returns, `scan` goes on from there, except
/// after an error.
#[allow(clippy::too_many_arguments)]
fn fk_scan<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    ctx: &FkCtx<'_>,
    check_ref: bool,
    foreign: &DictForeign,
    check_table: &Arc<RowTable>,
    check_index: &RowIndex,
    entry: &DTuple,
    scan: &mut FkScan,
) -> Result<Option<Box<UpdNode>>, Stop> {
    let def = &check_index.def;
    let key = SearchKey::new(check_index, entry)?;
    if scan.at == FkAt::Key {
        let mode = key.page_cur_mode(PAGE_CUR_GE);
        scan.pcur.try_open(io, def, key.tuple(), mode, BTR_SEARCH_LEAF)?;
        scan.at = FkAt::Rec;
    } else {
        let (_, same) =
            sel_restore_position(io, check_index, &mut scan.pcur, true)?;
        if !same {
            // It is on the next record, or still at the end of a page.
            scan.at = FkAt::Rec;
        }
    }
    let r = fk_scan_from(
        io,
        rt,
        ctx,
        check_ref,
        foreign,
        check_table,
        check_index,
        &key,
        scan,
    );
    if !matches!(&r, Ok(None) | Err(Stop::Failed(_))) {
        scan.pcur.store_here(io, def)?;
    }
    r
}

/// [`fk_scan`] from the place where the cursor is.
#[allow(clippy::too_many_arguments)]
fn fk_scan_from<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    ctx: &FkCtx<'_>,
    check_ref: bool,
    foreign: &DictForeign,
    check_table: &Arc<RowTable>,
    check_index: &RowIndex,
    key: &SearchKey<'_>,
    scan: &mut FkScan,
) -> Result<Option<Box<UpdNode>>, Stop> {
    let no_parent = || {
        tracing::warn!(
            constraint = %foreign.id.to_string_lossy(),
            "foreign key constraint fails: no parent row"
        );
        Err(DbErr::NoReferencedRow.into())
    };
    loop {
        let (page, rec) = (scan.pcur.page(), scan.pcur.rec());
        if scan.at == FkAt::Rec && !page_rec_is_infimum(rec) {
            // What the record is: the supremum, a record after the key
            // (`cmp < 0`), a delete-marked match or a match.
            let r = if page_rec_is_supremum(rec) {
                None
            } else {
                let r =
                    RecCopy::from_buf(io.held(page)?, rec, &check_index.def)?;
                Some((key.cmp_rec(&r), r))
            };
            let gap_mode = match &r {
                None => LOCK_ORDINARY,
                Some((c, _)) if *c < 0 => LOCK_GAP,
                Some((_, r)) if r.is_deleted() => LOCK_ORDINARY,
                // A matching record: lock only the record, so that inserts
                // into the gaps stay possible.
                Some(_) => LOCK_REC_NOT_GAP,
            };
            let mode = LockMode::S;
            let locked = try_set_rec_lock(
                io,
                rt,
                check_index,
                page,
                rec,
                mode,
                gap_mode,
            );
            if locked.is_err() && check_ref && gap_mode == LOCK_REC_NOT_GAP {
                // The gap before the parent is open. Until the next try, the
                // parent can go, and another one can come in there.
                scan.at = FkAt::Key;
            }
            locked?;
            match r {
                Some((cmp, _)) if cmp < 0 => {
                    return if check_ref { no_parent() } else { Ok(None) };
                }
                Some((_, r)) if !r.is_deleted() => {
                    if check_ref {
                        return Ok(None);
                    }
                    if foreign.type_ == 0 {
                        tracing::warn!(
                            constraint = %foreign.id.to_string_lossy(),
                            "foreign key constraint fails: trying to delete \
                             or update a referenced row"
                        );
                        return Err(DbErr::RowIsReferenced.into());
                    }
                    let savepoint = io.savepoint();
                    let pcur = &mut scan.pcur;
                    let cascade = row_ins_foreign_check_on_constraint(
                        io,
                        ctx,
                        foreign,
                        pcur,
                        check_table,
                        check_index,
                        rt,
                        &r,
                    )?;
                    if let Some(cascade) = cascade {
                        scan.at = FkAt::Next;
                        return Ok(Some(Box::new(cascade)));
                    }
                    // Without the row of the clustered index.
                    io.keep_only(savepoint, page);
                }
                _ => {}
            }
        }
        scan.at = FkAt::Next;
        if !scan.pcur.try_move_to_next(io)? {
            return if check_ref { no_parent() } else { Ok(None) };
        }
        scan.at = FkAt::Rec;
    }
}

/// A boxed future, `'a` and `Send`.
pub(crate) type BoxFut<'a, T> =
    std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// The futures of a cascade nest: an update node checks a constraint,
// whose action runs a cascaded update node, and so on, 15 deep. Their
// frames would need several MiB of stack, more than a Tokio worker
// thread has. These functions box the futures on the recursion path when
// they are created (inside a plain function, so the future is never a
// temporary of the caller's poll frame).

#[allow(clippy::too_many_arguments)]
fn check_foreign_constraint_boxed<'a>(
    ctx: &'a FkCtx<'a>,
    check_ref: bool,
    check: &'a FkCheck,
    table: &'a RowTable,
    entry: &'a mut DTuple,
) -> BoxFut<'a, Result<(), DbErr>> {
    Box::pin(row_ins_check_foreign_constraint(
        ctx, check_ref, check, table, entry,
    ))
}

/// `row_ins_cascade_calc_update_vec`: the update of the child row of
/// `foreign` (in its clustered index positions) that gives its foreign
/// key columns the new values the update of `node` (on the parent
/// table) gives the referenced columns. `None` (`ULINT_UNDEFINED`) if a
/// value does not fit the child column or is NULL for a NOT NULL one.
fn row_ins_cascade_calc_update_vec(
    node: &UpdNode,
    foreign: &DictForeign,
    child: &RowTable,
    index: &RowIndex,
) -> Result<Option<Upd>, DbErr> {
    let parent = &node.table;
    let parent_index = foreign
        .referenced_index
        .as_ref()
        .and_then(|n| {
            let mut indexes = parent.indexes.iter();
            indexes.find(|i| i.dict.name == *n && !i.is_dropped())
        })
        .ok_or(DbErr::Error)?;
    let mut update = Upd::default();
    for i in 0..foreign.n_fields {
        let parent_field_no = parent.clust_pos(parent_index.col_no(i));
        for pu in &node.update.fields {
            if Some(pu.field_no) != parent_field_no {
                continue;
            }
            let col = index.dict.fields[i].col();
            let field_no =
                child.clust_pos(col.ind).ok_or(DbErr::Corruption)?;
            let mut new_val = pu.new_val.clone();
            // The external storage flag is cleared.
            new_val.ext = false;
            let len = new_val.len;
            if len == UNIV_SQL_NULL {
                if col.is_not_null() {
                    return Ok(None);
                }
            } else {
                if dtype_get_at_most_n_mbchars(
                    col.prtype,
                    col.mbminlen,
                    col.mbmaxlen,
                    col.len as usize,
                    len,
                    &new_val.data[..len],
                ) < len
                {
                    return Ok(None);
                }
                // A shorter value for a fixed-length child column is
                // padded with spaces.
                let min_size = col.min_size();
                if min_size > len {
                    match col.mbminlen {
                        1 => {
                            if dtype_get_charset_coll(col.prtype)
                                == DATA_CLIENT_BINARY_CHARSET_COLL
                            {
                                return Ok(None);
                            }
                            new_val.data.truncate(len);
                            new_val.data.resize(min_size, 0x20);
                        }
                        2 => {
                            new_val.data.truncate(len);
                            while new_val.data.len() < min_size {
                                new_val.data.extend_from_slice(&[0, 0x20]);
                            }
                        }
                        _ => {
                            // 1.0.6: ut_error. The embedded build has
                            // mbminlen == 0 for every column (no charset
                            // information), so this aborts the server
                            // there; the port reports DB_ERROR instead.
                            tracing::error!(
                                constraint = %foreign.id.to_string_lossy(),
                                "cascaded update needs padding of a column \
                                 without a character set width"
                            );
                            return Err(DbErr::Error);
                        }
                    }
                    new_val.len = min_size;
                }
            }
            update.fields.push(UpdField { field_no, new_val, orig_len: 0 });
        }
    }
    Ok(Some(update))
}

/// `row_ins_foreign_check_on_constraint`: the child record `rec` under
/// `pcur` (of `index`, the foreign index of `foreign` in `child`)
/// matches the parent row that the update node of `ctx` deletes or
/// updates: the `ON DELETE` / `ON UPDATE` action of the constraint as a
/// cascaded update node (`CASCADE` or `SET NULL`), `None` if there is nothing
/// to do, or `DB_ROW_IS_REFERENCED`. It never waits. The child row stays
/// latched.
#[allow(clippy::too_many_arguments)]
fn row_ins_foreign_check_on_constraint<IO: BtrIo + ?Sized>(
    io: &mut IO,
    ctx: &FkCtx<'_>,
    foreign: &DictForeign,
    pcur: &mut BtrPcur,
    child: &Arc<RowTable>,
    index: &RowIndex,
    rt: &mut RowTrx<'_>,
    rec: &RecCopy,
) -> Result<Option<UpdNode>, Stop> {
    let fk = ctx.node.ok_or(DbErr::Error)?;
    let node = fk.node;
    let t = foreign.type_;
    if node.is_delete
        && t & (DICT_FOREIGN_ON_DELETE_CASCADE
            | DICT_FOREIGN_ON_DELETE_SET_NULL)
            == 0
    {
        tracing::warn!(
            constraint = %foreign.id.to_string_lossy(),
            "foreign key constraint fails: trying to delete a referenced row"
        );
        return Err(DbErr::RowIsReferenced.into());
    }
    if !node.is_delete
        && t & (DICT_FOREIGN_ON_UPDATE_CASCADE
            | DICT_FOREIGN_ON_UPDATE_SET_NULL)
            == 0
    {
        tracing::warn!(
            constraint = %foreign.id.to_string_lossy(),
            "foreign key constraint fails: trying to update a referenced row"
        );
        return Err(DbErr::RowIsReferenced.into());
    }
    let cascade_is_delete =
        node.is_delete && t & DICT_FOREIGN_ON_DELETE_CASCADE != 0;
    // No cyclic cascaded updates of a table (a delete may cycle):
    // this could loop forever, and the indexes of a parent table in
    // the chain may be half updated.
    if !cascade_is_delete && fk_ancestor_updates_table(Some(&fk), child.id()) {
        tracing::warn!(
            constraint = %foreign.id.to_string_lossy(),
            "foreign key constraint fails: a cyclic cascaded update"
        );
        return Err(DbErr::RowIsReferenced.into());
    }
    if fk_n_ancestors(Some(&fk)) >= 15 {
        tracing::warn!(
            constraint = %foreign.id.to_string_lossy(),
            "foreign key constraint fails: too deep a cascaded delete \
             or update"
        );
        return Err(DbErr::RowIsReferenced.into());
    }
    let clust = child.clust();
    let mut cpcur = BtrPcur::new(&clust.def);
    let (clust_page, clust_rec) = if index.is_clust() {
        (pcur.page(), pcur.rec())
    } else {
        let r = row_build_row_ref(child, index, rec)?;
        let latch = BTR_SEARCH_LEAF;
        cpcur.try_open(io, &clust.def, &r, PAGE_CUR_LE, latch)?;
        if !crate::page::page0page::page_rec_is_user_rec(cpcur.rec())
            || cpcur.low_match() < clust.n_unique()
        {
            tracing::error!(
                index = %index.dict.name,
                "error in cascade of a foreign key op: no clustered \
                 index record"
            );
            return Ok(None);
        }
        (cpcur.page(), cpcur.rec())
    };
    // An X lock on the child row (a record lock suffices: the search
    // already S-locked the gap if the key was not unique).
    let mut wait = None;
    let r = fk_lock_table(ctx, child.id(), LockMode::IX, &mut wait);
    if let Err(e) = r {
        rt.wait = wait;
        return Err(e.into());
    }
    let (mode, gap_mode) = (LockMode::X, LOCK_REC_NOT_GAP);
    try_set_rec_lock(io, rt, clust, clust_page, clust_rec, mode, gap_mode)?;
    let p = io.held(clust_page)?;
    if RecCopy::from_buf(p, clust_rec, &clust.def)?.is_deleted() {
        // A circular reference of rows: this row is already being
        // deleted by the cascade.
        return Ok(None);
    }
    let mut cascade = UpdNode::new(child.clone());
    cascade.is_delete = cascade_is_delete;
    cascade.foreign = Some(foreign.clone());
    let set_null = if node.is_delete {
        t & DICT_FOREIGN_ON_DELETE_SET_NULL != 0
    } else {
        t & DICT_FOREIGN_ON_UPDATE_SET_NULL != 0
    };
    if set_null {
        for i in 0..foreign.n_fields {
            let col = index.dict.fields[i].col();
            cascade.update.fields.push(UpdField {
                field_no: child.clust_pos(col.ind).ok_or(DbErr::Corruption)?,
                new_val: null_field(col_dtype(col)),
                orig_len: 0,
            });
        }
    }
    if !node.is_delete && t & DICT_FOREIGN_ON_UPDATE_CASCADE != 0 {
        let Some(u) =
            row_ins_cascade_calc_update_vec(node, foreign, child, index)?
        else {
            tracing::warn!(
                constraint = %foreign.id.to_string_lossy(),
                "foreign key constraint fails: the cascaded value does \
                 not fit the child column, or is NULL for a NOT NULL \
                 column"
            );
            return Err(DbErr::RowIsReferenced.into());
        };
        if u.fields.is_empty() {
            // The update does not change the referenced columns.
            return Ok(None);
        }
        cascade.update = u;
    }
    if index.is_clust() {
        pcur.store_position(io, &clust.def)?;
        cascade.pcur = pcur.clone();
    } else {
        cpcur.store_position(io, &clust.def)?;
        cascade.pcur = cpcur;
    }
    Ok(Some(cascade))
}

/// Runs `cascade`, a child of the update node of `ctx`.
async fn run_cascade(ctx: &FkCtx<'_>, cascade: UpdNode) -> Result<(), DbErr> {
    let fk = ctx.node.ok_or(DbErr::Error)?;
    let r = row_update_cascade_client(ctx, fk, cascade).await;
    // Let other threads at the dictionary latch for a while in a long
    // cascade; n_foreign_key_checks_running keeps the tables alive.
    if ctx.trx.dict_operation_lock_mode() == Some(false)
        && let Some(d) = &ctx.env.dict
    {
        ctx.trx.set_dict_latch(None);
        let give_up = ctx.env.sys.no_latch_any_more(false);
        let l = d.sys.freeze_data_dictionary_or(give_up).await?;
        ctx.trx.set_dict_latch(Some(l));
    }
    r
}

/// `row_update_cascade_client`: runs the cascaded update node (a child
/// of `parent`) to completion, waiting for locks here; errors go to the
/// parent node.
fn row_update_cascade_client<'a>(
    ctx: &'a FkCtx<'a>,
    parent: FkNode<'a>,
    mut cascade: UpdNode,
) -> BoxFut<'a, Result<(), DbErr>> {
    Box::pin(async move {
        loop {
            let (r, wait) = crate::row::row0updn::row_upd_step_low(
                ctx.env,
                ctx.trx,
                &mut cascade,
                Some(&parent),
            )
            .await;
            match r {
                Err(DbErr::LockWait) => {
                    ctx.env.suspend(ctx.trx, wait).await?;
                }
                r => return r,
            }
        }
    })
}
