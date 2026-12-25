//! Changes through a cursor that has read its row without an X lock: they take
//! the lock, and the row may have changed since the read.

use std::time::Duration;

use rstest::rstest;
use tokio::{task::JoinHandle, time::timeout};

use super::{
    api0lsn_tests::config_in,
    api0meet_tests::{
        Row, begin, create, find, insert, row_of, rows, start, waits,
    },
    *,
};
use crate::tests::test0event::{ChangeLocksRow, DirtyReadAgain, Recorder};

/// A change of one column, or of the whole row.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    B,
    Grow,
    Shrink,
    Move,
    Delete,
}

const CHANGES: [Change; 5] =
    [Change::B, Change::Grow, Change::Shrink, Change::Move, Change::Delete];

impl Change {
    /// The row after the change by number `by`, if it is still there.
    fn of(self, (a, b, len): Row, by: u32) -> Option<Row> {
        match self {
            Change::B => Some((a, 10_000 * by + a, len)),
            Change::Grow => Some((a, b, 30_000 + by as usize)),
            Change::Shrink => Some((a, b, by as usize)),
            Change::Move => Some((10_000 * by + a, b, len)),
            Change::Delete => None,
        }
    }

    /// Does it to the row that `c` is on, which the cursor has read as `old`.
    async fn run(
        self,
        c: &mut Cursor<'_>,
        old: &Tuple,
        by: u32,
    ) -> Result<()> {
        let Some((a, b, len)) = self.of(row_of(old), by) else {
            return c.delete_row().await;
        };
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, a)?;
        new.write_u32(1, b)?;
        let old_v = old.col_get_value(2)?.unwrap();
        let v = vec![by as u8; len];
        let same = matches!(self, Change::B | Change::Move);
        new.col_set_value(2, Some(if same { old_v } else { &v }))?;
        c.update_row(old, &new).await
    }
}

/// The row that `c` is on.
async fn row_at(c: &mut Cursor<'_>) -> Tuple {
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    row
}

/// Goes to row `a` and reads it, without a lock unless the cursor has a lock
/// mode.
async fn read(c: &mut Cursor<'_>, a: u32) -> Result<Tuple> {
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, a)?;
    // After an exact search without a lock nothing can be changed.
    c.set_match_mode(MatchMode::Closest);
    c.moveto(&key, SrchMode::Ge).await.into_result()?;
    let row = row_at(c).await;
    assert_eq!(row.read_u32(0)?, Some(a));
    Ok(row)
}

/// Does `change` to row `a` with an X lock.
async fn locked_change(e: &Engine, trx: &Trx, a: u32, change: Change) {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    find(&mut c, a).await.unwrap();
    let old = row_at(&mut c).await;
    change.run(&mut c, &old, 1).await.unwrap();
}

/// How the transaction ends that has changed the row first.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// Before the second one changes the row.
    Before,
    Commit,
    Rollback,
}

