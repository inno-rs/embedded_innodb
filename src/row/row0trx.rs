//! The transaction side of B-tree modifications made by the row layer:
//! record locks through the lock system and undo logging through the
//! transaction (`btr_cur_ins_lock_and_undo`, `btr_cur_upd_lock_and_undo`,
//! `trx_undo_report_row_operation` in 1.0.6).
//!
//! [`RowTrx`] implements [`BtrTrx`]. A lock request that has to wait is
//! kept in [`RowTrx::wait`] and the B-tree call fails with
//! [`DbErr::LockWait`]; the row operation then commits its
//! mini-transaction, waits for the lock outside of any latch and retries
//! (`ib_*_with_lock_retry` / `ib_handle_errors` of the API layer).

use std::sync::Arc;

use crate::{
    btr::{
        btr0blob::RbCtx,
        btr0cur::{BtrTrx, UndoFor},
        btr0io::BtrIo,
        btr0upd::{RollPtr, Upd},
    },
    data::data0types::DTuple,
    fsp::fsp0ahead::Ahead,
    innodb::innodb0types::{DbErr, SpaceId, TrxId},
    lock::{
        lock0lock::{LockStatus, LockSys, LockWait},
        lock0trx::{IsolationLevel, LockTrx, TrxHandle},
        lock0types::{LockIndex, PageRef},
    },
    mtr::mtr0stop::Stop,
    page::page0key::{WholeRec, page_rec_whole},
    rem::{
        rem0rec::{RecOffsets, rec_get_info_bits, rec_get_nth_field},
        rem0types::IndexDef,
    },
    row::{
        row0ext::RowExt,
        row0row::{entry_ref_undo_fields, mach_read_be, undo_field_of},
        row0types::{RowTable, dfield_bytes},
    },
    srv::PageSplit,
    trx::{
        trx0rec::{ExtPrefix, ModifyOp, ModifyRec, NewUndoRec},
        trx0report::UndoPlan,
        trx0sys::TrxSys,
        trx0trx::Trx,
    },
    ut::ut0probe::probe,
};

/// A lock-system handle on a transaction known only by its id: the
/// owner of an implicit lock found in a record's `DB_TRX_ID`. The lock
/// system keys its state by id, so this stands for the transaction.
#[derive(Debug)]
pub struct TrxById(pub u64);

impl LockTrx for TrxById {
    fn id(&self) -> TrxId {
        TrxId(self.0)
    }

    fn undo_no(&self) -> u64 {
        0
    }
}

/// The holder of an implicit lock on a record, by id: active while the
/// transaction system says so ([`LockTrx::is_active`]).
struct ImplHolder {
    id: u64,
    sys: TrxSys,
}

impl LockTrx for ImplHolder {
    fn id(&self) -> TrxId {
        TrxId(self.id)
    }

    fn undo_no(&self) -> u64 {
        0
    }

    fn is_active(&self) -> bool {
        self.sys.trx_is_active(self.id)
    }
}

/// The lock-system handle of `trx`.
pub fn trx_handle(trx: &Arc<Trx>) -> TrxHandle {
    trx.clone()
}

/// `lock_clust_rec_some_has_impl`: the active transaction whose id is the
/// record's `DB_TRX_ID`, if any (it holds an implicit X lock on the
/// record).
pub fn impl_lock_holder(
    sys: &TrxSys,
    me: &Arc<Trx>,
    rec_trx_id: u64,
) -> Option<TrxHandle> {
    if !sys.trx_is_active(rec_trx_id) {
        return None;
    }
    if rec_trx_id == me.id() {
        Some(trx_handle(me))
    } else {
        Some(Arc::new(ImplHolder { id: rec_trx_id, sys: sys.clone() }))
    }
}

/// Turns a lock request status into a result, keeping a wait.
pub fn lock_status(
    status: LockStatus,
    wait: &mut Option<LockWait>,
) -> Result<(), DbErr> {
    match status {
        LockStatus::Granted => Ok(()),
        LockStatus::Waiting(w) => {
            *wait = Some(w);
            Err(DbErr::LockWait)
        }
    }
}

/// Prefixes of externally stored ordering columns, fetched before a
/// B-tree modification (the undo log needs them while the page is
/// latched).
#[derive(Default, Debug, Clone)]
pub struct ExtPrefixes(pub Vec<(Vec<u8>, Vec<u8>)>);

