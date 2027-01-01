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

use crate::{
    innodb::innodb0types::TrxId,
    lock::lock0types::LockMode,
    trx::trx0trx::Trx,
    ut::ut0sync::{AtomicU64, Ordering},
};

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

/// The granted locks on tables that a transaction knows it has, so it doesn't
/// need the mutex of the lock system to ask for one again. Only the lock system
/// writes it, with its mutex, when it grants or removes the lock. So a lock is
/// never here before it is granted, or after it is gone. It can be missing: then
/// the transaction has to ask.
#[derive(Debug, Default)]
pub struct TableLocks([AtomicU64; 4]);

/// The bits of the modes in an entry. The id of the table is above them.
const MODE_BITS: u32 = 5;

impl TableLocks {
    fn of(&self, table_id: u64) -> Option<&AtomicU64> {
        self.0.iter().find(|e| {
            let e = e.load(Ordering::Acquire);
            e != 0 && e >> MODE_BITS == table_id
        })
    }

    /// Whether it has a lock on the table that is at least as strong as `mode`.
    pub(crate) fn has(&self, table_id: u64, mode: LockMode) -> bool {
        use LockMode::{AutoInc, IS, IX, S, X};
        // One read for the table and the modes: they belong together.
        self.0.iter().any(|e| {
            let e = e.load(Ordering::Acquire);
            e >> MODE_BITS == table_id
                && [IX, X, IS, S, AutoInc]
                    .iter()
                    .any(|m| e & bit(*m) != 0 && m.stronger_or_eq(mode))
        })
    }

    /// `mode` has been granted. If there is no room, it isn't remembered, and
    /// neither is `LOCK_NONE`, which 1.0.6 lets a client ask for.
    pub(super) fn add(&self, table_id: u64, mode: LockMode) {
        let fits = table_id < 1 << (u64::BITS - MODE_BITS);
        if !fits || mode == LockMode::None {
            return;
        }
        let free = || self.0.iter().find(|e| e.load(Ordering::Acquire) == 0);
        if let Some(e) = self.of(table_id).or_else(free) {
            let modes = e.load(Ordering::Acquire) | bit(mode);
            e.store(table_id << MODE_BITS | modes, Ordering::Release);
        }
    }

    /// A lock in `mode` is removed.
    pub(super) fn remove(&self, table_id: u64, mode: LockMode) {
        if mode != LockMode::None
            && let Some(e) = self.of(table_id)
        {
            let left = e.load(Ordering::Acquire) & !bit(mode);
            let has_any = left & ((1 << MODE_BITS) - 1) != 0;
            e.store(if has_any { left } else { 0 }, Ordering::Release);
        }
    }

    /// An error if it has a lock for which `is_granted` is false.
    pub(super) fn check(
        &self,
        is_granted: impl Fn(u64, LockMode) -> bool,
    ) -> Result<(), String> {
        for e in self.0.iter().map(|e| e.load(Ordering::Acquire)) {
            for mode in (0..MODE_BITS).map(LockMode::from_type_mode) {
                let table = e >> MODE_BITS;
                if e & bit(mode) != 0 && !is_granted(table, mode) {
                    return Err(format!("no {mode} lock on table {table}"));
                }
            }
        }
        Ok(())
    }

    /// All locks are removed.
    pub(super) fn clear(&self) {
        for e in &self.0 {
            e.store(0, Ordering::Release);
        }
    }
}

fn bit(mode: LockMode) -> u64 {
    1 << mode as u64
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

    /// Where the lock system notes the granted locks on tables.
    fn table_locks(&self) -> Option<&TableLocks> {
        None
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

    fn table_locks(&self) -> Option<&TableLocks> {
        Some(&self.table_locks)
    }
}
