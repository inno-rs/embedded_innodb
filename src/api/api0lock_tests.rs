//! Row locks that must keep others away, and latches that must not be held
//! or needed while a transaction waits for a row lock.

use std::{
    cell::RefCell, ops::RangeInclusive, pin::pin,
    sync::atomic::Ordering::Relaxed,
};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;
use tokio::task::JoinHandle;

use super::{
    api0ahead_tests::{Setup, leaves},
    api0insert_tests::Planted,
    api0lsn_tests::config_in,
    *,
};
use crate::{
    btr::btr0btr::MERGES_FILL_PAGES,
    buf::pool::ReadAhead,
    innodb::innodb0types::TrxId,
    lock::lock0types::LockMode,
    page::page0page::PAGE_HEAP_NO_SUPREMUM,
    row::row0test::scan,
    srv::{KeyFormat, PageFormat},
    tests::{
        test0event::{DeletedRowRestored, Recorder, TrxCommitted},
        test0rules::{Plant, plant},
    },
    trx::trx0sys::PURGE_WAKE_LOGS,
};

/// Every row is so wide that a leaf page has only a few.
fn pad() -> Vec<u8> {
    vec![b'x'; 3000]
}

/// `CREATE TABLE db/t (id INT UNSIGNED PRIMARY KEY, pad VARBINARY(8000))`
/// with the rows `ids`, in a new database.
async fn start_with(dir: &std::path::Path, ids: &[u32]) -> Engine {
    let mut c = config_in(dir);
    c.set_int("lock_wait_timeout", 10).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    e.database_create("db").await.unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/t")).await.unwrap();
    trx.commit().await.unwrap();
    let trx = begin(&e).await;
    for id in ids {
        insert(&e, &trx, *id).await.unwrap();
    }
    trx.commit().await.unwrap();
    e
}

fn schema(name: &str) -> TableSchema {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_col("pad", ColType::Varbinary, ColAttr::NONE, 0, 8000).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s
}

async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

async fn insert(e: &Engine, trx: &Trx, id: u32) -> Result<()> {
    insert_padded(e, trx, id, &pad()).await
}

