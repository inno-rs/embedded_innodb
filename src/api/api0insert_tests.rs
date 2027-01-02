//! Inserts without waiting (`docs/design/insert-without-waiting.md`): they
//! write the same as the others, and where they would have to wait, they
//! change nothing.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use rstest::rstest;
use tokio::time::timeout;

use super::{
    api0ahead_tests::{Setup, table},
    api0cur::HalfChange,
    api0force_tests,
    api0meet_tests::constraint,
    api0prefix_tests::create_index,
    api0truncated_tests::purge,
    *,
};
#[cfg(target_os = "linux")]
use crate::tests::test0missing::{self, none_at_each_page};
use crate::{
    btr::btr0io::BtrIo,
    buf::pool::{BufferPool, GetMode, LatchMode, ReadAhead},
    data::data0types::DTuple,
    dict::dict0crea::FkAction,
    innodb::innodb0types::{DbErr as InnerErr, PageId},
    log::log0log::Log,
    mtr::mtr0mtr::{LogSink, MtrLogSink},
    page::page0page::{
        page_get_max_insert_size, page_get_max_insert_size_after_reorganize,
    },
    row::{
        row0row::{row_build_index_entry, try_row_build},
        row0test::scan,
        row0types::RecCopy,
    },
    srv::{PageFormat, Srv},
    tests::{
        test0event::Recorder,
        test0rules::{Plant, finds, plant},
        test0stop::Stops,
    },
    trx::{
        trx0sys::TRX_SYS_SYSTEM_RSEG_ID, trx0trx::Trx as ITrx,
        trx0types::TrxDictOp,
    },
};

pub(super) const LIMIT: Duration = Duration::from_secs(60);
const PAGE: usize = 16 << 10;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Plain,
    Secondary,
    /// With a third column `w`, which has an index.
    Beside,
    /// With both indexes.
    Both,
    /// With `w`, and a unique index on it and the key.
    Unique,
    NoKey,
}

/// `CREATE TABLE <name> (a INT UNSIGNED, v BLOB)`, by default with the
/// primary key `a`.
pub(super) async fn create(e: &Engine, name: &str, kind: Kind) {
    let _ = e.database_create("db").await;
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_blob_col("v").unwrap();
    if kind != Kind::NoKey {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    if matches!(kind, Kind::Secondary | Kind::Both) {
        s.add_index("by_v").unwrap().add_col("v", 20).unwrap();
    }
    if matches!(kind, Kind::Beside | Kind::Both | Kind::Unique) {
        s.add_u32_col("w").unwrap();
        let mut by_w = s.add_index("by_w").unwrap();
        by_w.add_col("w", 0).unwrap();
        if kind == Kind::Unique {
            by_w.add_col("a", 0).unwrap();
            by_w.set_unique();
        }
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

pub(super) async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

pub(super) async fn open<'t>(
    e: &Engine,
    trx: &'t Trx,
    name: &str,
) -> Cursor<'t> {
    let mut c = e.open_table(name, Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c
}

pub(super) fn row(c: &Cursor<'_>, a: u32, len: usize) -> Tuple {
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, a).unwrap();
    t.col_set_value(1, Some(&vec![a as u8; len])).unwrap();
    set_w(&mut t, a);
    t
}

/// The column `w` of the row `a`, if there is one: many rows have the same.
pub(super) fn set_w(t: &mut Tuple, a: u32) {
    if t.n_user_cols() > 2 {
        t.write_u32(2, a % 70).unwrap();
    }
}

pub(super) async fn insert(
    c: &mut Cursor<'_>,
    a: u32,
    len: usize,
) -> Result<()> {
    let row = row(c, a, len);
    c.insert_row_waiting(&row).await
}

/// Whether the row is inserted without waiting.
fn inserts(c: &mut Cursor<'_>, a: u32, len: usize) -> bool {
    let row = row(c, a, len);
    matches!(c.try_insert_row(&row), Some(Ok(())))
}

/// The keys of `name`, with the lengths of their values.
pub(super) async fn rows(e: &Engine, name: &str) -> Vec<(u32, usize)> {
    let trx = begin(e).await;
    let mut c = e.open_table(name, Some(&trx)).await.unwrap();
    let mut all = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await.unwrap();
        let a = t.read_u32(0).unwrap().unwrap();
        let v = t.col_get_value(1).unwrap().unwrap();
        assert!(v.iter().all(|b| *b == a as u8), "{a}");
        all.push((a, v.len()));
        r = c.next().await;
    }
    drop(c);
    trx.commit().await.unwrap();
    all
}

pub(super) fn log(srv: &Srv) -> &Arc<Log> {
    match &srv.stack.log {
        LogSink::Redo(l) => l,
        LogSink::NoRedo(_) => unreachable!(),
    }
}

/// A table with the rows 0, 10, ..., 7990. Its root isn't a leaf, and the
/// leaves have room.
pub(super) async fn start(dir: &std::path::Path) -> Engine {
    let (e, _) = Setup::new(ReadAhead::Off).start(dir).await;
    fill(&e, "db/t", Kind::Plain).await;
    e
}

