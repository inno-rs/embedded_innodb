//! Updates and deletes without waiting
//! (`docs/design/update-without-waiting.md`): they write the same as the
//! others, and where they would have to wait, they change nothing.

use std::time::Duration;

use rand::{Rng, SeedableRng, rngs::StdRng};
use rstest::rstest;
use tokio::time::timeout;

use super::{
    api0ahead_tests::{Setup, table},
    api0cur::changes_of,
    api0force_tests,
    api0insert_tests::{
        Kind, LIMIT, Planted, begin, create, fill, insert, keys_by_index,
        leaf_of, log, open as open_ix, page, pages, set_w, start, state,
    },
    api0meet_tests::constraint,
    api0prefix_tests::create_index,
    api0truncated_tests::purge,
    *,
};
#[cfg(target_os = "linux")]
use crate::tests::test0missing::none_at_each_page;
use crate::{
    buf::pool::{BufferPool, LatchMode, ReadAhead},
    dict::dict0crea::FkAction,
    fut::fut0fut::{FilePages, PageLatch},
    innodb::innodb0types::PageId,
    lock::lock0types::LockMode,
    mtr::mtr0mtr::MtrLogSink,
    row::row0types::dfield_bytes,
    srv::PageFormat,
    tests::test0rules::Plant,
    trx::{trx0sys::TRX_SYS_SYSTEM_RSEG_ID, trx0types::TrxDictOp},
};

/// A row whose value has `len` bytes `v`.
fn row(c: &Cursor<'_>, a: u32, len: usize, v: u8) -> Tuple {
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, a).unwrap();
    t.col_set_value(1, Some(&vec![v; len])).unwrap();
    set_w(&mut t, a);
    t
}

/// A cursor that locks the rows that it finds.
async fn open<'t>(e: &Engine, trx: &'t Trx, name: &str) -> Cursor<'t> {
    let mut c = open_ix(e, trx, name).await;
    c.set_lock_mode(LckMode::X).await.unwrap();
    c
}

/// Moves the cursor to the row `a`, and returns it.
async fn at(c: &mut Cursor<'_>, a: u32) -> Tuple {
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, a).unwrap();
    let r = c.moveto(&k, SrchMode::Ge).await.into_result();
    assert_eq!(r.unwrap(), 0, "{a}");
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    t
}

/// What is to be done with the row under the cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// All bytes of the value.
    Set(u8),
    Delete,
}

impl Change {
    /// `None`: not without waiting.
    fn try_on(self, c: &mut Cursor<'_>, old: &Tuple) -> Option<bool> {
        let r = match self {
            Change::Set(v) => {
                let new = self.new_row(c, old, v);
                c.try_update_row(old, &new)
            }
            Change::Delete => c.try_delete_row(),
        };
        r.map(|r| r.is_ok())
    }

    async fn on(self, c: &mut Cursor<'_>, old: &Tuple) -> Result<()> {
        match self {
            Change::Set(v) => {
                let new = self.new_row(c, old, v);
                c.update_row(old, &new).await
            }
            Change::Delete => c.delete_row().await,
        }
    }

    fn new_row(self, c: &Cursor<'_>, old: &Tuple, v: u8) -> Tuple {
        let len = old.col_get_value(1).unwrap().unwrap().len();
        row(c, old.read_u32(0).unwrap().unwrap(), len, v)
    }
}

const BOTH: [Change; 2] = [Change::Set(255), Change::Delete];

/// The rows of `name`: key, length and first byte of the value.
async fn rows(e: &Engine, name: &str) -> Vec<(u32, usize, u8)> {
    let trx = begin(e).await;
    let mut c = e.open_table(name, Some(&trx)).await.unwrap();
    let mut all = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await.unwrap();
        let v = t.col_get_value(1).unwrap().unwrap();
        let first = v.first().copied().unwrap_or(0);
        assert!(v.iter().all(|b| *b == first));
        all.push((t.read_u32(0).unwrap().unwrap(), v.len(), first));
        r = c.next().await;
    }
    drop(c);
    trx.commit().await.unwrap();
    all
}

