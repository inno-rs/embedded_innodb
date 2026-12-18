//! Small transaction types (`include/trx0types.h`).

/// The internal error type of the transaction subsystem, re-exported for
/// implementors of its hook traits.
pub use crate::innodb::innodb0types::DbErr;

/// Undo record number (`undo_no_t`).
pub type UndoNo = u64;

/// Transaction state (`trx->conc_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum TrxState {
    /// `TRX_NOT_STARTED`.
    #[default]
    NotStarted,
    /// `TRX_ACTIVE`.
    Active,
    /// `TRX_COMMITTED_IN_MEMORY`: committed, locks released, cleanup of
    /// the undo logs in progress.
    CommittedInMemory,
    /// `TRX_PREPARED`: XA prepared.
    Prepared,
}

/// A savepoint: the undo number to roll back to (`trx_savept_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct TrxSavept {
    /// `least_undo_no`: records with undo numbers `>=` this are rolled
    /// back.
    pub least_undo_no: UndoNo,
}

/// The kind of dictionary operation a transaction performs
/// (`trx_dict_op_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum TrxDictOp {
    /// `TRX_DICT_OP_NONE`.
    #[default]
    None,
    /// `TRX_DICT_OP_TABLE`: the table is dropped if the transaction is
    /// rolled back at recovery.
    Table,
    /// `TRX_DICT_OP_INDEX`: the table is not dropped at recovery.
    Index,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
pub enum TrxQueState {
    /// The Transaction is running.
    #[default]
    TrxQueRunning,
    /// The Transaction is waiting for a lock.
    TrxQueLockWait,
    /// The Transaction is rolling back.
    TrxQueRollingBack,
    /// The Transaction is committing.
    TrxQueCommitting,
}