/// Creates such a table.
pub(super) async fn fill(e: &Engine, name: &str, kind: Kind) {
    create(e, name, kind).await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, name).await;
    let mut keys: Vec<u32> = (0..800).map(|i| 10 * i).collect();
    keys.shuffle(&mut StdRng::seed_from_u64(1));
    for a in keys {
        insert(&mut c, a, 60).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// The leaf of `db/t` with the row `a`, which must be there.
pub(super) async fn leaf_of(e: &Engine, a: u32) -> PageId {
    let trx = begin(e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, a).unwrap();
    c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
    let page = c.live.as_ref().unwrap().pb.pcur.page();
    drop(c);
    trx.commit().await.unwrap();
    page
}

/// What an insert or another change changes.
#[derive(Debug, PartialEq)]
pub(super) struct State {
    lsn: u64,
    pub(super) reserved: u64,
    pub(super) n_locks: usize,
    pub(super) undo_no: u64,
    n_inserted: u64,
    /// Rows that were updated, and deleted.
    pub(super) n_changed: (u64, u64),
    pub(super) pages: Vec<Vec<u8>>,
}

pub(super) async fn state(e: &Engine, trx: &Trx, pages: &[PageId]) -> State {
    let srv = e.srv().unwrap();
    let mut frames = Vec::new();
    for p in pages {
        let g = srv.stack.pool.get(*p, LatchMode::Shared, GetMode::Always);
        frames.push(g.await.unwrap().unwrap().as_ref().to_vec());
    }
    State {
        lsn: log(srv).get_lsn(),
        reserved: log(srv).reserved(),
        n_locks: srv.lock_sys.n_locks(),
        undo_no: trx.itrx().unwrap().get_undo_no(),
        n_inserted: srv.stats.sum(|s| s.rows_inserted.load(Ordering::Relaxed)),
        n_changed: (
            srv.stats.sum(|s| s.rows_updated.load(Ordering::Relaxed)),
            srv.stats.sum(|s| s.rows_deleted.load(Ordering::Relaxed)),
        ),
        pages: frames,
    }
}

/// Each page that an insert needs is missing once. It stops there, has written
/// nothing, and begins again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn it_stops_at_each_page_before_the_first_change() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    // It makes the undo log.
    insert(&mut c, 1, 60).await.unwrap();
    let row = row(&c, 4001, 60);
    let lsn = || log(e.srv().unwrap()).get_lsn();
    let (n, r) =
        none_at_each_page(lsn, || c.try_insert_row(&row).map(|r| r.is_ok()));
    assert!(r);
    // The root, the leaf and the page of the undo log.
    assert_eq!(n, 3);
    drop(c);
    trx.commit().await.unwrap();
    let rows = rows(&e, "db/t").await;
    assert_eq!(rows.iter().filter(|r| r.0 == 4001).count(), 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

pub(super) async fn undo_page(trx: &Trx) -> PageId {
    let logs = trx.itrx().unwrap().undo_logs();
    let undo = logs.insert_undo.as_ref().unwrap();
    PageId { space_id: undo.space, page_no: undo.last_page_no }
}

/// Each thing that an insert would have to wait for, alone: nothing changes.
/// Once it is free, the insert goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_changes_nothing_if_it_would_have_to_wait() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let pool = &srv.stack.pool;
    let leaf = leaf_of(&e, 4000).await;
    let of = table(&e, "db/t").await;
    let root = of.clust().def.root_page_id();
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let first = row(&c, 4001, 60);
    c.insert_row(&first).await.unwrap();
    let undo = undo_page(&trx).await;
    let pages = [root, leaf, undo];
    let mut next = 4001;

    macro_rules! refuses {
        ($what:literal, $hold:expr) => {{
            // The table has the multiples of ten.
            next += if next % 10 == 9 { 2 } else { 1 };
            let row = row(&c, next, 60);
            let before = state(&e, &trx, &pages).await;
            let held = $hold;
            assert!(c.try_insert_row(&row).is_none(), $what);
            drop(held);
            assert_eq!(state(&e, &trx, &pages).await, before, $what);
            let r = c.try_insert_row(&row).map(|r| r.is_ok());
            let free = {
                let p =
                    pool.get(leaf, LatchMode::Shared, GetMode::Always).await;
                let p = p.unwrap().unwrap();
                page_get_max_insert_size(p.as_ref(), 1)
            };
            assert_eq!(r, Some(true), "{}, {free} bytes free", $what);
            let after = state(&e, &trx, &pages).await;
            assert_eq!(after.undo_no, before.undo_no + 1);
            assert_eq!(after.n_inserted, before.n_inserted + 1);
            assert_eq!(after.n_locks, before.n_locks);
            assert_eq!(after.reserved, before.reserved);
            assert_eq!(after.pages[0], before.pages[0]);
            assert_ne!(after.pages[1], before.pages[1]);
            assert_ne!(after.pages[2], before.pages[2]);
        }};
    }
    let (x, s) = (LatchMode::Exclusive, LatchMode::Shared);
    // The next one remembers the leaf, and doesn't need the root any more.
    refuses!("the root", pool.try_get(root, x).unwrap());
    refuses!("the turn", trx.statement().await.unwrap());
    refuses!("the leaf", pool.try_get(leaf, s).unwrap());
    refuses!("the undo page", pool.try_get(undo, s).unwrap());
    refuses!("the index", {
        let mut io = srv.io.read().await.unwrap();
        BtrIo::lock_index(&mut io, &of.clust().def, true).await.unwrap();
        io
    });
    let log = log(srv);
    refuses!("the log files", {
        let mut rooms = Vec::new();
        while let Some(room) = srv.stack.log.try_log_room(16 << 10) {
            rooms.push(room);
        }
        rooms
    });

    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(log.reserved(), 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// After two rows on one leaf, the next one finds it without the pages above,
/// but only if it surely belongs there and the leaf is still the same.
#[tokio::test]
async fn an_insert_remembers_the_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let pool = &e.srv().unwrap().stack.pool;
    let root = table(&e, "db/t").await.clust().def.root_page_id();
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let leaf = leaf_of(&e, 4000).await;
    let (mut first, mut last) = (4000, 4000);
    while leaf_of(&e, first - 10).await == leaf {
        first -= 10;
    }
    while leaf_of(&e, last + 10).await == leaf {
        last += 10;
    }
    let mut free = (0..8000).filter(|a| a % 10 != 0);
    let mut remember = |c: &mut Cursor<'_>, near: u32| {
        // The second one goes to the leaf of the first one.
        for _ in 0..2 {
            let a = free.by_ref().find(|&a| a > near).unwrap();
            assert!(inserts(c, a, 60));
        }
    };
    // With the root latched, only the remembered leaf leads there.
    let finds = |c: &mut Cursor<'_>, a| {
        let _root = pool.try_get(root, LatchMode::Exclusive).unwrap();
        inserts(c, a, 60)
    };
    let mut c2 = open(&e, &trx, "db/t").await;
    // The first undo page.
    insert(&mut c2, 4001, 60).await.unwrap();
    assert!(inserts(&mut c2, 4002, 60));
    assert!(!finds(&mut c2, 4003), "after one row");
    remember(&mut c, 4003);
    assert!(finds(&mut c, 4022), "between two rows");
    assert!(finds(&mut c, first + 1), "behind the first one");
    assert!(finds(&mut c, last - 1), "before the last one");
    for (a, what) in [
        (first - 1, "before the first one"),
        (last + 1, "behind the last one"),
        (4000, "the same key"),
        (1, "another leaf"),
        (7991, "the last leaf"),
    ] {
        assert!(!finds(&mut c, a), "{what}");
        remember(&mut c, 4022);
    }
    // The page can't be read without being latched.
    let held = pool.try_get(leaf, LatchMode::Shared).unwrap();
    assert!(!inserts(&mut c, last - 2, 60), "a latched leaf");
    drop(held);

    // At the end of the index, nothing is to the right.
    assert!(inserts(&mut c2, 8001, 60) && inserts(&mut c2, 8002, 60));
    assert!(finds(&mut c2, 9000), "behind the last row of all");

    // Another cursor splits the leaf.
    remember(&mut c, 4040);
    let mut a = 4050;
    while leaf_of(&e, first).await == leaf_of(&e, last).await {
        a += 1;
        if a % 10 != 0 {
            let row = row(&c2, a, 900);
            c2.insert_row(&row).await.unwrap();
        }
    }
    assert!(!finds(&mut c, first + 2), "a split leaf");
    drop((c, c2));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Adds a unique index on `a`.
async fn unique_index(e: &Engine, table: &str) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = trx.index_schema_create("again", table).await.unwrap();
    s.add_col("a", 0).unwrap();
    s.set_unique();
    trx.index_create(&s).await.unwrap();
    drop(s);
    trx.commit().await.unwrap();
}

/// Rows that need something rarer take the ordinary way, and it inserts them
/// or finds the error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rarer_inserts_take_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/small", Kind::Plain).await;
    // Only one thing is in the way of each. (Compressed tables can't be
    // created yet.)
    let tables = [
        ("db/unique", Kind::Plain),
        ("db/no_key", Kind::NoKey),
        ("db/parent", Kind::Plain),
        ("db/child", Kind::Plain),
    ];
    for (name, kind) in tables {
        fill(&e, name, kind).await;
    }
    unique_index(&e, "db/unique").await;
    let cols: (&[&str], &[&str]) = (&["a"], &["a"]);
    constraint(&e, "db/child", "parent", cols, FkAction::Cascade).await;
    fill(&e, "db/unlocked", Kind::Plain).await;
    fill(&e, "db/changed", Kind::Plain).await;
    let srv = e.srv().unwrap();
    let leaf = leaf_of(&e, 4000).await;
    // A row that is only marked as deleted: a view keeps it.
    let view = begin(&e).await;
    let mut v = e.open_table("db/t", Some(&view)).await.unwrap();
    v.first().await.unwrap();
    {
        let trx = begin(&e).await;
        let mut c = open(&e, &trx, "db/t").await;
        c.set_lock_mode(LckMode::X).await.unwrap();
        let mut k = c.clust_search_tuple_create();
        k.write_u32(0, 3990).unwrap();
        c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        c.delete_row().await.unwrap();
        drop(c);
        trx.commit().await.unwrap();
    }

    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    let pages = [leaf, undo_page(&trx).await];
    for (a, len, result) in [
        (4000, 60, Err(DbErr::DuplicateKey)),
        (3990, 60, Ok(())),
        (4001, 12_000, Ok(())),
    ] {
        let row = row(&c, a, len);
        let before = state(&e, &trx, &pages).await;
        assert!(c.try_insert_row(&row).is_none(), "{a}");
        assert_eq!(state(&e, &trx, &pages).await, before, "{a}");
        let r = c.insert_row(&row).await;
        assert_eq!(r.map_err(|e| e.code()), result, "{a}");
    }
    // No lock on the table yet.
    {
        let mut other = e.open_table("db/unlocked", Some(&trx)).await.unwrap();
        let row = row(&other, 4001, 60);
        assert!(other.try_insert_row(&row).is_none(), "no lock");
        other.lock(LckMode::Ix).await.unwrap();
        assert!(matches!(other.try_insert_row(&row), Some(Ok(()))));
    }
    // The cursor doesn't know an index that was created after it.
    {
        let mut other = e.open_table("db/changed", Some(&trx)).await.unwrap();
        create_index(&e, "db/changed", "by_v", "v", 20).await.unwrap();
        other.lock(LckMode::Ix).await.unwrap();
        let row = row(&other, 4001, 60);
        assert!(other.try_insert_row(&row).is_none(), "a new index");
        other.insert_row(&row).await.unwrap();
    }
    // The root is the leaf, which the search finds out on the way.
    {
        let mut other = open(&e, &trx, "db/small").await;
        let row = row(&other, 4001, 60);
        assert!(matches!(other.try_insert_row(&row), Some(Ok(()))));
    }
    for (name, _) in tables {
        let mut other = open(&e, &trx, name).await;
        for a in 4001..4004 {
            let row = row(&other, a, 60);
            let before = state(&e, &trx, &pages).await;
            assert!(other.try_insert_row(&row).is_none(), "{name}");
            assert_eq!(state(&e, &trx, &pages).await, before, "{name}");
            other.insert_row(&row).await.unwrap();
        }
        drop(other);
    }
    // Purge is behind.
    let delay = &srv.trx_sys.shared.dml_needed_delay;
    let r4002 = row(&c, 4002, 60);
    delay.store(1, std::sync::atomic::Ordering::Relaxed);
    assert!(c.try_insert_row(&r4002).is_none());
    delay.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(c.try_insert_row(&r4002), Some(Ok(()))));
    drop((c, v));
    trx.commit().await.unwrap();
    view.commit().await.unwrap();

    let t = rows(&e, "db/t").await;
    assert_eq!(t.len(), 800 + 3);
    for r in [(3990, 60), (4001, 12_000), (4002, 60)] {
        assert!(t.contains(&r), "{r:?}");
    }
    assert_eq!(rows(&e, "db/small").await.len(), 1);
    for (name, _) in tables {
        assert_eq!(rows(&e, name).await.len(), 803, "{name}");
    }
    for name in ["db/unlocked", "db/changed"] {
        assert_eq!(rows(&e, name).await.len(), 801, "{name}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A row that is too long for the page as a whole takes the ordinary way,
/// also if it would fit on a leaf that is nearly empty.
#[tokio::test]
async fn large_values_take_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    create(&e, "db/t", Kind::Plain).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let large = row(&c, 100, 9_000);
    // Each leaf gets five of them, so the last one is often nearly empty.
    for a in 0..20 {
        insert(&mut c, a, 3_000).await.unwrap();
        assert!(c.try_insert_row(&large).is_none(), "{a}");
    }
    c.insert_row(&large).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await[20], (100, 9_000));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// If a split isn't finished, the search has to go to the right at the end.
/// Only the ordinary way does that.
#[tokio::test]
async fn an_unfinished_split_takes_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let s =
        Setup { format: PageFormat::Truncated, ..Setup::new(ReadAhead::Off) };
    let (e, _) = s.start(dir.path()).await;
    create(&e, "db/t", Kind::Plain).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let mut keys: Vec<u32> = (0..1_000).collect();
    keys.shuffle(&mut StdRng::seed_from_u64(3));
    let mut n_short = 0;
    for (i, a) in keys.into_iter().enumerate() {
        let left_behind = i > 500;
        let _planted =
            left_behind.then(|| Planted::new(Plant::SplitsLeftBehind));
        let row = row(&c, a, 200);
        match c.try_insert_row(&row) {
            Some(r) => {
                assert!(r.is_ok());
                n_short += usize::from(left_behind);
            }
            None => c.insert_row_waiting(&row).await.unwrap(),
        }
    }
    assert!(n_short > 100, "{n_short}");
    drop(c);
    trx.commit().await.unwrap();
    let keys: Vec<_> = rows(&e, "db/t").await.iter().map(|r| r.0).collect();
    assert_eq!(keys, (0..1_000).collect::<Vec<_>>());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A lock on the gap stops the short way, whoever has it, and also one that
/// isn't granted yet. It leaves no request. The ordinary way waits for the lock
/// of another transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_gap_takes_the_ordinary_way() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    for is_own in [true, false] {
        let a = if is_own { 4005 } else { 5005 };
        let other = begin(&e).await;
        let by = if is_own { &trx } else { &other };
        let mut o = e.open_table("db/t", Some(by)).await.unwrap();
        o.set_lock_mode(LckMode::S).await.unwrap();
        let mut k = o.clust_search_tuple_create();
        k.write_u32(0, a).unwrap();
        o.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        drop(o);
        let row = row(&c, a, 60);
        let n = srv.lock_sys.n_locks();
        assert!(c.try_insert_row(&row).is_none(), "own: {is_own}");
        assert_eq!(srv.lock_sys.n_locks(), n);
        let mut insert = Box::pin(c.insert_row(&row));
        if !is_own {
            let early = timeout(Duration::from_millis(50), &mut insert).await;
            assert!(early.is_err(), "it didn't wait for the lock");
        }
        other.commit().await.unwrap();
        timeout(LIMIT, insert).await.unwrap().unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await.len(), 803);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The first `n` pages of a file, without the fields that a write of the page
