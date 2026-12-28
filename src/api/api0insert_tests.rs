//! Inserts without waiting (`docs/design/insert-without-waiting.md`): they
//! write the same as the others, and where they would have to wait, they
//! change nothing.

use std::{sync::Arc, time::Duration};

use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use rstest::rstest;
use tokio::time::timeout;

use super::{
    api0ahead_tests::{Setup, table},
    api0force_tests,
    api0meet_tests::constraint,
    api0prefix_tests::create_index,
    *,
};
use crate::{
    btr::btr0io::BtrIo,
    buf::pool::{BufferPool, GetMode, LatchMode, ReadAhead},
    dict::dict0crea::FkAction,
    innodb::innodb0types::PageId,
    log::log0log::Log,
    mtr::mtr0mtr::{LogSink, MtrLogSink},
    srv::{PageFormat, Srv},
    tests::test0rules::{Plant, plant},
};

const LIMIT: Duration = Duration::from_secs(60);
const PAGE: usize = 16 << 10;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Secondary,
    NoKey,
}

/// `CREATE TABLE <name> (a INT UNSIGNED, v BLOB)`, by default with the
/// primary key `a`.
async fn create(e: &Engine, name: &str, kind: Kind) {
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
    if kind == Kind::Secondary {
        s.add_index("by_v").unwrap().add_col("v", 20).unwrap();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

async fn open<'t>(e: &Engine, trx: &'t Trx, name: &str) -> Cursor<'t> {
    let mut c = e.open_table(name, Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c
}

fn row(c: &Cursor<'_>, a: u32, len: usize) -> Tuple {
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, a).unwrap();
    t.col_set_value(1, Some(&vec![a as u8; len])).unwrap();
    t
}

async fn insert(c: &mut Cursor<'_>, a: u32, len: usize) -> Result<()> {
    let row = row(c, a, len);
    c.insert_row_waiting(&row).await
}

