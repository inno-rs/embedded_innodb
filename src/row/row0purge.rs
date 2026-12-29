//! Purge of obsolete records (`row/row0purge.c`): [`RowPurger`]
//! implements the transaction system's [`RowPurge`].
//!
//! For a delete-mark undo record, the secondary index entries of the
//! row that no version still visible to some read view needs are
//! removed, then the clustered index record if it is still the
//! delete-marked version. For an update undo record the old secondary
//! entries of changed ordering fields are removed the same way, and
//! externally stored columns the update replaced are freed.

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::{
        DROPPED_NOT_PURGED, FORGOTTEN, PURGE_KEEPS_TABLE, PURGE_WITHOUT_LATCH,
    },
    row::row0shuttle_tests,
    tests::{test0shuttle::bug_is_planted, test0shuttle_disk::pause},
};
use tokio::task::coop::consume_budget;

use crate::{
    btr::{
        btr0blob::{
            BTR_EXTERN_LEN, BTR_EXTERN_OWNER_FLAG, BTR_EXTERN_PAGE_NO,
            BTR_EXTERN_SPACE_ID, RbCtx, btr_rec_free_next_page,
            free_value_page,
        },
        btr0cur::{btr_cur_delete_on_leaf, btr_cur_pessimistic_delete},
        btr0io::{BtrIo, PageLatch},
        btr0merge::btr_merge_in_steps,
        btr0pcur::BtrPcur,
        btr0types::{BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_SEARCH_LEAF},
    },
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, PageId, UNIV_SQL_NULL},
    mtr::{
        mtr0env::{EnvMtr, PageEnv},
        mtr0stop::Stop,
    },
    page::{page0key::page_rec_get_offsets, page0types::PageWrite},
    read::read0read::ReadView,
    rem::{rem0rec::BTR_EXTERN_FIELD_REF_SIZE, rem0types::IndexDef},
    row::{
        row0env::RowEnv,
        row0row::{
            row_build_index_entry, row_get_rec_roll_ptr,
            try_search_index_entry,
        },
        row0types::{RowIndex, RowTable},
        row0undo::row_ref_from_undo,
        row0upd::{Upd, row_upd_changes_ord_field_binary, row_upd_from_undo},
        row0vers::{held_user_rec, try_old_has_index_entry},
    },
    srv::PageSplit,
    trx::{
        trx0purge::{PurgeRec, RowPurge},
        trx0rec::{
            TRX_UNDO_DEL_MARK_REC, TRX_UNDO_UPD_DEL_REC,
            TRX_UNDO_UPD_EXIST_REC, UPD_NODE_NO_ORD_CHANGE, UndoRec,
            trx_undo_rec_parse,
        },
        trx0sys::{TRX_SYS_SPACE, TrxSys},
    },
    ut::ut0probe::probe,
};

/// The [`RowPurge`] of a [`RowEnv`].
pub struct RowPurger {
    /// The environment.
    pub env: RowEnv,
    /// No call waits for the end of the purge
    /// ([`TrxSys::no_latch_any_more`]).
    ///
    /// [`TrxSys::no_latch_any_more`]:
    /// crate::trx::trx0sys::TrxSys::no_latch_any_more
    pub(crate) background: bool,
}

/// `purge_node_t`: the clustered index record of the row being purged.
struct Node<'a> {
    table: &'a RowTable,
    r: DTuple,
    roll_ptr: u64,
    pcur: BtrPcur,
    found_clust: bool,
    page_split: PageSplit,
}