/// sets.
pub(super) async fn pages(e: &Engine, space_id: u32, n: u32) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for page_no in 0..n {
        let id = PageId { space_id, page_no };
        all.push(page(e, id).await);
    }
    all
}

/// A page, without the fields that its write sets.
pub(super) async fn page(e: &Engine, id: PageId) -> Vec<u8> {
    let pool = &e.srv().unwrap().stack.pool;
    let g = pool.get(id, LatchMode::Shared, GetMode::Always).await;
    let mut p = g.unwrap().unwrap().as_ref().to_vec();
    p[..4].fill(0);
    p[16..34].fill(0);
    p[PAGE - 8..].fill(0);
    p
}

/// Both ways write the same pages, with splits, several undo pages, rollbacks
/// and errors in between, for one to three indexes.
#[rstest]
#[tokio::test]
async fn both_ways_write_the_same(
    #[values(PageFormat::Plain, PageFormat::Truncated)] format: PageFormat,
    #[values(true, false)] in_order: bool,
    #[values(true, false)] long: bool,
    #[values(Kind::Plain, Kind::Beside, Kind::Both)] kind: Kind,
) {
    const ROWS: u32 = 3_000;
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { format, ..Setup::new(ReadAhead::Off) };
        let (e, _) = s.start(dir.path()).await;
        create(&e, "db/t", kind).await;
        let mut rng = StdRng::seed_from_u64(7);
        let mut keys: Vec<u32> = (0..ROWS).collect();
        if !in_order {
            keys.shuffle(&mut rng);
        }
        let (mut n_short, mut n_half) = (0, 0);
        let mut left = &keys[..];
        for i in 0.. {
            // Shorter undo logs are written over longer ones, and rolled back.
            let n = if long { 500 } else { [1, 1, 5, 2, 1][i % 5] };
            let some;
            (some, left) = left.split_at(n.min(left.len()));
            if some.is_empty() {
                break;
            }
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            for &a in some {
                let row = row(&c, a, rng.random_range(0..300));
                let r = match is_short.then(|| c.try_insert_row(&row)) {
                    Some(Some(Ok(()))) => {
                        n_short += 1;
                        Ok(())
                    }
                    Some(Some(Err(half))) => {
                        n_half += 1;
                        c.end_change(half).await
                    }
                    _ => c.insert_row_waiting(&row).await,
                };
                r.unwrap();
                if a % 50 == 0 {
                    let r = c.insert_row(&row).await.unwrap_err();
                    assert_eq!(r, DbErr::DuplicateKey);
                }
            }
            drop(c);
            match i % 3 {
                1 => trx.rollback().await.unwrap(),
                _ => trx.commit().await.unwrap(),
            }
        }
        // The rest waits for a split, a new undo page or the log.
        assert!(!is_short || n_short > ROWS * 7 / 10, "{n_short}");
        assert_eq!(n_half > 0, is_short && kind != Kind::Plain);
        keys_by_index(&e, "db/t").await;
        let space = table(&e, "db/t").await.clust().def.space;
        let n_pages =
            e.srv().unwrap().stack.env.fil.space_get_size(space).await as u32;
        assert!(n_pages > 15);
        let rows = rows(&e, "db/t").await;
        assert!((ROWS / 2..ROWS * 3 / 4).contains(&(rows.len() as u32)));
        let mut all = pages(&e, space, n_pages).await;
        all.extend(cached_undo_pages(&e).await);
        results.push((rows, all));
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    let (long, short) = (results.pop().unwrap(), results.pop().unwrap());
    assert_eq!(short.0, long.0);
    for (i, (a, b)) in short.1.iter().zip(&long.1).enumerate() {
        let differs = a.iter().zip(b).position(|(a, b)| a != b);
        assert_eq!(differs, None, "page {i}");
    }
    assert_eq!(short.1.len(), long.1.len());
}

/// The keys of the rows. Each index has the entries of these rows. Those that
/// are marked as deleted don't count, nor do dropped indexes.
pub(super) async fn keys_by_index(e: &Engine, name: &str) -> Vec<u32> {
    let t = table(e, name).await;
    let mut all: Option<Vec<u32>> = None;
    let mut rows = Vec::new();
    for i in t.indexes.iter().filter(|i| !i.is_dropped()) {
        let mut io = e.srv().unwrap().io.read().await.unwrap();
        let mut recs = scan(&mut io, i).await;
        drop(io);
        recs.retain(|r| !r.is_deleted());
        if i.is_clust() {
            let row = |r| try_row_build(&t, r, None).unwrap().0;
            rows = recs.iter().map(row).collect();
        }
        let bytes = |r: &RecCopy| {
            Vec::from_iter(r.fields().map(|f| f.map(<[u8]>::to_vec)))
        };
        let of_row = |row: &DTuple| {
            let entry = row_build_index_entry(row, None, i).unwrap();
            bytes(&RecCopy::from_tuple(&i.def, &entry, 0).unwrap())
        };
        let mut want: Vec<_> = rows.iter().map(of_row).collect();
        let mut found: Vec<_> = recs.iter().map(bytes).collect();
        want.sort();
        found.sort();
        assert!(found == want, "other entries in {}", i.dict.name);
        let key_field = (0..i.n_fields()).find(|f| i.col_no(*f) == 0).unwrap();
        let key = |r: &RecCopy| {
            let values = i.values(r).unwrap();
            let a = values.get(key_field).unwrap().unwrap();
            // The sign is stored the other way round.
            u32::from_be_bytes(a.try_into().unwrap()) ^ 1 << 31
        };
        let mut keys: Vec<u32> = recs.iter().map(key).collect();
        keys.sort();
        match &all {
            Some(all) => assert_eq!(&keys, all, "{}", i.dict.name),
            None => all = Some(keys),
        }
    }
    all.unwrap()
}

/// Waits for the statement that a dropped call has left to a task.
async fn wait_unfinished(trx: &Trx) {
    timeout(LIMIT, trx.itrx().unwrap().wait_unfinished()).await.unwrap();
}

