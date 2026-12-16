pub type UndoNo = u64;
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
pub enum TrxStatus {
    TrxNotStarted,
    TrxActive,
    TrxCommittedInMemory,
    TrxPrepared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
pub enum TrxQueState {
    /// The Transaction is running.
    TrxQueRunning,
    /// The Transaction is waiting for a lock.
    TrxQueLockWait,
    /// The Transaction is rolling back.
    TrxQueRollingBack,
    /// The Transaction is committing.
    TrxQueCommitting,
}

pub struct UndoRecord {}

impl UndoRecord {
    pub fn new() -> Self {
        Self {}
    }
}