/// Somebody changes a row after a cursor has read it, and the cursor then
/// changes it too. It waits, and changes the row as it is then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_meets_a_newer_row() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let mut cases = Vec::new();
    for first in CHANGES {
        for second in CHANGES {
            for end in [End::Before, End::Commit, End::Rollback] {
                cases.push((first, second, end));
            }
        }
    }
    let mut want = Vec::new();
    let trx = begin(&e).await;
    for (n, _) in cases.iter().enumerate() {
        // Every second one begins with a value in pages of its own.
        let row = (2 * n as u32, n as u32, [100, 20_000][n % 2]);
        insert(&e, &trx, "db/t", row).await.unwrap();
        insert(&e, &trx, "db/t", (row.0 + 1, 0, 0)).await.unwrap();
        want.push((row.0 + 1, 0, 0));
    }
    trx.commit().await.unwrap();
    for (n, (first, second, end)) in cases.into_iter().enumerate() {
        let what = format!("{first:?}, {end:?}, then {second:?}");
        let old = (2 * n as u32, n as u32, [100, 20_000][n % 2]);
        let a = old.0;
        let (ready, is_ready) = tokio::sync::oneshot::channel();
        let (go, may_go) = tokio::sync::oneshot::channel();
        let e2 = e.clone();
        let task = tokio::spawn(async move {
            let trx = begin(&e2).await;
            let mut c = e2.open_table("db/t", Some(&trx)).await?;
            let old = read(&mut c, a).await?;
            ready.send(()).unwrap();
            may_go.await.unwrap();
            let r = second.run(&mut c, &old, 2).await;
            drop(c);
            trx.commit().await?;
            r
        });
        is_ready.await.unwrap();
        let trx = begin(&e).await;
        locked_change(&e, &trx, a, first).await;
        let now =
            if end == End::Rollback { Some(old) } else { first.of(old, 1) };
        if end == End::Before {
            trx.commit().await.unwrap();
            go.send(()).unwrap();
        } else {
            go.send(()).unwrap();
            assert!(waits(&e, &task, 1).await, "{what}: no wait");
            // It holds no latch: others can change the next row.
            let other = begin(&e).await;
            let next = locked_change(&e, &other, a + 1, Change::B);
            timeout(Duration::from_secs(10), next).await.expect(&what);
            other.rollback().await.unwrap();
            if end == End::Commit {
                trx.commit().await.unwrap();
            } else {
                trx.rollback().await.unwrap();
            }
        }
        let r = timeout(Duration::from_secs(20), task).await.expect(&what);
        let r = r.unwrap().map_err(|e| e.code());
        // A row with another key is another row.
        match now.filter(|now| now.0 == a) {
            Some(now) => {
                assert_eq!(r, Ok(()), "{what}");
                want.extend(second.of(now, 2));
            }
            None => {
                assert_eq!(r, Err(DbErr::RecordNotFound), "{what}");
                want.extend(now);
            }
        }
    }
    want.sort();
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A dirty read has found a row whose insert is not committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_waits_for_an_insert() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    for commit in [false, true] {
        let first = begin(&e).await;
        insert(&e, &first, "db/t", (9, 9, 0)).await.unwrap();
        let e2 = e.clone();
        let task = tokio::spawn(async move {
            let trx = e2.trx_begin(TrxLevel::ReadUncommitted).await?;
            let mut c = e2.open_table("db/t", Some(&trx)).await?;
            let old = read(&mut c, 9).await?;
            let r = Change::B.run(&mut c, &old, 2).await;
            drop(c);
            trx.commit().await?;
            r
        });
        assert!(waits(&e, &task, 1).await);
        if commit {
            first.commit().await.unwrap();
            task.await.unwrap().unwrap();
        } else {
            first.rollback().await.unwrap();
            let r = task.await.unwrap();
            assert_eq!(r.unwrap_err().code(), DbErr::RecordNotFound);
        }
    }
    let want = [(0, 0, 0), (1, 1, 0), (2, 2, 0), (9, 20_009, 0)];
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Inserts the row `a` with a long value, or changes it, and leaves the
/// transaction open.
async fn put_long(e: &Engine, a: u32, byte: u8, insert: bool) -> Trx {
    let trx = begin(e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, a).unwrap();
    new.write_u32(1, a).unwrap();
    new.col_set_value(2, Some(&[byte; 40_000])).unwrap();
    if insert {
        c.insert_row(&new).await.unwrap();
    } else {
        find(&mut c, a).await.unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        c.update_row(&old, &new).await.unwrap();
    }
    drop(c);
    trx
}

/// The long value of the row that `c` is on, all of whose bytes must be the
/// same.
async fn long_value(c: &mut Cursor<'_>) -> Result<u8> {
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await?;
    let v = row.col_get_value(2)?.unwrap();
    assert_eq!(v, vec![v[0]; 40_000]);
    Ok(v[0])
}

