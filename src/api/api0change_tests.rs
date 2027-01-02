//! Changes through a cursor that has read its row without an X lock: they take
//! the lock, and the row may have changed since the read.

use std::time::Duration;

use rstest::rstest;
use tokio::{task::JoinHandle, time::timeout};

#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use super::{
    api0ahead_tests::{leaves, table},
    api0cur::LongValues,
    api0lsn_tests::config_in,
    api0meet_tests::{
        Row, begin, create, delete, delete_with, find, foreign_key, insert,
        row_of, rows, start, update_with, waits,
    },
    *,
};
#[cfg(target_os = "linux")]
use crate::tests::test0missing::{once, stop_at_each_page};
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use crate::{
    btr::btr0io::PageLatch,
    buf::pool::{BufferPool, GetMode, LatchMode},
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr as InnerErr, PageId},
    mtr::mtr0stop::Stop,
    page::page0page::{page_get_infimum_rec, page_rec_get_next},
    row::row0types::RecCopy,
    tests::test0event::{ChangeLocksRow, ReadsLongValue, Recorder},
};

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
        match self.new_row(c, old, by)? {
            Some(new) => c.update_row(old, &new).await,
            None => c.delete_row().await,
        }
    }

    /// The same in the ordinary way.
    async fn run_waiting(
        self,
        c: &mut Cursor<'_>,
        old: &Tuple,
        by: u32,
    ) -> Result<()> {
        match self.new_row(c, old, by)? {
            Some(new) => c.update_row_waiting(old, &new).await,
            None => c.delete_row_waiting().await,
        }
    }

    /// [`Self::of`] the row `old`.
    fn new_row(
        self,
        c: &Cursor<'_>,
        old: &Tuple,
        by: u32,
    ) -> Result<Option<Tuple>> {
        let Some((a, b, len)) = self.of(row_of(old), by) else {
            return Ok(None);
        };
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, a)?;
        new.write_u32(1, b)?;
        let old_v = old.col_get_value(2)?.unwrap();
        let v = vec![by as u8; len];
        let same = matches!(self, Change::B | Change::Move);
        new.col_set_value(2, Some(if same { old_v } else { &v }))?;
        Ok(Some(new))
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

/// The steps that read a long value stop once at each of its pages, and go on
/// from there. If the value isn't whole, it is damaged.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_long_value_is_read_in_steps() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    put_long(&e, 9, b'a', true).await.commit().await.unwrap();
    put_long(&e, 10, b'b', true).await.commit().await.unwrap();
    let t = table(&e, "db/t").await;
    let (srv, ri) = (e.srv().unwrap(), t.clust());
    let c = e.open_table("db/t", None).await.unwrap();
    let tuple = c.clust_read_tuple_create();
    let leaf = leaves(&e).await[0];
    let mut io = srv.io.read().await.unwrap();
    let page = PageId { space_id: ri.def.space, page_no: leaf };
    io.latch_page(page, PageLatch::S).await.unwrap();
    let p = io.page(ri.def.space, leaf).await.unwrap();
    let first = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
    let second = page_rec_get_next(p, first).unwrap();
    let [rec, other] =
        [first, second].map(|r| RecCopy::from_buf(p, r, &ri.def).unwrap());
    io.commit().await.unwrap();

    let mut long = LongValues::default();
    let (stops, ()) = stop_at_each_page(
        || srv.current_lsn(),
        || long.go_on(&mut io, ri, &rec, &tuple),
    );
    // 40,000 bytes need three pages.
    assert_eq!(stops, 3);
    assert_eq!(long.values.len(), 1);
    assert!(long.values[0].1 == [b'a'; 40_000]);
    // The row has changed since, so nothing of it is left.
    long.go_on(&mut io, ri, &other, &tuple).unwrap();
    assert_eq!(long.values.len(), 1);
    assert!(long.values[0].1 == [b'b'; 40_000]);

    let i = (0..rec.n_fields()).find(|&i| rec.is_ext(i)).unwrap();
    let local = rec.field(i).unwrap();
    let end = local.as_ptr_range().end as usize - rec.buf.as_ptr() as usize;
    // Longer than its chain of pages, and with none.
    for len in [50_000u32, 0] {
        let mut part = rec.clone();
        part.buf[end - 4..end].copy_from_slice(&len.to_be_bytes());
        let r = LongValues::default().go_on(&mut io, ri, &part, &tuple);
        assert_eq!(r, Err(Stop::Failed(InnerErr::Corruption)), "{len}");
    }
    io.commit().await.unwrap();
}