impl ExtPrefixes {
    /// The prefixes `ext` that `row_build` read for `row`.
    pub fn of_row(row: &DTuple, ext: Option<&RowExt>) -> Self {
        let Some(ext) = ext else { return Self::default() };
        let local = |c: &usize| dfield_bytes(&row.fields[*c]);
        let cols = ext.cols.iter().zip(&ext.bufs);
        ExtPrefixes(
            cols.filter_map(|(c, buf)| {
                Some((local(c)?.to_vec(), buf.clone()?))
            })
            .collect(),
        )
    }
}

impl ExtPrefix for ExtPrefixes {
    fn prefix(&mut self, local: &[u8]) -> Result<Vec<u8>, DbErr> {
        self.0
            .iter()
            .find(|(l, _)| l == local)
            .map(|(_, p)| p.clone())
            .filter(|p| !p.is_empty())
            .ok_or(DbErr::Corruption)
    }
}

/// The [`BtrTrx`] of a row operation of `trx` on `table`.
pub struct RowTrx<'a> {
    /// The transaction.
    pub trx: &'a Arc<Trx>,
    /// The transaction system (for implicit locks).
    pub sys: &'a TrxSys,
    /// The lock system.
    pub lock_sys: &'a LockSys,
    /// The table the modified records belong to.
    pub table: &'a Arc<RowTable>,
    /// A lock request that has to wait, set with [`DbErr::LockWait`].
    pub wait: Option<LockWait>,
    /// A record lock that isn't free leaves no request behind: it is
    /// [`DbErr::LockWait`] without [`Self::wait`].
    pub only_now: bool,
    /// Prefixes of externally stored ordering columns for the undo log,
    /// set before the clustered index record is modified.
    pub ext: ExtPrefixes,
    /// How inserts split pages in the prefix format.
    pub page_split: PageSplit,
    /// The undo record that the mini-transaction is going to write.
    undo: Option<UndoPlan>,
}

impl<'a> RowTrx<'a> {
    /// Hooks for `trx` on `table`.
    pub fn new(
        trx: &'a Arc<Trx>,
        sys: &'a TrxSys,
        lock_sys: &'a LockSys,
        table: &'a Arc<RowTable>,
    ) -> Self {
        RowTrx {
            trx,
            sys,
            lock_sys,
            table,
            wait: None,
            only_now: false,
            ext: ExtPrefixes::default(),
            page_split: PageSplit::default(),
            undo: None,
        }
    }

    fn lock_index(index: &IndexDef) -> LockIndex {
        LockIndex { table_id: index.table_id, index_id: index.id }
    }
}

impl<IO: BtrIo + ?Sized> BtrTrx<IO> for RowTrx<'_> {
    fn undo_reserve(
        &mut self,
        io: &mut IO,
        index: &IndexDef,
        what: UndoFor<'_>,
    ) -> Result<(), Stop> {
        let rec = match what {
            UndoFor::Insert(entry) => {
                let key = entry_ref_undo_fields(entry, index.n_unique());
                let key: Vec<_> = key.collect();
                self.trx.undo_rec_of_insert(index.table_id, &key)?
            }
            UndoFor::Modify { page, rec, offsets, update, cmpl_info } => {
                let b = io.held(page)?;
                self.modify_undo_rec(
                    index, update, cmpl_info, b, rec, offsets,
                )?
            }
        };
        self.undo = Some(self.trx.undo_reserve(io, index.table_id, rec)?);
        probe!(
            locked,
            UndoPlaceFound {
                in_tree: io.index_latch(index.root_page_id()) == Some(true)
            }
        );
        Ok(())
    }

    fn undo_ahead(
        &mut self,
        ahead: &mut Ahead<'_>,
        space: SpaceId,
    ) -> Result<(), Stop> {
        match &self.undo {
            Some(plan) => plan.run_ahead(ahead, space),
            None => Ok(()),
        }
    }

    fn undo_write(&mut self, io: &mut IO) -> Result<RollPtr, DbErr> {
        let plan = self.undo.take().ok_or(DbErr::Error)?;
        Ok(self.trx.undo_write(io, plan)?.to_u64())
    }

    fn insert_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: PageRef,
        next_heap_no: usize,
    ) -> Result<bool, DbErr> {
        let check = self.lock_sys.rec_insert_check_and_lock(
            flags,
            &trx_handle(self.trx),
            page,
            next_heap_no,
            Self::lock_index(index),
        )?;
        let inherit = check.inherit;
        lock_status(check.status, &mut self.wait)?;
        Ok(inherit)
    }

    fn trx_id(&self) -> TrxId {
        TrxId(self.trx.id())
    }

    fn rb_ctx(&self) -> RbCtx {
        if self.trx.lock_inner().is_recovered {
            RbCtx::Recovery
        } else {
            RbCtx::Normal
        }
    }

    fn modify_check_and_lock(
        &mut self,
        flags: usize,
        index: &IndexDef,
        page: PageRef,
        heap_no: usize,
        rec_trx_id: Option<TrxId>,
    ) -> Result<(), DbErr> {
        let me = trx_handle(self.trx);
        let status = if index.is_clust() {
            let holder = rec_trx_id
                .and_then(|id| impl_lock_holder(self.sys, self.trx, id.0));
            self.lock_sys.clust_rec_modify_check_and_lock(
                flags,
                &me,
                page,
                heap_no,
                Self::lock_index(index),
                holder.as_ref(),
            )?
        } else {
            self.lock_sys.sec_rec_modify_check_and_lock(
                flags,
                &me,
                page,
                heap_no,
                Self::lock_index(index),
            )?
        };
        lock_status(status, &mut self.wait)
    }
}

