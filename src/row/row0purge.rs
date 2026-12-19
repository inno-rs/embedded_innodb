//! Purge of obsolete records (`row/row0purge.c`): [`RowPurger`]
//! implements the transaction system's [`RowPurge`].
//!
//! For a delete-mark undo record, the secondary index entries of the
//! row that no version still visible to some read view needs are
//! removed, then the clustered index record if it is still the
//! delete-marked version. For an update undo record the old secondary
//! entries of changed ordering fields are removed the same way, and
//! externally stored columns the update replaced are freed.

use crate::fut::fut0fut::{SyncPages, ready};
use crate::{
    btr::{
        btr0blob::{
            BTR_BLOB_HDR_NEXT_PAGE_NO, BTR_EXTERN_LEN, BTR_EXTERN_OWNER_FLAG,
            BTR_EXTERN_PAGE_NO, BTR_EXTERN_SPACE_ID, RbCtx,
        },
        btr0btr::btr_page_free_low,
        btr0cur::{btr_cur_optimistic_delete, btr_cur_pessimistic_delete},
        btr0io::{BtrIo, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::{BTR_MODIFY_LEAF, BTR_MODIFY_TREE, BTR_SEARCH_LEAF},
    },
    data::data0types::DTuple,
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL},
    innodb::innodb0types::{DbErr, PageId, UNIV_SQL_NULL},
    read::read0read::ReadView,
    rem::rem0rec::BTR_EXTERN_FIELD_REF_SIZE,
    row::{
        row0env::RowEnv,
        row0row::{
            row_build_index_entry, row_get_rec_roll_ptr,
            row_search_index_entry,
        },
        row0types::{RowIndex, RowTable},
        row0undo::row_ref_from_undo,
        row0upd::{Upd, row_upd_changes_ord_field_binary, row_upd_from_undo},
        row0vers::{pcur_user_rec, row_vers_old_has_index_entry},
    },
    trx::{
        trx0purge::{PurgeRec, RowPurge},
        trx0rec::{
            TRX_UNDO_DEL_MARK_REC, TRX_UNDO_UPD_DEL_REC,
            TRX_UNDO_UPD_EXIST_REC, UPD_NODE_NO_ORD_CHANGE, UndoRec,
            trx_undo_rec_parse,
        },
        trx0sys::TrxSys,
    },
};

/// The [`RowPurge`] of a [`RowEnv`].
pub struct RowPurger<IO: ?Sized> {
    /// The environment.
    pub env: RowEnv<IO>,
}

/// `purge_node_t`: the clustered index record of the row being purged.
struct Node<'a> {
    table: &'a RowTable,
    r: DTuple,
    roll_ptr: u64,
    pcur: BtrPcur,
    found_clust: bool,
}

impl Node<'_> {
    /// `row_purge_reposition_pcur`.
    fn reposition<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        mode: usize,
    ) -> Result<bool, DbErr> {
        let def = &self.table.clust().def;
        if self.found_clust {
            return ready(self.pcur.restore_position(io, def, mode));
        }
        let found =
            row_search_index_entry(io, def, &self.r, mode, &mut self.pcur)?;
        self.found_clust = found;
        if found {
            ready(self.pcur.store_position(io, def))?;
        }
        Ok(found)
    }

    /// `row_purge_remove_clust_if_poss_low`.
    fn remove_clust_low<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        mode: usize,
    ) -> Result<bool, DbErr> {
        let clust = self.table.clust();
        let r = (|| -> Result<bool, DbErr> {
            if !self.reposition(io, mode)? {
                return Ok(true);
            }
            let rec = pcur_user_rec(io, clust, &self.pcur)?
                .ok_or(DbErr::Corruption)?;
            // Modified again after the delete marking: not ours to purge.
            if row_get_rec_roll_ptr(self.table, &rec)? != self.roll_ptr {
                return Ok(true);
            }
            if mode == BTR_MODIFY_LEAF {
                ready(btr_cur_optimistic_delete(
                    io,
                    &mut self.pcur.btr_cur,
                    &clust.def,
                ))
            } else {
                ready(btr_cur_pessimistic_delete(
                    io,
                    false,
                    &mut self.pcur.btr_cur,
                    &clust.def,
                    RbCtx::None,
                ))?;
                Ok(true)
            }
        })();
        ready(self.pcur.commit_specify_mtr(io))?;
        r
    }

    /// `row_purge_remove_clust_if_poss`.
    fn remove_clust<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
    ) -> Result<(), DbErr> {
        if self.remove_clust_low(io, BTR_MODIFY_LEAF)?
            || self.remove_clust_low(io, BTR_MODIFY_TREE)?
        {
            Ok(())
        } else {
            Err(DbErr::OutOfFileSpace)
        }
    }

    /// `row_purge_remove_sec_if_poss_low`.
    fn remove_sec_low<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        sys: &TrxSys,
        index: &RowIndex,
        entry: &DTuple,
        mode: usize,
    ) -> Result<bool, DbErr> {
        let mut pcur = BtrPcur::new(&index.def);
        let r = (|| -> Result<bool, DbErr> {
            if !row_search_index_entry(io, &index.def, entry, mode, &mut pcur)?
            {
                // Rollback or an earlier purge removed it already.
                return Ok(true);
            }
            // Does the clustered record, or a version of it that cannot
            // be purged yet, still need the entry?
            let old_has = if self.reposition(io, BTR_SEARCH_LEAF)? {
                match pcur_user_rec(io, self.table.clust(), &self.pcur)? {
                    Some(c) => row_vers_old_has_index_entry(
                        &mut *io, true, sys, self.table, &c, index, entry,
                    )?,
                    None => false,
                }
            } else {
                false
            };
            if old_has {
                return Ok(true);
            }
            if mode == BTR_MODIFY_LEAF {
                ready(btr_cur_optimistic_delete(
                    io,
                    &mut pcur.btr_cur,
                    &index.def,
                ))
            } else {
                ready(btr_cur_pessimistic_delete(
                    io,
                    false,
                    &mut pcur.btr_cur,
                    &index.def,
                    RbCtx::None,
                ))?;
                Ok(true)
            }
        })();
        io.commit_now()?;
        r
    }

    /// `row_purge_remove_sec_if_poss`.
    fn remove_sec<IO: BtrIo + ?Sized>(
        &mut self,
        io: &mut IO,
        sys: &TrxSys,
        index: &RowIndex,
        entry: &DTuple,
    ) -> Result<(), DbErr> {
        if self.remove_sec_low(io, sys, index, entry, BTR_MODIFY_LEAF)?
            || self.remove_sec_low(io, sys, index, entry, BTR_MODIFY_TREE)?
        {
            Ok(())
        } else {
            Err(DbErr::OutOfFileSpace)
        }
    }
}