/// The first byte of `v` in the row `a`, if it is there.
async fn byte_of(e: &Engine, a: u32) -> Option<u8> {
    let trx = begin(e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, a).unwrap();
    c.set_match_mode(MatchMode::Exact);
    let byte = match c.moveto(&k, SrchMode::Ge).await.into_result() {
        Ok(_) => {
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            Some(t.col_get_value(1).unwrap().unwrap()[0])
        }
        Err(_) => None,
    };
    drop(c);
    trx.commit().await.unwrap();
    byte
}

/// A change of all indexes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    Insert,
    Delete,
    Update,
    /// An update that others only stop at the new entry, when the old one is
    /// marked already.
    UpdateNew,
}

impl What {
    fn is_update(self) -> bool {
        matches!(self, What::Update | What::UpdateNew)
    }

    /// The row to change. Only an insert adds one.
    fn key(self) -> u32 {
        if self == What::Insert { 4001 } else { 4000 }
    }

    /// The row whose place in an index others lock to stop the change of `a`.
    fn stops_before(self, a: u32) -> u32 {
        a + u32::from(self == What::UpdateNew)
    }

    /// The first byte of `v` in the row `a` after the change, or without it.
    fn byte(self, a: u32, is_done: bool) -> Option<u8> {
        match self {
            What::Insert => is_done.then_some(a as u8),
            What::Delete => (!is_done).then_some(a as u8),
            _ => Some((a + u32::from(is_done)) as u8),
        }
    }

    /// Gets ready for the change of the row `a`, which is there if it isn't an
    /// insert. Returns the old and the new row.
    async fn prepare(self, c: &mut Cursor<'_>, a: u32) -> [Tuple; 2] {
        let old = row(c, a, 60);
        let mut new = row(c, a, 60);
        if self != What::Insert {
            let mut k = c.clust_search_tuple_create();
            k.write_u32(0, a).unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
            c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        }
        if self.is_update() {
            // Both indexes change.
            new.col_set_value(1, Some(&[(a + 1) as u8; 60])).unwrap();
            set_w(&mut new, a + 1);
        }
        [old, new]
    }

    fn try_on<'t>(
        self,
        c: &mut Cursor<'t>,
        [old, new]: &[Tuple; 2],
    ) -> Option<std::result::Result<(), HalfChange<'t>>> {
        match self {
            What::Insert => c.try_insert_row(new),
            What::Delete => c.try_delete_row(),
            _ => c.try_update_row(old, new),
        }
    }
}

