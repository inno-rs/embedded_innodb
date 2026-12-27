//! Reads as of random LSNs against a model that remembers the table at
//! every commit: at or above the history floor they must match exactly,
//! below it they must fail.
//!
//! Each combination of the parameters has a seed of its own, or the same two
//! in a full run (`INNODB_FULL_TESTS`).
//! `INNODB_LSN_SEEDS=n` runs the seeds below `n` with each instead.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use super::{api0lsn_tests::config_in, *};
use crate::{
    innodb::innodb0types::Lsn,
    srv::{KeyFormat, Srv},
    tests::test0utils::full_tests,
    trx::trx0purge::HistoryRetention,
};

/// `id -> (k, n, body)`.
type Row = (Option<Vec<u8>>, u32, Vec<u8>);
type Model = BTreeMap<u32, Arc<Row>>;
/// The table after each commit, in LSN order.
type History = Vec<(Lsn, Model)>;

const IDS: u32 = 120;

fn seeds(format: KeyFormat, redo: bool) -> std::ops::Range<u64> {
    let own = u64::from(format == KeyFormat::Normalized) * 2 + u64::from(redo);
    match std::env::var("INNODB_LSN_SEEDS") {
        Ok(n) => 0..n.parse().unwrap(),
        Err(_) if full_tests() => 0..2,
        Err(_) => own..own + 1,
    }
}

/// Starts an engine with `t(id PRIMARY KEY, k, n, body, KEY by_k(k),
/// KEY by_n(n))`; returns the LSN from which it can be read.
async fn start(
    dir: &std::path::Path,
    redo: bool,
    format: KeyFormat,
) -> (Engine, Lsn) {
    let e = Engine::startup_impl(
        config_in(dir),
        Some("Barracuda"),
        None,
        Some(redo),
        Some(format),
        None,
    )
    .await
    .unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("k", 40).unwrap();
    s.add_u32_col("n").unwrap();
    s.add_blob_col("body").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    s.add_index("by_k").unwrap().add_col("k", 0).unwrap();
    s.add_index("by_n").unwrap().add_col("n", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    let lsn = trx.commit_with_lsn().await.unwrap().unwrap();
    (e, lsn)
}

fn random_row(rng: &mut ChaCha8Rng) -> Row {
    let k = rng
        .random_bool(0.9)
        .then(|| format!("k{:02}", rng.random_range(0..30)).into_bytes());
    let len = match rng.random_range(0..12) {
        0 => rng.random_range(9_000..30_000),
        _ => rng.random_range(0..60),
    };
    (k, rng.random_range(0..40), vec![rng.random(); len])
}

fn write_row(t: &mut Tuple, id: u32, r: &Row) {
    t.write_u32(0, id).unwrap();
    t.col_set_value(1, r.0.as_deref()).unwrap();
    t.write_u32(2, r.1).unwrap();
    t.col_set_value(3, Some(&r.2)).unwrap();
}

async fn read_row(c: &mut Cursor<'_>) -> (u32, Row) {
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    let k = t.col_get_value(1).unwrap().map(<[u8]>::to_vec);
    let body = t.col_get_value(3).unwrap().unwrap().to_vec();
    (
        t.read_u32(0).unwrap().unwrap(),
        (k, t.read_u32(2).unwrap().unwrap(), body),
    )
}

/// One random insert, update, key change or delete of an id with
/// `id % n == slot`, in the database and in `m`, the rows with such ids.
async fn change(
    e: &Engine,
    trx: &Trx,
    rng: &mut ChaCha8Rng,
    m: &mut Model,
    slot: (u32, u32),
) {
    try_change(e, trx, rng, m, slot).await.unwrap();
}

/// The same, but it can fail, for example if another transaction has locked
/// the gap.
async fn try_change(
    e: &Engine,
    trx: &Trx,
    rng: &mut ChaCha8Rng,
    m: &mut Model,
    (slot, n): (u32, u32),
) -> Result<()> {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await?;
    let mut random_id = || rng.random_range(0..IDS / n) * n + slot;
    let (id, other) = (random_id(), random_id());
    let mut new = c.clust_read_tuple_create();
    let Some(old_row) = m.get(&id).cloned() else {
        let row = random_row(rng);
        write_row(&mut new, id, &row);
        c.insert_row(&new).await?;
        m.insert(id, Arc::new(row));
        return Ok(());
    };
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    assert_eq!(c.moveto(&key, SrchMode::Ge).await.into_result(), Ok(0));
    if rng.random_bool(0.3) {
        c.delete_row().await?;
        m.remove(&id);
        return Ok(());
    }
    let mut row = random_row(rng);
    let new_id = if m.contains_key(&other) { id } else { other };
    if rng.random_bool(0.5) {
        row.2 = old_row.2.clone();
    }
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    write_row(&mut new, new_id, &row);
    c.update_row(&old, &new).await?;
    m.remove(&id);
    m.insert(new_id, Arc::new(row));
    Ok(())
}

/// Every row, by a scan of index `name`; checks the order.
async fn scan(e: &Engine, trx: &Trx, name: &str, back: bool) -> Model {
    let t = e.open_table("db/t", Some(trx)).await.unwrap();
    let mut c = t.open_index_using_name(name).await.unwrap();
    c.set_cluster_access();
    let mut rows = Vec::new();
    let mut r = if back { c.last().await } else { c.first().await };
    while r.is_ok() {
        rows.push(read_row(&mut c).await);
        r = if back { c.prev().await } else { c.next().await };
    }
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
    if back {
        rows.reverse();
    }
    let order = |(id, row): &(u32, Row)| match name {
        "by_k" => (row.0.clone(), 0, *id),
        "by_n" => (None, row.1, *id),
        _ => (None, 0, *id),
    };
    assert!(rows.is_sorted_by_key(order), "{name}");
    let n = rows.len();
    let m: Model = rows.into_iter().map(|(i, r)| (i, Arc::new(r))).collect();
    assert_eq!(m.len(), n, "{name}: a row twice");
    m
}

/// The entries `(n, id)` of `by_n`, without reading the clustered index.
async fn scan_entries(e: &Engine, trx: &Trx) -> Vec<(u32, u32)> {
    let t = e.open_table("db/t", Some(trx)).await.unwrap();
    let mut c = t.open_index_using_name("by_n").await.unwrap();
    let mut key = c.sec_search_tuple_create();
    let mut out = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut key).await.unwrap();
        let col = |i| key.read_u32(i).unwrap().unwrap();
        out.push((col(0), col(1)));
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
    out
}