async fn insert_padded(
    e: &Engine,
    trx: &Trx,
    id: u32,
    pad: &[u8],
) -> Result<()> {
    let mut c = e.open_table("db/t", Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    let mut t = c.clust_read_tuple_create();
    t.write_u32(0, id)?;
    t.col_set_value(1, Some(pad))?;
    c.insert_row(&t).await
}

/// Inserts a row in a transaction of its own, in the background.
fn inserts(e: &Engine, id: u32) -> JoinHandle<Result<()>> {
    let e = e.clone();
    tokio::spawn(async move {
        let trx = begin(&e).await;
        insert(&e, &trx, id).await?;
        trx.commit().await
    })
}

/// Whether `task` waits for a lock, as number `n` of those who do. Else it
/// has ended.
async fn waits<T>(e: &Engine, task: &JoinHandle<T>, n: usize) -> bool {
    let locks = &e.srv().unwrap().lock_sys;
    while !task.is_finished() {
        if locks.n_suspended() == n {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    false
}

/// An open transaction that keeps purge away from what is deleted next.
async fn hold_purge(e: &Engine) -> Trx {
    let trx = begin(e).await;
    e.open_table("db/t", Some(&trx)).await.unwrap().first().await.unwrap();
    trx
}

/// Waits until purge has left only `n` records.
pub(super) async fn purged(e: &Engine, n: usize) {
    let srv = e.srv().unwrap();
    srv.wake_purge();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let table = srv.row_table(id).unwrap();
    while scan(&mut srv.io.mtr().await.unwrap(), table.clust()).await.len() > n
    {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// A cursor that locks the rows it reads.
async fn locking<'t>(e: &Engine, trx: &'t Trx, mode: LckMode) -> Cursor<'t> {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.set_lock_mode(mode).await.unwrap();
    c.set_match_mode(MatchMode::Exact);
    c
}

async fn find(c: &mut Cursor<'_>, id: u32) -> Result<i32> {
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result()
}

/// The ids in the table, for a new transaction.
async fn ids(e: &Engine) -> Vec<u32> {
    let trx = begin(e).await;
    let mut ids = Vec::new();
    {
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut t = c.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut t).await.unwrap();
            ids.push(t.read_u32(0).unwrap().unwrap());
            r = c.next().await;
        }
    }
    trx.commit().await.unwrap();
    ids
}

/// A transaction looks for a row that isn't there, and nobody can insert it
/// until the transaction ends, although the next record, which carries the
/// lock on the gap, is removed (B5, T-L7).
#[rstest]
#[tokio::test]
async fn a_locked_gap_outlives_the_next_record(
    #[values(LckMode::S, LckMode::X)] mode: LckMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 30]).await;
    let undone = begin(&e).await;
    insert(&e, &undone, 20).await.unwrap();
    let reader = begin(&e).await;
    let mut c = locking(&e, &reader, mode).await;
    assert_eq!(find(&mut c, 15).await.unwrap_err(), DbErr::RecordNotFound);
    undone.rollback().await.unwrap();

    let other = inserts(&e, 15);
    assert!(waits(&e, &other, 1).await, "15 went into the locked gap");
    assert_eq!(find(&mut c, 15).await.unwrap_err(), DbErr::RecordNotFound);
    drop(c);
    reader.commit().await.unwrap();
    other.await.unwrap().unwrap();
    assert_eq!(ids(&e).await, [10, 15, 30]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same for a deleted row that purge removes. The reader has found the
/// key, but no row.
#[rstest]
#[tokio::test]
async fn a_locked_key_outlives_its_deleted_record(
    #[values(LckMode::S, LckMode::X)] mode: LckMode,
    #[values(MatchMode::Exact, MatchMode::Closest)] matches: MatchMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let old = hold_purge(&e).await;
    delete_20(&e).await;
    let reader = begin(&e).await;
    let mut c = locking(&e, &reader, mode).await;
    c.set_match_mode(matches);
    let found = find(&mut c, 20).await;
    if matches == MatchMode::Exact {
        assert_eq!(found.unwrap_err(), DbErr::RecordNotFound);
    } else {
        found.unwrap();
    }
    old.commit().await.unwrap();
    purged(&e, 2).await;

    let other = inserts(&e, 20);
    assert!(waits(&e, &other, 1).await, "20 went into the locked gap");
    drop(c);
    reader.commit().await.unwrap();
    other.await.unwrap().unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two inserts wait for a third one of the same key, which is rolled back.
/// They must not end up with a lock on the gap each, because then neither
/// could insert.
#[tokio::test]
async fn inserts_that_waited_for_a_rollback_do_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 30]).await;
    let undone = begin(&e).await;
    insert(&e, &undone, 20).await.unwrap();
    let a = inserts(&e, 20);
    assert!(waits(&e, &a, 1).await);
    let b = inserts(&e, 20);
    assert!(waits(&e, &b, 2).await);
    undone.rollback().await.unwrap();
    let ends = [a.await.unwrap(), b.await.unwrap()];
    let errors: Vec<_> = ends.into_iter().filter_map(Result::err).collect();
    assert_eq!(errors, [DbErr::DuplicateKey]);
    assert_eq!(ids(&e).await, [10, 20, 30]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same with a unique secondary index. There both get a lock on the gap,
/// which their check for duplicates needs, and one of them has to go.
#[tokio::test]
async fn a_rollback_lets_only_one_insert_into_a_unique_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[]).await;
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/u", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_u32_col("k").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    let mut by_k = s.add_index("by_k").unwrap();
    by_k.add_col("k", 0).unwrap();
    by_k.set_unique();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    // The row (id, 7), in a transaction that then commits or rolls back.
    let insert_7 = async |e: &Engine, trx: &Trx, id: u32| {
        let mut c = e.open_table("db/u", Some(trx)).await?;
        c.lock(LckMode::Ix).await?;
        let mut t = c.clust_read_tuple_create();
        t.write_u32(0, id)?;
        t.write_u32(1, 7)?;
        c.insert_row(&t).await
    };
    let undone = begin(&e).await;
    insert_7(&e, &undone, 1).await.unwrap();
    let mut others = Vec::new();
    for id in [2, 3] {
        let e2 = e.clone();
        let task = tokio::spawn(async move {
            let trx = begin(&e2).await;
            insert_7(&e2, &trx, id).await?;
            trx.commit().await
        });
        others.push(task);
        assert!(waits(&e, &others[others.len() - 1], others.len()).await);
    }
    undone.rollback().await.unwrap();
    let mut errors = Vec::new();
    for task in others {
        errors.extend(task.await.unwrap().err());
    }
    assert_eq!(errors, [DbErr::Deadlock]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// How a transaction reads the whole table.
#[derive(Clone, Copy, Debug)]
enum Reads {
    Forward,
    Backward,
    /// It looks for every row that isn't there.
    Missing,
}

/// After a locking read of everything, nobody can insert anywhere: not
/// between two leaf pages, and not after the last row (B6, T-L9).
#[rstest]
#[tokio::test]
async fn a_locking_scan_leaves_no_hole(
    #[values(Reads::Forward, Reads::Backward, Reads::Missing)] reads: Reads,
    #[values(LckMode::S, LckMode::X)] mode: LckMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<u32> = (1..=20).map(|i| i * 10).collect();
    let e = start_with(dir.path(), &rows).await;
    let gaps: Vec<u32> = (0..=20).map(|i| i * 10 + 5).collect();
    let reader = begin(&e).await;
    let mut c = locking(&e, &reader, mode).await;
    match reads {
        Reads::Forward => {
            let mut r = c.first().await;
            while r.is_ok() {
                r = c.next().await;
            }
        }
        Reads::Backward => {
            let mut r = c.last().await;
            while r.is_ok() {
                r = c.prev().await;
            }
        }
        Reads::Missing => {
            for id in &gaps {
                find(&mut c, *id).await.unwrap_err();
            }
        }
    }
    drop(c);
    // The locks are on several leaf pages.
    let locks = &e.srv().unwrap().lock_sys;
    let me = crate::innodb::innodb0types::TrxId(reader.itrx().unwrap().id());
    let mut pages: Vec<_> =
        locks.trx_locks(me).iter().filter_map(|l| l.page_id).collect();
    pages.sort_by_key(|p| p.page_no);
    pages.dedup();
    assert!(pages.len() > 2, "{pages:?}");

    let (mut waiting, mut holes) = (Vec::new(), Vec::new());
    for id in gaps {
        let task = inserts(&e, id);
        if waits(&e, &task, waiting.len() + 1).await {
            waiting.push(task);
        } else {
            holes.push(id);
        }
    }
    reader.commit().await.unwrap();
    for task in waiting {
        task.await.unwrap().unwrap();
    }
    assert!(holes.is_empty(), "inserted into {holes:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A row that grows splits its leaf page, and can be the first row of the new
/// one. Then the end of the old page is in the gap before it, and whoever has
/// locked the gap must have locked that too.
#[tokio::test]
async fn a_locked_gap_outlives_a_split_by_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[]).await;
    let trx = begin(&e).await;
    // All on one page. The new row 100 fits neither with 80 and 90 nor with 90
    // and 110. No value is so long that it is stored elsewhere.
    for (id, len) in
        [(60, 50), (70, 50), (80, 4900), (90, 4900), (100, 50), (110, 4950)]
    {
        insert_padded(&e, &trx, id, &vec![b'x'; len]).await.unwrap();
    }
    trx.commit().await.unwrap();

    let reader = begin(&e).await;
    let mut c = locking(&e, &reader, LckMode::S).await;
    find(&mut c, 95).await.unwrap_err();
    drop(c);

    let trx = begin(&e).await;
    let mut c = locking(&e, &trx, LckMode::X).await;
    find(&mut c, 100).await.unwrap();
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.write_u32(0, 100).unwrap();
    new.col_set_value(1, Some(&[b'y'; 6400])).unwrap();
    c.update_row(&old, &new).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();

    let me = TrxId(reader.itrx().unwrap().id());
    let locks = e.srv().unwrap().lock_sys.trx_locks(me);
    assert!(
        locks.iter().any(|l| l.heap_nos.contains(&PAGE_HEAP_NO_SUPREMUM)),
        "the end of the old page isn't locked: {locks:?}"
    );
    let other = inserts(&e, 95);
    assert!(waits(&e, &other, 1).await);
    reader.commit().await.unwrap();
    other.await.unwrap().unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A locking read through a secondary index locks the entry and the row, at
/// READ COMMITTED without the gaps between them. Entries of deleted rows stay
/// locked too, as in 1.0.6.
#[rstest]
#[tokio::test]
async fn a_locking_read_through_a_secondary_index_locks_rows(
    #[values(true, false)] deleted: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let ddl = begin(&e).await;
    ddl.schema_lock_exclusive().await.unwrap();
    let mut by_id = ddl.index_schema_create("by_id", "db/t").await.unwrap();
    by_id.add_col("id", 0).unwrap();
    ddl.index_create(&by_id).await.unwrap();
    ddl.commit().await.unwrap();
    let old = hold_purge(&e).await;
    if deleted {
        delete_20(&e).await;
    }

    let reader = e.trx_begin(TrxLevel::ReadCommitted).await.unwrap();
    let table = e.open_table("db/t", Some(&reader)).await.unwrap();
    let mut c = table.open_index_using_name("by_id").await.unwrap();
    c.set_cluster_access();
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let mut found = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.col_get_value(1).unwrap(), Some(&pad()[..]));
        found.push(row.read_u32(0).unwrap().unwrap());
        r = c.next().await;
    }
    drop((c, table));
    let all: &[u32] = if deleted { &[10, 30] } else { &[10, 20, 30] };
    assert_eq!(found, all);

    // Nobody needs to wait for a gap.
    inserts(&e, 15).await.unwrap().unwrap();
    let mut waiting = Vec::new();
    for id in [10, 20, 30] {
        // One finds the entry, the other one the row.
        for index in ["by_id", "PRIMARY"] {
            let e2 = e.clone();
            let task = tokio::spawn(async move {
                let trx = begin(&e2).await;
                let table = e2.open_table("db/t", Some(&trx)).await?;
                let mut c = table.open_index_using_name(index).await?;
                c.set_lock_mode(LckMode::S).await?;
                c.set_match_mode(MatchMode::Exact);
                let mut key = if index == "PRIMARY" {
                    c.clust_search_tuple_create()
                } else {
                    c.sec_search_tuple_create()
                };
                key.write_u32(0, id)?;
                let r = c.moveto(&key, SrchMode::Ge).await.into_result();
                drop((c, table));
                trx.commit().await?;
                r
            });
            let waits = waits(&e, &task, waiting.len() + 1).await;
            // Nothing leads to the row behind the entry of a deleted one.
            let locked = !deleted || id != 20 || index == "by_id";
            assert_eq!(waits, locked, "{id} {index}");
            if waits {
                waiting.push(task);
            }
        }
    }
    reader.commit().await.unwrap();
    for task in waiting {
        let _ = task.await.unwrap();
    }
    old.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `ib_table_lock` announces row locks, so it waits for somebody who has
/// locked all of the table.
#[tokio::test]
async fn an_intention_lock_waits_for_a_table_lock() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let id = e.table_get_id("db/t").await.unwrap();
    let trx = begin(&e).await;
    for mode in [LckMode::S, LckMode::X] {
        assert_eq!(
            e.table_lock(&trx, id, mode).await.unwrap_err(),
            DbErr::InvalidInput
        );
    }
    assert_eq!(
        e.table_lock(&trx, TableId(999), LckMode::Ix).await.unwrap_err(),
        DbErr::TableNotFound
    );
    let owner = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&owner)).await.unwrap();
    c.lock(LckMode::S).await.unwrap();
    drop(c);
    // Readers can share the table, writers can't.
    e.table_lock(&trx, id, LckMode::Is).await.unwrap();
    let e2 = e.clone();
    let other = tokio::spawn(async move {
        e2.table_lock(&trx, id, LckMode::Ix).await?;
        trx.commit().await
    });
    assert!(waits(&e, &other, 1).await);
    owner.commit().await.unwrap();
    other.await.unwrap().unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table lock that is free is granted without waiting, once for each mode.
/// The transaction gets its id for that.
#[rstest]
#[tokio::test]
async fn a_free_table_lock_needs_no_wait(
    #[values(LckMode::Is, LckMode::Ix, LckMode::S, LckMode::X)] mode: LckMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let locks = &e.srv().unwrap().lock_sys;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    assert_eq!(trx.itrx().unwrap().id(), 0);
    let id = TrxId(e.srv().unwrap().trx_sys.state().max_trx_id);
    for _ in 0..2 {
        assert!(c.try_lock(mode));
        assert_eq!(trx.itrx().unwrap().trx_get_id(), id);
        assert_eq!(locks.n_locks(), 1);
    }
    let table = e.table_get_id("db/t").await.unwrap().0;
    assert!(locks.table_has(id, table, lock_mode_of(mode)));
    let is_x = matches!(mode, LckMode::X);
    assert_eq!(locks.table_has(id, table, LockMode::X), is_x);

    // The rows are locked from now on.
    assert!(poll_at_once(pin!(c.set_lock_mode(LckMode::X))).is_ready());
    find(&mut c, 10).await.unwrap();
    let of_rows = locks.trx_locks(id).iter().filter(|l| l.is_rec()).count();
    assert_eq!(of_rows, 1);
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(locks.n_locks(), 0);

    // The cursor follows its table to the new id.
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    assert!(c.try_lock(mode));
    let now = e.table_get_id("db/t").await.unwrap().0;
    assert_ne!(now, table);
    let id = trx.itrx().unwrap().trx_get_id();
    assert!(locks.table_has(id, now, lock_mode_of(mode)));
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

fn lock_mode_of(mode: LckMode) -> LockMode {
    match mode {
        LckMode::Is => LockMode::IS,
        LckMode::Ix => LockMode::IX,
        LckMode::S => LockMode::S,
        _ => LockMode::X,
    }
}

thread_local! {
    /// Runs once between the check of the table and its lock.
    static BEFORE_TABLE_LOCK: RefCell<Option<Box<dyn FnOnce()>>> =
        const { RefCell::new(None) };
}

pub(super) fn before_table_lock() {
    if let Some(f) = BEFORE_TABLE_LOCK.take() {
        f();
    }
}

/// Somebody drops or truncates the table just between the check and the lock,
/// which is granted for a table that is gone. The second check notices it, and
/// the ordinary way finds the error, or the table under its new id.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_can_go_just_before_its_lock(
    #[values(true, false)] is_dropped: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let locks = &e.srv().unwrap().lock_sys;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let old = e.table_get_id("db/t").await.unwrap().0;
    let e2 = e.clone();
    let ddl = async move {
        if is_dropped {
            drop_table(&e2).await;
        } else {
            e2.table_truncate("db/t").await.unwrap();
        }
    };
    BEFORE_TABLE_LOCK.set(Some(Box::new(|| {
        let now = tokio::runtime::Handle::current();
        tokio::task::block_in_place(|| now.block_on(ddl));
    })));
    assert!(!c.try_lock(LckMode::Ix));
    assert!(BEFORE_TABLE_LOCK.take().is_none());
    // So it was the second check.
    let id = trx.itrx().unwrap().trx_get_id();
    assert!(locks.table_has(id, old, LockMode::IX));
    let r = c.lock(LckMode::Ix).await.map_err(|e| e.code());
    if is_dropped {
        assert_eq!(r, Err(DbErr::TableNotFound));
    } else {
        assert_eq!(r, Ok(()));
        let new = e.table_get_id("db/t").await.unwrap().0;
        assert_ne!(new, old);
        assert!(locks.table_has(id, new, LockMode::IX));
    }
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(locks.n_locks(), 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn drop_table(e: &Engine) {
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/t").await.unwrap();
    trx.commit().await.unwrap();
}

/// What a table lock has to wait for, or cannot be had because of.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NotNow {
    Turn,
    Other,
    /// Another transaction waits for the table. It comes first.
    Queue,
    /// The highest id has to be written before the next one is given out.
    Id,
    Failed,
    HandedOver,
    Shutdown,
    Dropped,
}

/// A table lock that isn't free takes the ordinary way. Nothing is left of the
/// attempt, except for an id if it came that far.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_lock_that_is_not_free_takes_the_ordinary_way(
    #[values(
        NotNow::Turn,
        NotNow::Other,
        NotNow::Queue,
        NotNow::Id,
        NotNow::Failed,
        NotNow::HandedOver,
        NotNow::Shutdown,
        NotNow::Dropped
    )]
    what: NotNow,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let srv = e.srv().unwrap();
    let locks = &srv.lock_sys;
    let trx = begin(&e).await;
    let itrx = trx.itrx().unwrap().clone();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    // It has an IX lock if somebody waits, or the S lock.
    let holder = begin(&e).await;
    let mut h = e.open_table("db/t", Some(&holder)).await.unwrap();
    let (mut turn, mut new, mut waiter) = (None, None, None);
    let reserved = &srv.trx_sys.shared.reserved_trx_ids;
    let written = reserved.load(SeqCst);
    let begun = &srv.trx_sys.shared.closing.begun;
    match what {
        NotNow::Turn => turn = Some(trx.statement().await.unwrap()),
        NotNow::Other => h.lock(LckMode::S).await.unwrap(),
        NotNow::Queue => {
            h.lock(LckMode::Ix).await.unwrap();
            let (other, e) = (e.clone(), e.clone());
            let task = tokio::spawn(async move {
                let trx = begin(&e).await;
                let mut w = e.open_table("db/t", Some(&trx)).await.unwrap();
                w.lock(LckMode::X).await.unwrap();
                drop(w);
                trx.commit().await.unwrap();
            });
            assert!(waits(&other, &task, 1).await);
            waiter = Some(task);
        }
        NotNow::Id => {
            reserved.store(srv.trx_sys.state().max_trx_id, SeqCst);
        }
        NotNow::Failed => {
            let e = crate::innodb::innodb0types::DbErr::Deadlock;
            itrx.set_failure(&mut itrx.lock_inner(), Some((e, 0)));
        }
        NotNow::HandedOver => new = Some(trx.hand_over().await),
        NotNow::Shutdown => _ = begun.set(srv.trx_sys.changes()),
        NotNow::Dropped => drop_table(&e).await,
    }
    let n = locks.n_locks();
    assert!(!c.try_lock(LckMode::Ix), "{what:?}");
    let set = poll_at_once(pin!(c.set_lock_mode(LckMode::X)));
    assert!(set.is_pending(), "{what:?}");
    assert_eq!(c.lock_mode, LckMode::None);
    assert_eq!(locks.n_locks(), n);
    let has_id = matches!(what, NotNow::Other | NotNow::Queue | NotNow::Id);
    assert_eq!(itrx.id() != 0, has_id, "{what:?}");
    drop(turn);
    reserved.store(written, SeqCst);
    begun.unset();
    drop(h);
    holder.commit().await.unwrap();
    let expected = match what {
        NotNow::Failed => Err(DbErr::Deadlock),
        NotNow::HandedOver => Err(DbErr::Error),
        NotNow::Dropped => Err(DbErr::TableNotFound),
        _ => Ok(()),
    };
    let r = c.lock(LckMode::Ix).await;
    assert_eq!(r.map_err(|e| e.code()), expected, "{what:?}");
    if let Some(waiter) = waiter {
        waiter.await.unwrap();
    }
    drop(c);
    match new {
        Some(new) => new.commit().await.unwrap(),
        None if what == NotNow::Failed => trx.rollback().await.unwrap(),
        None => trx.commit().await.unwrap(),
    }
    assert_eq!(locks.n_locks(), 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change of `rollback_on_timeout` counts for the next timeout: the whole
/// transaction is rolled back, or only the statement.
#[tokio::test]
async fn rollback_on_timeout_can_be_changed() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    let owner = begin(&e).await;
    let mut c = locking(&e, &owner, LckMode::X).await;
    find(&mut c, 10).await.unwrap();
    drop(c);
    for (id, all) in [(20, true), (30, false), (40, true)] {
        e.cfg_set("rollback_on_timeout", CfgValue::Bool(all)).unwrap();
        let trx = begin(&e).await;
        insert(&e, &trx, id).await.unwrap();
        assert_eq!(
            insert(&e, &trx, 10).await.unwrap_err(),
            DbErr::LockWaitTimeout
        );
        let state = if all { TrxState::NotStarted } else { TrxState::Active };
        assert_eq!(trx.state(), state);
        trx.commit().await.unwrap();
    }
    owner.commit().await.unwrap();
    assert_eq!(ids(&e).await, [10, 30]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A change of `flush_log_at_trx_commit` counts for the next commit.
#[tokio::test]
async fn flush_log_at_trx_commit_can_be_changed() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[]).await;
    for (id, mode) in [(10, 0), (20, 2), (30, 1)] {
        let value = CfgValue::Ulong(mode);
        e.cfg_set("flush_log_at_trx_commit", value).unwrap();
        let trx = begin(&e).await;
        insert(&e, &trx, id).await.unwrap();
        let me = trx.itrx().unwrap().id();
        let committed = events.pause_at(move |c: &TrxCommitted| c.trx == me);
        let commit = tokio::spawn(trx.commit());
        let committed = committed.reached().await;
        assert_eq!(committed.flush_mode, mode);
        if mode == 1 {
            let durable = e.srv().unwrap().log.flushed_to_disk_lsn();
            assert!(durable >= committed.lsn.unwrap());
        }
        drop(committed);
        commit.await.unwrap().unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction has locked one row of a table whose rows are deleted already.
/// Purge then removes them, and with them page after page, until the tree is
/// one empty page. The lock must go from heir to heir, and at the end nobody
/// can insert.
#[rstest]
#[tokio::test]
async fn locks_outlive_a_tree_that_becomes_empty(
    #[values(2, 3, 4, 7)] n: u32,
    #[values(true, false)] first: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[]).await;
    let trx = begin(&e).await;
    for id in 1..=n {
        insert_padded(&e, &trx, id * 10, &[b'x'; 7900]).await.unwrap();
    }
    trx.commit().await.unwrap();
    let old = hold_purge(&e).await;
    let trx = begin(&e).await;
    let mut c = locking(&e, &trx, LckMode::X).await;
    let mut r = c.first().await;
    while r.is_ok() {
        c.delete_row().await.unwrap();
        r = c.next().await;
    }
    drop(c);
    trx.commit().await.unwrap();

    let reader = begin(&e).await;
    let mut c = locking(&e, &reader, LckMode::S).await;
    find(&mut c, if first { 10 } else { n * 10 }).await.unwrap_err();
    drop(c);
    old.commit().await.unwrap();
    purged(&e, 0).await;

    let (mut waiting, mut holes) = (Vec::new(), Vec::new());
    for id in (1..=2 * n + 1).map(|i| i * 5) {
        let task = inserts(&e, id);
        if waits(&e, &task, waiting.len() + 1).await {
            waiting.push(task);
        } else {
            holes.push(id);
        }
    }
    reader.commit().await.unwrap();
    for task in waiting {
        task.await.unwrap().unwrap();
    }
    assert!(holes.is_empty(), "inserted {holes:?}");
    assert_eq!(ids(&e).await.len(), 2 * n as usize + 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction that inserted a row over a deleted one is rolled back.
/// Between the return of the deleted row and its removal, purge removes it,
/// and somebody else inserts the key. That row must stay (B12, T-P4).
#[tokio::test]
async fn a_rollback_does_not_remove_the_row_of_somebody_else() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let old = hold_purge(&e).await;
    delete_20(&e).await;
    let trx = begin(&e).await;
    insert(&e, &trx, 20).await.unwrap();

    let restored = events.pause_at(|_: &DeletedRowRestored| true);
    let rollback = tokio::spawn(trx.rollback());
    let restored = restored.reached().await;
    old.commit().await.unwrap();
    purged(&e, 2).await;
    let other = inserts(&e, 20);
    waits(&e, &other, 1).await;
    drop(restored);
    rollback.await.unwrap().unwrap();
    other.await.unwrap().unwrap();
    assert_eq!(ids(&e).await, [10, 20, 30]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The same for the rollback after a crash. That transaction has no lock on
/// the deleted row, so that nobody needs the purge to insert over it.
#[tokio::test]
async fn a_recovered_rollback_does_not_remove_the_row_of_somebody_else() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let old = hold_purge(&e).await;
    delete_20(&e).await;
    let trx = begin(&e).await;
    insert(&e, &trx, 20).await.unwrap();
    // A commit writes the log, and with it what `trx` did.
    inserts(&e, 40).await.unwrap().unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop((trx, old));

    let restored = events.pause_at(|_: &DeletedRowRestored| true);
    let e = Engine::startup(config_in(dir.path()), None).await.unwrap();
    let restored = restored.reached().await;
    inserts(&e, 20).await.unwrap().unwrap();
    drop(restored);
    e.srv().unwrap().wait_for_recovered_rollback().await.unwrap();
    assert_eq!(ids(&e).await, [10, 20, 30, 40]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn delete_20(e: &Engine) {
    let trx = begin(e).await;
    let mut c = locking(e, &trx, LckMode::X).await;
    find(&mut c, 20).await.unwrap();
    c.delete_row().await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
}

/// A few changes don't wake the purge task, which finds them in its next
/// second. Inserts leave nothing to purge at all.
#[tokio::test]
async fn a_short_history_is_purged_within_a_second_or_so() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let srv = e.srv().unwrap();
    let before = srv.n_purge_wakes();
    for (id, commits) in [(40, true), (50, false)] {
        let trx = begin(&e).await;
        insert(&e, &trx, id).await.unwrap();
        if commits {
            assert!(trx.commit_with_lsn().await.unwrap().is_some());
        } else {
            trx.rollback().await.unwrap();
        }
    }
    delete_20(&e).await;
    let deleted = std::time::Instant::now();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let table = srv.row_table(id).unwrap();
    while scan(&mut srv.io.mtr().await.unwrap(), table.clust()).await.len() > 3
    {
        assert!(deleted.elapsed().as_secs() < 5, "nobody purges");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(srv.n_purge_wakes(), before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A commit wakes the purge task after each [`PURGE_WAKE_LOGS`] logs, also if
/// a rollback has added the last of them, which itself wakes nobody. With
/// `max_purge_lag`, each commit does. All that is true of both ways to commit.
#[rstest]
#[tokio::test]
async fn many_logs_wake_purge(
    #[values(true, false)] by_commit: bool,
    #[values(None, Some(Plant::CommitsWait))] way: Option<Plant>,
) {
    plant(way);
    purge_is_woken(by_commit).await;
}

#[tokio::test]
#[should_panic(expected = "assertion `left == right` failed")]
async fn a_commit_that_does_not_wake_purge_is_found() {
    plant(Some(Plant::PurgeNotWoken));
    purge_is_woken(true).await;
}

async fn purge_is_woken(by_commit: bool) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let srv = e.srv().unwrap();
    let sys = &srv.trx_sys;
    let n_logs = || sys.shared.n_logs_added.load(Relaxed);
    let start = n_logs() / PURGE_WAKE_LOGS;
    let before = srv.n_purge_wakes();
    let change = async |commits: bool| {
        let trx = begin(&e).await;
        let mut c = locking(&e, &trx, LckMode::X).await;
        find(&mut c, 20).await.unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, 20).unwrap();
        let v = n_logs().to_be_bytes();
        new.col_set_value(1, Some(&v)).unwrap();
        c.update_row(&old, &new).await.unwrap();
        drop(c);
        if commits {
            trx.commit().await.unwrap();
        } else {
            trx.rollback().await.unwrap();
        }
    };
    let n_wakes = || srv.n_purge_wakes() - before;
    for i in 1..=2 {
        while n_logs() < (start + i) * PURGE_WAKE_LOGS - 1 {
            change(true).await;
        }
        assert_eq!(n_wakes() as u64, i - 1);
        change(by_commit).await;
        assert_eq!(n_logs(), (start + i) * PURGE_WAKE_LOGS);
        change(true).await;
        assert_eq!(n_wakes() as u64, i);
    }
    sys.set_max_purge_lag(1_000_000);
    change(true).await;
    change(true).await;
    assert_eq!(n_wakes(), 4);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A normal shutdown purges also what is too little to wake the purge task.
/// Afterwards the row is gone from the page, with nobody to purge it.
#[tokio::test]
async fn a_normal_shutdown_purges_a_short_history() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let before = e.srv().unwrap().n_purge_wakes();
    delete_20(&e).await;
    assert_eq!(e.srv().unwrap().n_purge_wakes(), before);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let mut c = config_in(dir.path());
    // Without background tasks.
    c.set_int("force_recovery", 2).unwrap();
    let e = Engine::startup(c, Some("Barracuda")).await.unwrap();
    let srv = e.srv().unwrap();
    let id = e.table_get_id("db/t").await.unwrap().0;
    let table = srv.row_table(id).unwrap();
    let mut mtr = srv.io.mtr().await.unwrap();
    assert_eq!(scan(&mut mtr, table.clust()).await.len(), 2);
    mtr.commit().await.unwrap();
    drop(mtr);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// What a transaction does that waits for a row lock.
#[derive(Clone, Copy, Debug)]
enum Waits {
    Insert,
    Update,
    Read,
}

/// While a transaction with the schema latch waits for a row lock, the owner
/// of the lock can get the latch, and afterwards the transaction has it again
/// (R6, N8).
#[rstest]
#[tokio::test]
async fn the_schema_latch_is_free_during_a_lock_wait(
    #[values(Waits::Insert, Waits::Update, Waits::Read)] waiter: Waits,
    #[values(true, false)] exclusive: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 30]).await;
    let owner = begin(&e).await;
    insert(&e, &owner, 20).await.unwrap();
    let mut c = locking(&e, &owner, LckMode::X).await;
    find(&mut c, 10).await.unwrap();
    drop(c);
    let other = tokio::spawn({
        let e = e.clone();
        async move {
            let trx = begin(&e).await;
            if exclusive {
                trx.schema_lock_exclusive().await.unwrap();
            } else {
                trx.schema_lock_shared().await.unwrap();
            }
            let r = match waiter {
                Waits::Insert => insert(&e, &trx, 20).await,
                Waits::Update => {
                    // It changes the key of row 30 to 20.
                    let mut c = locking(&e, &trx, LckMode::X).await;
                    find(&mut c, 30).await?;
                    let mut old = c.clust_read_tuple_create();
                    c.read_row(&mut old).await?;
                    let mut new = c.clust_read_tuple_create();
                    new.write_u32(0, 20)?;
                    new.col_set_value(1, Some(&pad()))?;
                    c.update_row(&old, &new).await
                }
                Waits::Read => {
                    let mut c = locking(&e, &trx, LckMode::X).await;
                    find(&mut c, 10).await.map(|_| ())
                }
            };
            assert_eq!(trx.schema_lock_is_exclusive(), exclusive);
            assert_eq!(trx.schema_lock_is_shared(), !exclusive);
            trx.commit().await.unwrap();
            r
        }
    });
    assert!(waits(&e, &other, 1).await);
    // Less than the lock wait timeout, which would end it.
    let limit = std::time::Duration::from_secs(5);
    let latch = tokio::time::timeout(limit, owner.schema_lock_exclusive());
    latch.await.expect("the other one keeps the latch").unwrap();
    owner.commit().await.unwrap();
    let r = other.await.unwrap().map_err(|e| e.code());
    let end = match waiter {
        Waits::Insert | Waits::Update => Err(DbErr::DuplicateKey),
        Waits::Read => Ok(()),
    };
    assert_eq!(r, end);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The caller drops a read that waits for a row lock. The transaction still
/// has the schema latch.
#[tokio::test]
async fn a_dropped_lock_wait_keeps_the_schema_latch() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let owner = begin(&e).await;
    let mut c = locking(&e, &owner, LckMode::X).await;
    find(&mut c, 10).await.unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut c2 = locking(&e, &trx, LckMode::X).await;
    let limit = std::time::Duration::from_millis(100);
    tokio::time::timeout(limit, find(&mut c2, 10)).await.unwrap_err();
    drop((c, c2));
    trx.schema_unlock().await.unwrap();
    trx.rollback().await.unwrap();
    owner.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two transactions with DDL, of which the second needs a row of the system
/// tables that the first has changed. It waits before it has the schema latch,
/// so the first one can take the latch again (R6, N8).
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ddl_waits_for_another_one_without_the_schema_latch(
    #[values(true, false)] commit: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[]).await;
    let owner = begin(&e).await;
    // It has deleted the row with the old name.
    owner.table_rename("db/t", "db/n").await.unwrap();
    owner.schema_unlock().await.unwrap();
    let other = tokio::spawn({
        let e = e.clone();
        async move {
            let trx = begin(&e).await;
            trx.schema_lock_exclusive().await.unwrap();
            let r = trx.table_create(&schema("db/t")).await;
            trx.commit().await.unwrap();
            r.map(drop).map_err(|e| e.code())
        }
    });
    let short = std::time::Duration::from_millis(200);
    tokio::time::sleep(short).await;
    assert!(!other.is_finished());
    let limit = std::time::Duration::from_secs(5);
    let latch = tokio::time::timeout(limit, owner.schema_lock_exclusive());
    latch.await.expect("the other one keeps the latch").unwrap();
    owner.table_create(&schema("db/o")).await.unwrap();
    owner.schema_unlock().await.unwrap();
    tokio::time::sleep(short).await;
    assert!(!other.is_finished());
    if commit {
        owner.commit().await.unwrap();
        assert_eq!(other.await.unwrap(), Ok(()));
    } else {
        owner.rollback().await.unwrap();
        assert_eq!(other.await.unwrap(), Err(DbErr::TableIsBeingUsed));
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The rollback of a DDL with the shared schema latch gives it back and waits
/// for the others that have it, because it frees trees. After a rollback to a
/// savepoint the transaction has it again. If the caller drops the call or the
/// handle meanwhile, a task goes on. Without DDL, nobody has to wait.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_undo_of_a_ddl_waits_for_the_shared_schema_latch(
    #[values("all", "savepoint", "dropped handle", "dropped call")] end: &str,
    #[values(true, false)] ddl: bool,
) {
    let limit = std::time::Duration::from_secs(5);
    let short = std::time::Duration::from_millis(200);
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let trx = begin(&e).await;
    trx.savepoint_take(b"s").await.unwrap();
    insert(&e, &trx, 20).await.unwrap();
    if ddl {
        trx.schema_lock_exclusive().await.unwrap();
        let mut index = trx.index_schema_create("new", "db/t").await.unwrap();
        index.add_col("id", 0).unwrap();
        trx.index_create(&index).await.unwrap();
        drop(index);
        trx.schema_unlock().await.unwrap();
    }
    insert(&e, &trx, 30).await.unwrap();
    trx.schema_lock_shared().await.unwrap();
    let other = begin(&e).await;
    other.schema_lock_shared().await.unwrap();
    // It waits for the transaction with the DDL first.
    let next = tokio::spawn({
        let e = e.clone();
        async move {
            let next = begin(&e).await;
            next.schema_lock_exclusive().await.unwrap();
            next.commit().await.unwrap();
        }
    });

    let end = end.to_string();
    let task = tokio::spawn(async move {
        match end.as_str() {
            "all" => trx.rollback().await.unwrap(),
            "savepoint" => {
                trx.savepoint_rollback(Some(b"s")).await.unwrap();
                assert!(trx.schema_lock_is_shared());
                trx.commit().await.unwrap();
            }
            "dropped handle" => drop(trx),
            _ => {
                let undo = trx.savepoint_rollback(Some(b"s"));
                let r = tokio::time::timeout(short / 2, undo).await;
                assert_eq!(r.is_err(), ddl);
                drop(trx);
            }
        }
    });
    tokio::time::sleep(short).await;
    let in_the_list = e.srv().unwrap().trx_sys.trx_list().len();
    // This one while it waits. The other two have changed nothing.
    assert_eq!(in_the_list, usize::from(ddl));
    assert!(!next.is_finished());
    let undo = tokio::time::timeout(limit, other.rollback());
    undo.await.expect("they wait for each other").unwrap();
    let all = async {
        task.await.unwrap();
        next.await.unwrap();
        while !e.srv().unwrap().trx_sys.trx_list().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(limit, all).await.expect("a latch is still held");
    assert!(e.index_get_id("db/t", "new").await.is_err());
    assert_eq!(ids(&e).await, [10]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction with DDL stays open. Others get an error after
/// `lock_wait_timeout`: also one that had the schema latch, and gave it back
/// while it waited for a lock on a table. Without DDL, nobody has to wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_the_ddl_of_another_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let idle = begin(&e).await;
    idle.schema_lock_exclusive().await.unwrap();
    idle.schema_unlock().await.unwrap();

    let owner = begin(&e).await;
    insert(&e, &owner, 20).await.unwrap();
    let truncate = tokio::spawn({
        let e = e.clone();
        async move { e.table_truncate("db/t").await }
    });
    assert!(waits(&e, &truncate, 1).await);
    e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
    idle.schema_lock_exclusive().await.unwrap();
    idle.table_create(&schema("db/o")).await.unwrap();
    idle.schema_unlock().await.unwrap();
    // The TRUNCATE gets its lock, but not the DDL lock.
    owner.commit().await.unwrap();
    let r = truncate.await.unwrap();
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    assert_eq!(ids(&e).await, [10, 20]);

    let other = begin(&e).await;
    let r = other.schema_lock_exclusive().await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    assert!(!other.schema_lock_is_exclusive());
    let r = e.database_drop("db").await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    // It waits for nobody.
    other.schema_lock_shared().await.unwrap();
    other.schema_unlock().await.unwrap();
    idle.rollback().await.unwrap();
    other.schema_lock_exclusive().await.unwrap();
    other.commit().await.unwrap();
    e.table_truncate("db/t").await.unwrap();
    assert!(ids(&e).await.is_empty());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction that holds the schema latch can write to tables with
/// foreign keys. It doesn't wait for its own latch (R7, N9), nor for the
/// dictionary mutex when the other table has to be loaded.
#[rstest]
#[tokio::test]
async fn foreign_keys_are_checked_under_the_own_schema_latch(
    #[values(true, false)] exclusive: bool,
    #[values(true, false)] cached: bool,
) {
    use crate::{dict::dict0crea::ForeignKeySpec, srv::srv0dict::SrvDdl};
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let srv = e.srv().unwrap().clone();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    // db/c.id references db/t.id.
    trx.table_create(&schema("db/c")).await.unwrap();
    {
        let ops = SrvDdl::new(&srv, trx.itrx().unwrap()).await.unwrap();
        let taken = trx.take_latch();
        let spec = ForeignKeySpec::new(&["id"], "t", &["id"]);
        ops.ddl()
            .add_foreign_constraints(
                taken.get().unwrap(),
                &ops.dtrx,
                b"db/c",
                &[spec],
            )
            .await
            .unwrap();
        drop(taken);
    }
    trx.commit().await.unwrap();
    if !cached {
        let id = e.table_get_id("db/t").await.unwrap().0;
        srv.dict.table_remove_from_cache(id).unwrap();
    }

    let trx = begin(&e).await;
    let other = begin(&e).await;
    if exclusive {
        trx.schema_lock_exclusive().await.unwrap();
    } else {
        trx.schema_lock_shared().await.unwrap();
    }
    // It waits for the latch, and a new shared one would wait behind it.
    let other = tokio::spawn(async move {
        other.schema_lock_exclusive().await.unwrap();
        other.commit().await
    });
    tokio::task::yield_now().await;
    let statements = async {
        let mut c = e.open_table("db/c", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        for (id, end) in [(11, Err(DbErr::NoReferencedRow)), (10, Ok(()))] {
            row.write_u32(0, id).unwrap();
            row.col_set_value(1, Some(b"x")).unwrap();
            let r = c.insert_row(&row).await;
            assert_eq!(r.map_err(|e| e.code()), end);
        }
        let mut c = locking(&e, &trx, LckMode::X).await;
        find(&mut c, 10).await.unwrap();
        let r = c.delete_row().await;
        assert_eq!(r.unwrap_err(), DbErr::RowIsReferenced);
    };
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, statements)
        .await
        .expect("it waits for itself");
    trx.commit().await.unwrap();
    other.await.unwrap().unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Two transactions that have only read, so that neither has an id, lock the
/// same row. The second one waits, and isn't taken for the first.
#[rstest]
#[tokio::test]
async fn readers_without_an_id_lock_the_same_row(
    #[values(LckMode::S, LckMode::X)] mode: LckMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20]).await;
    let (a, b) = (hold_purge(&e).await, hold_purge(&e).await);
    let id = |t: &Trx| t.itrx().unwrap().id();
    assert_eq!((id(&a), id(&b)), (0, 0));
    let mut c = locking(&e, &a, mode).await;
    find(&mut c, 20).await.unwrap();
    drop(c);
    let e2 = e.clone();
    let other = tokio::spawn(async move {
        let mut c = locking(&e2, &b, LckMode::X).await;
        find(&mut c, 20).await?;
        c.delete_row().await?;
        drop(c);
        b.commit().await
    });
    assert!(waits(&e, &other, 1).await, "both have the lock");
    assert_ne!(id(&a), 0);
    a.commit().await.unwrap();
    other.await.unwrap().unwrap();
    assert_eq!(ids(&e).await, [10]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A cursor is opened and used before its transaction has an id. It sees the
/// changes that come later, its own and those of another cursor, until they
/// are undone, back to a savepoint from before the id.
#[tokio::test]
async fn an_older_cursor_sees_its_own_changes() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10, 20, 30]).await;
    let trx = begin(&e).await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.set_match_mode(MatchMode::Exact);
    find(&mut c, 20).await.unwrap();
    trx.savepoint_take(b"s").await.unwrap();
    // Another one gets its id in between, and commits.
    let other = begin(&e).await;
    insert(&e, &other, 50).await.unwrap();
    insert(&e, &trx, 40).await.unwrap();
    other.commit().await.unwrap();
    let mut d = locking(&e, &trx, LckMode::X).await;
    find(&mut d, 20).await.unwrap();
    d.delete_row().await.unwrap();
    drop(d);
    assert_eq!(find(&mut c, 20).await.unwrap_err(), DbErr::RecordNotFound);
    find(&mut c, 40).await.unwrap();
    assert_eq!(find(&mut c, 50).await.unwrap_err(), DbErr::RecordNotFound);
    trx.savepoint_rollback(Some(b"s")).await.unwrap();
    find(&mut c, 20).await.unwrap();
    assert_eq!(find(&mut c, 40).await.unwrap_err(), DbErr::RecordNotFound);
    drop(c);
    trx.commit().await.unwrap();
    assert_eq!(ids(&e).await, [10, 20, 30, 50]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction without an id is rolled back, to a savepoint and as a whole,
/// and one that is prepared gets an id.
#[tokio::test]
async fn a_reader_is_rolled_back_or_prepared() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), &[10]).await;
    let sys = e.srv().unwrap().trx_sys.clone();
    let a = hold_purge(&e).await;
    a.savepoint_take(b"s").await.unwrap();
    a.savepoint_rollback(Some(b"s")).await.unwrap();
    a.savepoint_rollback(None).await.unwrap();
    assert_eq!(a.itrx().unwrap().id(), 0);
    a.rollback().await.unwrap();
    let b = hold_purge(&e).await;
    let t = b.itrx().unwrap().clone();
    let xid = crate::trx::trx0undo::Xid::default();
    t.prepare(xid).await.unwrap();
    assert!(t.id() != 0 && sys.trx_is_active(t.id()));
    b.rollback().await.unwrap();
    assert!(sys.trx_list().is_empty());
    assert_eq!(sys.n_read_views(), 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Others split, merge and discard the pages beside a gap that a locking read
/// has locked. Nobody can insert into it until the reader ends, whether a merge
/// may fill a page, as in 1.0.6, or not.
#[rstest]
#[case(KeyFormat::Typed, PageFormat::Plain)]
#[case(KeyFormat::Normalized, PageFormat::Plain)]
#[case(KeyFormat::Normalized, PageFormat::Prefix)]
#[case(KeyFormat::Normalized, PageFormat::Truncated)]
#[tokio::test]
async fn locked_gaps_outlive_splits_and_merges(
    #[case] keys: KeyFormat,
    #[case] format: PageFormat,
    #[values(false, true)] merges_fill_pages: bool,
) {
    let seed = std::env::var("GAPS_SEED").map_or(1, |s| s.parse().unwrap());
    gaps_stay_locked(keys, format, merges_fill_pages, seed).await;
}

/// The test above notices each way to lose the locks, if not with the first
/// seed, then with another.
#[rstest]
#[case(Plant::SplitOpensGap)]
#[case(Plant::MergeLeftOpensGap)]
#[case(Plant::MergeRightOpensGap)]
#[case(Plant::DiscardOpensGap)]
#[tokio::test]
#[should_panic(expected = "went into a locked gap")]
async fn a_lock_lost_by_a_split_or_a_merge_is_found(#[case] bug: Plant) {
    let _planted = Planted::new(bug);
    for seed in 1..10 {
        gaps_stay_locked(KeyFormat::Typed, PageFormat::Plain, false, seed)
            .await;
    }
}

async fn gaps_stay_locked(
    keys: KeyFormat,
    format: PageFormat,
    merges_fill_pages: bool,
    seed: u64,
) {
    /// The rows are 1000, 2000, ..., and gap `i` is the one behind row `i`.
    const ROWS: u32 = 200;
    MERGES_FILL_PAGES.set(merges_fill_pages);
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { keys, format, frames: 1024, ..Setup::new(ReadAhead::Off) };
    let (e, _) = s.start(dir.path()).await;
    e.database_create("db").await.unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/t")).await.unwrap();
    let rows: Vec<_> = (1..=ROWS).map(|i| i * 1000).collect();
    insert_rows(&e, &trx, &rows).await;
    trx.commit().await.unwrap();

    let (mut splits, mut merges) = (0, 0);
    for round in 0..120 {
        // The first page has no left neighbour, and the last no right one.
        let from = match round % 3 {
            0 => rng.random_range(0..40),
            1 => rng.random_range(40..ROWS - 40),
            _ => rng.random_range(ROWS - 40..=ROWS),
        };
        // The gap alone, where no row is, or a range with its rows.
        let n_rows = rng.random_range(0..4);
        let to = (from + u32::max(n_rows, 1) - 1).min(ROWS);
        // Many rows go again, by a rollback or by purge. They are in the next
        // gaps, which nobody locks, or also in the locked ones. Then the reader
        // has locked what goes, and the locks have to go to what is left.
        let by_purge = rng.random_bool(0.5);
        let inside = rng.random_bool(0.5) && (by_purge || n_rows == 0);
        let (n, side) = (rng.random_range(20..240), rng.random_range(0..3));
        let left = (from > 0 && side != 0).then(|| from - 1);
        let right = (to < ROWS && side != 1).then_some(to + 1);
        let mut more: Vec<_> = left
            .into_iter()
            .chain((from..=to).filter(|_| inside))
            .chain(right)
            .flat_map(|gap| (1..=n).map(move |i| gap * 1000 + i * 4 + 3))
            .collect();

        let n_leaves = leaves(&e).await.len();
        // Purge leaves what a reader could still see, so this one begins after
        // the rows are deleted.
        let old = hold_purge(&e).await;
        let filler = begin(&e).await;
        let (reader, filler) = if by_purge {
            insert_rows(&e, &filler, &more).await;
            filler.commit().await.unwrap();
            if rng.random_bool(0.5) {
                // As in a rollback. Then more pages are discarded.
                more.reverse();
            }
            delete_rows(&e, &more).await;
            (lock_gaps(&e, from, n_rows, &mut rng).await, None)
        } else if inside {
            insert_rows(&e, &filler, &more).await;
            (lock_gaps(&e, from, n_rows, &mut rng).await, Some(filler))
        } else {
            let reader = lock_gaps(&e, from, n_rows, &mut rng).await;
            insert_rows(&e, &filler, &more).await;
            (reader, Some(filler))
        };
        let n_full = leaves(&e).await.len();
        splits += usize::from(n_full > n_leaves);
        let mut waiting = Vec::new();
        insert_into_gaps(&e, from..=to, 501, &mut waiting).await;
        old.commit().await.unwrap();
        if let Some(filler) = filler {
            filler.rollback().await.unwrap();
        }
        // A row that gets in is one more, and purge never gets there.
        tokio::select! {
            () = purged(&e, ROWS as usize) => {}
            () = one_ends(&waiting) => {}
        }
        merges += usize::from(leaves(&e).await.len() < n_full);
        insert_into_gaps(&e, from..=to, 502, &mut waiting).await;

        reader.commit().await.unwrap();
        let mut inserted = Vec::new();
        for (id, task) in waiting {
            task.await.unwrap().unwrap();
            inserted.push(id);
        }
        delete_rows(&e, &inserted).await;
        purged(&e, ROWS as usize).await;
    }
    assert!(splits > 40 && merges > 40, "{splits} splits, {merges} merges");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A transaction that has locked the gap behind row `from` of
/// [`gaps_stay_locked`] by a search for a row that isn't there, or `n_rows`
/// rows from there on and the gaps before them.
async fn lock_gaps(
    e: &Engine,
    from: u32,
    n_rows: u32,
    rng: &mut ChaCha8Rng,
) -> Trx {
    let reader = begin(e).await;
    let mode = [LckMode::S, LckMode::X][rng.random_range(0..2)];
    let mut c = locking(e, &reader, mode).await;
    if n_rows > 0 {
        c.set_match_mode(MatchMode::Closest);
    }
    let mut r = find(&mut c, from * 1000 + 500).await.map(drop);
    for _ in 1..n_rows {
        // At the end of the index it locks the last gap.
        if r.is_ok() {
            r = c.next().await;
        }
    }
    drop(c);
    match n_rows {
        0 => assert_eq!(r.unwrap_err(), DbErr::RecordNotFound),
        _ => assert!(r.is_ok() || r.unwrap_err() == DbErr::EndOfIndex),
    }
    reader
}

type Waiting = Vec<(u32, JoinHandle<Result<()>>)>;

async fn one_ends(waiting: &Waiting) {
    while !waiting.iter().any(|(_, task)| task.is_finished()) {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// Each locked gap gets an insert at `at` behind its row, which has to wait.
async fn insert_into_gaps(
    e: &Engine,
    gaps: RangeInclusive<u32>,
    at: u32,
    waiting: &mut Waiting,
) {
    for gap in gaps {
        let id = gap * 1000 + at;
        waiting.push((id, inserts(e, id)));
        let locks = &e.srv().unwrap().lock_sys;
        // Also none of those that waited before.
        while locks.n_suspended() < waiting.len() {
            let got_in = waiting.iter().find(|(_, t)| t.is_finished());
            assert!(got_in.is_none(), "{got_in:?} went into a locked gap");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
}

async fn insert_rows(e: &Engine, trx: &Trx, ids: &[u32]) {
    for id in ids {
        insert_padded(e, trx, *id, &[b'x'; 400]).await.unwrap();
    }
}

async fn delete_rows(e: &Engine, ids: &[u32]) {
    let trx = begin(e).await;
    let mut c = locking(e, &trx, LckMode::X).await;
    for id in ids {
        find(&mut c, *id).await.unwrap();
        c.delete_row().await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}