/// A change that finds everything but one page goes on in the ordinary way
/// from the index where it has stopped. If it is given up there, nothing of it
/// is left.
#[cfg(target_os = "linux")]
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_goes_on_after_a_missing_page(
    #[values(What::Insert, What::Delete, What::Update)] what: What,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    fill(&e, "db/t", Kind::Both).await;
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    // The transaction has both undo logs.
    What::Delete.prepare(&mut c, 0).await;
    c.delete_row_waiting().await.unwrap();
    let mut want: Vec<u32> = (1..800).map(|i| 10 * i).collect();
    want.push(1);
    let mut changed = Vec::new();
    for goes_on in [true, false] {
        let (mut n_none, mut n_half) = (0, 0);
        for n in 0.. {
            let first = if goes_on { 4000 } else { 5000 };
            let a = first + 10 * n as u32 + u32::from(what == What::Insert);
            let row = what.prepare(&mut c, a).await;
            let mut is_done = || match what {
                What::Insert => want.push(a),
                What::Delete => want.retain(|k| *k != a),
                _ => (),
            };
            let undo_no = itrx.get_undo_no();
            let (r, was_missing) = {
                let _missing = test0missing::nth(n);
                (what.try_on(&mut c, &row), test0missing::nth_was_missing())
            };
            let half = match r {
                None => {
                    n_none += 1;
                    assert_eq!(itrx.get_undo_no(), undo_no);
                    continue;
                }
                Some(Ok(())) => {
                    is_done();
                    if was_missing {
                        // The remembered leaf.
                        continue;
                    }
                    break;
                }
                Some(Err(half)) => half,
            };
            n_half += 1;
            assert_eq!(itrx.get_undo_no(), undo_no + 1);
            // Nobody else can use the transaction now.
            assert!(itrx.try_turn().is_none());
            if goes_on {
                c.end_change(half).await.unwrap();
                is_done();
            } else {
                drop(half);
                assert!(itrx.try_turn().is_none() || !itrx.is_abandoned());
                wait_unfinished(&trx).await;
                assert_eq!(itrx.get_undo_no(), undo_no);
            }
            assert!(itrx.try_turn().is_some());
            changed.push((a, goes_on));
        }
        assert!(n_none > 0);
        // The root and the leaf of `by_v`, and `by_w`, which has one page.
        assert!(n_half >= 3, "{n_half}");
    }
    drop(c);
    trx.commit().await.unwrap();
    want.sort();
    assert_eq!(keys_by_index(&e, "db/t").await, want);
    for (a, is_done) in changed {
        assert_eq!(byte_of(&e, a).await, what.byte(a, is_done), "{a}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// What happens to a change that has to wait at another index than the
/// clustered one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    GoesOn,
    /// Its caller gives it up before or during the wait.
    Dropped,
    DroppedWaiting,
    TimesOut,
    Shutdown,
    Crash,
}

/// Locks the entry of the row `key` in the index `at` and all after it, with
/// their gaps.
async fn lock_from(e: &Engine, trx: &Trx, at: &str, key: u32) {
    let t = e.open_table("db/t", Some(trx)).await.unwrap();
    let mut o = t.open_index_using_name(at).await.unwrap();
    o.set_lock_mode(LckMode::S).await.unwrap();
    // A new row is the last one with its value.
    let mut k = o.sec_search_tuple_create();
    match at {
        "by_v" => k.col_set_value(0, Some(&[key as u8; 20])).unwrap(),
        _ => k.write_u32(0, key % 70).unwrap(),
    }
    o.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
    while o.next().await.is_ok() {}
}

/// A lock in another index stops a change behind the clustered one.
/// It leaves no request there, and its transaction stays taken until the
/// statement has ended in all indexes or in none.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_waits_at_another_index(
    #[values(
        What::Insert,
        What::Delete,
        What::Update,
        What::UpdateNew
    )]
    what: What,
    #[values("by_v", "by_w")] at: &str,
    #[values(
        Then::GoesOn,
        Then::Dropped,
        Then::DroppedWaiting,
        Then::TimesOut,
        Then::Shutdown,
        Then::Crash
    )]
    then: Then,
) {
    let short = Duration::from_millis(50);
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    fill(e, "db/t", Kind::Both).await;
    let srv = e.srv().unwrap();
    // Only the statement, so that the transaction can go on.
    srv.row_env().rollback_on_timeout.store(false, Ordering::Relaxed);
    let trx = begin(e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();

    let key = what.key();
    let other = begin(e).await;
    lock_from(e, &other, at, what.stops_before(key)).await;
    let new = what.prepare(&mut c, key).await;
    let n_locks = srv.lock_sys.n_locks();
    let half = what.try_on(&mut c, &new).unwrap().err().unwrap();
    assert_eq!(srv.lock_sys.n_locks(), n_locks);
    assert!(itrx.try_turn().is_none());
    let mut other = Some(other);
    match then {
        Then::Dropped => drop(half),
        Then::GoesOn | Then::DroppedWaiting | Then::TimesOut => {
            let mut rest = Box::pin(c.end_change(half));
            let early = timeout(short, &mut rest).await;
            assert!(early.is_err(), "it didn't wait for the lock");
            assert!(itrx.try_turn().is_none());
            if then == Then::GoesOn {
                other.take().unwrap().commit().await.unwrap();
            }
            if then != Then::DroppedWaiting {
                let r = timeout(LIMIT, rest).await.unwrap();
                let want = match then {
                    Then::GoesOn => Ok(()),
                    _ => Err(DbErr::LockWaitTimeout),
                };
                assert_eq!(r.map_err(|e| e.code()), want);
            }
        }
        Then::Shutdown => {
            {
                let mut rest = Box::pin(c.end_change(half));
                let early = timeout(short, &mut rest).await;
                assert!(early.is_err(), "it didn't wait for the lock");
                let end = e.clone().shutdown(ShutdownMode::Normal);
                let both = async { tokio::join!(rest, end) };
                let (r, end) = timeout(LIMIT, both).await.unwrap();
                assert_eq!(r.unwrap_err().code(), DbErr::Error);
                end.unwrap();
            }
            drop(c);
            drop((trx, other));
            drop(db);
            let db = api0force_tests::start(dir.path(), 0).await.unwrap();
            db.recovered().await.unwrap();
            assert_eq!(keys_by_index(&db.engine, "db/t").await.len(), 800);
            let byte = byte_of(&db.engine, key).await;
            assert_eq!(byte, what.byte(key, false));
            db.shutdown().await.unwrap();
            return;
        }
        Then::Crash => {
            srv.stack.log.flush_to_end().await.unwrap();
            db.io.crash_now();
            drop(half);
            drop(c);
            drop((trx, other));
            db.crash().await;
            let db = api0force_tests::start(dir.path(), 0).await.unwrap();
            db.recovered().await.unwrap();
            assert_eq!(keys_by_index(&db.engine, "db/t").await.len(), 800);
            let byte = byte_of(&db.engine, key).await;
            assert_eq!(byte, what.byte(key, false));
            db.shutdown().await.unwrap();
            return;
        }
    }
    wait_unfinished(&trx).await;
    assert_eq!(itrx.get_undo_no(), 1 + u64::from(then == Then::GoesOn));
    if let Some(other) = other {
        other.commit().await.unwrap();
    }
    let next = row(&c, 4002, 60);
    c.insert_row(&next).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    let mut want: Vec<u32> = (0..800).map(|i| 10 * i).collect();
    want.extend([1, 4002]);
    match what {
        _ if then != Then::GoesOn => (),
        What::Insert => want.push(key),
        What::Delete => want.retain(|k| *k != key),
        _ => (),
    }
    want.sort();
    assert_eq!(keys_by_index(e, "db/t").await, want);
    let byte = byte_of(e, key).await;
    assert_eq!(byte, what.byte(key, then == Then::GoesOn));
    db.shutdown().await.unwrap();
}

/// Whoever waits for the turn of a transaction gets it when a call is given up
/// between two indexes. At that moment the rest already counts as unfinished,
/// so that nobody takes the transaction for free.
#[rstest]
#[tokio::test]
async fn a_dropped_change_is_unfinished_before_it_gives_the_turn_back(
    #[values(What::Insert, What::Delete, What::Update)] what: What,
    #[values(false, true)] has_begun: bool,
) {
    /// Whether the change was unfinished when this was woken first.
    struct Woken(Arc<ITrx>, std::sync::OnceLock<bool>);
    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.1.get_or_init(|| self.0.is_abandoned());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    fill(&e, "db/t", Kind::Both).await;
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    let other = begin(&e).await;
    {
        let t = e.open_table("db/t", Some(&other)).await.unwrap();
        let mut o = t.open_index_using_name("by_w").await.unwrap();
        o.set_lock_mode(LckMode::S).await.unwrap();
        o.first().await.unwrap();
        while o.next().await.is_ok() {}
    }
    let key = what.key();
    let new = what.prepare(&mut c, key).await;
    let half = what.try_on(&mut c, &new).unwrap().err().unwrap();
    let woken = Arc::new(Woken(itrx.clone(), Default::default()));
    let waker = std::task::Waker::from(woken.clone());
    let mut cx = std::task::Context::from_waker(&waker);
    let mut turn = Box::pin(itrx.turn());
    assert!(turn.as_mut().poll(&mut cx).is_pending());
    if has_begun {
        let mut rest = Box::pin(c.end_change(half));
        let early = timeout(Duration::from_millis(50), &mut rest).await;
        assert!(early.is_err(), "it didn't wait for the lock");
        assert_eq!(woken.1.get(), None);
        drop(rest);
    } else {
        drop(half);
    }
    assert_eq!(woken.1.get(), Some(&true));
    drop(timeout(LIMIT, turn).await.unwrap().unwrap());
    assert_eq!(itrx.get_undo_no(), 0);
    drop(c);
    trx.commit().await.unwrap();
    other.commit().await.unwrap();
    assert_eq!(keys_by_index(&e, "db/t").await.len(), 800);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A dropped index stays in the definition of its table until the transaction
/// commits. Its changes leave the index alone, and go on with the one after it.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_passes_a_dropped_index(
    #[values(What::Insert, What::Delete, What::Update)] what: What,
) {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Off).start(dir.path()).await;
    fill(&e, "db/t", Kind::Both).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let by_v = e.index_get_id("db/t", "by_v").await.unwrap();
    trx.index_drop(by_v).await.unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    let t = c.live.as_ref().unwrap().rt.clone();
    let dropped: Vec<_> = t.indexes.iter().map(|i| i.is_dropped()).collect();
    assert_eq!(dropped, [false, true, false]);
    let first = what.key();
    for key in [first, first + 10] {
        let row = what.prepare(&mut c, key).await;
        match what.try_on(&mut c, &row) {
            Some(r) => assert!(r.is_ok()),
            None => panic!("it didn't take the short way"),
        }
    }
    drop(c);
    let mut io = e.srv().unwrap().io.read().await.unwrap();
    let recs = scan(&mut io, &t.indexes[1]).await;
    drop(io);
    assert_eq!(recs.iter().filter(|r| !r.is_deleted()).count(), 800);
    trx.commit().await.unwrap();
    let keys = keys_by_index(&e, "db/t").await;
    for key in [first, first + 10] {
        assert_eq!(keys.contains(&key), what != What::Delete);
        assert_eq!(byte_of(&e, key).await, what.byte(key, true));
    }
    let n = match what {
        What::Insert => 802,
        What::Delete => 798,
        _ => 800,
    };
    assert_eq!(keys.len(), n);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change panics, at each of its events in turn, in one go or after it has
/// stopped at another index. Its transaction can't commit it, and nothing of it
/// is left.
#[rstest]
#[tokio::test]
async fn a_change_panics_at_each_event(
    #[values(
        What::Insert,
        What::Delete,
        What::Update,
        What::UpdateNew
    )]
    what: What,
    #[values(None, Some("by_v"), Some("by_w"))] stops_at: Option<&str>,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = api0force_tests::start(dir.path(), 0).await.unwrap();
    fill(&db.engine, "db/t", Kind::Both).await;
    let want: Vec<u32> = (0..800).map(|i| 10 * i).collect();
    for at in 1.. {
        let e = &db.engine;
        let trx = begin(e).await;
        let mut c = open(e, &trx, "db/t").await;
        insert(&mut c, 1, 60).await.unwrap();
        if what != What::Insert {
            // The transaction has an undo log for these, too.
            what.prepare(&mut c, 0).await;
            c.delete_row_waiting().await.unwrap();
        }
        let key = what.key();
        let other = begin(e).await;
        if let Some(index) = stops_at {
            lock_from(e, &other, index, what.stops_before(key)).await;
        }
        let new = what.prepare(&mut c, key).await;

        let events = Recorder::default();
        let n = Arc::new(AtomicUsize::new(0));
        let in_change = Arc::new(AtomicBool::new(false));
        let (m, counts) = (n.clone(), in_change.clone());
        events.at_each(move || {
            if counts.load(Ordering::Relaxed) {
                let i = m.fetch_add(1, Ordering::Relaxed) + 1;
                assert_ne!(i, at, "a planned panic");
            }
            None
        });
        let poll = |f: &mut dyn FnMut() -> Poll<bool>| {
            in_change.store(true, Ordering::Relaxed);
            let r = catch_unwind(AssertUnwindSafe(f));
            in_change.store(false, Ordering::Relaxed);
            r.unwrap_or(Poll::Ready(false))
        };
        let listening = events.listen();
        let (is_done, has_stopped) = {
            let mut half = None;
            let r = poll(&mut || match what.try_on(&mut c, &new) {
                Some(r) => {
                    half = r.err();
                    Poll::Ready(true)
                }
                None => panic!("it didn't take the short way"),
            });
            other.commit().await.unwrap();
            match half {
                Some(half) => {
                    let mut rest = Box::pin(c.end_change(half));
                    let all = std::future::poll_fn(|cx| {
                        poll(&mut || rest.as_mut().poll(cx).map(|r| r.is_ok()))
                    });
                    (timeout(LIMIT, all).await.unwrap(), true)
                }
                None => (r == Poll::Ready(true), false),
            }
        };
        drop(listening);

        let has_panicked = n.load(Ordering::Relaxed) >= at;
        assert_eq!(is_done, !has_panicked, "event {at}");
        if has_panicked {
            assert!(insert(&mut c, 3, 60).await.is_err(), "event {at}");
        }
        drop(c);
        if !has_panicked {
            assert_eq!(has_stopped, stops_at.is_some());
            // The commits in three indexes, and the turn to two of them. An
            // update has two commits and turns in each of these.
            let n = if what.is_update() { 9 } else { 5 };
            assert!(at > n, "{at} events");
            trx.rollback().await.unwrap();
            break;
        }
        assert!(trx.commit().await.is_err(), "event {at}");
        db.crash().await;
        db = api0force_tests::start(dir.path(), 0).await.unwrap();
        db.recovered().await.unwrap();
        assert_eq!(keys_by_index(&db.engine, "db/t").await, want);
        let byte = byte_of(&db.engine, key).await;
        assert_eq!(byte, what.byte(key, false), "event {at}");
    }
    db.shutdown().await.unwrap();
}