impl Node<'_> {
    /// `row_purge_reposition_pcur`: whether the record is still there.
    fn reposition<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        mode: usize,
    ) -> Result<bool, Stop> {
        let def = &self.table.clust().def;
        if self.found_clust {
            let old = self.pcur.try_restore_position(io, def, mode)?;
            return Ok(old.is_none());
        }
        let pcur = &mut self.pcur;
        let found = try_search_index_entry(io, def, &self.r, mode, pcur)?;
        if found {
            self.pcur.store_position(io, def)?;
        }
        self.found_clust = found;
        Ok(found)
    }

    /// `row_purge_remove_clust_if_poss_low`: whether that is done.
    fn remove_clust_step<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        way: &mut Way,
    ) -> Result<bool, Stop> {
        let clust = self.table.clust();
        if !self.reposition(io, way.mode)? {
            return Ok(true);
        }
        let rec =
            held_user_rec(io, clust, &self.pcur)?.ok_or(DbErr::Corruption)?;
        // Modified again after the delete marking: not ours to purge.
        let ours = row_get_rec_roll_ptr(self.table, &rec)? == self.roll_ptr;
        #[cfg(test)]
        let ours = ours || is_planted(Plant::PurgeTakesNewRow);
        if !ours {
            return Ok(true);
        }
        let split = self.page_split;
        way.remove(io, clust, &mut self.pcur, split, RbCtx::None)
    }

    /// `row_purge_remove_clust_if_poss`.
    async fn remove_clust(&mut self, env: &PageEnv) -> Result<(), DbErr> {
        let clust = self.table.clust();
        in_two_ways(env, clust, |io, way| {
            let r = self.remove_clust_step(io, way);
            self.pcur.detach();
            r
        })
        .await
    }

    /// `row_purge_remove_sec_if_poss_low`: whether that is done.
    fn remove_sec_step<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        way: &mut Way,
        sys: &TrxSys,
        index: &RowIndex,
        entry: &DTuple,
    ) -> Result<bool, Stop> {
        let (def, mode) = (&index.def, way.mode);
        let mut pcur = BtrPcur::new(def);
        if !try_search_index_entry(io, def, entry, mode, &mut pcur)? {
            // Rollback or an earlier purge removed it already.
            return Ok(true);
        }
        // Does the clustered record, or a version of it that cannot
        // be purged yet, still need the entry?
        let clust = self.table.clust();
        let old_has = self.reposition(io, BTR_SEARCH_LEAF)?
            && match held_user_rec(io, clust, &self.pcur)? {
                Some(c) => try_old_has_index_entry(
                    io, true, sys, self.table, &c, index, entry,
                )?,
                None => false,
            };
        #[cfg(test)]
        let old_has = old_has && !is_planted(Plant::PurgeForgetsVersions);
        #[cfg(all(test, innodb_shuttle))]
        let old_has = old_has
            && !(mode == BTR_MODIFY_TREE
                && bug_is_planted(row0shuttle_tests::NOT_LOOKED_AGAIN));
        if old_has {
            return Ok(true);
        }
        way.remove(io, index, &mut pcur, self.page_split, RbCtx::None)
    }

    /// `row_purge_remove_sec_if_poss`.
    async fn remove_sec(
        &mut self,
        env: &PageEnv,
        sys: &TrxSys,
        index: &RowIndex,
        entry: &DTuple,
    ) -> Result<(), DbErr> {
        #[cfg(all(test, innodb_shuttle))]
        if index.is_dropped() && bug_is_planted(DROPPED_NOT_PURGED) {
            return Ok(());
        }
        in_two_ways(env, index, |io, way| {
            let r = self.remove_sec_step(io, way, sys, index, entry);
            self.pcur.detach();
            r
        })
        .await
    }
}

/// How a step changes an index: on the leaf alone, or with the latch of the
/// whole tree.
pub(super) struct Way {
    /// `BTR_MODIFY_LEAF` or `BTR_MODIFY_TREE`.
    pub(super) mode: usize,
    /// The leaf for this key has become too empty.
    merge: Option<DTuple>,
    /// A page of a long value was freed, and there can be more. So the step
    /// has to run again.
    again: bool,
}

impl Way {
    /// Frees the next page of a value that the record under `pcur` stores
    /// externally, before the record is removed or, with `update`, gets a new
    /// version. If this returns `true`, the step ends here.
    pub(super) fn free_page<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        def: &IndexDef,
        pcur: &BtrPcur,
        update: Option<&Upd>,
        rb_ctx: RbCtx,
    ) -> Result<bool, Stop> {
        let (page, rec) = (pcur.page(), pcur.rec());
        let p = io.held(page)?;
        let offsets = page_rec_get_offsets(p, rec, def, usize::MAX)?;
        self.again = offsets.any_extern()
            && btr_rec_free_next_page(
                io, def, page, rec, &offsets, update, rb_ctx,
            )?;
        Ok(self.again)
    }

    /// Removes the record under `pcur`. `false`: the leaf alone isn't enough,
    /// and nothing has changed.
    pub(super) fn remove<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        index: &RowIndex,
        pcur: &mut BtrPcur,
        split: PageSplit,
        rb_ctx: RbCtx,
    ) -> Result<bool, Stop> {
        let def = &index.def;
        if self.free_page(io, def, pcur, None, rb_ctx)? {
            return Ok(false);
        }
        let cur = &mut pcur.btr_cur;
        if self.mode == BTR_MODIFY_TREE {
            btr_cur_pessimistic_delete(io, false, cur, def)?;
            return Ok(true);
        }
        let done =
            btr_cur_delete_on_leaf(io, cur, def, index.in_steps(split))?;
        self.merge = cur.merge.take();
        Ok(done)
    }
}