/// The keys of `name`, with the lengths of their values.
async fn rows(e: &Engine, name: &str) -> Vec<(u32, usize)> {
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

fn log(srv: &Srv) -> &Arc<Log> {
    match &srv.stack.log {
        LogSink::Redo(l) => l,
        LogSink::NoRedo(_) => unreachable!(),
    }
}

/// A table with the rows 0, 10, ..., 7990. Its root isn't a leaf, and the
/// leaves have room.
async fn start(dir: &std::path::Path) -> Engine {
    let (e, _) = Setup::new(ReadAhead::Off).start(dir).await;
    fill(&e, "db/t", Kind::Plain).await;
    e
}

/// Creates such a table.
async fn fill(e: &Engine, name: &str, kind: Kind) {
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
async fn leaf_of(e: &Engine, a: u32) -> PageId {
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

/// What an insert changes.
#[derive(Debug, PartialEq)]
struct State {
    lsn: u64,
    reserved: (u64, usize),
    n_locks: usize,
    undo_no: u64,
    n_inserted: u64,
    pages: Vec<Vec<u8>>,
}

async fn state(e: &Engine, trx: &Trx, pages: &[PageId]) -> State {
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
        n_inserted: srv
            .stats
            .rows_inserted
            .load(std::sync::atomic::Ordering::Relaxed),
        pages: frames,
    }
}

async fn undo_page(trx: &Trx) -> PageId {
    let logs = trx.itrx().unwrap().undo_logs().await;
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
    let root = table(&e, "db/t").await.clust().def.root_page_id();
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    let first = row(&c, 4001, 60);
    assert!(c.try_insert_row(&first).is_none(), "no undo log yet");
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
                crate::page::page0page::page_get_max_insert_size(p.as_ref(), 1)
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
    refuses!("the turn", trx.statement().await.unwrap());
    refuses!("the root", pool.try_get(root, x).unwrap());
    refuses!("the leaf", pool.try_get(leaf, s).unwrap());
    refuses!("the undo page", pool.try_get(undo, s).unwrap());
    refuses!("the undo logs", itrx.undo_logs().await);
    let rseg_id = itrx.lock_inner().rseg_id.unwrap();
    let rseg = srv.trx_sys.rseg(rseg_id).unwrap();
    refuses!("the rollback segment", rseg.lock().await);
    refuses!("the index", {
        let mut io = srv.io.read().await.unwrap();
        BtrIo::lock_index(&mut io, root, true).await.unwrap();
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
    refuses!("the log buffer", {
        let mut rooms = Vec::new();
        while let Some(room) = log.try_buffer_room(64) {
            rooms.push(room);
        }
        rooms
    });

    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(log.reserved(), (0, 0));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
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
        ("db/by_v", Kind::Secondary),
        ("db/no_key", Kind::NoKey),
        ("db/parent", Kind::Plain),
        ("db/child", Kind::Plain),
    ];
    for (name, kind) in tables {
        fill(&e, name, kind).await;
    }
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
    // The root of the first one is a leaf.
    for name in ["db/small"].into_iter().chain(tables.map(|(n, _)| n)) {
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
    assert_eq!(rows(&e, "db/small").await.len(), 3);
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
async fn pages(e: &Engine, space_id: u32, n: u32) -> Vec<Vec<u8>> {
    let pool = &e.srv().unwrap().stack.pool;
    let mut all = Vec::new();
    for page_no in 0..n {
        let id = PageId { space_id, page_no };
        let g = pool.get(id, LatchMode::Shared, GetMode::Always).await;
        let mut p = g.unwrap().unwrap().as_ref().to_vec();
        p[..4].fill(0);
        p[16..34].fill(0);
        p[PAGE - 8..].fill(0);
        all.push(p);
    }
    all
}

/// Both ways write the same pages, with splits, several undo pages, rollbacks
/// and errors in between.
#[rstest]
#[tokio::test]
async fn both_ways_write_the_same(
    #[values(PageFormat::Plain, PageFormat::Truncated)] format: PageFormat,
    #[values(true, false)] in_order: bool,
) {
    const ROWS: u32 = 3_000;
    let mut results = Vec::new();
    for is_short in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { format, ..Setup::new(ReadAhead::Off) };
        let (e, _) = s.start(dir.path()).await;
        create(&e, "db/t", Kind::Plain).await;
        let mut rng = StdRng::seed_from_u64(7);
        let mut keys: Vec<u32> = (0..ROWS).collect();
        if !in_order {
            keys.shuffle(&mut rng);
        }
        let mut n_short = 0;
        for (i, some) in keys.chunks(500).enumerate() {
            let trx = begin(&e).await;
            let mut c = open(&e, &trx, "db/t").await;
            for &a in some {
                let row = row(&c, a, rng.random_range(0..300));
                let r = match is_short.then(|| c.try_insert_row(&row)) {
                    Some(Some(r)) => {
                        n_short += 1;
                        assert!(r.is_ok());
                        Ok(())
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
        assert!(!is_short || n_short > ROWS * 8 / 10, "{n_short}");
        let space = table(&e, "db/t").await.clust().def.space;
        let n_pages =
            e.srv().unwrap().stack.env.fil.space_get_size(space).await as u32;
        assert!(n_pages > 15);
        let rows = rows(&e, "db/t").await;
        assert_eq!(rows.len() as u32, ROWS * 2 / 3);
        results.push((rows, pages(&e, space, n_pages).await));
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

/// Plants a mistake until this is dropped.
struct Planted;

impl Planted {
    fn new(bug: Plant) -> Self {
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
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap();
    let mut c = open(&e, &trx, "db/t").await;
    c.insert_row(&row(&c, 4001, 60)).await.unwrap();
    let r = {
        let _planted = Planted::new(Plant::InsertFailsAfterUndo);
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

/// Between the two mini-transactions of an insert, a crash leaves an undo
/// record without a row. Recovery rolls it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_leaves_an_undo_record_without_its_row() {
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
    let itrx = trx.itrx().unwrap();
    let mut c = open(e, &trx, "db/t").await;
    insert(&mut c, 1, 60).await.unwrap();
    let row = row(&c, 2, 60);
    let failed = {
        let _planted = Planted::new(Plant::InsertFailsAfterUndo);
        c.try_insert_row(&row)
    };
    let failed = failed.unwrap().err().unwrap();
    assert_eq!(itrx.get_undo_no(), 2);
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