/// What the undo record of an update or a delete mark needs of the clustered
/// index record.
pub(crate) fn modify_rec<'a>(
    table: &RowTable,
    index: &IndexDef,
    rec: &'a WholeRec<'_>,
) -> Result<ModifyRec<'a>, DbErr> {
    let clust = table.clust();
    let (b, rec, offsets) = (rec.b, rec.rec, &*rec.offsets);
    let n = offsets.n_fields();
    let fields = (0..n)
        .map(|i| {
            undo_field_of(
                rec_get_nth_field(b, rec, offsets, i),
                offsets.nth_extern(i),
            )
        })
        .collect::<Vec<_>>();
    let trx_id_pos = table
        .clust_sys_pos(crate::data::data0types::DATA_TRX_ID)
        .ok_or(DbErr::Corruption)?;
    let field_u64 = |i: usize| {
        rec_get_nth_field(b, rec, offsets, i).map_or(0, mach_read_be)
    };
    let restore = clust.restore_pos();
    let ord_part = (0..n)
        .map(|i| {
            Some(i) != restore && table.dict.cols[clust.col_no(i)].ord_part
        })
        .collect();
    let ord_fields = table
        .dict
        .cols
        .iter()
        .filter(|c| c.ord_part)
        .filter_map(|c| clust.col_pos(c.ind))
        .chain(restore)
        .collect();
    Ok(ModifyRec {
        fields,
        n_unique: index.n_unique(),
        info_bits: rec_get_info_bits(b, rec, index.comp),
        trx_id: field_u64(trx_id_pos),
        roll_ptr: field_u64(trx_id_pos + 1),
        ord_part,
        ord_fields,
    })
}

impl RowTrx<'_> {
    /// The undo record of the change of a record in the page `b`.
    fn modify_undo_rec(
        &mut self,
        index: &IndexDef,
        update: Option<&Upd>,
        cmpl_info: usize,
        b: &[u8],
        rec: usize,
        offsets: &RecOffsets,
    ) -> Result<NewUndoRec, DbErr> {
        let mut buf = Vec::new();
        let whole = page_rec_whole(b, rec, offsets, &mut buf)?;
        let rec = modify_rec(self.table, index, &whole)?;
        let positions: Vec<usize>;
        let op = match update {
            None => ModifyOp::DelMark,
            Some(u) => {
                positions = u.fields.iter().map(|f| f.field_no).collect();
                ModifyOp::Update(&positions)
            }
        };
        let (id, cmpl_info) = (index.table_id, cmpl_info as u8);
        self.trx.undo_rec_of_modify(id, &rec, op, cmpl_info, &mut self.ext)
    }
}

/// `trx->isolation_level` as the row layer sees it.
pub fn isolation(trx: &Trx) -> IsolationLevel {
    trx.isolation_level()
}
