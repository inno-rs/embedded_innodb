//! Statements of one transaction that a program polls at the same time run
//! one after the other (`trx::trx0finish`, transactions T-S12).

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use rstest::rstest;
use tokio::{join, time::timeout};

use super::{
    api0meet_tests::{
        Row, begin, create, delete, insert, rows, start, update,
    },
    *,
};
use crate::{
    buf::pool::{BufferPool, LatchMode},
    innodb::innodb0types::PageId,
    lock::lock0types::LockMode,
    row::row0test::scan,
    tests::{
        test0cancel::{Cut, drop_at},
        test0event::{ChangeUndone, CommitBegins, Recorder},
    },
};

/// Longer than any of these tests takes, but shorter than a lock wait.
const LIMIT: Duration = Duration::from_secs(20);
/// Whoever hasn't ended by then waits.
const MOMENT: Duration = Duration::from_millis(100);

fn first_rows() -> Vec<Row> {
    (0..10).map(|i| (i, i, 0)).collect()
}

fn with(more: &[Row]) -> Vec<Row> {
    let mut all = first_rows();
    all.extend_from_slice(more);
    all
}

/// `db/t` and `db/u` with ten rows each, and `db/v` without any. Another
/// transaction has the lock on row 5 of `db/t`, and has the value 70 in its
/// unique index.
async fn setup(dir: &std::path::Path) -> (Engine, Trx) {
    let e = start(dir).await;
    for (name, n) in [("db/t", 10), ("db/u", 10), ("db/v", 0)] {
        create(&e, name, true, n).await;
    }
    let holder = begin(&e).await;
    update(&e, &holder, "db/t", 5, (5, 5)).await.unwrap();
    insert(&e, &holder, "db/t", (70, 70, 0)).await.unwrap();
    (e, holder)
}

fn lock_wait_timeout(e: &Engine, secs: u64) {
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(secs)).unwrap();
}

/// Until somebody waits for a lock of the transaction from [`setup`].
async fn somebody_waits(e: &Engine) {
    while e.srv().unwrap().lock_sys.n_suspended() == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Polls `f` until it waits for a lock.
async fn until_it_waits<T: std::fmt::Debug>(
    e: &Engine,
    f: &mut (impl Future<Output = T> + Unpin),
) {
    tokio::select! {
        r = f => panic!("it doesn't wait: {r:?}"),
        () = somebody_waits(e) => {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    Insert,
    Update,
    Delete,
    Ddl,
}

/// Deletes row 5 of `name`, which the cursor has read without a lock.
async fn delete_unlocked(e: &Engine, trx: &Trx, name: &str) -> Result<()> {
    let mut c = e.open_table(name, Some(trx)).await?;
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, 5)?;
    c.moveto(&key, SrchMode::Ge).await.into_result()?;
    c.delete_row().await
}

/// A statement on `db/t` that waits for the transaction from [`setup`].
/// Before that, the insert and the update have changed the clustered index.
async fn waiting(e: &Engine, trx: &Trx, what: What) -> Result<()> {
    match what {
        What::Insert => insert(e, trx, "db/t", (30, 70, 0)).await,
        What::Update => update(e, trx, "db/t", 3, (3, 70)).await,
        What::Delete => delete_unlocked(e, trx, "db/t").await,
        What::Ddl => {
            let mut s = trx.index_schema_create("new", "db/t").await?;
            s.add_col("b", 0)?;
            trx.index_create(&s).await.map(drop)
        }
    }
}

/// A statement that waits for no lock.
async fn other(e: &Engine, trx: &Trx, what: What) -> Result<()> {
    match what {
        What::Insert => insert(e, trx, "db/u", (20, 20, 0)).await,
        What::Update => update(e, trx, "db/u", 5, (5, 50)).await,
        What::Delete => delete(e, trx, "db/u", 5).await,
        What::Ddl => trx.table_rename("db/v", "db/w").await,
    }
}

/// `db/u` or the name of `db/v` after [`other`].
async fn check_other(e: &Engine, what: What) {
    let want = match what {
        What::Insert => with(&[(20, 20, 0)]),
        What::Ddl => {
            assert_eq!(rows(e, "db/w").await, []);
            first_rows()
        }
        _ => {
            let mut all = first_rows();
            all.remove(5);
            if what == What::Update {
                all.insert(5, (5, 50, 0));
            }
            all
        }
    };
    assert_eq!(rows(e, "db/u").await, want);
}

/// The first statement fails after a second, and rolls back what it has done.
/// The other one, which has begun later, returns `Ok` and is not undone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_statement_undoes_no_other(
    #[values(What::Insert, What::Update, What::Delete, What::Ddl)] fails: What,
    #[values(What::Insert, What::Update, What::Delete, What::Ddl)] ok: What,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    lock_wait_timeout(&e, 1);
    e.cfg_set("rollback_on_timeout", CfgValue::Bool(false)).unwrap();
    let trx = begin(&e).await;
    insert(&e, &trx, "db/v", (1, 1, 0)).await.unwrap();
    delete(&e, &trx, "db/v", 1).await.unwrap();
    if fails == What::Ddl {
        trx.schema_lock_exclusive().await.unwrap();
    }
    let second = async {
        somebody_waits(&e).await;
        // So that the turn comes before this has waited for a second, too.
        tokio::time::sleep(MOMENT).await;
        other(&e, &trx, ok).await
    };
    let both = async { join!(waiting(&e, &trx, fails), second) };
    let (first, second) = timeout(LIMIT, both).await.expect("they hang");
    assert_eq!(first.unwrap_err(), DbErr::LockWaitTimeout);
    second.unwrap();
    trx.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, first_rows());
    check_other(&e, ok).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Both statements succeed. A savepoint that is taken meanwhile comes after the
/// first statement, which has begun before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_savepoint_waits_for_a_statement() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    let more = async {
        somebody_waits(&e).await;
        join!(trx.savepoint_take(b"s"), other(&e, &trx, What::Insert), async {
            tokio::time::sleep(MOMENT).await;
            holder.rollback().await
        })
    };
    // It waits before it has changed anything.
    let first = insert(&e, &trx, "db/t", (70, 71, 0));
    let both = async { join!(first, more) };
    let (first, more) = timeout(LIMIT, both).await.expect("they hang");
    first.and(more.0).and(more.1).and(more.2).unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, with(&[(70, 71, 0)]));
    assert_eq!(rows(&e, "db/u").await, first_rows());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A rollback to a savepoint waits for a statement that has begun after it,
