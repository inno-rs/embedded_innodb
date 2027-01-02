//! Updating and deleting rows: the update node of `row/row0upd.c`
//! (`row_upd_step` and below), driven as `ib_cursor_update_row` /
//! `ib_cursor_delete_row` of `api/api0api.c` drive it.
//!
//! The cursor is positioned on the clustered index record (the client
//! cursor's stored position). A delete only delete-marks the clustered
//! record and the secondary entries; purge removes them later. An update
//! that changes no ordering field of the clustered index updates the
//! record in place (optimistic, then pessimistic, storing new long
//! columns externally); one that does delete-marks the record and
//! inserts the new version. Secondary index entries whose ordering
//! fields change are delete-marked and the new entries inserted.

use std::{borrow::Cow, sync::Arc};

#[cfg(any(test, feature = "test-hooks"))]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(test)]
use crate::tests::test0stop::stop_after_step;
use crate::{
    btr::{
        btr0blob::{
            btr_cur_mark_dtuple_inherited_extern,
            btr_cur_mark_extern_inherited_fields,
            btr_cur_unmark_dtuple_extern_fields,
        },
        btr0btr::{frame_mut, page_ref},
        btr0cur::{
            BtrTrx, UpdateResult, btr_cur_del_mark_set_clust_rec,
            btr_cur_del_mark_set_sec_rec, btr_cur_optimistic_update,
            btr_cur_pessimistic_update, btr_cur_update_in_place,
            del_mark_clust_on, update_in_place_on,
        },
        btr0io::BtrIo,
        btr0pcur::{BtrPcur, RelPos},
        btr0types::{BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_NO_LOCKING_FLAG},
        btr0upd::{
            row_upd_changes_field_size_or_external,
            row_upd_index_entry_sys_field,
        },
    },
    data::data0types::{BigRec, DATA_TRX_ID, DField, DTuple},
    dict::dict0mem::DictForeign,
    fut::fut0fut::waiting,
    innodb::innodb0types::{DbErr, TrxId},
    lock::{lock0lock::LockWait, lock0types::LockMode},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{
        mtr0mtr::{Mtr, MtrLogSink},
        mtr0stop::Stop,
    },
    page::page0key::{page_rec_get_offsets, page_rec_whole_copy},
    page::page0page::{
        page_has_lost_format, page_is_comp, page_rec_get_heap_no,
        page_rec_is_user_rec,
    },
    rem::rem0rec::rec_get_deleted_flag,
    row::{
        row0env::RowEnv,
        row0ext::{BtrExtern, RowExt},
        row0ins::{
            BoxFut, EntryStep, FkCtx, FkNode, row_ins_index_entry,
            row_upd_check_references_constraints, row_upd_index_is_referenced,
            store_long_values, try_further_entry,
        },
        row0row::{
            row_build_index_entry, row_build_index_entry_of_rec,
            row_get_rec_trx_id, try_row_build, try_search_index_entry,
        },
        row0trx::{ExtPrefixes, RowTrx, modify_rec, trx_handle},
        row0types::{RecCopy, RowIndex, RowTable, dfield_bytes},
        row0upd::{
            Upd, row_upd_changes_ord_field_binary,
            row_upd_changes_ord_field_of, stored_update, try_row_upd_replace,
        },
        row0vers::held_user_rec,
    },
    trx::{
        trx0rec::{ModifyOp, UPD_NODE_NO_ORD_CHANGE, UPD_NODE_NO_SIZE_CHANGE},
        trx0trx::Trx,
        trx0types::TrxSavept,
    },
    ut::ut0probe::probe,
};
#[cfg(all(test, innodb_shuttle))]
use crate::{row::row0shuttle_tests, tests::test0shuttle::bug_is_planted};

/// `upd_node_t::state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdState {
    /// `UPD_NODE_UPDATE_CLUSTERED`.
    UpdateClustered,
    /// `UPD_NODE_INSERT_CLUSTERED`: the old clustered record is
    /// delete-marked, the new one is still to be inserted.
    InsertClustered,
    /// `UPD_NODE_UPDATE_ALL_SEC`.
    UpdateAllSec,
    /// `UPD_NODE_UPDATE_SOME_SEC`.
    UpdateSomeSec,
}