/// Checks that `trx` sees exactly `m`.
async fn check(
    e: &Engine,
    trx: &Trx,
    m: &Model,
    rng: &mut ChaCha8Rng,
    what: &str,
) {
    for name in ["PRIMARY", "by_k", "by_n"] {
        let got = scan(e, trx, name, rng.random()).await;
        // Not assert_eq: the rows are long.
        let diff: Vec<_> = (0..IDS)
            .filter(|id| got.get(id) != m.get(id))
            .map(|id| (id, got.contains_key(&id), m.contains_key(&id)))
            .collect();
        assert!(diff.is_empty(), "{what} {name} (id, got, want): {diff:?}");
    }
    // Without a past LSN, an entry that is deleted by now isn't found, as in
    // 1.0.6.
    if trx.as_of_lsn().is_some() {
        let mut want: Vec<_> = m.iter().map(|(id, r)| (r.1, *id)).collect();
        want.sort();
        assert_eq!(scan_entries(e, trx).await, want, "{what}");
    }

    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.set_match_mode(MatchMode::Exact);
    let mut key = c.clust_search_tuple_create();
    for _ in 0..5 {
        let id = rng.random_range(0..IDS);
        key.write_u32(0, id).unwrap();
        let found = c.moveto(&key, SrchMode::Ge).await.into_result();
        match m.get(&id) {
            Some(row) => {
                assert!(found.is_ok(), "{what} row {id}: {found:?}");
                assert!(read_row(&mut c).await == (id, (**row).clone()));
            }
            None => assert_eq!(
                found.unwrap_err().code(),
                DbErr::RecordNotFound,
                "{what} row {id}"
            ),
        }
    }
}

/// The table as of `lsn`.
fn at(h: &History, lsn: Lsn) -> &Model {
    &h[h.partition_point(|(l, _)| *l <= lsn) - 1].1
}

fn floor(srv: &Srv) -> Lsn {
    srv.trx_sys.state().history_floor
}