/// and undoes all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_savepoint_rollback_waits_for_a_statement() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    other(&e, &trx, What::Insert).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    let undo = async {
        somebody_waits(&e).await;
        let end = async {
            tokio::time::sleep(MOMENT).await;
            holder.rollback().await
        };
        join!(trx.savepoint_rollback(Some(b"s")), end)
    };
    let both = async { join!(waiting(&e, &trx, What::Insert), undo) };
    let (first, undo) = timeout(LIMIT, both).await.expect("they hang");
    first.and(undo.0).and(undo.1).unwrap();
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, first_rows());
    // Nor is there an entry without a row.
    let id = e.table_get_id("db/t").await.unwrap().0;
    let srv = e.srv().unwrap().clone();
    let by_b = &srv.row_table(id).unwrap().indexes[1];
    let n = scan(&mut srv.io.mtr().await.unwrap(), by_b).await.len();
    assert_eq!(n, first_rows().len());
    check_other(&e, What::Insert).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A program has polled a statement, and then only polls others. They fail
/// after `lock_wait_timeout` and do nothing, and the transaction goes on.
/// Reads without locks don't wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forgotten_statement_ends_the_wait_of_others() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    insert(&e, &trx, "db/u", (40, 40, 0)).await.unwrap();
    {
        let mut c = e.open_table("db/u", Some(&trx)).await.unwrap();
        c.set_lock_mode(LckMode::S).await.unwrap();
        let mut forgotten = pin!(waiting(&e, &trx, What::Insert));
        until_it_waits(&e, &mut forgotten).await;
        lock_wait_timeout(&e, 1);
        for what in [What::Insert, What::Update, What::Delete, What::Ddl] {
            let r = timeout(LIMIT, other(&e, &trx, what)).await;
            let r = r.expect("it hangs").unwrap_err();
            assert_eq!(r, DbErr::LockWaitTimeout, "{what:?}");
        }
        let r = timeout(LIMIT, trx.savepoint_take(b"s")).await;
        assert_eq!(r.unwrap().unwrap_err(), DbErr::LockWaitTimeout);
        let r = timeout(LIMIT, trx.schema_lock_exclusive()).await;
        assert_eq!(r.unwrap().unwrap_err(), DbErr::LockWaitTimeout);
        // A deadlock could end the transaction.
        let r = timeout(LIMIT, c.first()).await;
        assert_eq!(r.unwrap().unwrap_err(), DbErr::LockWaitTimeout);
        lock_wait_timeout(&e, 60);
        let read = async {
            let mut c = e.open_table("db/u", Some(&trx)).await?;
            c.first().await?;
            c.next().await?;
            let mut row = c.clust_read_tuple_create();
            c.read_row(&mut row).await
        };
        timeout(LIMIT, read).await.expect("a read waits").unwrap();
        holder.rollback().await.unwrap();
        forgotten.await.unwrap();
    }
    assert_eq!(trx.state(), TrxState::Active);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, with(&[(30, 70, 0)]));
    assert_eq!(rows(&e, "db/u").await, with(&[(40, 40, 0)]));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The first statement is dropped. The next one waits until it is undone.