/// `upd_node_t` as `row_create_update_node` makes it for the client
/// interface.
#[derive(Debug)]
pub struct UpdNode {
    /// The table.
    pub table: Arc<RowTable>,
    /// A delete (delete-mark) instead of an update.
    pub is_delete: bool,
    /// The new column values, with clustered index field positions.
    pub update: Upd,
    /// `UPD_NODE_NO_ORD_CHANGE`, `UPD_NODE_NO_SIZE_CHANGE`.
    pub cmpl_info: u8,
    /// The caller holds an X lock on the clustered record. If not, the
    /// first step takes it. (1.0.6 always says that the client holds it.)
    /// `DB_RECORD_NOT_FOUND` means that somebody has deleted the row or
    /// changed its key since it was read.
    pub has_clust_rec_x_lock: bool,
    /// The stored position of the clustered index record.
    pub pcur: BtrPcur,
    /// The step.
    pub state: UpdState,
    /// The next index to handle (position in the table's indexes).
    pub index_pos: usize,
    /// How far its entry is.
    pub step: EntryStep,
    /// `foreign`: for a cascaded update node, the constraint whose `ON
    /// DELETE` / `ON UPDATE` action it runs.
    pub foreign: Option<DictForeign>,
    trx_id: u64,
    row: Option<DTuple>,
    ext: Option<RowExt>,
    upd_row: Option<DTuple>,
    upd_ext: Option<RowExt>,
}

impl UpdNode {
    /// The old entry is delete-marked, and that is committed. `rec`: a foreign
    /// key can reference it.
    fn old_is_marked(&mut self, rec: Option<RecCopy>) {
        self.step = match rec {
            Some(rec) => EntryStep::References(rec),
            None => self.after_references(),
        };
    }

    /// The step after the foreign keys that reference the old entry.
    fn after_references(&self) -> EntryStep {
        if self.is_delete { EntryStep::Done } else { EntryStep::New }
    }

    /// `row_create_update_node`.
    pub fn new(table: Arc<RowTable>) -> Self {
        let pcur = BtrPcur::new(&table.clust().def);
        UpdNode {
            table,
            is_delete: false,
            update: Upd::default(),
            cmpl_info: 0,
            has_clust_rec_x_lock: true,
            pcur,
            state: UpdState::UpdateClustered,
            index_pos: 0,
            step: EntryStep::Old,
            foreign: None,
            trx_id: 0,
            row: None,
            ext: None,
            upd_row: None,
            upd_ext: None,
        }
    }

    /// The node of a statement of `trx_id` that has changed the row, which was
    /// `rec`, in the clustered index and in the others up to `left`
    /// ([`row_try_change`]).
    fn rest_of_change(
        table: &Arc<RowTable>,
        rec: &RecCopy,
        update: Option<&Upd>,
        left: (usize, EntryStep),
        trx_id: u64,
    ) -> Result<Self, Stop> {
        let (row, _) = try_row_build(table, rec, None)?;
        let (index_pos, step) = left;
        let mut node =
            UpdNode { index_pos, step, trx_id, ..Self::new(table.clone()) };
        if let Some(update) = update {
            let mut new = row.clone();
            try_row_upd_replace(table, &mut new, update, None)?;
            node.upd_row = Some(new);
            node.update = update.clone();
            node.state = UpdState::UpdateSomeSec;
        } else {
            node.is_delete = true;
            node.state = UpdState::UpdateAllSec;
        }
        node.row = Some(row);
        Ok(node)
    }

    /// `btr_pcur_copy_stored_position`: the record to update is the one
    /// `pcur` (on the clustered index, with a stored position) is on.
    pub fn set_position(&mut self, pcur: &BtrPcur) -> Result<(), DbErr> {
        if pcur.rel_pos() != Some(RelPos::On) {
            return Err(DbErr::Error);
        }
        self.pcur = pcur.clone();
        Ok(())
    }

    /// Positions the node on the clustered index record with the
    /// reference `r`; `false` if there is none.
    pub async fn position_on_ref<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        r: &DTuple,
    ) -> Result<bool, DbErr> {
        let def = &self.table.clust().def;
        let mut pcur = BtrPcur::new(def);
        let mode = crate::btr::btr0types::BTR_SEARCH_LEAF;
        let found = waiting(io, |io| {
            try_search_index_entry(io, def, r, mode, &mut pcur)
        })
        .await;
        let found = match found {
            Ok(true) => pcur.store_position(io, def).map(|()| true),
            r => r,
        };
        io.commit().await?;
        if found? {
            self.pcur = pcur;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// The environment of an update node for its foreign key checks.
struct FkEnv<'a> {
    env: &'a RowEnv,
    trx: &'a Arc<Trx>,
    /// The parent of a cascaded update node.
    parent: Option<&'a FkNode<'a>>,
}

impl<'a> FkEnv<'a> {
    /// The foreign key context of `node` running.
    fn ctx<'b>(&'b self, node: &'b UpdNode) -> FkCtx<'b>
    where
        'a: 'b,
    {
        FkCtx {
            env: self.env,
            trx: self.trx,
            node: Some(FkNode { node, parent: self.parent }),
        }
    }
}

/// `row_upd_changes_some_index_ord_field_binary`.
pub fn row_upd_changes_some_index_ord_field_binary(
    table: &RowTable,
    update: &Upd,
) -> bool {
    let clust = table.clust();
    update
        .fields
        .iter()
        .any(|uf| table.dict.cols[clust.col_no(uf.field_no)].ord_part)
}

/// `row_upd_store_row`, and the column prefixes that the undo log record
/// of the change needs.
fn store_row<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    node: &mut UpdNode,
) -> Result<(), Stop> {
    let table = node.table.clone();
    let clust = table.clust();
    let rec =
        held_user_rec(io, clust, &node.pcur)?.ok_or(DbErr::Corruption)?;
    let mut x = BtrExtern { io: &mut *io, index: &clust.def };
    let (row, ext) = try_row_build(&table, &rec, Some(&mut x))?;
    if node.is_delete {
        node.upd_row = None;
        node.upd_ext = None;
    } else {
        let (upd, mut upd_row) = (&node.update, row.clone());
        node.upd_ext =
            try_row_upd_replace(&table, &mut upd_row, upd, Some(&mut x))?;
        node.upd_row = Some(upd_row);
    }
    rt.ext = ExtPrefixes::of_row(&row, ext.as_ref());
    node.row = Some(row);
    node.ext = ext;
    Ok(())
}