/// Inserts rows of 100 bytes in one transaction, and returns how many went the
/// short way, if they may.
async fn fill_gaps(e: &Engine, keys: &[u32], may_be_short: bool) -> usize {
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    let mut n_short = 0;
    for &a in keys {
        if may_be_short && inserts(&mut c, a, 100) {
            n_short += 1;
        } else {
            insert(&mut c, a, 100).await.unwrap();
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    n_short
}

/// Deletes these rows of `db/t`, and purges them.
async fn make_gaps(e: &Engine, keys: &[u32]) {
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut k = c.clust_search_tuple_create();
    for &a in keys {
        k.write_u32(0, a).unwrap();
        c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        c.delete_row().await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    purge(e).await;
}

/// A split and purge leave gaps in a page. Rows go there without waiting, and
/// the pages are the same as in the ordinary way.
#[rstest]
#[tokio::test]
async fn gaps_are_filled_without_waiting(
    #[values(PageFormat::Plain, PageFormat::Prefix, PageFormat::Truncated)]
    format: PageFormat,
) {
    const ROWS: usize = 3_000;
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { format, ..Setup::new(ReadAhead::Off) };
        let (e, _) = s.start(dir.path()).await;
        create(&e, "db/t", Kind::Plain).await;
        let mut keys: Vec<u32> = (0..ROWS as u32).collect();
        keys.shuffle(&mut StdRng::seed_from_u64(5));
        let n = fill_gaps(&e, &keys, is_short).await;
        // The rest waits for a split, a new undo page or the log.
        assert!(!is_short || n > ROWS * 95 / 100, "after splits: {n}");
        let some = &keys[..ROWS / 5];
        make_gaps(&e, some).await;
        let n = fill_gaps(&e, some, is_short).await;
        assert!(!is_short || n > some.len() * 95 / 100, "after purge: {n}");
        let space = table(&e, "db/t").await.clust().def.space;
        let fil = &e.srv().unwrap().stack.env.fil;
        let n_pages = fil.space_get_size(space).await as u32;
        let rows = rows(&e, "db/t").await;
        assert!(rows.iter().copied().eq((0..ROWS as u32).map(|a| (a, 100))));
        results.push(pages(&e, space, n_pages).await);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
    assert_eq!(results[0].len(), results[1].len());
    for (i, (a, b)) in results[0].iter().zip(&results[1]).enumerate() {
        let differs = a.iter().zip(b).position(|(a, b)| a != b);
        assert_eq!(differs, None, "page {i}");
    }
}

/// Recovery puts the rows into the same gaps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_in_gaps_survive_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    create(e, "db/t", Kind::Plain).await;
    let mut keys: Vec<u32> = (0..2_000).collect();
    keys.shuffle(&mut StdRng::seed_from_u64(5));
    fill_gaps(e, &keys, true).await;
    make_gaps(e, &keys[..400]).await;
    let n = fill_gaps(e, &keys[..400], true).await;
    assert!(n > 380, "{n}");
    let space = table(e, "db/t").await.clust().def.space;
    let fil = &e.srv().unwrap().stack.env.fil;
    let n_pages = fil.space_get_size(space).await as u32;
    let before = pages(e, space, n_pages).await;
    e.srv().unwrap().stack.log.flush_to_end().await.unwrap();
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    let after = pages(&db.engine, space, n_pages).await;
    // From the root on. On the pages before it, the fields for the neighbours
    // aren't used, and the log doesn't have them.
    let both = before.iter().zip(&after).enumerate();
    for (i, (a, b)) in both.skip(3) {
        let differs = a.iter().zip(b).position(|(a, b)| a != b);
        assert_eq!(differs, None, "page {i}");
    }
    let all = rows(&db.engine, "db/t").await;
    assert!(all.into_iter().eq((0..2_000).map(|a| (a, 100))));
    db.shutdown().await.unwrap();
}

/// A gap that is one byte too small isn't enough, and nothing changes. A row
/// that just fits goes there.
async fn a_gap_has_to_be_large_enough() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let leaf = leaf_of(&e, 4000).await;
    let room = async || {
        let p = page(&e, leaf).await;
        let whole = page_get_max_insert_size_after_reorganize(&p, 1);
        (page_get_max_insert_size(&p, 1), whole)
    };
    // Until no other one has room behind the last record. No two rows in turn
    // are neighbours, because then the page would be split before.
    let keys = (0..500).map(|i| 3500 + 37 * i % 500);
    let keys: Vec<u32> = keys.filter(|a| a % 10 != 0).collect();
    for &a in &keys {
        if room().await.0 < 90 {
            break;
        }
        insert(&mut c, a, 60).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    make_gaps(&e, &keys[..9]).await;
    let (behind, whole) = room().await;
    assert!(behind < 80 && whole > 700, "{behind} {whole}");

    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    // It makes the undo log.
    insert(&mut c, 1, 60).await.unwrap();
    let pages = [leaf, undo_page(&trx).await];
    let before = state(&e, &trx, &pages).await;
    assert!(!inserts(&mut c, 4001, 61));
    assert_eq!(state(&e, &trx, &pages).await, before);
    assert!(inserts(&mut c, 4001, 60));
    assert_eq!(room().await.0, behind);
    // The ordinary way reorganizes the page.
    insert(&mut c, 4002, 61).await.unwrap();
    assert!(room().await.0 > behind);
    assert_eq!(leaf_of(&e, 4002).await, leaf);
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[test]
fn a_gap_that_is_too_small_is_found() {
    finds(Plant::GapOneByteTooSmall, a_gap_has_to_be_large_enough);
}

/// The file of a table grows before anything is latched, also for the pages of
/// indexes and for rows that become longer. Only the later pages of a long
/// value can still need more with the row latched. A statement that `stops`
/// after each step looks again before the next one.
#[rstest]
#[tokio::test]
async fn a_table_grows_without_latches(
    #[values(PageFormat::Plain, PageFormat::Prefix)] format: PageFormat,
    #[values(false, true)] stops: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { format, ..Setup::new(ReadAhead::Off) };
    let (e, _) = s.start(dir.path()).await;
    create(&e, "db/t", Kind::Secondary).await;
    let space = table(&e, "db/t").await.clust().def.space;
    let fil = &e.srv().unwrap().stack.env.fil;
    let n_late =
        || fil.n_grown_late.load(std::sync::atomic::Ordering::Relaxed);
    // The creation of an index still extends the file itself.
    let before = n_late();
    let mut keys: Vec<u32> = (0..4_000).collect();
    keys.shuffle(&mut StdRng::seed_from_u64(7));
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    let stops = stops.then(Stops::new);
    for &a in &keys {
        insert(&mut c, a, 1_000).await.unwrap();
    }
    for a in 0..400 {
        let mut k = c.clust_search_tuple_create();
        k.write_u32(0, a).unwrap();
        assert_eq!(c.moveto(&k, SrchMode::Ge).await.into_result(), Ok(0));
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let new = row(&c, a, 5_000);
        c.update_row(&old, &new).await.unwrap();
    }
    // Each insert stops after the entry of the clustered index at least.
    assert!(stops.as_ref().is_none_or(|s| s.count() >= keys.len()));
    drop((c, stops));
    trx.commit().await.unwrap();
    // From 4 pages, first page by page and then by a megabyte.
    assert!(fil.space_get_size(space).await >= 6 * 64);
    assert_eq!(n_late(), before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor makes each row in the memory of the one before. Nothing of that is
/// left in it, whatever the rows are, and also after a row that went the
/// ordinary way or a TRUNCATE.
#[tokio::test]
async fn a_row_has_nothing_of_the_one_before() {
    type Row = [Option<Vec<u8>>; 4];
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/u", TblFmt::Dynamic, 0).unwrap();
    // The end of a record says what the key has lost: the spaces at the end.
    s.add_col("s", ColType::Varchar, ColAttr::NOT_NULL, 0, 40).unwrap();
    s.add_col("p", ColType::Varchar, ColAttr::NOT_NULL, 0, 90).unwrap();
    s.add_col("c", ColType::Binary, ColAttr::NONE, 0, 20).unwrap();
    s.add_blob_col("v").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("s", 0).unwrap();
    pk.add_col("p", 5).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();

    let mut rng = StdRng::seed_from_u64(3);
    let mut some = |i: u32, len: usize| {
        let mut b = format!("{i:05}").into_bytes();
        let n = rng.random_range(0..=len);
        b.extend((0..n).map(|_| b"aAbB zZ9"[rng.random_range(0..8)]));
        b.push(b'x');
        b.resize(b.len() + rng.random_range(0..4), b' ');
        b
    };
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/u").await;
    let index = table(&e, "db/u").await.clust().clone();
    assert!(index.restore_pos().is_some());
    let mut n_short = 0;
    for part in 0..2 {
        let mut all: Vec<Row> = Vec::new();
        for i in 0..1000 {
            let len = if i % 100 == 99 { 20_000 } else { 200 };
            let mut row =
                [some(i, 31), some(i, 81), some(i, 11), some(i, len)]
                    .map(Some);
            row[2].take_if(|_| i % 3 == 0);
            row[3].take_if(|_| i % 5 == 0);
            let mut t = c.clust_read_tuple_create();
            for (i, v) in row.iter().enumerate() {
                t.col_set_value(i, v.as_deref()).unwrap();
            }
            match c.try_insert_row(&t) {
                Some(r) => {
                    assert!(r.is_ok());
                    n_short += 1;
                }
                None => c.insert_row_waiting(&t).await.unwrap(),
            }
            if let Some(c) = &mut row[2] {
                c.resize(20, 0);
            }
            all.push(row);
        }
        let mut r = c.first().await;
        for row in &all {
            r.unwrap();
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            for (i, v) in row.iter().enumerate() {
                assert_eq!(t.col_get_value(i).unwrap(), v.as_deref(), "{i}");
            }
            r = c.next().await;
        }
        assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
        if part == 0 {
            trx.schema_lock_exclusive().await.unwrap();
            open(&e, &trx, "db/u").await.truncate().await.unwrap();
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    assert!(n_short > 1500, "{n_short}");
}

/// A tuple with only the key gives a row whose other columns are NULL, also
/// after a row with a value.
#[tokio::test]
async fn a_missing_column_is_null() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 100).await.unwrap();
    assert!(inserts(&mut c, 2, 100));
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, 3).unwrap();
    assert!(matches!(c.try_insert_row(&key), Some(Ok(()))));
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    assert_eq!(t.read_u32(0).unwrap(), Some(3));
    assert_eq!(t.col_get_value(1).unwrap(), None);
    drop(c);
    trx.commit().await.unwrap();
}

/// A row whose `NOT NULL` column was never set is refused both ways.
#[tokio::test]
async fn a_missing_not_null_column_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/n", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_col("b", ColType::Varchar, ColAttr::NOT_NULL, 0, 900).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("a", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();

    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/n").await;
    let mut t = c.clust_read_tuple_create();
    t.col_set_value(1, Some(&[b'b'; 900])).unwrap();
    // The short way needs a table with more than one page.
    let mut was_short = false;
    for a in 0..40 {
        t.write_u32(0, a).unwrap();
        was_short = c.try_insert_row(&t).is_some();
        if !was_short {
            c.insert_row_waiting(&t).await.unwrap();
        }
    }
    assert!(was_short);
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, 40).unwrap();
    assert!(c.try_insert_row(&t).is_none());
    let r = c.insert_row_waiting(&t).await;
    assert_eq!(r.unwrap_err(), DbErr::DataMismatch);
    drop(c);
    trx.commit().await.unwrap();
}

/// The pages of the cached undo segments for inserts, in the order in which
/// they are used again.
pub(super) async fn cached_undo_pages(e: &Engine) -> Vec<Vec<u8>> {
    let sys = &e.srv().unwrap().trx_sys;
    let mut all = Vec::new();
    for &id in &sys.shared.rseg_list {
        let rseg = sys.rseg(id).unwrap().lock();
        let undo = rseg.insert_undo_cached.iter();
        let ids: Vec<_> = undo.map(|u| (u.space, u.hdr_page_no)).collect();
        drop(rseg);
        for (space_id, page_no) in ids {
            all.push(page(e, PageId { space_id, page_no }).await);
        }
    }
    all
}

/// Every rollback segment that transactions get has a cached undo segment for
/// inserts then. It still has the records of three inserts.
async fn cache_undo(e: &Engine) {
    create(e, "db/other", Kind::Plain).await;
    let n = e.srv().unwrap().trx_sys.shared.rseg_list.len() as u32;
    for a in 0..n {
        let trx = begin(e).await;
        let mut c = open(e, &trx, "db/other").await;
        for i in 0..3 {
            insert(&mut c, 3 * a + i, 60).await.unwrap();
        }
        drop(c);
        trx.commit().await.unwrap();
    }
}

/// A transaction that only has what a first insert leaves behind if it gives
/// up. It has written nothing, and nothing is left of it.
async fn ends_without_a_change(e: &Engine, trx: Trx) {
    let srv = e.srv().unwrap();
    let id = trx.itrx().unwrap().id();
    assert_ne!(id, 0);
    // The C interface asks this before it commits without the runtime.
    assert!(!trx.has_only_read());
    assert!(srv.trx_sys.trx_is_active(id));
    let lsn = log(srv).get_lsn();
    assert_eq!(trx.commit_with_lsn().await.unwrap(), None);
    assert_eq!(log(srv).get_lsn(), lsn);
    assert!(!srv.trx_sys.trx_is_active(id));
    assert_eq!(srv.lock_sys.n_locks(), 0);
}

/// The first insert of a transaction, which has no id, no lock and no undo log
/// yet, doesn't wait if an undo segment is cached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_insert_takes_a_cached_undo_segment() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let srv = e.srv().unwrap();
    let is_cached = async |n: usize| {
        let ids = &srv.trx_sys.shared.rseg_list;
        assert!(ids.len() > 1);
        // No transaction gets that of the system.
        for &id in ids.iter().filter(|&&id| id != TRX_SYS_SYSTEM_RSEG_ID) {
            let rseg = srv.trx_sys.rseg(id).unwrap().lock();
            assert_eq!(rseg.insert_undo_cached.len(), n);
        }
    };
    for &id in &srv.trx_sys.shared.rseg_list {
        let mut rseg = srv.trx_sys.rseg(id).unwrap().lock();
        // They are lost, which nobody notices here.
        rseg.insert_undo_cached.clear();
    }
    {
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(inserts(&mut c, 4001, 60), "it makes a segment");
        assert_eq!(trx.itrx().unwrap().get_undo_no(), 1);
        drop(c);
        trx.rollback().await.unwrap();
    }
    cache_undo(&e).await;
    is_cached(1).await;
    for a in 4001..4006 {
        let trx = begin(&e).await;
        let itrx = trx.itrx().unwrap().clone();
        assert_eq!(itrx.id(), 0);
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(inserts(&mut c, a, 60), "{a}");
        assert_eq!(itrx.get_undo_no(), 1);
        let rseg_id = itrx.lock_inner().rseg_id.unwrap();
        let rseg = srv.trx_sys.rseg(rseg_id).unwrap().lock();
        assert_eq!(rseg.insert_undo_list.len(), 1);
        assert!(rseg.insert_undo_cached.is_empty());
        drop(rseg);
        drop(c);
        if a == 4003 {
            trx.rollback().await.unwrap();
        } else {
            assert!(trx.commit_with_lsn().await.unwrap().is_some());
        }
        assert_eq!(srv.lock_sys.n_locks(), 0);
    }
    is_cached(1).await;
    assert_eq!(rows(&e, "db/t").await.len(), 804);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// What the ordinary way checks before it gives out an id comes before the id
/// here, too. The transaction gets neither an id nor a lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_insert_checks_before_it_takes_an_id() {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    cache_undo(&e).await;
    let srv = e.srv().unwrap();

    macro_rules! refuses {
        ($what:literal, $trx:expr, $len:expr, $hold:expr) => {{
            let trx = $trx;
            let itrx = trx.itrx().unwrap().clone();
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            let r = row(&c, 4001, $len);
            {
                #[allow(
                    clippy::redundant_closure_call,
                    clippy::let_unit_value
                )]
                let _held = $hold(&itrx);
                assert!(c.try_insert_row(&r).is_none(), $what);
            }
            assert_eq!(itrx.id(), 0, $what);
            assert_eq!(srv.lock_sys.n_locks(), 0, $what);
            drop(c);
            trx
        }};
    }
    let past = e.trx_begin_at_lsn(srv.current_lsn()).await.unwrap();
    let trx = refuses!("reads the past", past, 60, |_| ());
    trx.rollback().await.unwrap();
    let trx = refuses!("large", begin(&e).await, 12_000, |_| ());
    trx.commit().await.unwrap();
    let rooms = |_: &_| {
        let mut rooms = Vec::new();
        while let Some(room) = srv.stack.log.try_log_room(16 << 10) {
            rooms.push(room);
        }
        rooms
    };
    let trx = refuses!("the log files", begin(&e).await, 60, rooms);
    trx.commit().await.unwrap();
    let begun = &srv.trx_sys.shared.closing.begun;
    let begins = |_: &_| _ = begun.set(srv.trx_sys.changes());
    let trx = refuses!("a shutdown", begin(&e).await, 60, begins);
    begun.unset();
    trx.commit().await.unwrap();
    let is_open = &srv.open_dict_trx;
    let opens = |_: &_| is_open.store(true, SeqCst);
    let trx = refuses!("a dictionary change", begin(&e).await, 60, opens);
    is_open.store(false, SeqCst);
    trx.commit().await.unwrap();
    let delay = &srv.trx_sys.shared.dml_needed_delay;
    let trx =
        refuses!("purge", begin(&e).await, 60, |_| delay.store(1, SeqCst));
    delay.store(0, SeqCst);
    trx.commit().await.unwrap();

    // It has to be rolled back, and the next call says so.
    let trx = refuses!("failed", begin(&e).await, 60, |t: &Arc<ITrx>| {
        let failure = Some((InnerErr::Deadlock, 0));
        t.set_failure(&mut t.lock_inner(), failure);
    });
    let mut c = e.open_table("db/t", None).await.unwrap();
    c.attach_trx(&trx).unwrap();
    let r = c.insert_row(&row(&c, 4001, 60)).await;
    assert_eq!(r.unwrap_err(), DbErr::Deadlock);
    drop(c);
    trx.rollback().await.unwrap();

    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let new = trx.hand_over().await;
    assert!(c.try_insert_row(&row(&c, 4001, 60)).is_none(), "handed over");
    assert_eq!(new.itrx().unwrap().id(), 0);
    drop(c);
    new.commit().await.unwrap();
    assert_eq!(rows(&e, "db/t").await.len(), 800);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let db = api0force_tests::start(dir.path(), 4).await.unwrap();
    let e = &db.engine;
    let trx = begin(e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    assert!(c.try_insert_row(&row(&c, 4001, 60)).is_none(), "level 4");
    assert_eq!(trx.itrx().unwrap().id(), 0);
    let r = c.insert_row(&row(&c, 4001, 60)).await;
    assert_eq!(r.unwrap_err(), DbErr::Readonly);
    drop(c);
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
}