#[tokio::test]
async fn a_dropped_statement_keeps_its_turn_until_it_is_undone() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    let undone = events.pause_at(|_: &ChangeUndone| true);
    {
        let mut first = Box::pin(waiting(&e, &trx, What::Insert));
        until_it_waits(&e, &mut first).await;
        let mut second = pin!(other(&e, &trx, What::Insert));
        assert!(timeout(MOMENT, &mut second).await.is_err());
        drop(first);
        // Its rollback stops here for a while.
        let stopped = tokio::select! {
            r = &mut second => panic!("it doesn't wait: {r:?}"),
            s = undone.reached() => s,
        };
        assert!(timeout(MOMENT, &mut second).await.is_err());
        drop(stopped);
        timeout(LIMIT, second).await.expect("it hangs").unwrap();
    }
    trx.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, first_rows());
    check_other(&e, What::Insert).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A dropped call has ended with an error, and the transaction is gone. The next
/// statement says so, although it doesn't have to wait. The one after it starts
/// the transaction again.
#[tokio::test]
async fn the_next_statement_returns_the_error_of_a_dropped_one() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    let t = trx.itrx().unwrap();
    t.rollback(&mut e.srv().unwrap().row_env().undoer()).await.unwrap();
    let call = t.finish(async {
        tokio::task::yield_now().await;
        Err::<(), _>(crate::innodb::innodb0types::DbErr::Deadlock)
    });
    assert!(matches!(drop_at(call, 1).await, Cut::Dropped));
    t.wait_unfinished().await;
    let row = (30, 30, 0);
    let missed = insert(&e, &trx, "db/u", row).await;
    assert_eq!(missed.unwrap_err(), DbErr::Deadlock);
    insert(&e, &trx, "db/u", row).await.unwrap();
    trx.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert_eq!(rows(&e, "db/u").await, with(&[row]));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A shutdown doesn't wait for whoever waits for his turn, but ends the wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_ends_the_wait_for_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    {
        let turn = trx.turn().await.unwrap();
        let mut waits = pin!(other(&e, &trx, What::Insert));
        assert!(timeout(MOMENT, &mut waits).await.is_err());
        let down = e.clone().shutdown(ShutdownMode::Normal);
        let both = async { join!(waits, down) };
        let (r, down) = timeout(LIMIT, both).await.expect("they hang");
        assert_eq!(r.unwrap_err(), DbErr::Error);
        down.unwrap();
        drop(turn);
    }
    drop((trx, holder, e));
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/u").await, first_rows());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction with the schema latch opens a table while a statement of it
/// has taken the latch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_is_opened_during_a_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    holder.rollback().await.unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    {
        let ddl = trx.turn().await.unwrap();
        let latch = trx.take_latch();
        let mut open = pin!(e.open_table("db/u", Some(&trx)));
        assert!(timeout(MOMENT, &mut open).await.is_err());
        drop(latch);
        drop(ddl);
        timeout(LIMIT, open).await.expect("it hangs").unwrap();
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An idle transaction has the schema latch. A shutdown ends the wait of others
/// for it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_ends_the_wait_for_the_schema_latch(
    #[values("shared", "exclusive", "rename", "table", "index", "id", "lock")]
    what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let (idle, trx) = (begin(&e).await, begin(&e).await);
    let id = e.table_get_id("db/t").await.unwrap();
    {
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        match what {
            // The exclusive latch comes with the lock for DDL.
            "exclusive" | "rename" => idle.schema_lock_shared().await,
            _ => idle.schema_lock_exclusive().await,
        }
        .unwrap();
        let wait = async {
            match what {
                "shared" => trx.schema_lock_shared().await,
                "exclusive" => trx.schema_lock_exclusive().await,
                "rename" => trx.table_rename("db/v", "db/w").await,
                "table" => e.open_table("db/t", Some(&trx)).await.map(drop),
                "index" => c.open_index_using_name("by_b").await.map(drop),
                "id" => e.index_get_id("db/none", "by_b").await.map(drop),
                _ => trx.table_lock(id, LckMode::Is).await,
            }
        };
        let mut wait = pin!(wait);
        assert!(timeout(MOMENT, &mut wait).await.is_err());
        let down = e.clone().shutdown(ShutdownMode::Normal);
        let both = async { join!(wait, down) };
        let (r, down) = timeout(LIMIT, both).await.expect("they hang");
        assert_eq!(r.unwrap_err(), DbErr::Interrupted);
        down.unwrap();
    }
    drop((idle, trx, holder));
}