/// A dirty read has found its row and waits for a page of the long value. The
/// row is rolled back meanwhile, and perhaps another transaction inserts it
/// again, with a value of the same length. The read returns no byte of the first
/// value.
#[cfg(target_os = "linux")]
#[rstest]
#[tokio::test]
async fn a_rollback_overtakes_a_dirty_read(
    #[values(false, true)] again: bool,
) {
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
    // It has the first page when it waits for the second one.
    let mut n = 0;
    let pause = events.pause_at(move |_: &ReadsLongValue| {
        n += 1;
        n == 2
    });
    let _missing = once();
    let rollback = async {
        let stopped = pause.reached().await;
        first.rollback().await.unwrap();
        if again {
            put_long(&e, 9, b'n', true).await.commit().await.unwrap();
        }
        drop(stopped);
    };
    let (value, ()) = tokio::join!(long_value(&mut c), rollback);
    let want = if again { Ok(b'n') } else { Err(DbErr::RecordNotFound) };
    assert_eq!(value.map_err(|e| e.code()), want);
}

/// Inserts the row `(a, b)` with a value of `len` bytes, or changes it.
async fn put_row(
    e: &Engine,
    trx: &Trx,
    (a, b): (u32, u32),
    (byte, len): (u8, usize),
    insert: bool,
) -> Result<()> {
    let mut c = e.open_table("db/t", Some(trx)).await?;
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, a)?;
    new.write_u32(1, b)?;
    new.col_set_value(2, Some(&vec![byte; len]))?;
    if insert {
        return c.insert_row(&new).await;
    }
    find(&mut c, a).await?;
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    c.update_row(&old, &new).await
}

/// The row that `c` is on: `a`, `b`, and the bytes of its value, which must
/// all be the same, with their number.
async fn whole_row(
    c: &mut Cursor<'_>,
) -> std::result::Result<(u32, u32, u8, usize), DbErr> {
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.map_err(|e| e.code())?;
    let v = row.col_get_value(2).unwrap().unwrap_or_default().to_vec();
    let (a, b, _) = row_of(&row);
    let first = v.first().copied().unwrap_or_default();
    assert_eq!(v, vec![first; v.len()], "row {a}");
    Ok((a, b, first, v.len()))
}

/// How a change is undone.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Undo {
    Savepoint,
    /// The statement fails, after it has changed the clustered index.
    Statement,
    /// The whole transaction, and the cursor gets another one.
    Whole,
}