/// A dirty read finds a row whose long value is stored in other pages. Before
/// it reads the value, a rollback frees the pages, and another row gets them,
/// or a third transaction changes or deletes the row (trx T-R10). It returns
/// the row as it is now, and never the value of the other row.
#[rstest]
#[tokio::test]
async fn a_dirty_read_gets_no_other_value(
    #[values("insert", "update", "change", "delete", "mark")] what: &str,
    #[values(false, true)] secondary: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    if what != "insert" {
        put_long(&e, 9, b'o', true).await.commit().await.unwrap();
    }
    let first = match what {
        "insert" => Some(put_long(&e, 9, b'a', true).await),
        "update" => Some(put_long(&e, 9, b'a', false).await),
        _ => None,
    };
    let dirty = e.trx_begin(TrxLevel::ReadUncommitted).await.unwrap();
    let mut c = e.open_table("db/t", Some(&dirty)).await.unwrap();
    if secondary {
        c = c.open_index_using_name("by_b").await.unwrap();
        c.set_cluster_access();
    }
    let mut key = match secondary {
        true => c.sec_search_tuple_create(),
        false => c.clust_search_tuple_create(),
    };
    key.write_u32(0, 9).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let mut marks = None;
    match first {
        Some(first) => first.rollback().await.unwrap(),
        None if what == "change" => {
            put_long(&e, 9, b'n', false).await.commit().await.unwrap();
        }
        None => {
            let trx = begin(&e).await;
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            find(&mut c, 9).await.unwrap();
            c.delete_row().await.unwrap();
            drop(c);
            if what == "mark" {
                marks = Some(trx);
            } else {
                trx.commit().await.unwrap();
            }
        }
    }
    put_long(&e, 10, b'b', true).await.commit().await.unwrap();
    let want = match what {
        "update" => Ok(b'o'),
        "change" => Ok(b'n'),
        _ => Err(DbErr::RecordNotFound),
    };
    assert_eq!(long_value(&mut c).await.map_err(|e| e.code()), want);
    // The cursor has kept its position.
    c.next().await.unwrap();
    assert_eq!(long_value(&mut c).await.unwrap(), b'b');
    drop(marks);
}

/// A dirty read has found its row, and the rollback of the row comes before it
/// reads the long value. The rollback waits until the value is read.
#[tokio::test]
async fn a_rollback_waits_for_a_dirty_read() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    let first = put_long(&e, 9, b'a', true).await;
    let dirty = e.trx_begin(TrxLevel::ReadUncommitted).await.unwrap();
    let mut c = e.open_table("db/t", Some(&dirty)).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, 9).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let pause = events.pause_at(|_: &DirtyReadAgain| true);
    let rollback = async {
        let stopped = pause.reached().await;
        let mut end = tokio::spawn(first.rollback());
        let early = timeout(Duration::from_millis(500), &mut end).await;
        assert!(early.is_err(), "the rollback doesn't wait");
        drop(stopped);
        end.await.unwrap().unwrap();
    };
    let (value, ()) = tokio::join!(long_value(&mut c), rollback);
    assert_eq!(value.unwrap(), b'a');
}