fn random_retention(rng: &mut ChaCha8Rng) -> HistoryRetention {
    match rng.random_range(0..5) {
        0 => HistoryRetention::None,
        1 => HistoryRetention::UntilTrimmed,
        _ => HistoryRetention::LogBytes(rng.random_range(10_000..400_000)),
    }
}

/// Interleaved transactions of three slots, reads at random LSNs (some
/// kept open), trims and changes of the retention, in one task, with the
/// background purge.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_reads_match_the_model(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    #[values(true, false)] redo: bool,
) {
    for seed in seeds(format, redo) {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let (e, created) = start(dir.path(), redo, format).await;
        let srv = e.srv().unwrap().clone();
        srv.purge.set_history_retention(HistoryRetention::UntilTrimmed);
        let mut history = vec![(created, Model::new())];
        // The committed rows of each slot, and its open transaction with
        // the rows it sees.
        let mut slots: [(Model, Option<(Trx, Model)>); 3] = Default::default();
        let mut held: Vec<(Lsn, Trx)> = Vec::new();
        let (mut n_ok, mut n_missing) = (0, 0);
        for step in 0..1500 {
            match rng.random_range(0..100) {
                0..68 => {
                    let i = rng.random_range(0..3);
                    let (rows, open) = &mut slots[i];
                    if open.is_none() {
                        let level = TrxLevel::RepeatableRead;
                        let trx = e.trx_begin(level).await.unwrap();
                        *open = Some((trx, rows.clone()));
                    }
                    let (trx, m) = open.as_mut().unwrap();
                    let slot = (i as u32, 3);
                    let back = rng.random_bool(0.1).then(|| m.clone());
                    trx.savepoint_take(b"s").await.unwrap();
                    for _ in 0..rng.random_range(1..4) {
                        change(&e, trx, &mut rng, m, slot).await;
                    }
                    if let Some(back) = back {
                        trx.savepoint_rollback(Some(b"s")).await.unwrap();
                        *m = back;
                    }
                }
                68..82 => {
                    let (rows, open) = &mut slots[rng.random_range(0..3)];
                    let Some((trx, m)) = open.take() else { continue };
                    if rng.random_bool(0.2) {
                        trx.rollback().await.unwrap();
                        continue;
                    }
                    let lsn = trx.commit_with_lsn().await.unwrap();
                    *rows = m;
                    let all = slots.iter().flat_map(|s| s.0.clone()).collect();
                    history.push((lsn.unwrap(), all));
                }
                82..95 => {
                    let near = history[rng.random_range(0..history.len())].0;
                    let lsn = match rng.random_range(0..5) {
                        0 => near - 1,
                        1 => near + 1,
                        2 => e.current_lsn().unwrap(),
                        _ => near,
                    }
                    .clamp(created, e.current_lsn().unwrap());
                    let below = lsn < floor(&srv);
                    let what = format!("seed {seed} step {step} lsn {lsn}");
                    match e.trx_begin_at_lsn(lsn).await {
                        Ok(trx) => {
                            assert!(!below, "{what}");
                            let want = at(&history, lsn);
                            check(&e, &trx, want, &mut rng, &what).await;
                            n_ok += 1;
                            if held.len() < 3 && rng.random_bool(0.3) {
                                held.push((lsn, trx));
                            } else {
                                trx.commit().await.unwrap();
                            }
                        }
                        Err(err) => {
                            assert_eq!(err.code(), DbErr::MissingHistory);
                            assert!(lsn < floor(&srv), "{what}");
                            n_missing += 1;
                        }
                    }
                }
                95..97 => {
                    let lsn = history[rng.random_range(0..history.len())].0;
                    srv.trim_mvcc_below_lsn(lsn).await.unwrap();
                }
                97 => {
                    srv.purge.set_history_retention(random_retention(&mut rng))
                }
                _ if !held.is_empty() => {
                    let i = rng.random_range(0..held.len());
                    let (lsn, trx) = held.swap_remove(i);
                    let what = format!("seed {seed} step {step} held {lsn}");
                    let want = at(&history, lsn);
                    check(&e, &trx, want, &mut rng, &what).await;
                    trx.commit().await.unwrap();
                }
                _ => {}
            }
        }
        assert!(n_ok > 30 && n_missing > 10, "{n_ok} {n_missing}");
        for (_, trx) in held {
            trx.commit().await.unwrap();
        }
        for (_, open) in slots {
            if let Some((trx, _)) = open {
                trx.rollback().await.unwrap();
            }
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// The same with concurrent writers, readers and trims. Each writer has
/// its own ids; what the readers saw is checked at the end, against the
/// histories of all writers.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_past_reads_match_the_model(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    #[values(true, false)] redo: bool,
) {
    const WRITERS: u32 = 4;
    for seed in seeds(format, redo) {
        let dir = tempfile::tempdir().unwrap();
        let (e, created) = start(dir.path(), redo, format).await;
        let srv = e.srv().unwrap().clone();
        let keep = HistoryRetention::LogBytes(20_000);
        srv.purge.set_history_retention(keep);
        let stop = Arc::new(AtomicBool::new(false));

        let mut writers = tokio::task::JoinSet::new();
        for slot in 0..WRITERS {
            let e = e.clone();
            let mut rng = ChaCha8Rng::seed_from_u64(seed << 8 | slot as u64);
            writers.spawn(async move {
                let mut history = vec![(created, Model::new())];
                for _ in 0..250 {
                    let level = TrxLevel::RepeatableRead;
                    let trx = e.trx_begin(level).await.unwrap();
                    let mut m = history.last().unwrap().1.clone();
                    for _ in 0..rng.random_range(1..5) {
                        let slot = (slot, WRITERS);
                        change(&e, &trx, &mut rng, &mut m, slot).await;
                    }
                    if rng.random_bool(0.15) {
                        trx.rollback().await.unwrap();
                    } else {
                        let lsn = trx.commit_with_lsn().await.unwrap();
                        history.push((lsn.unwrap(), m));
                    }
                }
                history
            });
        }
        let mut readers = tokio::task::JoinSet::new();
        for i in 0..4u64 {
            let (e, srv, stop) = (e.clone(), srv.clone(), stop.clone());
            let mut rng = ChaCha8Rng::seed_from_u64(seed << 8 | 0x80 | i);
            readers.spawn(async move {
                let mut seen = Vec::new();
                let mut n_missing = 0;
                while !stop.load(Ordering::Relaxed) {
                    let now = e.current_lsn().unwrap();
                    // Mostly recent, or around the floor while it moves: an
                    // old reader holds it back for the others.
                    let floor_now = floor(&srv);
                    let lsn = match rng.random_range(0..6) {
                        0 => floor_now,
                        1 => floor_now + rng.random_range(0..2_000),
                        2 => now,
                        3 => now - rng.random_range(0..30_000),
                        _ => now - rng.random_range(0..3_000),
                    }
                    .min(now)
                    .max(created);
                    if i == 0 && rng.random_bool(0.3) {
                        srv.trim_mvcc_below_lsn(lsn).await.unwrap();
                        continue;
                    }
                    // The floor only moves up.
                    let below = e.trx_begin_at_lsn(floor_now - 1).await;
                    assert_eq!(
                        below.err().map(|e| e.code()),
                        Some(DbErr::MissingHistory)
                    );
                    if rng.random_bool(0.2) {
                        // Ordinary reads go on as ever.
                        let level = TrxLevel::RepeatableRead;
                        let trx = e.trx_begin(level).await.unwrap();
                        let a = scan(&e, &trx, "PRIMARY", false).await;
                        assert!(a == scan(&e, &trx, "by_k", false).await);
                        trx.commit().await.unwrap();
                    }
                    let trx = match e.trx_begin_at_lsn(lsn).await {
                        Ok(trx) => trx,
                        Err(err) => {
                            assert_eq!(err.code(), DbErr::MissingHistory);
                            assert!(lsn < floor(&srv));
                            n_missing += 1;
                            tokio::task::yield_now().await;
                            continue;
                        }
                    };
                    let name =
                        ["PRIMARY", "by_k", "by_n"][rng.random_range(0..3)];
                    let first = scan(&e, &trx, name, rng.random()).await;
                    if rng.random_bool(0.2) {
                        let what = format!("seed {seed} lsn {lsn}");
                        check(&e, &trx, &first, &mut rng, &what).await;
                    }
                    trx.commit().await.unwrap();
                    seen.push((lsn, first));
                }
                (seen, n_missing)
            });
        }
        let histories = writers.join_all().await;
        stop.store(true, Ordering::Relaxed);
        let (mut n_ok, mut n_missing) = (0, 0);
        for (seen, missing) in readers.join_all().await {
            n_missing += missing;
            n_ok += seen.len();
            for (lsn, got) in seen {
                let want: Model = histories
                    .iter()
                    .flat_map(|h| at(h, lsn).clone())
                    .collect();
                assert!(got == want, "seed {seed} lsn {lsn}");
            }
        }
        assert!(n_ok > 10, "ok {n_ok} missing {n_missing}");
        // Until here, readers one after the other can have held the floor
        // back. Without them, purge gets to the last commit, or to a rollback
        // after it.
        srv.trim_mvcc_below_lsn(e.current_lsn().unwrap()).await.unwrap();
        let last = histories.iter().map(|h| h.last().unwrap().0).max();
        assert!(Some(floor(&srv)) >= last);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A commit that has its LSN but is not in the commit log yet still holds
/// its rollback segment: a view at that LSN waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_read_waits_for_a_commit_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (e, created) = start(dir.path(), true, KeyFormat::Normalized).await;
    let srv = e.srv().unwrap().clone();
    let rseg = srv.trx_sys.rseg(srv.trx_sys.rseg_ids()[0]).unwrap();
    let committing = rseg.lock().await;
    let e2 = e.clone();
    let past = tokio::spawn(async move { e2.trx_begin_at_lsn(created).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!past.is_finished());
    drop(committing);
    past.await.unwrap().unwrap().commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// An open transaction of [`views_match_the_model`].
struct Open {
    trx: Trx,
    /// The rows of its slot, as it has changed them.
    own: Model,
    /// The whole table when its view was opened, by its first cursor.
    view: Option<Model>,
}

impl Open {
    fn sees(&self, slot: u32, n: u32) -> Model {
        let mut m = self.view.clone().unwrap();
        m.retain(|id, _| id % n != slot);
        m.extend(self.own.clone());
        m
    }
}

/// Transactions read before, between and after their changes, so that they
/// get their ids at any time after their views. Others commit and roll back,
/// and purge works. Each sees what was committed when its view was opened, and
/// its own changes, by every index.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn views_match_the_model(
    #[values(KeyFormat::Typed, KeyFormat::Normalized)] format: KeyFormat,
    #[values(true, false)] redo: bool,
) {
    const N: u32 = 5;
    for seed in seeds(format, redo) {
        let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x750);
        let dir = tempfile::tempdir().unwrap();
        let (e, _) = start(dir.path(), redo, format).await;
        let srv = e.srv().unwrap().clone();
        e.cfg_set("lock_wait_timeout", CfgValue::Ulint(1)).unwrap();
        let mut slots: [(Model, Option<Open>); N as usize] =
            Default::default();
        // Transactions that read before their first change, and that never
        // had an id.
        let (mut n_late, mut n_never, mut n_timeouts) = (0, 0, 0);
        for step in 0..1200 {
            let i = rng.random_range(0..N as usize);
            let all: Model = slots.iter().flat_map(|s| s.0.clone()).collect();
            let (rows, open) = &mut slots[i];
            let o = match open {
                Some(o) => o,
                None => {
                    let level = TrxLevel::RepeatableRead;
                    let trx = e.trx_begin(level).await.unwrap();
                    let own = rows.clone();
                    open.insert(Open { trx, own, view: None })
                }
            };
            let id = o.trx.itrx().unwrap().id();
            let slot = i as u32;
            match rng.random_range(0..100) {
                0..35 => {
                    n_late += u32::from(id == 0 && o.view.is_some());
                    o.view.get_or_insert(all);
                    let back = rng.random_bool(0.2).then(|| o.own.clone());
                    o.trx.savepoint_take(b"s").await.unwrap();
                    let mut r = Ok(());
                    for _ in 0..rng.random_range(1..4) {
                        let (t, own) = (&o.trx, &mut o.own);
                        r = r.and(
                            try_change(&e, t, &mut rng, own, (slot, N)).await,
                        );
                    }
                    if let Err(err) = r {
                        assert_eq!(err.code(), DbErr::LockWaitTimeout);
                        n_timeouts += 1;
                        if o.trx.state() == TrxState::NotStarted {
                            *open = None;
                            continue;
                        }
                    }
                    if let Some(back) = back {
                        o.trx.savepoint_rollback(Some(b"s")).await.unwrap();
                        o.own = back;
                    }
                }
                35..75 => {
                    o.view.get_or_insert(all);
                    let what = format!("seed {seed} step {step} trx {id}");
                    let want = o.sees(slot, N);
                    check(&e, &o.trx, &want, &mut rng, &what).await;
                    assert_eq!(o.trx.itrx().unwrap().id(), id, "{what}");
                }
                75..90 => {
                    n_never += u32::from(id == 0);
                    let o = open.take().unwrap();
                    if rng.random_bool(0.3) {
                        o.trx.rollback().await.unwrap();
                    } else {
                        o.trx.commit().await.unwrap();
                        *rows = o.own;
                    }
                }
                _ => {
                    let now = e.current_lsn().unwrap();
                    srv.trim_mvcc_below_lsn(now).await.unwrap();
                }
            }
        }
        assert!(n_late > 20 && n_never > 10, "{n_late} {n_never}");
        assert!(n_timeouts < 20, "{n_timeouts}");
        for (_, open) in slots {
            if let Some(o) = open {
                o.trx.rollback().await.unwrap();
            }
        }
        assert!(srv.trx_sys.trx_list().is_empty());
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// The same in many threads at a time. Of the rows of another one, a
/// transaction sees the state after one of the commits from the last that had
/// returned before its view was opened, and always the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_views_match_the_model() {
    const N: u32 = 6;
    /// The rows of a slot after each commit.
    type Slot = std::sync::Mutex<Vec<Model>>;
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = start(dir.path(), true, KeyFormat::Normalized).await;
    let slots: Arc<Vec<Slot>> =
        Arc::new((0..N).map(|_| vec![Model::new()].into()).collect());
    let mut tasks = tokio::task::JoinSet::new();
    for slot in 0..N {
        let (e, slots) = (e.clone(), slots.clone());
        let mut rng = ChaCha8Rng::seed_from_u64(0x750 << 8 | slot as u64);
        tasks.spawn(async move {
            let mine = slot as usize;
            for round in 0..200 {
                let level = TrxLevel::RepeatableRead;
                let trx = e.trx_begin(level).await.unwrap();
                let mut own = slots[mine].lock().unwrap().last().cloned();
                let own = own.as_mut().unwrap();
                let first: Vec<usize> =
                    slots.iter().map(|s| s.lock().unwrap().len()).collect();
                let mut seen = scan(&e, &trx, "PRIMARY", false).await;
                let changes = rng.random_range(0..4);
                for _ in 0..changes {
                    change(&e, &trx, &mut rng, own, (slot, N)).await;
                }
                seen.retain(|id, _| id % N != slot);
                seen.extend(own.clone());
                for name in ["by_k", "by_n", "PRIMARY"] {
                    let got = scan(&e, &trx, name, rng.random()).await;
                    assert!(got == seen, "slot {slot} round {round} {name}");
                }
                if changes > 0 && rng.random_bool(0.2) {
                    trx.rollback().await.unwrap();
                } else {
                    trx.commit().await.unwrap();
                    slots[mine].lock().unwrap().push(own.clone());
                }
                // The others may have committed and not said so yet, so
                // their states are compared at the end.
                for (k, s) in slots.iter().enumerate() {
                    if k == mine {
                        continue;
                    }
                    let mut theirs = seen.clone();
                    theirs.retain(|id, _| id % N == k as u32);
                    let is_there = || {
                        let s = s.lock().unwrap();
                        s[first[k] - 1..].contains(&theirs)
                    };
                    let mut tries = 0;
                    while !is_there() {
                        tries += 1;
                        assert!(tries < 2_000, "{slot} sees a wrong {k}");
                        tokio::time::sleep(std::time::Duration::from_millis(
                            5,
                        ))
                        .await;
                    }
                }
            }
        });
    }
    tasks.join_all().await;
    assert!(e.srv().unwrap().trx_sys.trx_list().is_empty());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