/// What [`change_clust_step`] has done.
enum Changed {
    /// The row is gone.
    NotFound,
    /// The leaf alone isn't enough, and nothing has changed.
    Fail,
    /// The row has its new version, but not these long values.
    Updated(Option<BigRec>),
    /// The row is delete-marked. A foreign key can reference this record.
    Marked(Option<RecCopy>),
}

/// `row_upd_clust_rec`: an update that keeps the ordering fields of the
/// clustered index.
fn clust_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    node: &mut UpdNode,
    mode: usize,
) -> Result<Changed, Stop> {
    let clust = node.table.clust();
    let def = &clust.def;
    let cmpl = node.cmpl_info as usize;
    let update = &stored_update(clust, &node.update);
    let thr: &mut Option<&mut dyn BtrTrx<_>> = &mut Some(rt);
    let flags = BTR_NO_LOCKING_FLAG;
    let cur = &mut node.pcur.btr_cur;
    if mode == BTR_MODIFY_TREE {
        let mut big = None;
        btr_cur_pessimistic_update(
            io, flags, cur, def, update, cmpl, thr, &mut big,
        )?;
        return Ok(Changed::Updated(big));
    }
    let r = if node.cmpl_info & UPD_NODE_NO_SIZE_CHANGE != 0 {
        btr_cur_update_in_place(io, flags, cur, def, update, cmpl, thr)?
    } else {
        btr_cur_optimistic_update(io, flags, cur, def, update, cmpl, thr)?
    };
    Ok(match r {
        UpdateResult::Success => Changed::Updated(None),
        _ => Changed::Fail,
    })
}

/// The first half of `row_upd_clust_rec_by_insert`: delete-marks the
/// clustered record. `check_ref`: a foreign key can reference it.
fn mark_clust<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    node: &UpdNode,
    check_ref: bool,
) -> Result<Changed, Stop> {
    let clust = node.table.clust();
    let def = &clust.def;
    let thr: &mut Option<&mut dyn BtrTrx<_>> = &mut Some(rt);
    let (flags, cur) = (BTR_NO_LOCKING_FLAG, &node.pcur.btr_cur);
    btr_cur_del_mark_set_clust_rec(io, flags, cur, def, true, thr)?;
    if !node.is_delete {
        // The new version inherits the externally stored fields the
        // update does not change: purge of the delete-marked record
        // must not free them.
        let (page, rec) = (node.pcur.page(), node.pcur.rec());
        let offsets =
            page_rec_get_offsets(io.held(page)?, rec, def, usize::MAX)?;
        btr_cur_mark_extern_inherited_fields(
            &mut frame_mut(io, page)?,
            def,
            rec,
            &offsets,
            Some(&node.update),
        )?;
    }
    Ok(Changed::Marked(match check_ref {
        true => held_user_rec(io, clust, &node.pcur)?,
        false => None,
    }))
}

/// What is left to do for the entry in `index` after the change of the old
/// one: its foreign keys, and for an update the insert of the new entry.
async fn rest_of_entry(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
    index: &RowIndex,
) -> Result<(), DbErr> {
    // The checks of foreign keys look at the node meanwhile.
    let mut step = std::mem::replace(&mut node.step, EntryStep::Done);
    let r = rest_of_entry_from(rt, fx, node, index, &mut step).await;
    node.step = step;
    r
}