/// Runs `step`, which changes `index`, on the leaf alone, and if it returns
/// that this isn't enough, again with the latch of the whole tree. In between,
/// others can change the index and the row.
pub(super) async fn in_two_ways(
    env: &PageEnv,
    index: &RowIndex,
    mut step: impl FnMut(&mut EnvMtr<'_>, &mut Way) -> Result<bool, Stop>,
) -> Result<(), DbErr> {
    for mode in [BTR_MODIFY_LEAF, BTR_MODIFY_TREE] {
        let mut again = true;
        while again {
            let mut way = Way { mode, merge: None, again: false };
            let done = env.step(|io| step(io, &mut way)).await?;
            if let Some(key) = way.merge {
                let mut io = env.mtr().await?;
                btr_merge_in_steps(&mut io, &index.def, &key).await?;
            }
            if done {
                return Ok(());
            }
            again = way.again;
            if again {
                probe!(step);
                // A value can have many pages, all of them in the pool.
                consume_budget().await;
            }
        }
        #[cfg(all(test, innodb_shuttle))]
        pause(300).await;
    }
    Err(DbErr::OutOfFileSpace)
}

/// Removes a secondary index entry of the row `r` if no version of the row
/// needs it, as purge does.
pub(crate) async fn remove_old_sec(
    env: &PageEnv,
    sys: &TrxSys,
    table: &RowTable,
    r: DTuple,
    index: &RowIndex,
    entry: &DTuple,
    page_split: PageSplit,
) -> Result<(), DbErr> {
    let mut node = Node {
        table,
        r,
        roll_ptr: 0,
        pcur: BtrPcur::new(&table.clust().def),
        found_clust: false,
        page_split,
    };
    node.remove_sec(env, sys, index, entry).await
}

/// `trx_undo_rec_get_partial_row`: the ordering columns of the row
/// stored in an undo record (other columns are SQL NULL). The columns of
/// a normalised key come from the row reference, which has all of them.
fn partial_row(table: &RowTable, undo: &UndoRec<'_>) -> Result<DTuple, DbErr> {
    let clust = table.clust();
    let mut row = table.row_template();
    let restore = undo
        .ord_fields
        .iter()
        .flatten()
        .find(|(pos, _)| Some(*pos) == clust.restore_pos());
    let keys = clust.decode_keys(|i| match undo.row_ref.get(i) {
        Some(f) => f.data,
        None => restore.and_then(|(_, f)| f.data),
    })?;
    for (pos, v) in keys.iter().enumerate() {
        if let Some(v) = v
            && clust.prefix_len(pos) == 0
        {
            let fld = &mut row.fields[clust.col_no(pos)];
            fld.data = v.clone();
            fld.len = v.len();
        }
    }
    for (pos, f) in undo.ord_fields.iter().flatten() {
        if *pos < keys.len() || *pos >= clust.n_fields() {
            continue;
        }
        let fld = &mut row.fields[clust.col_no(*pos)];
        match f.data {
            Some(d) => {
                fld.data = d.to_vec();
                fld.len = d.len();
                fld.ext = f.ext;
            }
            None => {
                fld.data.clear();
                fld.len = UNIV_SQL_NULL;
                fld.ext = false;
            }
        }
    }
    Ok(row)
}

/// `btr_free_externally_stored_field` for a reference that is in an undo
/// record (`row_purge_upd_exist_or_extern`): the reference is on the undo
/// page `undo_page_no` of the system tablespace at `ref_off`. Each BLOB
/// page is freed in a mini-transaction of its own that also advances the
/// reference on the undo page to the next page and zeroes its length
/// (`MLOG_4BYTES` twice), so a purge repeated after a crash (the undo log
/// stays in the history until it is truncated) frees nothing twice.
///
/// The undo page is latched in the same mini-transaction as the BLOB
/// pages when the undo logs and the trees share a page environment (the
/// buffer pool); the in-memory test environments keep them apart, and
/// there the reference is updated in a mini-transaction of its own.
async fn free_extern_from_undo(
    env: &PageEnv,
    undo_env: &PageEnv,
    table: &RowTable,
    undo_page: PageId,
    ref_off: usize,
) -> Result<(), DbErr> {
    let def = &table.clust().def;
    let is_one_step = env.same_as(undo_env);
    #[cfg(test)]
    let is_one_step = is_one_step && !is_planted(Plant::ValueFreedFirst);
    if is_one_step {
        while env
            .step(|io| {
                let Some(ext) = first_page_of(io, undo_page, ref_off)? else {
                    return Ok(false);
                };
                let next = free_value_page(io, def, ext)?;
                set_first_page(io, undo_page, ref_off, next)?;
                Ok(true)
            })
            .await?
        {
            probe!(step);
            consume_budget().await;
        }
        return Ok(());
    }
    loop {
        let ext =
            undo_env.read_step(|io| first_page_of(io, undo_page, ref_off));
        let Some(ext) = ext.await? else { return Ok(()) };
        let next = env.step(|io| free_value_page(io, def, ext)).await?;
        undo_env
            .step(|io| set_first_page(io, undo_page, ref_off, next))
            .await?;
        probe!(step);
    }
}

/// The first page of the value whose reference is at `ref_off` of an undo page,
/// if the undo record owns it and there is still one.
fn first_page_of<IO: BtrIo + ?Sized>(
    io: &mut IO,
    undo_page: PageId,
    ref_off: usize,
) -> Result<Option<PageId>, Stop> {
    io.try_latch(undo_page, PageLatch::X)?;
    let p = io.held(undo_page)?;
    let r = p.get(ref_off..ref_off + BTR_EXTERN_FIELD_REF_SIZE);
    let r = r.ok_or(DbErr::Corruption)?;
    let be32 = |o: usize| u32::from_be_bytes(r[o..o + 4].try_into().unwrap());
    let page_no = be32(BTR_EXTERN_PAGE_NO);
    if r.iter().all(|&b| b == 0)
        || page_no == FILL_NULL
        || r[BTR_EXTERN_LEN] & BTR_EXTERN_OWNER_FLAG != 0
    {
        return Ok(None);
    }
    Ok(Some(PageId { space_id: be32(BTR_EXTERN_SPACE_ID), page_no }))
}

/// The value begins at page `next` now.
fn set_first_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    undo_page: PageId,
    ref_off: usize,
    next: u32,
) -> Result<(), Stop> {
    io.try_latch(undo_page, PageLatch::X)?;
    let mut p = io.held_mut(undo_page)?;
    p.write_u32(ref_off + BTR_EXTERN_PAGE_NO, next);
    p.write_u32(ref_off + BTR_EXTERN_LEN + 4, 0);
    Ok(())
}