/// After the id, a first insert leaves at most the id and the lock behind, and
/// the ordinary way goes on with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_insert_may_leave_its_id_and_the_lock() {
    use std::sync::atomic::Ordering::SeqCst;

    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    cache_undo(&e).await;
    let srv = e.srv().unwrap();
    let pool = &srv.stack.pool;
    let leaf = leaf_of(&e, 4000).await;
    let mut a = 4000;

    // The highest id has to be written first. The short way never does that.
    {
        let reserved = &srv.trx_sys.shared.reserved_trx_ids;
        let next = srv.trx_sys.state().max_trx_id;
        let written = reserved.swap(next, SeqCst);
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        for _ in 0..2 {
            assert!(c.try_insert_row(&row(&c, 4001, 60)).is_none(), "the id");
            assert_eq!(srv.lock_sys.n_locks(), 0);
        }
        reserved.store(written, SeqCst);
        drop(c);
        ends_without_a_change(&e, trx).await;
    }

    // A lock on the table: no request stays in the queue.
    {
        let other = begin(&e).await;
        let mut o = e.open_table("db/t", Some(&other)).await.unwrap();
        o.lock(LckMode::S).await.unwrap();
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(c.try_insert_row(&row(&c, 1, 60)).is_none(), "the table");
        assert_eq!(srv.lock_sys.n_locks(), 1);
        drop((c, o));
        other.commit().await.unwrap();
        ends_without_a_change(&e, trx).await;
    }
    // Nor does it overtake a request that waits.
    {
        let holder = begin(&e).await;
        let h = open(&e, &holder, "db/t").await;
        let other = begin(&e).await;
        let mut o = e.open_table("db/t", Some(&other)).await.unwrap();
        let mut waits = Box::pin(o.lock(LckMode::X));
        let short = Duration::from_millis(50);
        assert!(timeout(short, &mut waits).await.is_err());
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        assert!(c.try_insert_row(&row(&c, 1, 60)).is_none(), "the queue");
        assert_eq!(srv.lock_sys.n_locks(), 2);
        drop((c, h));
        holder.commit().await.unwrap();
        timeout(LIMIT, waits).await.unwrap().unwrap();
        drop(o);
        other.commit().await.unwrap();
        ends_without_a_change(&e, trx).await;
    }

    macro_rules! refuses {
        ($what:literal, |$undo:ident| $hold:expr) => {
            for goes_on in [true, false] {
                let trx = begin(&e).await;
                let itrx = trx.itrx().unwrap().clone();
                itrx.start_if_not_started().await.unwrap();
                let rseg_id = itrx.lock_inner().rseg_id.unwrap();
                let rseg = srv.trx_sys.rseg(rseg_id).unwrap();
                let undo = {
                    let rseg = rseg.lock();
                    let undo = rseg.insert_undo_cached.first().unwrap();
                    let (space_id, page_no) = (undo.space, undo.hdr_page_no);
                    PageId { space_id, page_no }
                };
                let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
                a += 1;
                let row = row(&c, a, 60);
                let before = state(&e, &trx, &[leaf, undo]).await;
                {
                    let $undo = undo;
                    let _held = $hold;
                    assert!(c.try_insert_row(&row).is_none(), $what);
                }
                let after = state(&e, &trx, &[leaf, undo]).await;
                assert_eq!((before.n_locks, after.n_locks), (0, 1));
                let after = State { n_locks: 0, ..after };
                assert_eq!(after, before, $what);
                assert_eq!(rseg.lock().insert_undo_cached.len(), 1);
                if goes_on {
                    assert!(inserts(&mut c, a, 60), $what);
                    drop(c);
                    trx.commit().await.unwrap();
                } else {
                    drop(c);
                    ends_without_a_change(&e, trx).await;
                }
            }
        };
    }
    let s = LatchMode::Shared;
    refuses!("the leaf", |_undo| pool.try_get(leaf, s).unwrap());
    refuses!("the undo page", |undo| pool.try_get(undo, s).unwrap());
    // These write more than the plain header.
    for (is_xa, a) in [(true, 4009), (false, 4011)] {
        let trx = begin(&e).await;
        let itrx = trx.itrx().unwrap();
        if is_xa {
            itrx.set_support_xa(true);
        } else {
            itrx.set_dict_operation(TrxDictOp::Index, 0);
        }
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let r = row(&c, a, 60);
        assert_eq!(c.try_insert_row(&r).map(|r| r.is_ok()), Some(true));
        let logs = itrx.undo_logs();
        let undo = logs.insert_undo.as_ref().unwrap();
        assert_eq!(undo.dict_operation, !is_xa);
        drop(logs);
        drop(c);
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Plants a mistake until this is dropped.
pub(super) struct Planted;

impl Planted {
    pub(super) fn new(bug: Plant) -> Self {
        plant(Some(bug));
        Planted
    }
}

impl Drop for Planted {
    fn drop(&mut self) {
        plant(None);
    }
}

/// If an insert fails after its undo record is written, the statement is
/// undone, and the transaction goes on.
#[tokio::test]
async fn a_failed_insert_is_undone() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    cache_undo(&e).await;
    {
        // The first one of its transaction. The undo log stays, and is empty.
        let trx = begin(&e).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let r = {
            let _planted = Planted::new(Plant::ChangeFailsAfterUndo);
            c.insert_row(&row(&c, 4003, 60)).await
        };
        assert_eq!(r.unwrap_err(), DbErr::Corruption);
        assert_eq!(trx.itrx().unwrap().get_undo_no(), 0);
        assert!(inserts(&mut c, 4003, 70));
        drop(c);
        trx.rollback().await.unwrap();
    }
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    c.insert_row(&row(&c, 4001, 60)).await.unwrap();
    let r = {
        let _planted = Planted::new(Plant::ChangeFailsAfterUndo);
        c.insert_row(&row(&c, 4002, 60)).await
    };
    assert_eq!(r.unwrap_err(), DbErr::Corruption);
    assert_eq!(itrx.get_undo_no(), 1);
    assert!(matches!(c.try_insert_row(&row(&c, 4002, 70)), Some(Ok(()))));
    drop(c);
    trx.commit().await.unwrap();
    let all = rows(&e, "db/t").await;
    assert_eq!(all.len(), 802);
    let near = [(4000, 60), (4001, 60), (4002, 70), (4010, 60)];
    assert_eq!(all[400..404], near);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// In the ordinary way, a crash can leave an undo record without its row.
/// Without waiting, only an error between the two can. Recovery rolls it back.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_leaves_an_undo_record_without_its_row(
    #[values(true, false)] is_first: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    create(e, "db/t", Kind::Plain).await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    for a in 0..800 {
        insert(&mut c, 10 * a, 60).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    cache_undo(e).await;

    let trx = begin(e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(e, &trx, "db/t").await;
    if !is_first {
        insert(&mut c, 1, 60).await.unwrap();
    }
    let row = row(&c, 2, 60);
    let failed = {
        let _planted = Planted::new(Plant::ChangeFailsAfterUndo);
        c.try_insert_row(&row)
    };
    let failed = failed.unwrap().err().unwrap();
    if is_first {
        // Behind the new record are those of an older transaction.
        let p = page(e, undo_page(&trx).await).await;
        let undo = crate::trx::trx0undo::UndoPage::new_checked(&p[..]);
        let end = undo.unwrap().page_free();
        assert!(p[end..end + 40].iter().any(|b| *b != 0));
    }
    assert_eq!(itrx.get_undo_no(), if is_first { 1 } else { 2 });
    e.srv().unwrap().stack.log.flush_to_end().await.unwrap();
    db.io.crash_now();
    drop(failed);
    drop(c);
    drop(trx);
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    let all = rows(&db.engine, "db/t").await;
    assert_eq!(all.len(), 800);
    assert_eq!(all[..2], [(0, 60), (10, 60)]);
    db.shutdown().await.unwrap();
}

/// A panic between the undo record and the row leaves a changed page without
/// its log. So the engine stops, writes no page any more, and the next start
/// finds neither of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_after_the_undo_record_stops_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    let e = &db.engine;
    create(e, "db/t", Kind::Plain).await;
    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    for a in 0..800 {
        insert(&mut c, 10 * a, 60).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();

    let trx = begin(e).await;
    let mut c = open(e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    let row = row(&c, 2, 60);
    let r = {
        let _planted = Planted::new(Plant::ChangePanicsAfterUndo);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.try_insert_row(&row).is_some()
        }))
    };
    assert!(r.is_err());
    assert!(insert(&mut c, 3, 60).await.is_err());
    drop(c);
    drop(trx);
    db.crash().await;

    let db = api0force_tests::start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    assert_eq!(rows(&db.engine, "db/t").await.len(), 800);
    db.shutdown().await.unwrap();
}

/// A task that finds all pages in memory lets the others run.
#[tokio::test]
async fn inserts_give_way_to_other_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    let trx = begin(&e).await;
    let mut c = open(&e, &trx, "db/t").await;
    insert(&mut c, 1, 0).await.unwrap();
    let other = tokio::spawn(async {});
    let mut a = 10_000;
    while !other.is_finished() {
        a += 1;
        c.insert_row(&row(&c, a, 0)).await.unwrap();
        assert!(a < 20_000, "the other task doesn't run");
    }
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