async fn rest_of_entry_from(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &UpdNode,
    index: &RowIndex,
    step: &mut EntryStep,
) -> Result<(), DbErr> {
    let ctx = fx.ctx(node);
    if let EntryStep::References(rec) = &*step {
        row_upd_check_references_constraints(&ctx, &node.table, index, rec)
            .await?;
        *step = node.after_references();
        #[cfg(test)]
        stop_after_step()?;
    }
    if matches!(step, EntryStep::Done) {
        return Ok(());
    }
    let upd_row = node.upd_row.as_ref().ok_or(DbErr::Corruption)?;
    let mut entry =
        row_build_index_entry(upd_row, node.upd_ext.as_ref(), index)
            .ok_or(DbErr::Corruption)?;
    if index.is_clust() {
        let trx_id = fx.trx.id();
        row_upd_index_entry_sys_field(
            &mut entry,
            &index.def,
            DATA_TRX_ID,
            trx_id,
        );
        // The fields were marked as not owned above: the new record owns
        // them, but they are inherited so that a rollback keeps them. 1.0.6
        // does this only if an off-page column is indexed (`node->upd_ext`),
        // and frees the others twice.
        btr_cur_unmark_dtuple_extern_fields(&mut entry);
        btr_cur_mark_dtuple_inherited_extern(&mut entry, &node.update);
    }
    let (io, ctx) = (&fx.env.io, Some(&ctx));
    row_ins_index_entry(io, rt, index, &mut entry, ctx, step).await
}

/// `row_upd_clust_step`.
async fn clust_step(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
) -> Result<(), DbErr> {
    let table = node.table.clone();
    if matches!(node.step, EntryStep::Old) {
        change_clust(rt, fx, node).await?;
        probe!(step);
        #[cfg(test)]
        stop_after_step()?;
    }
    if node.is_delete || node.state == UpdState::InsertClustered {
        rest_of_entry(rt, fx, node, table.clust()).await?;
        node.state = UpdState::UpdateAllSec;
    } else {
        let (io, pcur) = (&fx.env.io, &mut node.pcur);
        store_long_values(io, table.clust(), pcur, &mut node.step).await?;
        node.state = UpdState::UpdateSomeSec;
    }
    node.index_pos = 1;
    node.step = EntryStep::Old;
    Ok(())
}

/// Locks the clustered record if the caller hasn't, and changes or
/// delete-marks it.
async fn change_clust(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
) -> Result<(), DbErr> {
    let clust = node.table.clust();
    let check_ref = row_upd_index_is_referenced(fx.env, &node.table, clust)?;
    for mode in [BTR_MODIFY_LEAF, BTR_MODIFY_TREE] {
        let changed = fx.env.io.step(|io| {
            let r = change_clust_step(io, rt, node, mode, check_ref);
            node.pcur.detach();
            r
        });
        match changed.await? {
            Changed::NotFound => return Err(DbErr::RecordNotFound),
            Changed::Fail => {}
            Changed::Updated(big) => {
                node.step = EntryStep::after_change(big);
                return Ok(());
            }
            Changed::Marked(rec) => {
                node.old_is_marked(rec);
                if !node.is_delete {
                    node.state = UpdState::InsertClustered;
                }
                return Ok(());
            }
        }
    }
    Err(DbErr::Error)
}

/// The mini-transaction of [`change_clust`], with the undo record.
fn change_clust_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    node: &mut UpdNode,
    mode: usize,
    check_ref: bool,
) -> Result<Changed, Stop> {
    let table = node.table.clone();
    let clust = table.clust();
    let def = &clust.def;
    if node.pcur.try_restore_position(io, def, mode)?.is_some() {
        return Ok(Changed::NotFound);
    }
    let (page, rec) = (node.pcur.page(), node.pcur.rec());
    if !node.has_clust_rec_x_lock {
        let r =
            held_user_rec(io, clust, &node.pcur)?.ok_or(DbErr::Corruption)?;
        let rec_trx_id = row_get_rec_trx_id(&table, &r)?;
        let heap_no = page_rec_get_heap_no(io.held(page)?, rec);
        let pref = page_ref(io, page)?;
        probe!(locked, ChangeLocksRow {});
        BtrTrx::<IO>::modify_check_and_lock(
            rt,
            0,
            def,
            pref,
            heap_no,
            Some(TrxId(rec_trx_id)),
        )?;
        // This makes no lock if nobody else has one: the change itself is the
        // lock. So if this step stops before it, the next one asks again.
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(crate::api::api0shuttle_tests::LOCK_REMEMBERED) {
            node.has_clust_rec_x_lock = true;
        }
    }
    // The transaction can have deleted the row. 1.0.6 only asserts that it
    // hasn't, and would bring the row back without its secondary index
    // entries.
    let p = io.held(page)?;
    if rec_get_deleted_flag(p, rec, page_is_comp(p)) {
        return Ok(Changed::NotFound);
    }
    if !node.is_delete && node.cmpl_info & UPD_NODE_NO_ORD_CHANGE != 0 {
        return clust_rec(io, rt, node, mode);
    }
    store_row(io, rt, node)?;
    let (row, update) = (node.row.as_ref(), &node.update);
    if node.is_delete
        || row_upd_changes_ord_field_binary(&table, row, clust, update)
    {
        return mark_clust(io, rt, node, check_ref);
    }
    clust_rec(io, rt, node, mode)
}