/// An update has the columns that differ as the table stores them: a short value
/// of a column of a fixed length is the same as one with zeros after it.
#[tokio::test]
async fn an_update_has_the_columns_that_differ() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/fixed", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_col("b", ColType::Binary, ColAttr::NONE, 0, 20).unwrap();
    s.add_varchar_col("c", 40).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("a", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let c = e.open_table("db/fixed", None).await.unwrap();
    let rt = &c.live.as_ref().unwrap().rt;
    let long = [b'x'; 20];
    let values: [Option<&[u8]>; 7] = [
        None,
        Some(b""),
        Some(b"ab"),
        Some(b"ab\0"),
        Some(b"ab\0c"),
        Some(&long[..19]),
        Some(&long),
    ];
    for (col, len) in [(1, 20), (2, 0)] {
        let stored = |v: Option<&[u8]>| {
            v.map(|v| {
                let mut v = v.to_vec();
                v.resize(v.len().max(len), 0);
                v
            })
        };
        for (old, new) in
            values.iter().flat_map(|o| values.iter().map(move |n| (*o, *n)))
        {
            let row = |v| {
                let mut t = c.clust_read_tuple_create();
                t.write_u32(0, 1).unwrap();
                t.col_set_value(col, v).unwrap();
                t
            };
            let upd = changes_of(rt, &row(old), &row(new)).unwrap();
            let got: Vec<_> = upd
                .fields
                .iter()
                .map(|f| (f.field_no, dfield_bytes(&f.new_val)))
                .collect();
            let (old, new) = (stored(old), stored(new));
            let pos = rt.clust_pos(col).unwrap();
            match old == new {
                true => assert_eq!(got, []),
                false => assert_eq!(got, [(pos, new.as_deref())]),
            }
        }
    }
    drop(c);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Each page that a change needs is missing once. It stops there, has written
/// nothing, and begins again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn it_stops_at_each_page_before_the_first_change() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    // It makes the undo log.
    let old = at(&mut c, 10).await;
    let new = row(&c, 10, 61, 1);
    c.update_row_waiting(&old, &new).await.unwrap();
    for (a, change) in [(4000, BOTH[0]), (5000, BOTH[1])] {
        let old = at(&mut c, a).await;
        let lsn = || log(e.srv().unwrap()).get_lsn();
        let (n, r) = none_at_each_page(lsn, || change.try_on(&mut c, &old));
        assert!(r);
        // The leaf and the page of the undo log.
        assert_eq!(n, 2, "{change:?}");
    }
    drop(c);
    trx.commit().await.unwrap();
    let rows = rows(&e, "db/t").await;
    assert!(rows.contains(&(4000, 60, 255)));
    assert!(rows.iter().all(|r| r.0 != 5000));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn undo_page(trx: &Trx) -> PageId {
    let logs = trx.itrx().unwrap().undo_logs();
    let undo = logs.update_undo.as_ref().unwrap();
    PageId { space_id: undo.space, page_no: undo.last_page_no }
}

/// Each thing that a change would have to wait for, alone: nothing changes.
/// Once it is free, the change goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_changes_nothing_if_it_would_have_to_wait() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let pool = &srv.stack.pool;
    let leaf = leaf_of(&e, 4000).await;
    let mut keys = Vec::new();
    for a in 300..500 {
        if leaf_of(&e, 10 * a).await == leaf {
            keys.push(10 * a);
        }
    }
    let mut keys = keys.into_iter();
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let old = at(&mut c, keys.next().unwrap()).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let undo = undo_page(&trx).await;
    let pages = [leaf, undo];

    macro_rules! refuses {
        ($what:literal, $hold:expr) => {
            for change in BOTH {
                let old = at(&mut c, keys.next().unwrap()).await;
                let before = state(&e, &trx, &pages).await;
                let held = $hold;
                assert_eq!(change.try_on(&mut c, &old), None, $what);
                drop(held);
                assert_eq!(state(&e, &trx, &pages).await, before, $what);
                assert_eq!(change.try_on(&mut c, &old), Some(true), $what);
                let after = state(&e, &trx, &pages).await;
                assert_eq!(after.undo_no, before.undo_no + 1);
                let (updated, deleted) = before.n_changed;
                let n = match change {
                    Change::Set(_) => (updated + 1, deleted),
                    Change::Delete => (updated, deleted + 1),
                };
                assert_eq!(after.n_changed, n);
                assert_eq!(after.n_locks, before.n_locks);
                assert_eq!(after.reserved, before.reserved);
                assert_ne!(after.pages[0], before.pages[0]);
                assert_ne!(after.pages[1], before.pages[1]);
            }
        };
    }
    let s = LatchMode::Shared;
    refuses!("the turn", trx.statement().await.unwrap());
    refuses!("the leaf", pool.try_get(leaf, s).unwrap());
    refuses!("the undo page", pool.try_get(undo, s).unwrap());
    let log = log(srv);
    refuses!("the log files", {
        let mut rooms = Vec::new();
        while let Some(room) = srv.stack.log.try_log_room(16 << 10) {
            rooms.push(room);
        }
        rooms
    });
    let delay = &srv.trx_sys.shared.dml_needed_delay;
    refuses!("purge", {
        delay.store(1, std::sync::atomic::Ordering::Relaxed);
        scopeguard(|| delay.store(0, std::sync::atomic::Ordering::Relaxed))
    });

    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(log.reserved(), 0);
    assert_eq!(rows(&e, "db/t").await.len(), 800 - 5);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// If the leaf is busy, a transaction gets its id and its lock on the table
/// before it waits. If the leaf is free, it gets them when it knows that the
/// change is possible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lock_on_the_table_comes_before_a_busy_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let leaf = leaf_of(&e, 4000).await;
    for change in BOTH {
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let old = at(&mut c, 4000).await;
        let longer = row(&c, 4000, 61, 1);
        assert!(c.try_update_row(&old, &longer).is_none());
        assert_eq!(trx.itrx().unwrap().id(), 0);
        let held = srv.stack.pool.try_get(leaf, LatchMode::Shared).unwrap();
        assert_eq!(change.try_on(&mut c, &old), None);
        let id = trx.itrx().unwrap().trx_get_id();
        assert_ne!(id.0, 0);
        let locks = srv.lock_sys.trx_locks(id);
        assert_eq!(locks.len(), 1, "{locks:?}");
        assert_eq!(locks[0].mode(), LockMode::IX);
        drop(held);
        assert_eq!(change.try_on(&mut c, &old), Some(true));
        assert_eq!(srv.lock_sys.trx_locks(id), locks);
        drop(c);
        trx.commit().await.unwrap();
    }
    assert_eq!(rows(&e, "db/t").await.len(), 799);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction knows its lock on the table from the first time on, also
/// after a rollback to a savepoint, and no longer when it has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_remembers_its_lock_on_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let id = e.table_get_id("db/t").await.unwrap().0;
    for commits in [true, false] {
        let trx = begin(&e).await;
        let itrx = trx.itrx().unwrap().clone();
        let knows = || itrx.table_locks.has(id, LockMode::IX);
        assert!(!knows());
        let mut c = open(&e, &trx, "db/t").await;
        assert!(knows());
        trx.savepoint_take(b"s").await.unwrap();
        let old = at(&mut c, 4000).await;
        Change::Set(7).on(&mut c, &old).await.unwrap();
        drop(c);
        trx.savepoint_rollback(Some(b"s")).await.unwrap();
        assert!(knows());
        let mut c = open(&e, &trx, "db/t").await;
        let old = at(&mut c, 4010).await;
        assert_eq!(Change::Set(8).try_on(&mut c, &old), Some(true));
        drop(c);
        if commits {
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
        }
        assert!(!knows());
    }
    let rows = rows(&e, "db/t").await;
    assert!(rows.contains(&(4000, 60, 4000u32 as u8)));
    assert!(rows.contains(&(4010, 60, 8)));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Calls `f` when it is dropped.
fn scopeguard<F: FnMut()>(f: F) -> impl Drop {
    struct Guard<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Guard<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    Guard(f)
}

/// Changes that need something rarer take the ordinary way, and it makes them
/// or finds the error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rarer_changes_take_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let tables = [
        ("db/by_w", Kind::Unique),
        ("db/no_key", Kind::NoKey),
        ("db/parent", Kind::Plain),
        ("db/child", Kind::Plain),
    ];
    for (name, kind) in tables {
        fill(&e, name, kind).await;
    }
    let cols: (&[&str], &[&str]) = (&["a"], &["a"]);
    constraint(&e, "db/child", "parent", cols, FkAction::Cascade).await;
    fill(&e, "db/changed", Kind::Plain).await;
    fill(&e, "db/unlocked", Kind::Plain).await;

    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let old = at(&mut c, 10).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let leaf = leaf_of(&e, 4000).await;
    let pages = [leaf, undo_page(&trx).await];

    macro_rules! refuses {
        ($what:expr, $c:expr, $old:expr, $new:expr, $result:expr) => {{
            let before = state(&e, &trx, &pages).await;
            let is_some = match &$new {
                Some(new) => $c.try_update_row(&$old, new).is_some(),
                None => $c.try_delete_row().is_some(),
            };
            assert!(!is_some, "{}", $what);
            assert_eq!(state(&e, &trx, &pages).await, before, "{}", $what);
            let r = match &$new {
                Some(new) => $c.update_row(&$old, new).await,
                None => $c.delete_row().await,
            };
            assert_eq!(r.map_err(|e| e.code()), $result, "{}", $what);
        }};
    }
    let none = None::<Tuple>;
    let old = at(&mut c, 4000).await;
    let new = Some(row(&c, 4001, 60, 1));
    refuses!("another key", c, old, new, Ok(()));
    for (len, a) in [(59, 4010), (61, 4020), (12_000, 4030)] {
        let old = at(&mut c, a).await;
        let new = Some(row(&c, a, len, 2));
        refuses!("another size", c, old, new, Ok(()));
    }
    let old = at(&mut c, 4030).await;
    let new = Some(row(&c, 4030, 12_000, 3));
    refuses!("a value outside the row", c, old, new, Ok(()));
    let old = at(&mut c, 4030).await;
    refuses!("a value outside the row", c, old, none, Ok(()));
    let gone = Err(DbErr::RecordNotFound);
    let new = Some(row(&c, 4030, 12_000, 4));
    refuses!("deleted", c, old, new, gone);
    refuses!("deleted", c, old, none, gone);
    let old = at(&mut c, 4080).await;
    c.delete_row().await.unwrap();
    let new = Some(row(&c, 4080, 60, 4));
    refuses!("deleted", c, old, new, gone);
    refuses!("deleted", c, old, none, gone);
    let old = at(&mut c, 4040).await;
    let key = Some(c.clust_search_tuple_create());
    refuses!("not a row", c, old, key, Err(DbErr::DataMismatch));
    {
        let mut other = open(&e, &trx, "db/t").await;
        refuses!("no position", other, old, none, gone);
    }
    // A search without a lock by the whole key stores no position.
    {
        let mut other = open_ix(&e, &trx, "db/t").await;
        let mut k = other.clust_search_tuple_create();
        k.write_u32(0, 4050).unwrap();
        other.set_match_mode(MatchMode::Exact);
        other.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        let mut old = other.clust_read_tuple_create();
        other.read_row(&mut old).await.unwrap();
        let new = Some(row(&other, 4050, 60, 5));
        refuses!("not stored", other, old, new, Ok(()));
    }
    // Another cursor has moved the record.
    {
        let old = at(&mut c, 4060).await;
        let mut other = open(&e, &trx, "db/t").await;
        let o = at(&mut other, 4060).await;
        let longer = row(&other, 4060, 100, 6);
        other.update_row(&o, &longer).await.unwrap();
        let new = Some(row(&c, 4060, 60, 7));
        refuses!("moved", c, old, new, Ok(()));
    }
    // The cursor doesn't know an index that was created after it.
    {
        let mut other = e.open_table("db/changed", Some(&trx)).await.unwrap();
        create_index(&e, "db/changed", "by_v", "v", 20).await.unwrap();
        other.lock(LckMode::Ix).await.unwrap();
        other.set_lock_mode(LckMode::X).await.unwrap();
        let old = at(&mut other, 4000).await;
        let new = Some(row(&other, 4000, 60, 8));
        refuses!("a new index", other, old, new, Ok(()));
    }
    // No lock on the table yet.
    {
        let mut other = e.open_table("db/unlocked", Some(&trx)).await.unwrap();
        let old = at(&mut other, 4000).await;
        let new = Some(row(&other, 4000, 60, 8));
        refuses!("no lock", other, old, new, Ok(()));
    }
    for (name, kind) in tables {
        let mut other = open(&e, &trx, name).await;
        if kind == Kind::NoKey {
            other.first().await.unwrap();
        } else {
            // The delete in the parent takes the row 4000 of the child along.
            at(&mut other, if name == "db/child" { 4010 } else { 4000 }).await;
        }
        let mut old = other.clust_read_tuple_create();
        other.read_row(&mut old).await.unwrap();
        let a = old.read_u32(0).unwrap().unwrap();
        let mut new = row(&other, a, 60, 9);
        if kind == Kind::Unique {
            // Only its own column matters.
            assert!(other.try_update_row(&old, &new).unwrap().is_ok());
            new.write_u32(2, 69).unwrap();
        }
        let new = Some(new);
        refuses!(name, other, old, new, Ok(()));
        if kind == Kind::Unique {
            assert!(other.try_delete_row().unwrap().is_ok());
        } else {
            refuses!(name, other, old, none, Ok(()));
        }
    }
    drop(c);
    trx.commit().await.unwrap();

    let t = rows(&e, "db/t").await;
    assert_eq!(t.len(), 798);
    for r in [
        (10, 60, 1),
        (4001, 60, 1),
        (4010, 59, 2),
        (4020, 61, 2),
        (4040, 60, 4040u32 as u8),
        (4050, 60, 5),
        (4060, 60, 7),
    ] {
        assert!(t.contains(&r), "{r:?}");
    }
    for name in ["db/changed", "db/unlocked"] {
        assert!(rows(&e, name).await.contains(&(4000, 60, 8)), "{name}");
    }
    for (name, n) in [
        ("db/by_w", 799),
        ("db/no_key", 799),
        ("db/parent", 799),
        ("db/child", 798),
    ] {
        assert_eq!(rows(&e, name).await.len(), n, "{name}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// If the table has another index, that one finds the rows as they are after an
/// update that leaves its column alone or changes it, and after a delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_beside_another_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    fill(&e, "db/beside", Kind::Beside).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/beside").await;
    // Only these have a 69 in the index in the end.
    let mut moved = [4000, 4010].map(|a| (a, 0));
    for (a, v) in &mut moved {
        let old = at(&mut c, *a).await;
        *v = *a as u8 + 1;
        let new = row(&c, *a, 60, *v);
        assert!(c.try_update_row(&old, &new).unwrap().is_ok());
        let old = at(&mut c, *a).await;
        let mut new = row(&c, *a, 60, *v);
        new.write_u32(2, 69).unwrap();
        assert!(c.try_update_row(&old, &new).unwrap().is_ok());
        // The next change doesn't touch the index again.
        let old = at(&mut c, *a).await;
        *v += 1;
        let mut new = row(&c, *a, 60, *v);
        new.write_u32(2, 69).unwrap();
        assert!(c.try_update_row(&old, &new).unwrap().is_ok());
    }
    at(&mut c, 4020).await;
    assert!(c.try_delete_row().unwrap().is_ok());
    drop(c);
    trx.commit().await.unwrap();

    let trx = begin(&e).await;
    let c = e.open_table("db/beside", Some(&trx)).await.unwrap();
    let mut by_w = c.open_index_using_name("by_w").await.unwrap();
    by_w.set_cluster_access();
    let (mut found, mut n) = (Vec::new(), 0);
    let mut r = by_w.first().await;
    while r.is_ok() {
        n += 1;
        let mut t = by_w.clust_read_tuple_create();
        by_w.read_row(&mut t).await.unwrap();
        let (a, w) = (t.read_u32(0), t.read_u32(2).unwrap().unwrap());
        let a = a.unwrap().unwrap();
        if w == 69 {
            found.push((a, t.col_get_value(1).unwrap().unwrap()[0]));
        } else {
            assert_eq!(w, a % 70);
        }
        r = by_w.next().await;
    }
    assert_eq!((found, n), (moved.to_vec(), 799));
    drop((by_w, c));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Who else has the row when a change comes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Other {
    /// Its lock.
    Reads,
    /// It has changed the row, and there is no lock in the table of locks.
    Has,
    /// It waits for the lock that this transaction has.
    Waits,
    /// It has a lock on the gap before the row, which doesn't matter.
    Gap,
}

/// A row that others have locked takes the ordinary way, which waits for them.
/// The short way leaves no request.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_row_takes_the_ordinary_way(
    #[values(Other::Reads, Other::Has, Other::Waits, Other::Gap)] how: Other,
    #[values(BOTH[0], BOTH[1])] change: Change,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let short = Duration::from_millis(50);
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    // From now on it has a log.
    let old = at(&mut c, 10).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    if how != Other::Waits {
        c.set_lock_mode(LckMode::None).await.unwrap();
    }
    let other = begin(&e).await;
    let mut o = open(&e, &other, "db/t").await;
    let mut waits = None;
    let old;
    match how {
        Other::Reads => {
            old = at(&mut c, 4000).await;
            at(&mut o, 4000).await;
        }
        Other::Has => {
            // Not through a locking search, so the lock is only implicit.
            o.set_lock_mode(LckMode::None).await.unwrap();
            let r = at(&mut o, 4000).await;
            Change::Set(3).on(&mut o, &r).await.unwrap();
            old = at(&mut c, 4000).await;
        }
        Other::Waits => {
            old = at(&mut c, 4000).await;
            let third = begin(&e).await;
            let e = e.clone();
            let mut w = Box::pin(async move {
                let mut o = open(&e, &third, "db/t").await;
                let mut k = o.clust_search_tuple_create();
                k.write_u32(0, 4000).unwrap();
                let r = o.moveto(&k, SrchMode::Ge).await.into_result();
                let found = r.unwrap() == 0;
                drop(o);
                third.commit().await.unwrap();
                found
            });
            assert!(timeout(short, &mut w).await.is_err());
            waits = Some(w);
        }
        Other::Gap => {
            old = at(&mut c, 4000).await;
            let mut k = o.clust_search_tuple_create();
            k.write_u32(0, 3995).unwrap();
            o.set_match_mode(MatchMode::Exact);
            let r = o.moveto(&k, SrchMode::Ge).await.into_result();
            assert_ne!(r.ok(), Some(0));
        }
    }
    let n = srv.lock_sys.n_locks();
    let r = change.try_on(&mut c, &old);
    assert_eq!(srv.lock_sys.n_locks(), n);
    if matches!(how, Other::Waits | Other::Gap) {
        assert_eq!(r, Some(true));
        drop(c);
        trx.commit().await.unwrap();
        if let Some(waits) = waits.take() {
            let found = timeout(LIMIT, waits).await.unwrap();
            assert_eq!(found, change != Change::Delete);
        }
        drop(o);
        other.commit().await.unwrap();
    } else {
        assert_eq!(r, None);
        {
            let mut ordinary = Box::pin(change.on(&mut c, &old));
            let early = timeout(short, &mut ordinary).await;
            assert!(early.is_err(), "it didn't wait for the lock");
            drop(o);
            other.commit().await.unwrap();
            timeout(LIMIT, ordinary).await.unwrap().unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
    }
    let all = rows(&e, "db/t").await;
    match change {
        Change::Set(v) => assert!(all.contains(&(4000, 60, v))),
        Change::Delete => assert_eq!(all.len(), 799),
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The pages of the cached undo segments of both types.
async fn cached_undo_pages(e: &Engine) -> Vec<Vec<u8>> {
    let sys = &e.srv().unwrap().trx_sys;
    let mut all = Vec::new();
    for &id in &sys.shared.rseg_list {
        let rseg = sys.rseg(id).unwrap().lock();
        let cached =
            rseg.insert_undo_cached.iter().chain(&rseg.update_undo_cached);
        let ids: Vec<_> = cached.map(|u| (u.space, u.hdr_page_no)).collect();
        drop(rseg);
        for (space_id, page_no) in ids {
            all.push(page(e, PageId { space_id, page_no }).await);
        }
    }
    all
}

/// Both ways write the same pages, with rows that move, several undo pages and
/// rollbacks in between, also if the table has an index that the updates don't
/// touch. With two more indexes, there are more deletes, which mark the
/// entries of all, and the updates change one of them or both.
#[rstest]
#[tokio::test]
async fn both_ways_write_the_same(
    #[values(PageFormat::Plain, PageFormat::Truncated)] format: PageFormat,
    #[values(true, false)] long: bool,
    #[values(Kind::Plain, Kind::Beside, Kind::Both)] kind: Kind,
) {
    const CHANGES: usize = 3_000;
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { format, ..Setup::new(ReadAhead::Off) };
        let (e, _) = s.start(dir.path()).await;
        fill(&e, "db/t", kind).await;
        // Purge would remove rows at different times.
        let view = begin(&e).await;
        let mut v = e.open_table("db/t", Some(&view)).await.unwrap();
        v.first().await.unwrap();
        let mut rng = StdRng::seed_from_u64(7);
        let (mut n, mut n_short, mut n_deletes, mut n_half) = (0, 0, 0, 0);
        for i in 0.. {
            if n >= CHANGES {
                break;
            }
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            for _ in 0..if long { 500 } else { [1, 1, 5, 2, 1][i % 5] } {
                n += 1;
                let mut k = c.clust_search_tuple_create();
                k.write_u32(0, rng.random_range(0..7_900)).unwrap();
                c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
                let mut old = c.clust_read_tuple_create();
                c.read_row(&mut old).await.unwrap();
                let a = old.read_u32(0).unwrap().unwrap();
                let what = rng.random_range(0..20);
                let deletes = what == 1 || kind == Kind::Both && what == 2;
                let len = match what {
                    0 => rng.random_range(0..200),
                    _ => old.col_get_value(1).unwrap().unwrap().len(),
                };
                let mut new = row(&c, a, len, rng.random());
                if kind == Kind::Both {
                    // Some get a value again that they have had.
                    new.write_u32(2, rng.random_range(0..4)).unwrap();
                }
                let r = match is_short {
                    true if deletes => c.try_delete_row(),
                    true => c.try_update_row(&old, &new),
                    false => None,
                };
                match r {
                    Some(r) => {
                        n_short += 1;
                        n_deletes += usize::from(deletes);
                        if let Err(half) = r {
                            // Mostly the page of the new entry is full.
                            n_half += 1;
                            c.end_change(half).await.unwrap();
                        }
                    }
                    None if deletes => {
                        c.delete_row_waiting().await.unwrap();
                    }
                    None => c.update_row_waiting(&old, &new).await.unwrap(),
                }
            }
            drop(c);
            match i % 3 {
                1 => trx.rollback().await.unwrap(),
                _ => trx.commit().await.unwrap(),
            }
        }
        assert!(!is_short || n_short > CHANGES / 2, "{n_short}");
        assert!(n_half < if kind == Kind::Both { 200 } else { 1 }, "{n_half}");
        assert!(!is_short || n_deletes > 50, "{n_deletes}");
        let space = table(&e, "db/t").await.clust().def.space;
        let n_pages =
            e.srv().unwrap().stack.env.fil.space_get_size(space).await as u32;
        keys_by_index(&e, "db/t").await;
        let rows = rows(&e, "db/t").await;
        assert!((400..790).contains(&rows.len()), "{}", rows.len());
        let mut all = pages(&e, space, n_pages).await;
        all.extend(cached_undo_pages(&e).await);
        results.push((rows, all));
        drop(v);
        view.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    let (long, short) = (results.pop().unwrap(), results.pop().unwrap());
    assert_eq!(short.0, long.0);
    assert_eq!(short.1.len(), long.1.len());
    for (i, (a, b)) in short.1.iter().zip(&long.1).enumerate() {
        let differs = a.iter().zip(b).position(|(a, b)| a != b);
        assert_eq!(differs, None, "page {i}");
    }
}

/// An update sets an indexed column back to a value whose entry is still there
/// with its mark, or to one that only differs in its case, which the index
/// takes for the same. Both ways write the same pages.
#[rstest]
#[tokio::test]
async fn an_update_takes_up_a_marked_entry(
    #[values(PageFormat::Plain, PageFormat::Truncated)] format: PageFormat,
    #[values(true, false)] in_one_trx: bool,
) {
    async fn find(c: &mut Cursor<'_>) -> Tuple {
        let mut k = c.clust_search_tuple_create();
        k.write_u32(0, 1).unwrap();
        c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await.unwrap();
        t
    }
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { format, ..Setup::new(ReadAhead::Off) };
        let (e, _) = s.start(dir.path()).await;
        e.database_create("db").await.unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = TableSchema::new("db/t", TblFmt::Dynamic, 0).unwrap();
        s.add_u32_col("a").unwrap();
        s.add_varchar_col("v", 20).unwrap();
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
        s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
        let trx = begin(&e).await;
        let mut c = open_ix(&e, &trx, "db/t").await;
        for (a, v) in [(0, "aaa"), (1, "abc"), (2, "abd"), (3, "xyz")] {
            let mut t = c.clust_read_tuple_create();
            t.write_u32(0, a).unwrap();
            t.col_set_value(1, Some(v.as_bytes())).unwrap();
            c.insert_row(&t).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();

        // Purge would remove the marked entries.
        let view = begin(&e).await;
        let mut seen = e.open_table("db/t", Some(&view)).await.unwrap();
        seen.first().await.unwrap();
        let mut trx = begin(&e).await;
        let space = table(&e, "db/t").await.clust().def.space;
        let values = ["xyz", "abc", "ABC", "abC", "xyz", "XYZ", "Abc"];
        for v in values {
            let mut c = open(&e, &trx, "db/t").await;
            let old = find(&mut c).await;
            let mut new = find(&mut c).await;
            new.col_set_value(1, Some(v.as_bytes())).unwrap();
            if is_short {
                assert!(c.try_update_row(&old, &new).unwrap().is_ok(), "{v}");
            } else {
                c.update_row_waiting(&old, &new).await.unwrap();
            }
            let now = find(&mut c).await;
            assert_eq!(now.col_get_value(1).unwrap(), Some(v.as_bytes()));
            drop(c);
            assert_eq!(keys_by_index(&e, "db/t").await, [0, 1, 2, 3], "{v}");
            if !in_one_trx {
                trx.commit().await.unwrap();
                trx = begin(&e).await;
            }
        }
        let t = find(&mut seen).await;
        assert_eq!(t.col_get_value(1).unwrap(), Some(&b"abc"[..]));
        let n = e.srv().unwrap().stack.env.fil.space_get_size(space).await;
        results.push(pages(&e, space, n as u32).await);
        trx.rollback().await.unwrap();
        assert_eq!(keys_by_index(&e, "db/t").await, [0, 1, 2, 3]);
        let t = find(&mut seen).await;
        assert_eq!(t.col_get_value(1).unwrap(), Some(&b"abc"[..]));
        drop(seen);
        view.commit().await.unwrap();
        purge(&e).await;
        assert_eq!(keys_by_index(&e, "db/t").await, [0, 1, 2, 3]);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    assert!(results[0] == results[1], "other pages");
}

/// The first change of a transaction takes a cached undo segment, behind the
/// logs that are in it already. If there is none, it makes one, and if its page
/// is too full, it adds a page. It hardly ever has to wait, also if the pool is
/// full: then a new page takes the frame of a clean one.
#[rstest]
#[tokio::test]
async fn a_first_change_takes_a_cached_undo_segment(
    #[values(320, 2048)] frames: u64,
) {
    const LEN: usize = 5_500;
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames, ..Setup::new(ReadAhead::Off) };
    let (e, _) = s.start(dir.path()).await;
    create(&e, "db/t", Kind::Plain).await;
    let trx = begin(&e).await;
    let mut c = open_ix(&e, &trx, "db/t").await;
    for a in 0..10 {
        insert(&mut c, a, LEN).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    let sys = &e.srv().unwrap().trx_sys;
    let ids = &sys.shared.rseg_list;
    // No transaction gets that of the system.
    let n = ids.iter().filter(|&&id| id != TRX_SYS_SYSTEM_RSEG_ID).count();
    let (mut v, mut n_waits) = (100, 0);
    // Two logs fit into a page, and a third one doesn't.
    for round in 0..3 {
        for i in 0..n {
            v = v % 200 + 1;
            let trx = begin(&e).await;
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            let old = at(&mut c, 5).await;
            assert_eq!(trx.itrx().unwrap().id(), 0);
            let new = row(&c, 5, LEN, v);
            let r = c.try_update_row(&old, &new).map(|r| r.is_ok());
            assert_ne!(r, Some(false), "{round}, {i}");
            if r.is_none() {
                n_waits += 1;
                c.update_row(&old, &new).await.unwrap();
            }
            let id = trx.itrx().unwrap().lock_inner().rseg_id.unwrap();
            let rseg = sys.rseg(id).unwrap().lock();
            assert_eq!(rseg.update_undo_list.len(), 1);
            assert!(rseg.update_undo_cached.is_empty());
            drop(rseg);
            drop(c);
            if i % 5 == 1 {
                trx.rollback().await.unwrap();
                v = old.col_get_value(1).unwrap().unwrap()[0];
            } else {
                trx.commit().await.unwrap();
            }
        }
    }
    assert!(n_waits <= 2, "{n_waits} of {} changes waited", 3 * n);
    assert_eq!(rows(&e, "db/t").await[5], (5, LEN, v));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An undo log gets new pages while others look at the page of the insert buffer
/// bitmap for them. The short way only reads that page, too, and before its
/// first change.
#[tokio::test]
async fn an_undo_log_grows_while_its_bitmap_page_is_read() {
    const LEN: usize = 5_500;
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    create(&e, "db/t", Kind::Plain).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 0, LEN).await.unwrap();
    let mut old = at(&mut c, 0).await;
    let new = row(&c, 0, LEN, 1);
    c.update_row(&old, &new).await.unwrap();
    old = new;
    let mut reader = e.srv().unwrap().io.read().await.unwrap();
    let bitmap = PageId { space_id: 0, page_no: 1 };
    reader.latch_page(bitmap, PageLatch::S).await.unwrap();
    // Two records fit into a page. All of this fits into half of the log
    // buffer, so nobody has to write it in between.
    for i in 2..22 {
        let new = row(&c, 0, LEN, i);
        let r = c.try_update_row(&old, &new);
        assert!(r.expect("nothing to wait for").is_ok(), "{i}");
        old = new;
    }
    reader.commit().await.unwrap();
    drop(reader);
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await[0], (0, LEN, 21));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// If a change fails after its undo record is written, the statement is
/// undone, and the transaction goes on.
#[rstest]
#[tokio::test]
async fn a_failed_change_is_undone(
    #[values(BOTH[0], BOTH[1])] change: Change,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let old = at(&mut c, 3990).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let old = at(&mut c, 4000).await;
    let r = {
        let _planted = Planted::new(Plant::ChangeFailsAfterUndo);
        change.on(&mut c, &old).await
    };
    assert_eq!(r.unwrap_err(), DbErr::Corruption);
    assert_eq!(trx.itrx().unwrap().get_undo_no(), 1);
    let same = at(&mut c, 4000).await;
    assert_eq!(same.col_get_value(1).unwrap(), old.col_get_value(1).unwrap());
    assert_eq!(Change::Set(2).try_on(&mut c, &same), Some(true));
    drop(c);
    trx.commit().await.unwrap();
    let all = rows(&e, "db/t").await;
    assert_eq!(all.len(), 800);
    assert_eq!(all[399..401], [(3990, 60, 1), (4000, 60, 2)]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A panic between the undo record and the change leaves changed pages without
/// their log. So the engine stops, and the next start finds neither of them.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_after_the_undo_record_of_a_change_stops_the_engine(
    #[values(BOTH[0], BOTH[1])] change: Change,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    fill(e, "db/t", Kind::Plain).await;
    let before = rows(e, "db/t").await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    let old = at(&mut c, 3990).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let old = at(&mut c, 4000).await;
    let r = {
        let _planted = Planted::new(Plant::ChangePanicsAfterUndo);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            change.try_on(&mut c, &old)
        }))
    };
    assert!(r.is_err());
    assert!(change.on(&mut c, &old).await.is_err());
    drop(c);
    drop(trx);
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    assert_eq!(rows(&db.engine, "db/t").await, before);
    db.shutdown().await.unwrap();
}

/// An undo record fails while it is written into its page. Nobody takes that
/// for a change that hasn't begun: the engine stops, and the next start finds
/// nothing of it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn half_an_undo_record_stops_the_engine(
    #[values(None, Some(BOTH[0]), Some(BOTH[1]))] change: Option<Change>,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    fill(e, "db/t", Kind::Plain).await;
    let before = rows(e, "db/t").await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    // The transaction has both undo logs.
    c.insert_row(&row(&c, 3991, 60, 0)).await.unwrap();
    let old = at(&mut c, 3990).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let old = at(&mut c, 4000).await;
    let done = {
        let _planted = Planted::new(Plant::UndoPutFails);
        match change {
            Some(change) => change.try_on(&mut c, &old),
            None => c.try_insert_row(&row(&c, 4001, 60, 0)).map(|r| r.is_ok()),
        }
    };
    assert_eq!(done, Some(false));
    assert!(e.srv().unwrap().stack.env.has_stopped());
    assert!(Change::Set(2).on(&mut c, &old).await.is_err());
    drop(c);
    drop(trx);
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    assert_eq!(rows(&db.engine, "db/t").await, before);
    db.shutdown().await.unwrap();
}

/// In the ordinary way, a crash can leave an undo record whose change isn't in
/// the row. Without waiting, only an error between the two can. Recovery rolls
/// it back.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_leaves_an_undo_record_without_its_change(
    #[values(BOTH[0], BOTH[1])] change: Change,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    fill(e, "db/t", Kind::Plain).await;
    let before = rows(e, "db/t").await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    // This one is in the row, and is undone as well.
    let old = at(&mut c, 3990).await;
    Change::Set(1).on(&mut c, &old).await.unwrap();
    let old = at(&mut c, 4000).await;
    let failed = {
        let _planted = Planted::new(Plant::ChangeFailsAfterUndo);
        match change {
            Change::Delete => c.try_delete_row(),
            Change::Set(v) => {
                let new = row(&c, 4000, 60, v);
                c.try_update_row(&old, &new)
            }
        }
    };
    let failed = failed.unwrap().err().unwrap();
    assert_eq!(trx.itrx().unwrap().get_undo_no(), 2);
    e.srv().unwrap().stack.log.flush_to_end().await.unwrap();
    db.io.crash_now();
    drop(failed);
    drop(c);
    drop(trx);
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    assert_eq!(rows(&db.engine, "db/t").await, before);
    db.shutdown().await.unwrap();
}

/// These write more than the plain header of an undo log.
#[tokio::test]
async fn rarer_transactions_need_not_wait() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let n = e.srv().unwrap().trx_sys.shared.rseg_list.len() as u32;
    for i in 0..n + 3 {
        let trx = begin(&e).await;
        let itrx = trx.itrx().unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let old = at(&mut c, 4000).await;
        match i.checked_sub(n) {
            Some(1) => itrx.set_support_xa(true),
            Some(2) => itrx.set_dict_operation(TrxDictOp::Index, 0),
            _ => (),
        }
        // At first, no segment is cached.
        let r = Change::Set(i as u8).try_on(&mut c, &old);
        assert_eq!(r, Some(true), "{i}");
        drop(c);
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A task that finds all pages in memory lets the others run.
#[rstest]
#[tokio::test]
async fn changes_give_way_to_other_tasks(
    #[values(true, false)] deletes: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let mut old = at(&mut c, 0).await;
    let other = tokio::spawn(async {});
    let mut n = 0u32;
    while !other.is_finished() {
        n += 1;
        assert!(n < 700, "the other task doesn't run");
        if deletes {
            // Without `at`, which would give way itself.
            let mut k = c.clust_search_tuple_create();
            k.write_u32(0, 10 * n).unwrap();
            assert!(c.try_moveto(&k, SrchMode::Ge).is_some());
            c.delete_row().await.unwrap();
        } else {
            let new = row(&c, 0, 60, n as u8);
            c.update_row(&old, &new).await.unwrap();
            old = new;
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A delete through a cursor whose table was truncated finds no row. It takes
/// no lock then, so the table can be truncated again.
#[tokio::test]
async fn a_delete_without_a_row_takes_no_lock() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    assert!(c.next().await.is_err());
    let locks = &e.srv().unwrap().lock_sys;
    let n_locks = locks.n_locks();
    assert!(c.delete_row().await.is_err());
    assert_eq!(locks.n_locks(), n_locks);
    let again = timeout(LIMIT, e.table_truncate("db/t")).await;
    again.unwrap().unwrap();
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
