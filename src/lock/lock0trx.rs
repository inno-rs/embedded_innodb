//! What the lock system needs from a transaction.
//!
//! The lock system keeps all of its per-transaction state itself (the
//! list of lock structs, `wait_lock`, the deadlock mark, the "chosen as
//! deadlock victim" flag and the wait slot the suspended future parks
//! on), keyed by [`LockTrx::id`]. A transaction only has to answer the
//! few questions below, so the trx layer can implement [`LockTrx`] on
//! whatever its transaction object becomes.
//!
//! Latch order: the lock system calls these methods while it holds its
//! internal mutex, so an implementation must not call back into the
//! lock system, and must not hold its own latch while calling the lock
//! system.

use std::sync::Arc;

use crate::{innodb::innodb0types::TrxId, trx::trx0trx::Trx};

/// Transaction isolation level, as far as locking cares
/// (`trx->isolation_level`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IsolationLevel {
    /// `TRX_ISO_READ_UNCOMMITTED`
    ReadUncommitted,
    /// `TRX_ISO_READ_COMMITTED`
    ReadCommitted,
    /// `TRX_ISO_REPEATABLE_READ`
    #[default]
    RepeatableRead,
    /// `TRX_ISO_SERIALIZABLE`
    Serializable,
}

/// The transaction interface of the lock system.
pub trait LockTrx: Send + Sync + 'static {
    /// `trx->id`. Two handles with the same id are the same transaction.
    fn id(&self) -> TrxId;

    /// `trx->undo_no`: number of undo records written so far. Together
    /// with the number of lock structs it is `TRX_WEIGHT`, which picks
    /// the deadlock victim.
    fn undo_no(&self) -> u64;

    /// `trx->isolation_level`. Under READ COMMITTED, X locks are not
    /// inherited as gap locks when a record is removed.
    fn isolation_level(&self) -> IsolationLevel {
        IsolationLevel::RepeatableRead
    }

    /// `trx->client_thd != NULL` in `trx_weight_cmp`: a transaction that
    /// may have edited non-transactional tables is heavier than one that
    /// has not, whatever their undo counts.
    fn edits_nontrans_tables(&self) -> bool {
        false
    }

    /// Whether the transaction is still active (`trx_is_active`), asked
    /// under the lock system mutex before an implicit lock is made
    /// explicit: a transaction that committed after its record was read
    /// has released its locks and must not get a new one.
    fn is_active(&self) -> bool {
        true
    }

    /// Whether the transaction has released its locks, or is about to. Asked
    /// under the lock system mutex: nobody would release another lock.
    fn has_ended(&self) -> bool {
        false
    }
}

/// Shared handle on a transaction, as stored by the lock system.
pub type TrxHandle = Arc<dyn LockTrx>;

impl LockTrx for Trx {
    fn id(&self) -> TrxId {
        self.trx_get_id()
    }

    fn undo_no(&self) -> u64 {
        self.get_undo_no()
    }

    fn isolation_level(&self) -> IsolationLevel {
        Trx::isolation_level(self)
    }

    fn has_ended(&self) -> bool {
        Trx::has_ended(self)
    }
}