impl RowPurger {
    /// `row_purge` for one undo record.
    pub async fn purge_rec(&self, rec: &PurgeRec) -> Result<(), DbErr> {
        if let Some(stack) = self.env.io.pool_stack()
            && stack.env.fil.files_unread()
        {
            // The record can be of a table that only can't be read now. The
            // next start purges it.
            return Err(DbErr::Interrupted);
        }
        let pars = &rec.pars;
        let rec_type = pars.rec_type;
        let updated_extern = pars.updated_extern;
        if rec_type == TRX_UNDO_UPD_DEL_REC && !updated_extern {
            return Ok(());
        }
        if rec_type == TRX_UNDO_UPD_EXIST_REC
            && pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE != 0
            && !updated_extern
        {
            return Ok(());
        }
        // row_purge_parse_undo_rec: the dictionary latch in S mode for the
        // whole purge of the record, so that DROP TABLE, TRUNCATE and the
        // other DDL (which hold it in X mode) cannot free the trees under
        // it. A table that no longer exists under its id (dropped, or
        // truncated: a new id), has lost its .ibd file or has no
        // clustered index is skipped.
        #[cfg(all(test, innodb_shuttle))]
        let old = self
            .env
            .table(pars.table_id)
            .filter(|_| bug_is_planted(PURGE_KEEPS_TABLE));
        #[cfg(all(test, innodb_shuttle))]
        if old.is_some() {
            pause(500).await;
        }
        let (_frozen, table) = match &self.env.dict {
            Some(d) => {
                let give_up = self.env.sys.no_latch_any_more(self.background);
                let latch = d.sys.freeze_data_dictionary_or(give_up).await?;
                match d.table_of_undo(None, pars.table_id).await? {
                    Some(t)
                        if !t.ibd_file_missing && !t.indexes.is_empty() =>
                    {
                        (Some(latch), Some(self.env.row_table(&t)))
                    }
                    #[cfg(all(test, innodb_shuttle))]
                    _ if old.is_some() => (Some(latch), None),
                    _ => return Ok(()),
                }
            }
            None => (None, self.env.table(pars.table_id)),
        };
        #[cfg(all(test, innodb_shuttle))]
        let _frozen = _frozen.filter(|_| !bug_is_planted(PURGE_WITHOUT_LATCH));
        #[cfg(all(test, innodb_shuttle))]
        let table = old.or(table);
        let Some(table) = table else { return Ok(()) };
        #[cfg(all(test, innodb_shuttle))]
        for index in table.secondaries() {
            // The creation of the index, or its drop, may be undone now.
            let is_new = index.dict.trx_id != 0;
            if !is_new && !index.is_dropped() {
                continue;
            }
            pause(300).await;
            let dict = self.env.dict.as_ref().unwrap();
            let cached = dict.sys.index_get_if_in_cache(index.dict.id);
            assert!(cached.is_some(), "{FORGOTTEN}");
        }
        probe!(PurgeHasTable { table: pars.table_id });
        let clust = table.clust();
        let undo = trx_undo_rec_parse(&rec.rec, clust.n_unique())?;
        let upd: Upd = row_upd_from_undo(&table, &undo)?;
        let row = partial_row(&table, &undo)?;
        let mut node = Node {
            table: &table,
            r: row_ref_from_undo(&table, &undo.row_ref),
            roll_ptr: rec.roll_ptr.to_u64(),
            pcur: BtrPcur::new(&clust.def),
            found_clust: false,
            page_split: self.env.page_split,
        };
        let sys = &self.env.sys;
        let env = &self.env.io;
        if rec_type == TRX_UNDO_DEL_MARK_REC {
            for index in table.secondaries() {
                // No entry: the undo record is older than the index and
                // lacks a column of it, and so the index has no entry
                // for this version.
                if let Some(entry) = row_build_index_entry(&row, None, index) {
                    node.remove_sec(env, sys, index, &entry).await?;
                }
            }
            node.remove_clust(env).await?;
        } else if updated_extern || rec_type == TRX_UNDO_UPD_EXIST_REC {
            if rec_type != TRX_UNDO_UPD_DEL_REC {
                for index in table.secondaries() {
                    if row_upd_changes_ord_field_binary(
                        &table, None, index, &upd,
                    ) && let Some(entry) =
                        row_build_index_entry(&row, None, index)
                    {
                        node.remove_sec(env, sys, index, &entry).await?;
                    }
                }
            }
            // The references are read from the undo page itself: their
            // offsets there are the record's offset (the roll pointer)
            // plus their offsets in the record.
            let base = rec.rec.as_ptr() as usize;
            for (_, f) in undo.update.iter().filter(|(_, f)| f.ext) {
                let d = f.data.ok_or(DbErr::Corruption)?;
                if d.len() < BTR_EXTERN_FIELD_REF_SIZE {
                    return Err(DbErr::Corruption);
                }
                let in_rec = d.as_ptr() as usize - base + d.len()
                    - BTR_EXTERN_FIELD_REF_SIZE;
                free_extern_from_undo(
                    env,
                    sys.io(),
                    &table,
                    PageId {
                        space_id: TRX_SYS_SPACE as u32,
                        page_no: rec.roll_ptr.page_no,
                    },
                    usize::from(rec.roll_ptr.offset) + in_rec,
                )
                .await?;
            }
        }
        Ok(())
    }
}

impl RowPurge for RowPurger {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        _view: &ReadView,
    ) -> Result<(), DbErr> {
        // The purge view is the transaction system's (`purge_sys->view`),
        // which the version building consults.
        match self.purge_rec(rec).await {
            // The table was dropped or truncated after the record was
            // written: 1.0.6 finds no table (or `ibd_file_missing`) in
            // `row_purge_parse_undo_rec` and skips the record.
            Err(DbErr::TablespaceDeleted) => Ok(()),
            r => r,
        }
    }
}