/// A cursor is on a row that its own transaction has inserted or changed. This
/// is undone, and other rows get the pages of its long value. The cursor
/// returns what the transaction may see now, and goes on from where it was
/// (trx T-R10).
#[rstest]
#[tokio::test]
async fn a_read_after_an_undone_change(
    #[values(Undo::Savepoint, Undo::Statement, Undo::Whole)] undo: Undo,
    #[values(false, true)] insert: bool,
    #[values("PRIMARY", "by_b")] index: &str,
    #[values(10, 40_000)] len: usize,
) {
    if undo == Undo::Statement && index == "by_b" {
        // As the statement waits, its entry is not there yet.
        return;
    }
    for level in [
        TrxLevel::ReadCommitted,
        TrxLevel::RepeatableRead,
        TrxLevel::Serializable,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let e = start(dir.path()).await;
        create(&e, "db/t", undo == Undo::Statement, 3).await;
        let trx = begin(&e).await;
        put_row(&e, &trx, (90, 90), (b'z', len), true).await.unwrap();
        if !insert {
            put_row(&e, &trx, (9, 9), (b'o', len), true).await.unwrap();
        }
        trx.commit().await.unwrap();
        // The entry that the statement waits for.
        let other = begin(&e).await;
        if undo == Undo::Statement {
            put_row(&e, &other, (50, 19), (b'x', 0), true).await.unwrap();
        }
        let trx = e.trx_begin(level).await.unwrap();
        let next = e.trx_begin(level).await.unwrap();
        trx.savepoint_take(b"s").await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        if index == "by_b" {
            c = c.open_index_using_name(index).await.unwrap();
            c.set_cluster_access();
        }
        let changed = (9, 19, b'a', len);
        let position = async |c: &mut Cursor<'_>| {
            let (mut key, first) = match index {
                "by_b" => (c.sec_search_tuple_create(), 19),
                _ => (c.clust_search_tuple_create(), 9),
            };
            key.write_u32(0, first).unwrap();
            c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        };
        let change = put_row(&e, &trx, (9, 19), (b'a', len), insert);
        if undo == Undo::Statement {
            let read = async {
                loop {
                    position(&mut c).await;
                    if whole_row(&mut c).await == Ok(changed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                other.commit().await.unwrap();
            };
            let (r, ()) = tokio::join!(change, read);
            assert_eq!(r.unwrap_err().code(), DbErr::DuplicateKey);
        } else {
            change.await.unwrap();
            position(&mut c).await;
            other.commit().await.unwrap();
        }
        match undo {
            Undo::Savepoint => {
                trx.savepoint_rollback(Some(b"s")).await.unwrap();
            }
            Undo::Statement => {}
            Undo::Whole => {
                trx.hand_over().await.rollback().await.unwrap();
                c.reset().await.unwrap();
                c.attach_trx(&next).unwrap();
                c.set_cluster_access();
            }
        }
        let others = begin(&e).await;
        put_row(&e, &others, (99, 99), (b'b', len), true).await.unwrap();
        if insert && undo == Undo::Savepoint {
            // Its view hides this one.
            put_row(&e, &others, (9, 9), (b'n', len), true).await.unwrap();
        }
        if !insert && undo == Undo::Whole {
            // The view of the cursor's new transaction hides this.
            put_row(&e, &others, (9, 9), (b'n', len), false).await.unwrap();
        }
        others.commit().await.unwrap();
        let what = format!("{level:?}");
        let want = match insert {
            true => Err(DbErr::RecordNotFound),
            false => Ok((9, 9, b'o', len)),
        };
        assert_eq!(whole_row(&mut c).await, want, "{what}");
        assert_eq!(whole_row(&mut c).await, want, "{what}, again");
        c.next().await.unwrap();
        let mut row = whole_row(&mut c).await.unwrap();
        if row.0 == 50 {
            c.next().await.unwrap();
            row = whole_row(&mut c).await.unwrap();
        }
        assert_eq!(row, (90, 90, b'z', len), "{what}");
    }
}

/// An entry of a secondary index alone, whose row the transaction has changed
/// and undone.
#[rstest]
#[tokio::test]
async fn an_entry_of_an_undone_change(
    #[values(false, true)] insert: bool,
    #[values(LckMode::None, LckMode::S)] lock: LckMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    let a = if insert { 11 } else { 9 };
    put_row(&e, &trx, (a, 19), (b'a', 1), insert).await.unwrap();
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    if lock != LckMode::None {
        c.set_lock_mode(lock).await.unwrap();
    }
    let mut read = async |b: u32, undo: bool| {
        let mut key = c.sec_search_tuple_create();
        key.write_u32(0, b).unwrap();
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        if undo {
            trx.savepoint_rollback(Some(b"s")).await.unwrap();
        }
        let mut row = c.sec_read_tuple_create();
        let r = c.read_row(&mut row).await.map_err(|e| e.code());
        r.map(|()| row.read_u32(1).unwrap().unwrap())
    };
    assert_eq!(read(19, false).await, Ok(19));
    assert_eq!(read(19, true).await, Err(DbErr::RecordNotFound));
    // Nothing has happened to this one.
    assert_eq!(read(5, true).await, Ok(5));
}

/// A search has locked an entry of a secondary index. Another transaction has
/// marked the row, and waits for this lock. The entry can still be read,
/// whatever its transaction undoes.
#[rstest]
#[tokio::test]
async fn a_locked_entry_of_a_marked_row(#[values(false, true)] undo: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    insert(&e, &trx, "db/t", (500, 900, 0)).await.unwrap();
    let table = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = table.open_index_using_name("by_b").await.unwrap();
    c.set_lock_mode(LckMode::S).await.unwrap();
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 5).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let e2 = e.clone();
    let other = tokio::spawn(async move {
        let trx = begin(&e2).await;
        delete(&e2, &trx, "db/t", 5).await.unwrap();
        trx.commit().await.unwrap();
    });
    assert!(waits(&e, &other, 1).await);
    if undo {
        trx.savepoint_rollback(Some(b"s")).await.unwrap();
    }
    let mut row = c.sec_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    assert_eq!(row.read_u32(1).unwrap(), Some(5));
    drop((c, table));
    trx.commit().await.unwrap();
    other.await.unwrap();
}