/// `row_upd_sec_index_entry`: delete-marks the entry of the old row and
/// (for an update) inserts the entry of the new one.
async fn sec_index_entry(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
    index: &RowIndex,
) -> Result<(), DbErr> {
    if matches!(node.step, EntryStep::Old) {
        mark_sec(rt, fx, node, index).await?;
        probe!(step);
        #[cfg(test)]
        stop_after_step()?;
    }
    rest_of_entry(rt, fx, node, index).await
}

/// Delete-marks the entry of the old row in a secondary index.
async fn mark_sec(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
    index: &RowIndex,
) -> Result<(), DbErr> {
    let check_ref = row_upd_index_is_referenced(fx.env, &node.table, index)?;
    let row = node.row.as_ref().ok_or(DbErr::Corruption)?;
    let entry = row_build_index_entry(row, node.ext.as_ref(), index)
        .ok_or(DbErr::Corruption)?;
    let r =
        fx.env.io.step(|io| mark_sec_step(io, rt, index, &entry, check_ref));
    node.old_is_marked(r.await?);
    Ok(())
}

/// The mini-transaction of [`mark_sec`]. Returns the record that it has marked,
/// if `wants_rec`.
fn mark_sec_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    rt: &mut RowTrx<'_>,
    index: &RowIndex,
    entry: &DTuple,
    wants_rec: bool,
) -> Result<Option<RecCopy>, Stop> {
    let def = &index.def;
    let mut pcur = BtrPcur::new(def);
    if !try_search_index_entry(io, def, entry, BTR_MODIFY_LEAF, &mut pcur)? {
        tracing::error!(
            index = %index.dict.name,
            "row_upd_sec_index_entry: secondary index entry not found"
        );
        return Ok(None);
    }
    let p = io.held(pcur.page())?;
    if !page_rec_is_user_rec(pcur.rec()) || page_has_lost_format(p, def) {
        return Err(DbErr::Corruption.into());
    }
    if rec_get_deleted_flag(p, pcur.rec(), def.comp) {
        return Ok(None);
    }
    let rec = match wants_rec {
        true => held_user_rec(io, index, &pcur)?,
        false => None,
    };
    let thr: &mut Option<&mut dyn BtrTrx<_>> = &mut Some(rt);
    btr_cur_del_mark_set_sec_rec(io, 0, &pcur.btr_cur, def, true, thr)?;
    Ok(rec)
}

// Cascaded update nodes nest these futures (see `row0ins::BoxFut`): they
// are boxed where they are created.

fn row_upd_boxed<'a, 'r>(
    rt: &'a mut RowTrx<'r>,
    fx: &'a FkEnv<'a>,
    node: &'a mut UpdNode,
) -> BoxFut<'a, Result<(), DbErr>>
where
    'r: 'a,
{
    Box::pin(row_upd(rt, fx, node))
}

fn clust_step_boxed<'a, 'r>(
    rt: &'a mut RowTrx<'r>,
    fx: &'a FkEnv<'a>,
    node: &'a mut UpdNode,
) -> BoxFut<'a, Result<(), DbErr>>
where
    'r: 'a,
{
    Box::pin(clust_step(rt, fx, node))
}

fn sec_index_entry_boxed<'a, 'r>(
    rt: &'a mut RowTrx<'r>,
    fx: &'a FkEnv<'a>,
    node: &'a mut UpdNode,
    index: &'a RowIndex,
) -> BoxFut<'a, Result<(), DbErr>>
where
    'r: 'a,
{
    Box::pin(sec_index_entry(rt, fx, node, index))
}