/// A change without a lock goes to the row that the cursor shows. An exact
/// search without a lock keeps no position, or reads rows ahead: as in 1.0.6,
/// the change then finds no row, and doesn't touch another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_never_goes_to_another_row() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in 0..40 {
        insert(&e, &trx, "db/t", (a, a / 20, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    for change in [Change::Shrink, Change::Delete] {
        for way in 0..4 {
            for (n_moves, locked_before) in
                [(0, false), (0, true), (1, false), (5, true), (17, false)]
            {
                let trx = begin(&e).await;
                let table = e.open_table("db/t", Some(&trx)).await.unwrap();
                let mut c = if way < 3 {
                    e.open_table("db/t", Some(&trx)).await.unwrap()
                } else {
                    let mut c =
                        table.open_index_using_name("by_b").await.unwrap();
                    c.set_cluster_access();
                    c
                };
                if locked_before {
                    // It was on a row that it locked.
                    c.lock(LckMode::Ix).await.unwrap();
                    c.set_lock_mode(LckMode::X).await.unwrap();
                    c.first().await.unwrap();
                    c.set_lock_mode(LckMode::None).await.unwrap();
                }
                let first = match way {
                    0 => {
                        c.first().await.unwrap();
                        0
                    }
                    1 => {
                        let mut key = c.clust_search_tuple_create();
                        key.write_u32(0, 7).unwrap();
                        let r = c.moveto(&key, SrchMode::Ge).await;
                        r.into_result().unwrap();
                        7
                    }
                    2 => {
                        // It was somewhere else before.
                        c.first().await.unwrap();
                        let mut key = c.clust_search_tuple_create();
                        key.write_u32(0, 7).unwrap();
                        c.set_match_mode(MatchMode::Exact);
                        let r = c.moveto(&key, SrchMode::Ge).await;
                        r.into_result().unwrap();
                        7
                    }
                    _ => {
                        let mut key = c.sec_search_tuple_create();
                        key.write_u32(0, 1).unwrap();
                        c.set_match_mode(MatchMode::Exact);
                        let r = c.moveto(&key, SrchMode::Ge).await;
                        r.into_result().unwrap();
                        20
                    }
                };
                // Nothing follows a search for a whole key.
                let n_moves = if way == 2 { 0 } else { n_moves };
                for _ in 0..n_moves {
                    c.next().await.unwrap();
                }
                let what =
                    format!("{change:?}, {way}, {n_moves}, {locked_before}");
                let mut old = c.clust_read_tuple_create();
                c.read_row(&mut old).await.unwrap();
                let a = old.read_u32(0).unwrap().unwrap();
                assert_eq!(a, first + n_moves, "{what}");
                let r =
                    change.run(&mut c, &old, 9).await.map_err(|e| e.code());
                let found_it = way < 2;
                let want =
                    if found_it { Ok(()) } else { Err(DbErr::RecordNotFound) };
                assert_eq!(r, want, "{what}");
                drop(c);
                // What has changed, for the transaction itself.
                let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
                let mut row = c.clust_read_tuple_create();
                let mut found = Vec::new();
                let mut r = c.first().await;
                while r.is_ok() {
                    c.read_row(&mut row).await.unwrap();
                    found.push(row_of(&row));
                    r = c.next().await;
                }
                drop((c, table));
                let want: Vec<_> = (0..40)
                    .map(|a| (a, a / 20, 0))
                    .filter_map(|row| {
                        if found_it && row.0 == a {
                            change.of(row, 9)
                        } else {
                            Some(row)
                        }
                    })
                    .collect();
                assert_eq!(found, want, "{what}");
                trx.rollback().await.unwrap();
            }
        }
    }
    assert_eq!(rows(&e, "db/t").await.len(), 40);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Several have locked a row in S mode, and all change it. All but one end
/// with a deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_with_shared_locks_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    for change in [Change::B, Change::Delete] {
        let all_read = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let tasks: Vec<JoinHandle<Result<()>>> = (0..3)
            .map(|_| {
                let (e, all_read) = (e.clone(), all_read.clone());
                tokio::spawn(async move {
                    let trx = begin(&e).await;
                    let mut c = e.open_table("db/t", Some(&trx)).await?;
                    c.set_lock_mode(LckMode::S).await?;
                    let old = read(&mut c, 5).await?;
                    all_read.wait().await;
                    let r = change.run(&mut c, &old, 2).await;
                    drop(c);
                    let state = trx.state();
                    if r.is_ok() {
                        trx.commit().await?;
                    } else {
                        assert_eq!(state, TrxState::NotStarted);
                        trx.release().await?;
                    }
                    r
                })
            })
            .collect();
        let mut n_changed = 0;
        for task in tasks {
            let r = timeout(Duration::from_secs(20), task).await;
            match r.expect("hangs").unwrap() {
                Ok(()) => n_changed += 1,
                Err(e) => assert_eq!(e.code(), DbErr::Deadlock),
            }
        }
        assert_eq!(n_changed, 1);
    }
    assert_eq!(rows(&e, "db/t").await.len(), 9);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// After a timeout the transaction goes on with what it did before, and the
/// cursor can try again. After a deadlock the locks of the cursor are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_a_failed_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.set_int("lock_wait_timeout", 1).unwrap();
    config.set_bool_off("rollback_on_timeout").unwrap();
    let e = Engine::startup(config, Some("Barracuda")).await.unwrap();
    create(&e, "db/t", false, 10).await;
    let first = begin(&e).await;
    locked_change(&e, &first, 5, Change::B).await;
    let second = begin(&e).await;
    locked_change(&e, &second, 6, Change::B).await;
    let mut c = e.open_table("db/t", Some(&second)).await.unwrap();
    let old = read(&mut c, 5).await.unwrap();
    for change in [Change::B, Change::Delete] {
        let r = change.run(&mut c, &old, 2).await;
        assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
        assert_eq!(second.state(), TrxState::Active);
    }
    first.rollback().await.unwrap();
    Change::Grow.run(&mut c, &old, 2).await.unwrap();
    drop(c);
    second.commit().await.unwrap();

    // Both have locked a row, and want the other one.
    let victim = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&victim)).await.unwrap();
    find(&mut c, 1).await.unwrap();
    let old = row_at(&mut c).await;
    let other = begin(&e).await;
    for a in [2, 3, 4] {
        locked_change(&e, &other, a, Change::B).await;
    }
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        locked_change(&e2, &other, 1, Change::B).await;
        other
    });
    assert!(waits(&e, &task, 1).await);
    {
        let mut c = e.open_table("db/t", Some(&victim)).await.unwrap();
        let r = find(&mut c, 2).await;
        assert_eq!(r.unwrap_err().code(), DbErr::Deadlock);
    }
    let other = task.await.unwrap();
    victim.start(TrxLevel::RepeatableRead).await.unwrap();
    let r = Change::Delete.run(&mut c, &old, 2).await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    drop(c);
    victim.rollback().await.unwrap();
    other.commit().await.unwrap();
    let mut want: Vec<Row> = (0..10).map(|a| (a, a, 0)).collect();
    for a in [1, 2, 3, 4, 6] {
        want[a].1 += 10_000;
    }
    want[5].2 = 30_002;
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// With `rollback_on_timeout` a timeout rolls the whole transaction back, as
/// that of a locking read does. It can start again, and use the same cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_whose_timeout_ends_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.set_int("lock_wait_timeout", 1).unwrap();
    config.set_bool_on("rollback_on_timeout").unwrap();
    let e = Engine::startup(config, Some("Barracuda")).await.unwrap();
    create(&e, "db/t", false, 10).await;
    for change in [Change::B, Change::Delete] {
        let first = begin(&e).await;
        locked_change(&e, &first, 5, Change::B).await;
        let second = begin(&e).await;
        locked_change(&e, &second, 6, Change::B).await;
        let mut c = e.open_table("db/t", Some(&second)).await.unwrap();
        let old = read(&mut c, 5).await.unwrap();
        let r = change.run(&mut c, &old, 2).await;
        assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
        assert_eq!(second.state(), TrxState::NotStarted);
        // Its lock on the other row is gone, too.
        locked_change(&e, &first, 6, Change::Shrink).await;
        first.rollback().await.unwrap();
        second.start(TrxLevel::RepeatableRead).await.unwrap();
        c.reset().await.unwrap();
        c.attach_trx(&second).unwrap();
        let old = read(&mut c, 5).await.unwrap();
        change.run(&mut c, &old, 2).await.unwrap();
        drop(c);
        second.commit().await.unwrap();
    }
    let mut want: Vec<Row> = (0..10).map(|a| (a, a, 0)).collect();
    want.remove(5);
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor that has X-locked its row changes it without another request.
#[tokio::test]
async fn a_change_asks_for_the_lock_only_without_one() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let n_asked = || events.trace().all::<ChangeLocksRow>().count();
    let trx = begin(&e).await;
    for a in [1, 2] {
        locked_change(&e, &trx, a, Change::B).await;
        locked_change(&e, &trx, a, Change::Delete).await;
    }
    assert_eq!(n_asked(), 0);
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for (n, change) in [(1, Change::B), (2, Change::Delete)] {
        let old = read(&mut c, 3).await.unwrap();
        change.run(&mut c, &old, 2).await.unwrap();
        assert_eq!(n_asked(), n);
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
