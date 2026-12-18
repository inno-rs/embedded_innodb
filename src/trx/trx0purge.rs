//! Purge (`trx/trx0purge.c`): the history list of committed update undo
//! logs.
//!
//! INTERIM(P4): raw, unlogged page writes through [`FspIo`] (resolved Q14).

use crate::{
    fil::fil0types::FILL_NULL,
    fsp::fsp0io::FspIo,
    fut::fut0lst::{FilAddr, flst_add_first},
    innodb::innodb0types::DbErr,
    trx::{
        trx0rseg::{RsegHeader, TRX_RSEG, TRX_RSEG_HISTORY, TrxRseg},
        trx0undo::{
            TRX_UNDO_HISTORY_NODE, TrxUndo, TrxUndoState, undo_page_mut,
        },
    },
};

/// `trx_purge_add_update_undo_to_history`: puts the update undo log of a
/// committing transaction with number `trx_no` first in the history list
/// of its rollback segment, writes the trx number and the delete-mark flag
/// into its header, and, if the segment will not be reused, frees its
/// rollback segment slot and adds its pages to the history size. The
/// caller increments `trx_sys->rseg_history_len`.
pub fn trx_purge_add_update_undo_to_history<IO: FspIo + ?Sized>(
    io: &mut IO,
    rseg: &mut TrxRseg,
    undo: &TrxUndo,
    trx_no: u64,
) -> Result<(), DbErr> {
    let space = rseg.space;
    if undo.state != TrxUndoState::Cached {
        let mut h =
            RsegHeader::new_checked(io.page_mut(space, rseg.page_no)?)?;
        h.set_undo_slot(undo.id, FILL_NULL);
        let n = h.history_size();
        h.set_history_size(n + undo.size);
    }
    flst_add_first(
        io,
        space,
        FilAddr::new(rseg.page_no, TRX_RSEG + TRX_RSEG_HISTORY),
        FilAddr::new(
            undo.hdr_page_no,
            undo.hdr_offset + TRX_UNDO_HISTORY_NODE,
        ),
    )?;
    {
        let mut p = undo_page_mut(io, undo.space, undo.hdr_page_no)?;
        let mut h = p.log_header_mut(undo.hdr_offset)?;
        h.set_trx_no(trx_no);
        if !undo.del_marks {
            h.set_del_marks(false);
        }
    }
    if rseg.last_page_no == FILL_NULL {
        rseg.last_page_no = undo.hdr_page_no;
        rseg.last_offset = undo.hdr_offset;
        rseg.last_trx_no = trx_no;
        rseg.last_del_marks = undo.del_marks;
    }
    Ok(())
}