/// `row_upd` (one attempt).
async fn row_upd(
    rt: &mut RowTrx<'_>,
    fx: &FkEnv<'_>,
    node: &mut UpdNode,
) -> Result<(), DbErr> {
    node.cmpl_info = if node.is_delete
        || row_upd_changes_some_index_ord_field_binary(
            &node.table,
            &node.update,
        ) {
        0
    } else {
        UPD_NODE_NO_ORD_CHANGE
    };
    if matches!(
        node.state,
        UpdState::UpdateClustered | UpdState::InsertClustered
    ) {
        clust_step_boxed(rt, fx, node).await?;
    }
    if node.is_delete || node.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0 {
        let table = node.table.clone();
        while node.index_pos < table.indexes.len() {
            let index = &table.indexes[node.index_pos];
            if index.is_dropped() {
                node.index_pos += 1;
                node.step = EntryStep::Old;
                continue;
            }
            if node.state == UpdState::UpdateAllSec
                || row_upd_changes_ord_field_binary(
                    &table,
                    node.row.as_ref(),
                    index,
                    &node.update,
                )
            {
                probe!(NextIndex { pos: node.index_pos });
                probe!(step);
                sec_index_entry_boxed(rt, fx, node, index).await?;
            }
            node.index_pos += 1;
            node.step = EntryStep::Old;
        }
    }
    node.row = None;
    node.ext = None;
    node.upd_row = None;
    node.upd_ext = None;
    node.state = UpdState::UpdateClustered;
    Ok(())
}

/// `row_upd_step` (one attempt): the table IX lock, then [`row_upd`].
/// Returns the lock request to wait for after `DB_LOCK_WAIT`.
pub async fn row_upd_step(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut UpdNode,
) -> (Result<(), DbErr>, Option<LockWait>) {
    row_upd_step_low(env, trx, node, None).await
}

/// [`row_upd_step`] of a node whose parent update node is `parent` (a
/// cascaded update node runs as the child of the node whose constraint
/// check started it).
pub(crate) async fn row_upd_step_low(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut UpdNode,
    parent: Option<&FkNode<'_>>,
) -> (Result<(), DbErr>, Option<LockWait>) {
    let fx = FkEnv { env, trx, parent };
    let mut wait = None;
    let locked = async {
        trx.start_if_not_started().await?;
        // The client interface sets the IX lock when the cursor is
        // opened for a modifying read; take it here if it is missing
        // (the lock system requires it for record modify checks).
        if node.trx_id != trx.id() {
            env.lock_table_ix(trx, &mut node.table, &mut wait)?;
            node.trx_id = trx.id();
        }
        Ok(())
    }
    .await;
    if locked.is_err() {
        return (locked, wait);
    }
    #[cfg(test)]
    {
        node.step.plant_mistake(EntryStep::Old);
        if is_planted(Plant::ReferencesForgotten)
            && matches!(node.step, EntryStep::References(_))
        {
            node.step = node.after_references();
        }
    }
    let table = node.table.clone();
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), &table);
    rt.page_split = env.page_split;
    let r = row_upd_boxed(&mut rt, &fx, node).await;
    (r, rt.wait.take())
}

/// `ib_execute_update_query_graph`: updates or deletes the row the node
/// is positioned on, as one statement, retrying after lock waits. On an
/// error the statement (or the transaction) is rolled back as by
/// `ib_handle_errors`; `DB_RECORD_NOT_FOUND` (the record is gone) is
/// returned without a rollback.
pub async fn row_update_for_client(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut UpdNode,
) -> Result<(), DbErr> {
    trx.start_if_not_started().await?;
    let savept = trx.savept_take();
    node.state = UpdState::UpdateClustered;
    node.step = EntryStep::Old;
    row_update_from(env, trx, node, savept).await
}

/// [`row_update_for_client`] from where `node` is. `savept` is from before the
/// statement.
pub(crate) async fn row_update_from(
    env: &RowEnv,
    trx: &Arc<Trx>,
    node: &mut UpdNode,
    savept: TrxSavept,
) -> Result<(), DbErr> {
    loop {
        let (r, wait) = row_upd_step(env, trx, node).await;
        match r {
            Ok(()) => return Ok(()),
            Err(DbErr::RecordNotFound) => return Err(DbErr::RecordNotFound),
            Err(DbErr::LockWait) => {
                probe!(step);
                if let Err(e) = env.suspend(trx, wait).await {
                    return Err(env.handle_error(trx, e, Some(savept)).await);
                }
                #[cfg(all(test, innodb_shuttle))]
                if node.index_pos > 0 {
                    if bug_is_planted(row0shuttle_tests::INDEX_SKIPPED) {
                        node.index_pos += 1;
                        node.step = EntryStep::Old;
                    } else if bug_is_planted(row0shuttle_tests::BEGINS_AGAIN) {
                        node.state = UpdState::UpdateClustered;
                        node.step = EntryStep::Old;
                    }
                }
            }
            Err(e) => {
                return Err(env.handle_error(trx, e, Some(savept)).await);
            }
        }
    }
}

/// A change of a row that isn't in all indexes yet.
pub(crate) struct RestOfChange {
    /// Goes on with it ([`row_update_from`]).
    pub(crate) node: Box<UpdNode>,
    /// From before the statement.
    pub(crate) savept: TrxSavept,
}