/// `trx_undo_rec_get_partial_row`: the ordering columns of the row
/// stored in an undo record (other columns are SQL NULL).
fn partial_row(table: &RowTable, undo: &UndoRec<'_>) -> DTuple {
    let clust = table.clust();
    let mut row = table.row_template();
    for (pos, f) in undo.ord_fields.iter().flatten() {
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
    row
}

/// `btr_free_externally_stored_field` for a reference that is in an undo
/// record: frees the BLOB pages unless the reference does not own them.
///
/// INTERIM(trx-undo-write): the reference in the undo page is not
/// updated as the pages are freed (the undo log pages belong to the
/// transaction system's file IO); purge handles each record once.
fn free_extern_from_undo<IO: BtrIo + ?Sized>(
    io: &mut IO,
    table: &RowTable,
    field_ref: &[u8],
) -> Result<(), DbErr> {
    let def = &table.clust().def;
    let be32 = |b: &[u8], o: usize| {
        u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
    };
    if field_ref.iter().all(|&b| b == 0)
        || field_ref[BTR_EXTERN_LEN] & BTR_EXTERN_OWNER_FLAG != 0
    {
        return Ok(());
    }
    let space_id = be32(field_ref, BTR_EXTERN_SPACE_ID);
    let mut page_no = be32(field_ref, BTR_EXTERN_PAGE_NO);
    let root = def.root_page_id();
    let r = (|| -> Result<(), DbErr> {
        ready(io.lock_index(root, true))?;
        ready(io.latch_page(root, PageLatch::X))?;
        while page_no != FILL_NULL {
            let ext = PageId { space_id, page_no };
            ready(io.latch_page(ext, PageLatch::X))?;
            let next = be32(
                io.page_now(space_id, page_no)?,
                FIL_PAGE_DATA + BTR_BLOB_HDR_NEXT_PAGE_NO,
            );
            ready(btr_page_free_low(io, def, ext, 0))?;
            io.release_page(ext);
            page_no = next;
        }
        Ok(())
    })();
    io.commit_now()?;
    r
}

impl<IO: BtrIo + Send + ?Sized + 'static> RowPurger<IO> {
    /// `row_purge` for one undo record.
    pub fn purge_sync(&self, rec: &PurgeRec) -> Result<(), DbErr> {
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
        let Some(table) = self.env.table(pars.table_id) else { return Ok(()) };
        let clust = table.clust();
        let undo = trx_undo_rec_parse(&rec.rec, clust.n_unique())?;
        let upd: Upd = row_upd_from_undo(&table, &undo)?;
        let row = partial_row(&table, &undo);
        let mut node = Node {
            table: &table,
            r: row_ref_from_undo(&table, &undo.row_ref),
            roll_ptr: rec.roll_ptr.to_u64(),
            pcur: BtrPcur::new(&clust.def),
            found_clust: false,
        };
        let sys = &self.env.sys;
        let mut io = self.env.io.lock();
        let io = &mut *io;
        if rec_type == TRX_UNDO_DEL_MARK_REC {
            for index in table.secondaries() {
                let entry = row_build_index_entry(&row, None, index)
                    .ok_or(DbErr::Corruption)?;
                node.remove_sec(io, sys, index, &entry)?;
            }
            node.remove_clust(io)?;
        } else if updated_extern || rec_type == TRX_UNDO_UPD_EXIST_REC {
            if rec_type != TRX_UNDO_UPD_DEL_REC {
                for index in table.secondaries() {
                    if row_upd_changes_ord_field_binary(
                        &table, None, index, &upd,
                    ) {
                        let entry = row_build_index_entry(&row, None, index)
                            .ok_or(DbErr::Corruption)?;
                        node.remove_sec(io, sys, index, &entry)?;
                    }
                }
            }
            for uf in upd.fields.iter().filter(|uf| uf.new_val.ext) {
                let d = &uf.new_val.data[..uf.new_val.len];
                if d.len() < BTR_EXTERN_FIELD_REF_SIZE {
                    return Err(DbErr::Corruption);
                }
                free_extern_from_undo(
                    io,
                    &table,
                    &d[d.len() - BTR_EXTERN_FIELD_REF_SIZE..],
                )?;
            }
        }
        Ok(())
    }
}

impl<IO: BtrIo + Send + ?Sized + 'static> RowPurge for RowPurger<IO> {
    async fn purge(
        &mut self,
        rec: &PurgeRec,
        _view: &ReadView,
    ) -> Result<(), DbErr> {
        // The purge view is the transaction system's (`purge_sys->view`),
        // which the version building consults.
        self.purge_sync(rec)
    }
}