/// An exact search reads rows ahead, and finds the end of its rows. The moves
/// go on with the next row, as they do with a savepoint, which prevents the
/// reading ahead.
#[rstest]
#[tokio::test]
async fn an_exact_scan_goes_on_after_its_rows(
    #[values(1, 3, 7, 8, 10)] n: u32,
    #[values(false, true)] savepoint: bool,
    #[values(false, true)] up: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    let mut want: Vec<_> = (0..4).map(|a| (a, 40)).collect();
    want.extend((10..10 + n).map(|a| (a, 50)));
    want.extend((100..104).map(|a| (a, 60)));
    for &(a, b) in &want {
        insert(&e, &trx, "db/t", (a, b, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    want.retain(|(_, b)| if up { *b >= 50 } else { *b <= 50 });
    let trx = begin(&e).await;
    if savepoint {
        trx.savepoint_take(b"s").await.unwrap();
    }
    insert(&e, &trx, "db/t", (500, 900, 0)).await.unwrap();
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    c.set_cluster_access();
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 50).unwrap();
    c.set_match_mode(MatchMode::Exact);
    let mode = if up { SrchMode::Ge } else { SrchMode::Le };
    c.moveto(&key, mode).await.into_result().unwrap();
    let mut found = Vec::new();
    loop {
        let (a, b, ..) = whole_row(&mut c).await.unwrap();
        if b != 900 {
            found.push((a, b));
        }
        if !up {
            found.sort();
        }
        let r = if up { c.next().await } else { c.prev().await };
        if r.is_err() {
            break;
        }
    }
    assert_eq!(found, want);
}

/// An update of the key of a row waits, while a scan of the same transaction
/// begins. Then the update fails and is undone, and the scan finds the row.
#[tokio::test]
async fn a_scan_over_a_failed_statement() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in [100, 102, 104, 106] {
        insert(&e, &trx, "db/t", (a, 50, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    let other = begin(&e).await;
    insert(&e, &other, "db/t", (999, 1, 0)).await.unwrap();
    let trx = begin(&e).await;
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    c.set_cluster_access();
    let change = async {
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        update_with(&mut c, 104, (999, 50)).await
    };
    let scan = async {
        // The update has marked its row.
        let mut d = e.open_table("db/t", Some(&trx)).await.unwrap();
        loop {
            let mut key = d.clust_search_tuple_create();
            key.write_u32(0, 104).unwrap();
            d.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
            if whole_row(&mut d).await.unwrap().0 != 104 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut key = c.sec_search_tuple_create();
        key.write_u32(0, 50).unwrap();
        c.set_match_mode(MatchMode::Exact);
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        other.commit().await.unwrap();
    };
    let (r, ()) = tokio::join!(change, scan);
    assert_eq!(r.unwrap_err().code(), DbErr::DuplicateKey);
    let mut found = vec![whole_row(&mut c).await.unwrap().0];
    while c.next().await.is_ok() {
        found.push(whole_row(&mut c).await.unwrap().0);
    }
    assert_eq!(found, [100, 102, 104, 106]);
}

/// An exact search reads rows ahead. Between two of them the transaction undoes
/// an insert, an update and a delete of rows that come later in the scan.
#[tokio::test]
async fn a_scan_over_undone_changes() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    let len = 40_000;
    let trx = begin(&e).await;
    let mut want = Vec::new();
    for a in (100..120).step_by(2) {
        put_row(&e, &trx, (a, 50), (b'o', len), true).await.unwrap();
        want.push((a, 50, b'o', len));
    }
    trx.commit().await.unwrap();
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    put_row(&e, &trx, (103, 50), (b'a', len), true).await.unwrap();
    put_row(&e, &trx, (104, 50), (b'a', len), false).await.unwrap();
    {
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        find(&mut c, 106).await.unwrap();
        c.delete_row().await.unwrap();
    }
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = c.open_index_using_name("by_b").await.unwrap();
    c.set_cluster_access();
    let mut key = c.sec_search_tuple_create();
    key.write_u32(0, 50).unwrap();
    c.set_match_mode(MatchMode::Exact);
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let mut found = vec![whole_row(&mut c).await.unwrap()];
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    let others = begin(&e).await;
    for a in 200..203 {
        put_row(&e, &others, (a, 60), (b'b', len), true).await.unwrap();
    }
    others.commit().await.unwrap();
    while c.next().await.is_ok() {
        found.push(whole_row(&mut c).await.unwrap());
    }
    assert_eq!(found, want);
}

/// A change without a lock goes to the row that the cursor shows, also after an
/// exact search, which keeps no position or reads rows ahead. (1.0.6 finds no
/// row then.)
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
        for way in 0..5 {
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
                        if way == 3 {
                            c.set_match_mode(MatchMode::Exact);
                        }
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
                let r = change.run(&mut c, &old, 9).await;
                assert_eq!(r, Ok(()), "{what}");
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
                        if row.0 == a { change.of(row, 9) } else { Some(row) }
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

/// A cursor has read only an index entry, and gets access to the whole rows
/// after that. It doesn't know the row, and must not take the entry for it.
#[tokio::test]
async fn a_change_after_reading_an_index_entry() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in 0..40 {
        insert(&e, &trx, "db/t", (a, a / 20, 0)).await.unwrap();
    }
    let table = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = table.open_index_using_name("by_b").await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.first().await.unwrap();
    c.set_cluster_access();
    let r = c.delete_row().await.map_err(|e| e.code());
    assert_eq!(r, Err(DbErr::RecordNotFound));
    c.next().await.unwrap();
    c.delete_row().await.unwrap();
    drop((c, table));
    trx.commit().await.unwrap();
    let found = rows(&e, "db/t").await;
    assert_eq!(found.len(), 39);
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
        // The short way asks differently.
        change.run_waiting(&mut c, &old, 2).await.unwrap();
        assert_eq!(n_asked(), n);
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change without an X lock waits for its undo page after it has asked for
/// the lock, and somebody else changes the row meanwhile. The change then waits
/// for the end of the other transaction, whose rollback undoes everything.
#[rstest]
#[tokio::test]
async fn a_change_that_begins_again_asks_for_the_lock_again(
    #[values(Change::B, Change::Move, Change::Delete)] change: Change,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let n_asked = || events.trace().all::<ChangeLocksRow>().count();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let (e2, trx) = (e.clone(), begin(&e).await);
    locked_change(&e, &trx, 3, Change::B).await;
    let logs = trx.itrx().unwrap().undo_logs().update_undo.clone().unwrap();
    let undo = PageId { space_id: logs.space, page_no: logs.last_page_no };
    let pool = &e.srv().unwrap().stack.pool;
    let held = pool.get(undo, LatchMode::Exclusive, GetMode::Always);
    let held = held.await.unwrap().unwrap();
    let task = tokio::spawn(async move {
        let mut c = e2.open_table("db/t", Some(&trx)).await?;
        let old = read(&mut c, 5).await?;
        change.run(&mut c, &old, 2).await?;
        drop(c);
        trx.commit().await
    });
    while n_asked() == 0 {
        assert!(!task.is_finished());
        tokio::task::yield_now().await;
    }
    let other = begin(&e).await;
    locked_change(&e, &other, 5, Change::Grow).await;
    drop(held);
    assert!(waits(&e, &task, 1).await, "it changes a locked row");
    other.rollback().await.unwrap();
    task.await.unwrap().unwrap();
    let mut want: Vec<Row> = (0..10).map(|a| (a, a, 0)).collect();
    want[3] = Change::B.of(want[3], 1).unwrap();
    let old = want.remove(5);
    want.extend(change.of(old, 2));
    want.sort();
    assert_eq!(rows(&e, "db/t").await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change without an X lock doesn't fit into its leaf and waits for the whole
/// tree, and somebody else changes the row meanwhile. The leaf was latched when
/// it asked for the lock, so it asks again.
#[tokio::test]
async fn a_change_that_needs_the_tree_asks_for_the_lock_again() {
    // In the third leaf.
    const ROW: u32 = 11;
    let events = Recorder::default();
    let _listening = events.listen();
    let n_asked = || events.trace().all::<ChangeLocksRow>().count();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in 0..30 {
        insert(&e, &trx, "db/t", (a, a, 3_000)).await.unwrap();
    }
    trx.commit().await.unwrap();

    // The change takes the leaf beside its own only with the whole tree.
    let pages = leaves(&e).await;
    let srv = e.srv().unwrap();
    let space_id = table(&e, "db/t").await.clust().def.space;
    let beside = PageId { space_id, page_no: pages[3] };
    let pool = &srv.io.pool_stack().unwrap().pool;
    let held = pool.get(beside, LatchMode::Shared, GetMode::Always);
    let held = held.await.unwrap().unwrap();
    let (e2, trx) = (e.clone(), begin(&e).await);
    let task = tokio::spawn(async move {
        let mut c = e2.open_table("db/t", Some(&trx)).await?;
        let old = read(&mut c, ROW).await?;
        let mut new = c.clust_read_tuple_create();
        new.copy_from(&old)?;
        new.col_set_value(2, Some(&[2; 6_000]))?;
        c.update_row(&old, &new).await?;
        drop(c);
        trx.commit().await
    });
    while n_asked() == 0 {
        assert!(!task.is_finished());
        tokio::task::yield_now().await;
    }
    let other = begin(&e).await;
    locked_change(&e, &other, ROW, Change::B).await;
    let n = n_asked();
    drop(held);
    assert!(waits(&e, &task, 1).await, "it changes a locked row");
    assert_eq!(n_asked(), n + 1);
    other.rollback().await.unwrap();
    task.await.unwrap().unwrap();
    let mut want: Vec<Row> = (0..30).map(|a| (a, a, 3_000)).collect();
    want[ROW as usize].2 = 6_000;
    assert_eq!(rows(&e, "db/t").await, want);
    assert!(leaves(&e).await.len() > pages.len());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// How a transaction removes a row beside the cursor that is on it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Gone {
    /// With another cursor.
    Deleted,
    /// Another cursor gives it another key.
    Moved,
    /// With the row that it refers to.
    Cascade,
}

/// A transaction removes a row while its cursor is on it, and then changes it
/// through the cursor. That finds no row and changes nothing. If the row has
/// been inserted again, the cursor changes the new one.
#[rstest]
#[tokio::test]
async fn a_change_finds_no_row_that_its_transaction_has_removed(
    #[values(Gone::Deleted, Gone::Moved, Gone::Cascade)] gone: Gone,
    #[values(false, true)] by_b: bool,
    #[values(false, true)] is_locked: bool,
) {
    // A cursor on an index only knows where the row is if it has locked it.
    if by_b && !is_locked {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/p", false, 10).await;
    create(&e, "db/t", false, 10).await;
    foreign_key(&e, "db/t", &["b"], &["b"]).await;
    let all: Vec<Row> = (0..10).map(|a| (a, a, 0)).collect();
    for change in CHANGES {
        for again in [false, true] {
            let what = format!("{change:?} {again}");
            // The new row can have another parent.
            let trx = begin(&e).await;
            insert(&e, &trx, "db/p", (100, 10_005, 0)).await.unwrap();
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            if by_b {
                c = c.open_index_using_name("by_b").await.unwrap();
            }
            c.set_cluster_access();
            c.lock(LckMode::Ix).await.unwrap();
            if is_locked {
                c.set_lock_mode(LckMode::X).await.unwrap();
            }
            c.first().await.unwrap();
            for _ in 0..5 {
                c.next().await.unwrap();
            }
            let old = row_at(&mut c).await;
            assert_eq!(row_of(&old), (5, 5, 0));
            let mut want = all.clone();
            let mut other = e.open_table("db/t", Some(&trx)).await.unwrap();
            match gone {
                Gone::Deleted => delete_with(&mut other, 5).await.unwrap(),
                Gone::Moved => {
                    update_with(&mut other, 5, (50, 5)).await.unwrap();
                    want.push((50, 5, 0));
                }
                Gone::Cascade => {
                    let p = e.open_table("db/p", Some(&trx)).await;
                    let mut p = p.unwrap();
                    delete_with(&mut p, 5).await.unwrap();
                    insert(&e, &trx, "db/p", (5, 5, 0)).await.unwrap();
                }
            }
            want.remove(5);
            if again {
                insert(&e, &trx, "db/t", (5, 5, 0)).await.unwrap();
            }
            let r = change.run(&mut c, &old, 1).await;
            if again {
                assert_eq!(r, Ok(()), "{what}");
                want.extend(change.of((5, 5, 0), 1));
                want.sort();
            } else {
                assert_eq!(r.unwrap_err().code(), DbErr::RecordNotFound);
                // A second attempt finds nothing either.
                let r = change.run(&mut c, &old, 1).await;
                assert_eq!(r.unwrap_err().code(), DbErr::RecordNotFound);
            }
            drop((c, other));
            trx.commit().await.unwrap();
            assert_eq!(rows(&e, "db/t").await, want, "{what}");
            // Everything as before.
            let trx = begin(&e).await;
            for (a, ..) in want {
                delete(&e, &trx, "db/t", a).await.unwrap();
            }
            delete(&e, &trx, "db/p", 100).await.unwrap();
            for row in &all {
                insert(&e, &trx, "db/t", *row).await.unwrap();
            }
            trx.commit().await.unwrap();
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change of the key has marked the old row when it waits for the insert of
/// somebody else with the new key. It goes on afterwards, and doesn't take its
/// row for one that was gone before.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_goes_on_after_it_has_marked_its_row(
    #[values(false, true)] is_locked: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 3).await;
    let first = begin(&e).await;
    insert(&e, &first, "db/t", (10_001, 0, 0)).await.unwrap();
    let e2 = e.clone();
    let task = tokio::spawn(async move {
        let trx = begin(&e2).await;
        let mut c = e2.open_table("db/t", Some(&trx)).await?;
        c.lock(LckMode::Ix).await?;
        if is_locked {
            c.set_lock_mode(LckMode::X).await?;
        }
        let old = read(&mut c, 1).await?;
        Change::Move.run(&mut c, &old, 1).await?;
        drop(c);
        trx.commit().await
    });
    assert!(waits(&e, &task, 1).await);
    first.rollback().await.unwrap();
    assert_eq!(task.await.unwrap(), Ok(()));
    assert_eq!(rows(&e, "db/t").await, [(0, 0, 0), (2, 2, 0), (10_001, 1, 0)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A search for a whole key finds no row. As in 1.0.6, the cursor is nowhere
/// then if it reads without a lock, also if it was on a row before. With a lock
/// it is on the next row.
#[rstest]
#[tokio::test]
async fn a_search_without_a_result_leaves_the_cursor(
    #[values(false, true)] was_on_a_row: bool,
    #[values(false, true)] locks: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 0).await;
    let trx = begin(&e).await;
    for a in [10, 20] {
        insert(&e, &trx, "db/t", (a, a, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();

    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if was_on_a_row {
        read(&mut c, 10).await.unwrap();
    }
    if locks {
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
    }
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, 15).unwrap();
    c.set_match_mode(MatchMode::Exact);
    let found = c.moveto(&key, SrchMode::Ge).await.into_result();
    assert_eq!(found.map_err(|e| e.code()), Err(DbErr::RecordNotFound));
    let mut row = c.clust_read_tuple_create();
    let read = c.read_row(&mut row).await.map_err(|e| e.code());
    if !locks {
        assert_eq!(read, Err(DbErr::RecordNotFound));
    } else {
        read.unwrap();
        assert_eq!(row.read_u32(0).unwrap(), Some(20));
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