/// Somebody loads a table, for which it needs the dictionary mutex. Others open
/// the tables that are loaded meanwhile, but not one that a DDL may be changing.
#[rstest]
#[tokio::test]
async fn a_table_is_opened_while_another_is_loaded(
    #[values("name", "id", "index", "lock")] what: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let dict = &e.srv().unwrap().dict;
    let trx = begin(&e).await;
    let id = e.table_get_id("db/u").await.unwrap();
    {
        let c = e.open_table("db/u", Some(&trx)).await.unwrap();
        let shared = c.live.as_ref().unwrap().rt.dict.shared.clone();
        let open = async || match what {
            "name" => e.open_table("db/u", Some(&trx)).await.map(drop),
            "id" => e.open_table_using_id(id, None).await.map(drop),
            "index" => c.open_index_using_name("by_b").await.map(drop),
            _ => trx.table_lock(id, LckMode::Is).await,
        };
        let load = dict.mutex_enter().await;
        timeout(LIMIT, open()).await.expect("it waits").unwrap();
        drop(load);
        let ddl = dict.mutex_enter_to_change().await;
        assert!(timeout(MOMENT, open()).await.is_err());
        drop(ddl);
        timeout(LIMIT, open()).await.expect("it hangs").unwrap();
        assert_eq!(shared.n_handles_opened(), 1);
    }
    trx.commit().await.unwrap();
    holder.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The undo of a DDL turns its exclusive schema latch into the shared one. From
/// then on the tables aren't being changed any more, and others open them without
/// the dictionary mutex, also while somebody waits for the exclusive latch.
#[tokio::test]
async fn a_table_is_opened_after_the_undo_of_a_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", true, 1).await;
    let dict = &e.srv().unwrap().dict;
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/t", "db/u").await.unwrap();
    trx.schema_unlock().await.unwrap();
    trx.schema_lock_shared().await.unwrap();
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    assert!(trx.schema_lock_is_shared());
    let load = timeout(LIMIT, dict.mutex_enter()).await.expect("it is kept");
    let mut change = Box::pin(dict.lock_data_dictionary());
    assert!(timeout(MOMENT, &mut change).await.is_err());
    let open = timeout(LIMIT, e.open_table("db/t", None));
    drop(open.await.expect("it waits for the mutex").unwrap());
    drop(load);
    trx.commit().await.unwrap();
    drop(timeout(LIMIT, change).await.expect("the latch is kept"));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Nobody finds a table that isn't committed. Afterwards the first one who opens
/// it asks whether its transaction has ended, and the others don't have to.
#[tokio::test]
async fn a_table_forgets_the_transaction_that_created_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", true, 1).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_rename("db/t", "db/u").await.unwrap();
    trx.schema_unlock().await.unwrap();
    for _ in 0..2 {
        let r = e.open_table("db/u", None).await.map(drop);
        assert_eq!(r.unwrap_err(), DbErr::TableNotFound);
        e.open_table("db/u", Some(&trx)).await.unwrap();
    }
    trx.commit().await.unwrap();
    let c = e.open_table("db/u", None).await.unwrap();
    assert_eq!(c.live.as_ref().unwrap().rt.dict.shared.ddl_trx(), 0);
    drop(c);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two calls of a transaction wait for the dictionary mutex, which somebody
/// else has: one takes the schema latch, and the other opens a table or an
/// index. The first one gets the mutex and keeps it.
#[rstest]
#[tokio::test]
async fn a_table_is_opened_while_the_latch_is_taken(
    #[values(false, true)] index: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    {
        let c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let other = e.srv().unwrap().dict.mutex_enter_to_change().await;
        let open = async {
            match index {
                true => c.open_index_using_name("by_b").await,
                false => e.open_table("db/u", Some(&trx)).await,
            }
        };
        let end = async {
            tokio::time::sleep(MOMENT).await;
            drop(other);
        };
        let all = async { join!(trx.schema_lock_exclusive(), open, end) };
        let (latch, open, ()) = timeout(LIMIT, all).await.expect("they hang");
        latch.unwrap();
        open.unwrap();
        assert!(trx.schema_lock_is_exclusive());
    }
    trx.commit().await.unwrap();
    holder.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A DROP INDEX has given the schema latch back while it waits for a lock. Then
/// a call of the same transaction that opens a table waits for the dictionary
/// mutex, which somebody else has, and the DROP INDEX gets it first.
#[tokio::test]
async fn a_table_is_opened_while_a_ddl_waits_for_a_lock() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let id = e.index_get_id("db/t", "by_b").await.unwrap();
    {
        let mut ddl = pin!(trx.index_drop(id));
        until_it_waits(&e, &mut ddl).await;
        let other = e.srv().unwrap().dict.mutex_enter_to_change().await;
        holder.rollback().await.unwrap();
        // Now it has the lock, and waits for the mutex.
        assert!(timeout(MOMENT, &mut ddl).await.is_err());
        let mut open = pin!(e.open_table("db/t", Some(&trx)));
        assert!(timeout(MOMENT, &mut open).await.is_err());
        drop(other);
        let both = async { join!(ddl, open) };
        let (ddl, open) = timeout(LIMIT, both).await.expect("they hang");
        ddl.unwrap();
        open.unwrap();
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// In C, another thread can end a transaction when a call has begun and doesn't
/// have its turn yet (tables G12). The call takes no latch or lock then, which
/// nobody would give back, and doesn't start the transaction again.
#[tokio::test]
async fn no_call_uses_a_transaction_that_has_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    holder.rollback().await.unwrap();
    let id = e.table_get_id("db/t").await.unwrap();
    let old = begin(&e).await;
    old.savepoint_take(b"s").await.unwrap();
    let t = old.trx.clone().unwrap();
    let new = old.hand_over().await;
    let refused = async || {
        let level = TrxLevel::RepeatableRead;
        for r in [
            old.schema_lock_shared().await,
            old.schema_lock_exclusive().await,
            old.schema_unlock().await,
            old.savepoint_rollback(Some(b"s")).await,
            old.table_lock(id, LckMode::Ix).await,
            old.table_rename("db/v", "db/w").await,
            old.table_drop("db/v").await,
            old.start(level).await,
        ] {
            assert_eq!(r.unwrap_err(), DbErr::Error);
        }
    };
    refused().await;
    new.commit().await.unwrap();
    refused().await;
    // A read without locks may be past all checks of the call.
    assert!(t.start_if_not_started().await.is_err());
    let srv = e.srv().unwrap();
    let handle = crate::row::row0trx::trx_handle(&t);
    let r = srv.lock_sys.lock_table(0, &handle, id.0, LockMode::IX);
    assert!(r.is_err(), "a lock that nobody gives back");
    let other = begin(&e).await;
    other.schema_lock_exclusive().await.unwrap();
    let mut c = e.open_table("db/t", Some(&other)).await.unwrap();
    timeout(LIMIT, c.lock(LckMode::X)).await.expect("a lock is left").unwrap();
    drop(c);
    other.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A commit is dropped while it waits for the page of its undo log, and then the
/// task that finishes it panics before anything is in the log (tables G10).
/// Nobody else has the transaction any more, so that task rolls it back.
#[tokio::test]
async fn a_dropped_commit_that_panics_is_rolled_back() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    holder.rollback().await.unwrap();
    let trx = begin(&e).await;
    insert(&e, &trx, "db/t", (80, 80, 0)).await.unwrap();
    let page = {
        let logs = trx.itrx().unwrap().undo_logs();
        let undo = logs.insert_undo.as_ref().unwrap();
        PageId { space_id: undo.space, page_no: undo.hdr_page_no }
    };
    let pool = &e.srv().unwrap().stack.pool;
    let held = pool.try_get(page, LatchMode::Shared).unwrap();
    assert!(timeout(MOMENT, trx.commit()).await.is_err(), "it doesn't wait");
    let panicked = Arc::new(AtomicBool::new(false));
    let first = panicked.clone();
    // The rollback ends with a commit, too.
    let _pause = events.pause_at(move |c: &CommitBegins| {
        assert!(!c.has_pages || first.swap(true, SeqCst), "on purpose");
        false
    });
    drop(held);
    tokio::time::sleep(MOMENT).await;
    assert!(panicked.load(SeqCst));
    let other = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&other)).await.unwrap();
    timeout(LIMIT, c.lock(LckMode::X)).await.expect("a lock is left").unwrap();
    drop(c);
    other.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, first_rows());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A rollback panics after one of its changes. Nobody else can end the
