#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pretty_assertions::assert_eq;
    use rstest::{fixture, rstest};

    use crate::{
        innodb::innodb0types::TrxId,
        lock::lock0types::LockId,
        trx::{
            trx0trx::{ChangedTables, Trx},
            trx0types::TrxQueState,
        },
    };

    /// With more tables than places, the count of a table may be too high, but
    /// never too low. The tables that were changed last have the right one.
    #[test]
    fn the_last_changes_of_many_tables() {
        for n_tables in [1, 8, 9, 100, 3000] {
            let mut tables = ChangedTables::default();
            let mut last = vec![0; n_tables];
            let mut recent: Vec<usize> = Vec::new();
            let mut x = 1_u64;
            for n in 1..=5000 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                let t = (x >> 33) as usize % n_tables;
                tables.add(t as u64 + 1);
                last[t] = n;
                recent.retain(|r| *r != t);
                recent.push(t);
                if recent.len() > 8 {
                    recent.remove(0);
                }
                for (t, last) in last.iter().enumerate().take(20) {
                    assert!(tables.last_change(t as u64 + 1) >= *last);
                }
                for t in &recent {
                    assert_eq!(tables.last_change(*t as u64 + 1), last[*t]);
                }
            }
            // A table that was never changed.
            let other = tables.last_change(1 << 40);
            assert_eq!(other == 0, n_tables <= 8);
        }
    }

    /// Commits of several rollback segments can come in any order.
    #[test]
    fn the_commit_log_is_in_lsn_order() {
        use crate::trx::trx0sys::{CommitEntry, TrxSysState};
        let mut st = TrxSysState::default();
        for (i, lsn) in [20, 50, 30, 60, 10, 60, 70].into_iter().enumerate() {
            let trx_id = i as u64 + 1;
            st.log_commit(CommitEntry { lsn, trx_id, trx_no: trx_id });
            assert!(st.commit_log.iter().is_sorted_by_key(|e| e.lsn));
        }
        let ids: Vec<_> = st.commit_log.iter().map(|e| e.trx_id).collect();
        assert_eq!(ids, [5, 1, 3, 2, 6, 4, 7]);
    }

    #[fixture]
    fn trx() -> Arc<Trx> {
        Arc::new(Trx::new(TrxId(1)))
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_new() {
        let trx = Trx::new(TrxId(42));

        // Verify the transaction has the expected ID
        assert_eq!(trx.trx_get_id(), TrxId(42));

        // Verify the transaction is in the running state
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueRunning);

        // Verify the transaction is not marked as deadlocked
        assert!(!trx.trx_is_deadlock_mark());

        // Verify the transaction is not waiting for any lock
        assert_eq!(trx.get_wait_lock(), None);
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_get_id(trx: Arc<Trx>) {
        // Verify the transaction ID is as expected
        assert_eq!(trx.trx_get_id(), TrxId(1));
    }

    #[rstest]
    #[tokio::test]
    async fn test_set_wait_lock(trx: Arc<Trx>) {
        // Initially, the transaction should not be waiting for any lock
        assert_eq!(trx.get_wait_lock(), None);

        // Set a wait lock
        let lock_id = LockId(42);
        trx.set_wait_lock(Some(lock_id));

        // Verify the wait lock is set correctly
        assert_eq!(trx.get_wait_lock(), Some(lock_id));

        // Clear the wait lock
        trx.set_wait_lock(None);

        // Verify the wait lock is cleared
        assert_eq!(trx.get_wait_lock(), None);
    }

    #[rstest]
    #[tokio::test]
    async fn test_get_wait_lock(trx: Arc<Trx>) {
        // Initially, the transaction should not be waiting for any lock
        assert_eq!(trx.get_wait_lock(), None);

        // Set a wait lock
        let lock_id = LockId(42);
        trx.set_wait_lock(Some(lock_id));

        // Verify the wait lock is set correctly
        assert_eq!(trx.get_wait_lock(), Some(lock_id));
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_get_que_state(trx: Arc<Trx>) {
        // Initially, the transaction should be in the running state
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueRunning);

        // Change the state
        trx.trx_set_que_state(TrxQueState::TrxQueLockWait);

        // Verify the state is changed
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueLockWait);
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_set_que_state(trx: Arc<Trx>) {
        // Initially, the transaction should be in the running state
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueRunning);

        // Change the state to lock wait
        trx.trx_set_que_state(TrxQueState::TrxQueLockWait);

        // Verify the state is changed to lock wait
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueLockWait);

        // Change the state back to running
        trx.trx_set_que_state(TrxQueState::TrxQueRunning);

        // Verify the state is changed back to running
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueRunning);
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_is_deadlock_mark(trx: Arc<Trx>) {
        // Initially, the transaction should not be marked as deadlocked
        assert!(!trx.trx_is_deadlock_mark());

        // Mark the transaction as deadlocked
        trx.trx_set_deadlock_mark(true);

        // Verify the transaction is marked as deadlocked
        assert!(trx.trx_is_deadlock_mark());
    }

    #[rstest]
    #[tokio::test]
    async fn test_trx_set_deadlock_mark(trx: Arc<Trx>) {
        // Initially, the transaction should not be marked as deadlocked
        assert!(!trx.trx_is_deadlock_mark());

        // Mark the transaction as deadlocked
        trx.trx_set_deadlock_mark(true);

        // Verify the transaction is marked as deadlocked
        assert!(trx.trx_is_deadlock_mark());

        // Unmark the transaction
        trx.trx_set_deadlock_mark(false);

        // Verify the transaction is not marked as deadlocked
        assert!(!trx.trx_is_deadlock_mark());
    }

    #[rstest]
    #[tokio::test]
    async fn test_add_and_remove_lock(trx: Arc<Trx>) {
        let lock_id = LockId(42);

        // Add a lock to the transaction
        trx.add_lock(lock_id);

        // Remove the lock from the transaction
        trx.remove_lock(lock_id);

        // Adding the same lock again should succeed
        // (if remove_lock worked correctly)
        trx.add_lock(lock_id);
    }

    #[rstest]
    #[tokio::test]
    #[should_panic(expected = "assertion failed")]
    async fn test_remove_non_existent_lock(trx: Arc<Trx>) {
        // Attempt to remove a lock that doesn't exist
        // This should panic with an assertion failure
        trx.remove_lock(LockId(42));
    }

    #[rstest]
    #[tokio::test]
    #[should_panic(expected = "assertion failed")]
    async fn test_add_existing_lock(trx: Arc<Trx>) {
        let lock_id = LockId(42);

        // Add a lock to the transaction
        trx.add_lock(lock_id);

        // Attempt to add the same lock again
        // This should panic with an assertion failure
        trx.add_lock(lock_id);
    }

    #[rstest]
    #[tokio::test]
    async fn test_end_lock_wait(trx: Arc<Trx>) {
        // Set the transaction state to lock wait
        trx.trx_set_que_state(TrxQueState::TrxQueLockWait);

        // End the lock wait
        trx.end_lock_wait();

        // Verify the transaction state is changed to running
        assert_eq!(trx.trx_get_que_state(), TrxQueState::TrxQueRunning);
    }

    #[rstest]
    #[tokio::test]
    #[should_panic(expected = "assertion failed")]
    async fn test_end_lock_wait_not_in_lock_wait_state(trx: Arc<Trx>) {
        // The transaction is already in the running state
        // Calling end_lock_wait should panic with an assertion failure
        trx.end_lock_wait();
    }
}