/// [`row_update_for_client`] of the row at `pcur`, if that takes no waiting
/// and no read: an update in place that changes no column of a unique index, or
/// a delete mark without an `update`. The other indexes get their entries, too.
/// `None`: it has to wait, or it is one of the rarer cases. Then no page has
/// changed, and the caller goes the ordinary way. The transaction may have got
/// its id and the IX lock, which that needs, too. After an error, the caller
/// has to roll back to the savepoint ([`RowEnv::handle_error`]).
///
/// First this decides, and may return `None`. Then it changes pages, and
/// never waits. If another index than the clustered one would have to wait,
/// the caller has to go on with the [`RestOfChange`], before anybody else can
/// use the transaction. The caller has the turn of `trx`. The design is in
/// `docs/design/update-without-waiting.md`.
pub(crate) fn row_try_change(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    pcur: &BtrPcur,
    update: Option<&Upd>,
) -> Option<Result<Option<RestOfChange>, (DbErr, TrxSavept)>> {
    let index = table.clust();
    let def = &index.def;
    if !index.is_unique()
        || index.is_dropped()
        || table.dict.zip_size() != 0
        || table.has_foreign_keys()
        || env.sys.dml_needed_delay() != 0
    {
        return None;
    }
    // Does it change other indexes? The check for duplicates in a unique one
    // can have to wait.
    let changes_further = match update {
        None => table.indexes.len() > 1,
        Some(u) => row_upd_changes_some_index_ord_field_binary(table, u),
    };
    if let Some(u) = update
        && changes_further
        && table.indexes.iter().any(|i| {
            i.is_unique()
                && row_upd_changes_ord_field_binary(table, None, i, u)
        })
    {
        return None;
    }
    let new = update;
    let update = update.map(|u| stored_update(index, u));
    let stack = env.io.pool_stack()?;
    // It is given back at the end.
    let log_room = stack.log.try_log_room(LOG_ROOM_PER_TASK)?;
    let id = table.id();
    // The first change of a transaction needs an id and the lock. Both stay
    // also after `None`, and the ordinary way needs them, too.
    let has_id_and_lock = || {
        trx.get_undo_no() != 0
            || trx.try_get_id()
                && env.sys.lock_sys().try_lock_table(
                    &trx_handle(trx),
                    id,
                    LockMode::IX,
                )
    };
    let mut mtr = Mtr::with_env(&stack.pool, &stack.log, &stack.env);
    let leaf = match pcur.try_latch_record(&mut mtr) {
        Ok(leaf) => leaf?,
        Err(_) => {
            // Many want the page. The transaction gets both now, and not when
            // it has the page and the others wait for it.
            drop((mtr, log_room));
            has_id_and_lock();
            return None;
        }
    };
    let (p, page, rec) = (mtr.bytes(leaf), pcur.page(), pcur.rec());
    let offsets = page_rec_get_offsets(p, rec, def, usize::MAX).ok()?;
    if rec_get_deleted_flag(p, rec, def.comp)
        || offsets.any_extern()
        || page_has_lost_format(p, def)
        || update.as_ref().is_some_and(|u| {
            row_upd_changes_field_size_or_external(def, &offsets, u)
        })
    {
        return None;
    }
    // A copy, because the undo record is written while the page is changed.
    let mut buf = Vec::new();
    let whole = page_rec_whole_copy(p, rec, &offsets, &mut buf).ok()?;
    let old = modify_rec(table, def, &whole).ok()?;
    if !has_id_and_lock() {
        return None;
    }
    let trx_id = trx.trx_get_id();
    // As long as the page is latched, nobody else can change or lock the
    // record. With the IX lock, the definition of the table can't change
    // either.
    let heap_no = page_rec_get_heap_no(p, rec);
    if old.trx_id != trx_id.0 && env.sys.trx_is_active(old.trx_id)
        || !env.sys.lock_sys().may_modify(&trx_handle(trx), id, page, heap_no)
    {
        return None;
    }
    if !env.is_current(table) {
        return None;
    }
    let fields: Vec<usize>;
    let (op, cmpl_info) = match &update {
        None => (ModifyOp::DelMark, 0),
        Some(u) => {
            fields = u.fields.iter().map(|f| f.field_no).collect();
            let cmpl_info = match changes_further {
                true => 0,
                false => UPD_NODE_NO_ORD_CHANGE,
            };
            (ModifyOp::Update(&fields), cmpl_info)
        }
    };
    let savept = trx.savept_take();
    let undo = trx.undo_modify(&mut mtr, id, &old, op, cmpl_info)?;

    // From here on there is no `None` any more.
    let change = || {
        let roll_ptr = undo.inspect_err(|e| mtr.stop_if_changed(e))?;
        let roll_ptr = roll_ptr.to_u64();
        #[cfg(any(test, feature = "test-hooks"))]
        if is_planted(Plant::ChangeFailsAfterUndo) {
            return Err(DbErr::Corruption);
        }
        #[cfg(test)]
        assert!(!is_planted(Plant::ChangePanicsAfterUndo));
        let (flags, me) = (BTR_NO_LOCKING_FLAG, Some(trx_id));
        let (page, at) = (&mut mtr.page_mut(leaf), (rec, &offsets));
        match &update {
            None => {
                del_mark_clust_on(page, at, def, true, flags, me, roll_ptr)
            }
            Some(u) => {
                update_in_place_on(page, at, def, u, flags, me, roll_ptr)
            }
        }
    };
    let r = change();
    if let Err(e) = &r
        && mtr.has_changed(leaf)
    {
        mtr.stop_if_changed(e);
    }
    // After an error, the undo record is there
    // without its change, and the rollback finds none.
    let committed = mtr.commit_now().map(|_| ());
    drop(log_room);
    // The entries of the other indexes are made from the copy.
    let origin = whole.rec;
    let of_copy = match whole.offsets {
        Cow::Owned(offsets) => Some(offsets),
        Cow::Borrowed(_) => None,
    };
    let r = r.and(committed).and_then(|()| {
        if !changes_further {
            return Ok(None);
        }
        let offsets = of_copy.unwrap_or(offsets);
        let rec = RecCopy { buf, origin, offsets };
        let Some(left) = try_change_further(env, trx, table, &rec, new)?
        else {
            #[cfg(any(test, feature = "test-hooks"))]
            if new.is_some() {
                crate::tests::UPDATES_WITHOUT_WAITING
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            return Ok(None);
        };
        // The ordinary way goes on with the whole row.
        let node = UpdNode::rest_of_change(table, &rec, new, left, trx_id.0);
        let node = node.map_err(|_| DbErr::Corruption)?;
        Ok(Some(RestOfChange { node: Box::new(node), savept }))
    });
    Some(r.map_err(|e| (e, savept)))
}

/// The part of [`row_try_change`] after the clustered index, where the row was
/// `rec`. As in the ordinary way, the mark of the old entry and the insert of
/// the new one are mini-transactions of their own. Returns the first index in
/// which something is left to do, and what.
fn try_change_further(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    rec: &RecCopy,
    update: Option<&Upd>,
) -> Result<Option<(usize, EntryStep)>, DbErr> {
    let values = table.clust().values(rec)?;
    // The row can have other values than those that the caller has read.
    let has = |col_no, new: &DField| {
        let pos = table.clust_pos(col_no);
        pos.is_some_and(|i| values.get(i) == Ok(dfield_bytes(new)))
    };
    let mut rt = RowTrx::new(trx, &env.sys, env.sys.lock_sys(), table);
    rt.only_now = true;
    for (pos, index) in table.indexes.iter().enumerate().skip(1) {
        if index.is_dropped()
            || update.is_some_and(|u| {
                !row_upd_changes_ord_field_of(table, index, u, has)
            })
        {
            continue;
        }
        probe!(locked, NextIndex { pos });
        let entry = row_build_index_entry_of_rec(table, &values, None, index)
            .ok_or(DbErr::Corruption)?;
        let r = env
            .io
            .try_step(|io| mark_sec_step(io, &mut rt, index, &entry, false));
        match r {
            Some(Ok(_)) => {}
            Some(Err(e)) if e != DbErr::LockWait => return Err(e),
            _ => return Ok(Some((pos, EntryStep::Old))),
        }
        if update.is_none() {
            continue;
        }
        probe!(locked, NextEntry { pos });
        let entry =
            row_build_index_entry_of_rec(table, &values, update, index);
        // The ordinary way returns the error.
        let is_done = match entry {
            Some(mut entry) => {
                try_further_entry(env, &mut rt, index, &mut entry)?
            }
            None => false,
        };
        if !is_done {
            return Ok(Some((pos, EntryStep::New)));
        }
    }
    Ok(None)
}

/// `ib_calc_diff` (without the NOT NULL check, which the API does): the
/// update vector that turns the row `old` into `new` (both full rows by
/// column number; system columns are skipped).
pub fn row_upd_calc_diff(table: &RowTable, old: &DTuple, new: &DTuple) -> Upd {
    use crate::row::row0upd::{UpdField, dfield_datas_are_binary_equal};
    let mut upd = Upd::default();
    for col_no in 0..table.n_user_cols() {
        let (o, n) = (&old.fields[col_no], &new.fields[col_no]);
        if !dfield_datas_are_binary_equal(o, n)
            && let Some(pos) = table.clust_pos(col_no)
        {
            upd.fields.push(UpdField {
                field_no: pos,
                new_val: n.clone(),
                orig_len: 0,
            });
        }
    }
    upd
}