/// transaction, so it is tried again, and no change and no lock is left.
#[rstest]
#[tokio::test]
async fn a_rollback_that_panics_is_tried_again(
    #[values("rollback", "release", "drop", "savepoint", "dropped call")]
    how: &str,
    #[values(1, 3)] at: usize,
    #[values(false, true)] ddl: bool,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    holder.rollback().await.unwrap();
    let trx = begin(&e).await;
    if ddl {
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_rename("db/v", "db/w").await.unwrap();
    }
    trx.savepoint_take(b"s").await.unwrap();
    for id in 80..83 {
        insert(&e, &trx, "db/t", (id, id, 0)).await.unwrap();
    }
    update(&e, &trx, "db/t", 3, (90, 90)).await.unwrap();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = seen.clone();
    let _pause = events.pause_at(move |_: &ChangeUndone| {
        assert!(n.fetch_add(1, SeqCst) != at, "on purpose");
        false
    });
    match how {
        "drop" => drop(trx),
        "dropped call" => {
            // The background finishes it, and panics there.
            let first = events.pause_at(|_: &ChangeUndone| true);
            let mut call = Box::pin(trx.rollback());
            let stopped = tokio::select! {
                r = &mut call => panic!("it doesn't stop: {r:?}"),
                s = first.reached() => s,
            };
            drop(call);
            drop(stopped);
        }
        _ => {
            let how = how.to_owned();
            let call = tokio::spawn(async move {
                match how.as_str() {
                    "rollback" => trx.rollback().await.unwrap(),
                    "release" => trx.release().await.unwrap(),
                    _ => trx.savepoint_rollback(Some(b"s")).await.unwrap(),
                }
            });
            assert!(call.await.unwrap_err().is_panic());
        }
    }
    let end = async {
        while !e.srv().unwrap().trx_sys.trx_list().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let ended = timeout(LIMIT / 2, end).await;
    assert!(seen.load(SeqCst) > at);
    assert!(ended.is_ok(), "the transaction stays open");
    let other = begin(&e).await;
    other.schema_lock_exclusive().await.unwrap();
    let mut c = e.open_table("db/t", Some(&other)).await.unwrap();
    timeout(LIMIT, c.lock(LckMode::X)).await.expect("a lock is left").unwrap();
    drop(c);
    other.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await, first_rows());
    assert_eq!(rows(&e, "db/v").await, []);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Each try of a rollback panics. After the second one the transaction stays
/// open, and the log says so. The next start rolls it back.
#[tokio::test]
async fn a_rollback_that_always_panics_is_given_up() {
    #[derive(Clone, Default)]
    struct Log(Arc<parking_lot::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _log = tracing::subscriber::set_default(sub);
    let events = Recorder::default();
    let listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, holder) = setup(dir.path()).await;
    holder.rollback().await.unwrap();
    let trx = begin(&e).await;
    for id in 80..90 {
        insert(&e, &trx, "db/t", (id, id, 0)).await.unwrap();
    }
    let id = trx.trx.as_ref().unwrap().id();
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = tries.clone();
    let _pause = events.pause_at(move |_: &ChangeUndone| {
        n.fetch_add(1, SeqCst);
        panic!("on purpose")
    });
    drop(trx);
    let last = format!("rollback of transaction {id} has panicked again");
    let logged = || String::from_utf8_lossy(&log.0.lock()).contains(&last);
    let given_up = async {
        while !logged() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(LIMIT, given_up).await.expect("nothing in the log");
    tokio::time::sleep(5 * MOMENT).await;
    assert_eq!(tries.load(SeqCst), 2);
    assert!(e.srv().unwrap().trx_sys.trx_is_active(id));
    let down = e.shutdown(ShutdownMode::Normal);
    timeout(LIMIT, down).await.expect("it hangs").unwrap();

    drop(listening);
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await, first_rows());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
