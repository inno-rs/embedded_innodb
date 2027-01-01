//! The whole engine on a simulated machine ([`super::test0sim`]): start,
//! work, power failure, restart, check.
//!
//! A run is a function of its seed. It creates a database and then, in
//! several rounds, starts the engine on what the last power failure left,
//! checks the contents, and works until the power fails at a random step of
//! its I/O. That can be in recovery, in the check or in the shutdown too.
//! Some of the failures are only kills of the process, which lose nothing
//! but make the next power failure harder to survive. In some runs the power
//! fails at a chosen moment instead ([`super::test0moments`]). In the last
//! round the engine finishes its work, shuts down and is checked once more.
//!
//! The work: [`DML_TASKS`] tasks run transactions of inserts, updates and
//! deletes on rows they own in two shared tables, with `BLOB`s of several
//! pages, a secondary index and rollbacks (some because of deadlocks and
//! timeouts, since their gaps interleave). A DDL task creates, fills,
//! indexes, renames and drops tables, and another forces checkpoints. In some
//! runs [`READERS`] more tasks read the shared tables in old views, and in some
//! the buffer pool grows and shrinks ([`resize_task`]).
//!
//! What must hold after a power failure ([`Model::check`]):
//!
//! * The rows of each task are what its first `n` commits made, for some
//!   `n`: no commit is there in part, nothing of a rolled-back or open
//!   transaction, and no commit without the ones before it.
//! * With `flush_log_at_trx_commit = 1` no commit that returned is missing.
//!   With 0 and 2 none is that returned [`MAX_LOSS`] before the failure.
//! * With every setting, no commit is missing that the engine called
//!   durable (`flushed_to_disk_lsn`), or that is older than one that
//!   survived, in any task.
//! * Every index holds the rows of the clustered index, and every tree and
//!   tablespace is valid.
//!
//! After each life of the engine its events are checked too: whether it kept
//! its rules on the way, see [`super::test0rules`].
//!
//! Each run is a process of its own (this binary, executed again), since
//! Tokio seeds `select!` from a counter of the process. See "Simulated
//! power failures" in book/reference/contributing/testing.md.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    pin::Pin,
    process::Command,
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use tokio::time::Instant;

use super::{
    test0cases,
    test0event::Recorder,
    test0machine::start_engine,
    test0missing,
    test0moments::{self, MOMENTS, Moment},
    test0rules,
    test0sim::{Disk, Errors, Files, Hash, Options, Rng, Skip, seed_thread},
    test0sim_ddl,
};
use crate::{
    api::{
        CfgValue, ColAttr, ColType, Config, Cursor, DbErr, Engine,
        EngineInner, Error, LckMode, ShutdownMode, SrchMode, TableSchema,
        TblFmt, Trx, TrxLevel, Tuple, settings_from_env, srv_startup,
    },
    buf::pool::{
        BufferPool, PoolImpl, ReadAhead, ResizeError, resize::MIN_PAGES,
        runtime::BoxFuture,
    },
    fut::fut0fut::waiting,
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
    log::log0log::Log,
    srv::{PageFormat, PageSplit, Srv},
    tests::{test0pool::pool_from_env, test0utils::on_own_thread},
};

/// The seeds of a normal run are 1 to this, or `TURMOIL_SEEDS`.
const DEFAULT_SEEDS: u64 = 40;
/// Power failures of a run.
const ROUNDS: u64 = 6;
/// With [`Options::at_moment`] the power fails after so many steps if the
/// moment doesn't come. In every other round it has twice as many: recovery
/// from the log of a whole round takes more steps than that round.
const MOMENT_STEPS: u64 = 2500;
pub(super) const HOME: &str = "/data";
pub(super) const LOG_FILE_SIZE: u64 = 2 << 20;
/// The shared tables.
pub(super) const SHARED: [(&str, TblFmt); 2] =
    [("db/t_comp", TblFmt::Compact), ("db/t_red", TblFmt::Redundant)];
/// Tasks that read, with [`Options::readers`].
const READERS: usize = 2;
/// Task `k` owns the rows whose id is `k` modulo this.
const DML_TASKS: u32 = 3;
const DDL_TASK: usize = DML_TASKS as usize;
/// With `flush_log_at_trx_commit` 0 and 2 the log is flushed about once a
/// second.
const MAX_LOSS: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------
// The model.

/// A row as the seeds of its columns `v` and `b` (0: NULL).
pub(super) type Row = (u64, u64);
pub(super) type Rows = BTreeMap<u32, Row>;
/// Tables by name, each with whether it has the index `by_v10`.
pub(super) type Tables = BTreeMap<String, (bool, Rows)>;

#[derive(Debug, Clone)]
pub(super) enum Op {
    Put(String, u32, Row),
    Del(String, u32),
    Create(String),
    Index(String),
    Rename(String, String),
    Drop(String),
}

pub(super) fn apply(t: &mut Tables, op: &Op) {
    match op {
        Op::Put(n, id, row) => {
            t.get_mut(n).unwrap().1.insert(*id, *row);
        }
        Op::Del(n, id) => {
            t.get_mut(n).unwrap().1.remove(id);
        }
        Op::Create(n) => {
            t.insert(n.clone(), (false, Rows::new()));
        }
        Op::Index(n) => t.get_mut(n).unwrap().0 = true,
        Op::Rename(from, to) => {
            let x = t.remove(from).unwrap();
            t.insert(to.clone(), x);
        }
        Op::Drop(n) => {
            t.remove(n);
        }
    }
}

#[derive(Debug)]
struct Commit {
    ops: Vec<Op>,
    /// The LSN before the commit, which is less than the commit's.
    before: Lsn,
    /// The LSN of the commit and the time it returned, if it did.
    done: Option<(Lsn, Instant)>,
}

/// What one task did.
#[derive(Debug, Default)]
struct Task {
    /// Its tables, or its part of the shared ones, after the last check.
    base: Tables,
    commits: Vec<Commit>,
}

#[derive(Default)]
struct Model {
    /// The number in the name of the next table. A name is used once.
    next_table: u32,
    tasks: Vec<Task>,
    /// The log of the engine that did the work.
    log: Option<Arc<Log>>,
    /// When the power or the log failed during the work.
    failed_at: Option<Instant>,
    n_commits: usize,
    /// To fill the log faster.
    large_values: bool,
    /// How often the power failed at the [`Moment`] of the run.
    n_moments: usize,
    /// How often the buffer pool was made smaller, and how often the power
    /// failed in the middle of that.
    n_shrinks: usize,
    n_cut_shrinks: usize,
    /// The buffer pool is being made smaller.
    shrinking: bool,
}

type Shared = Arc<Mutex<Model>>;

/// What was read back: like [`Tables`], with the contents hashed.
pub(super) type Found = BTreeMap<String, (bool, BTreeMap<u32, u64>)>;

pub(super) fn hash_row(v: &[u8], b: Option<&[u8]>) -> u64 {
    let mut h = Hash(b.is_some() as u64);
    h.add_bytes(v);
    h.add_bytes(b.unwrap_or_default());
    h.0
}

pub(super) fn as_found(t: &Tables) -> Found {
    t.iter()
        .map(|(name, (indexed, rows))| {
            let hashes = rows.iter().map(|(id, r)| {
                (*id, hash_row(&v_of(r.0), b_of(r.1).as_deref()))
            });
            (name.clone(), (*indexed, hashes.collect()))
        })
        .collect()
}

impl Model {
    /// Checks `found`, read after a restart, against the commits since the
    /// last check, and starts a new list of them.
    fn check(&mut self, mut found: Found, mode: u64) {
        // Each task's part of what was found.
        let mut parts: Vec<Found> = vec![Found::new(); DDL_TASK];
        for (name, _) in SHARED {
            let (indexed, rows) = found.remove(name).expect("shared table");
            for (k, part) in parts.iter_mut().enumerate() {
                let mine = rows
                    .iter()
                    .filter(|(id, _)| *id % DML_TASKS == k as u32)
                    .map(|(id, r)| (*id, *r));
                part.insert(name.into(), (indexed, mine.collect()));
            }
        }
        parts.push(found);

        // For each task, the fewest and the most commits that explain it.
        let mut survived = Vec::new();
        for (k, (task, part)) in self.tasks.iter_mut().zip(&parts).enumerate()
        {
            let mut state = task.base.clone();
            let mut fits: Option<(usize, usize, Tables)> = None;
            for n in 0..=task.commits.len() {
                if n > 0 {
                    for op in &task.commits[n - 1].ops {
                        apply(&mut state, op);
                    }
                }
                if as_found(&state) == *part {
                    let first = fits.as_ref().map_or(n, |f| f.0);
                    fits = Some((first, n, state.clone()));
                }
            }
            let Some((min, max, state)) = fits else {
                panic!(
                    "task {k}: no prefix of its {} commits explains the \
                     contents: {}",
                    task.commits.len(),
                    difference(&as_found(&state), part)
                );
            };
            task.base = state;
            survived.push((min, max));
        }

        // The log is a prefix too: what must be in it?
        let flushed = self.log.as_ref().map_or(0, |l| l.flushed_to_disk_lsn());
        let newest = self
            .tasks
            .iter()
            .zip(&survived)
            .filter(|(_, (min, _))| *min > 0)
            .map(|(t, (min, _))| t.commits[min - 1].before)
            .max()
            .unwrap_or(0);
        for (k, (t, (_, max))) in self.tasks.iter().zip(&survived).enumerate()
        {
            for (n, c) in t.commits.iter().enumerate().skip(*max) {
                let Some((lsn, at)) = c.done else { continue };
                let what = format!(
                    "task {k}: commit {n} of {} at LSN {lsn} is lost",
                    t.commits.len()
                );
                assert!(mode != 1, "{what}, but it had returned");
                assert!(lsn > flushed, "{what}, but {flushed} was flushed");
                assert!(lsn > newest, "{what}, but not one after {newest}");
                let age = self.failed_at.map_or(Duration::MAX, |now| now - at);
                assert!(age <= MAX_LOSS, "{what}, {age:?} after it returned");
            }
        }
        for t in &mut self.tasks {
            t.commits.clear();
        }
        self.failed_at = None;
    }
}

pub(super) fn difference(want: &Found, got: &Found) -> String {
    let names: BTreeSet<_> = want.keys().chain(got.keys()).collect();
    for n in names {
        let (Some(w), Some(g)) = (want.get(n), got.get(n)) else {
            return format!(
                "after all of them {n} exists: {}, but found: {}",
                want.contains_key(n),
                got.contains_key(n)
            );
        };
        if w != g {
            let ids: BTreeSet<_> = w.1.keys().chain(g.1.keys()).collect();
            let ids: Vec<_> =
                ids.into_iter().filter(|i| w.1.get(i) != g.1.get(i)).collect();
            return format!(
                "{n} differs from the state after all of them in the rows \
                 {ids:?} (index {} and {})",
                w.0, g.0
            );
        }
    }
    "nothing differs".into()
}

// ---------------------------------------------------------------------
// Operations through the API.

fn config(mode: u64, flush_method: &str, log_file_size: u64) -> Config {
    let mut c = Config::new();
    let home = format!("{HOME}/");
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_text("flush_method", flush_method).unwrap();
    c.set_int("log_file_size", log_file_size).unwrap();
    c.set_int("buffer_pool_size", 5 << 20).unwrap();
    c.set_int("lock_wait_timeout", 2).unwrap();
    c.set_int("flush_log_at_trx_commit", mode).unwrap();
    c.set_bool_on("file_per_table").unwrap();
    c
}

/// `v`: a random secondary key and a filler.
pub(super) fn v_of(seed: u64) -> Vec<u8> {
    let mut r = Rng::new(seed);
    let k = r.below(100_000_000);
    let mut v = format!("{k:08}").into_bytes();
    v.resize(8 + r.below(240) as usize, b'a' + (k % 26) as u8);
    v
}

/// `b`: NULL, a short value, or (one seed in 6) one of several pages.
pub(super) fn b_of(seed: u64) -> Option<Vec<u8>> {
    if seed == 0 {
        return None;
    }
    let mut r = Rng::new(seed);
    let len =
        if seed % 6 == 0 { 9_000 + r.below(30_000) } else { r.below(300) };
    let s = r.next() as usize;
    Some((0..len as usize).map(|i| s.wrapping_add(i * 31) as u8).collect())
}

/// With `large`, half of the values in `b` have several pages.
fn new_row(rng: &mut Rng, large: bool) -> Row {
    let row = (rng.next(), if rng.below(4) == 0 { 0 } else { rng.next() });
    if large && row.1 % 2 == 0 { (row.0, row.1 / 6 * 6) } else { row }
}

pub(super) async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

pub(super) async fn create_table(
    trx: &Trx,
    name: &str,
    fmt: TblFmt,
) -> Result<(), Error> {
    let mut s = TableSchema::new(name, fmt, 0)?;
    let attr = ColAttr::NOT_NULL | ColAttr::UNSIGNED;
    s.add_col("id", ColType::Int, attr, 0, 4)?;
    s.add_varchar_col("v", 400)?;
    s.add_blob_col("b")?;
    {
        let mut pk = s.add_index("PRIMARY")?;
        pk.add_col("id", 0)?;
        pk.set_clustered();
    }
    s.add_index("by_v")?.add_col("v", 0)?;
    trx.table_create(&s).await.map(drop)
}

pub(super) fn fill(t: &mut Tuple, id: u32, r: Row) -> Result<(), Error> {
    t.write_u32(0, id)?;
    t.col_set_value(1, Some(&v_of(r.0)))?;
    t.col_set_value(2, b_of(r.1).as_deref())
}

/// Positions `c` (X-locking) on row `id`, which must exist.
async fn seek(c: &mut Cursor<'_>, id: u32) -> Result<(), Error> {
    c.set_lock_mode(LckMode::X).await?;
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, id)?;
    let r = c.moveto(&k, SrchMode::Ge).await.into_result()?;
    assert_eq!(r, 0, "row {id} not found");
    Ok(())
}

/// Runs a [`Op::Put`] or [`Op::Del`]; `exists` tells an update from an
/// insert.
pub(super) async fn dml(
    e: &Engine,
    trx: &Trx,
    op: &Op,
    exists: bool,
) -> Result<(), Error> {
    dml_by(e, trx, op, exists, false).await
}

/// [`dml`], and with `steps` in the ordinary way, so that a test can stop it
/// between two mini-transactions.
pub(super) async fn dml_by(
    e: &Engine,
    trx: &Trx,
    op: &Op,
    exists: bool,
    steps: bool,
) -> Result<(), Error> {
    let (Op::Put(table, id, _) | Op::Del(table, id)) = op else {
        unreachable!("{op:?}")
    };
    let mut c = e.open_table(table, Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    if exists {
        seek(&mut c, *id).await?;
    }
    let Op::Put(_, _, row) = op else {
        return match steps {
            true => c.delete_row_waiting().await,
            false => c.delete_row().await,
        };
    };
    let mut new = c.clust_read_tuple_create();
    fill(&mut new, *id, *row)?;
    if !exists {
        return match steps {
            true => c.insert_row_waiting(&new).await,
            false => c.insert_row(&new).await,
        };
    }
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    match steps {
        true => c.update_row_waiting(&old, &new).await,
        false => c.update_row(&old, &new).await,
    }
}

/// The rows of `table` read through `index` (`None`: the clustered one).
pub(super) async fn scan(
    e: &Engine,
    trx: &Trx,
    table: &str,
    index: Option<&str>,
) -> BTreeMap<u32, u64> {
    let mut rows = BTreeMap::new();
    let cur = e.open_table(table, Some(trx)).await.unwrap();
    let name = index.unwrap_or(cur.index_name());
    let mut c = cur.open_index_using_name(name).await.unwrap();
    if index.is_some() {
        c.set_cluster_access();
    }
    let mut t = cur.clust_read_tuple_create();
    let mut last = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut t).await.unwrap();
        let id = t.read_u32(0).unwrap().unwrap();
        let v = t.col_get_value(1).unwrap().unwrap();
        let key = match index {
            Some(_) => v[..8].to_vec(),
            None => id.to_be_bytes().to_vec(),
        };
        assert!(last <= key, "{table} {index:?}: not in key order");
        last = key;
        let row = hash_row(v, t.col_get_value(2).unwrap());
        assert!(rows.insert(id, row).is_none(), "{table} {index:?}: {id}");
        t.clear();
        r = c.next().await;
    }
    let err = r.unwrap_err().code();
    assert!(
        matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound),
        "{table} {index:?}: {err:?}"
    );
    rows
}

/// Reads every table through every index. With `validate` (when nothing
/// else runs) also checks the trees and tablespaces.
pub(super) async fn read_all(e: &Engine, validate: bool) -> Found {
    // The shared ones at once, while transactions that recovery found open
    // are still rolled back.
    let mut found = Found::new();
    let shared = SHARED.map(|(name, _)| name.to_owned());
    read_tables(e, shared.into(), validate, &mut found).await;

    // The names of the others are only right after the rollback, as with
    // 1.0.6: the dictionary has no versions.
    e.srv().unwrap().wait_for_recovered_rollback().await.unwrap();
    let mut names = Vec::new();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.schema_tables_iterate(&mut |n| {
        if n.starts_with("db/d") {
            names.push(n.to_owned());
        }
        std::ops::ControlFlow::Continue(())
    })
    .await
    .unwrap();
    trx.commit().await.unwrap();
    read_tables(e, names, validate, &mut found).await;
    found
}

pub(super) async fn read_tables(
    e: &Engine,
    names: Vec<String>,
    validate: bool,
    found: &mut Found,
) {
    let srv = e.srv().unwrap();
    let trx = begin(e).await;
    for table in names {
        let rows = scan(e, &trx, &table, None).await;
        let id = e.table_get_id(&table).await.unwrap();
        let rt = srv.adapters.row_env().table(id.0).unwrap();
        let mut indexed = false;
        for index in &rt.indexes {
            if validate {
                let mut io = srv.io.mtr().await.unwrap();
                crate::btr::btr0btr::btr_validate_index(&mut io, &index.def)
                    .await
                    .unwrap_or_else(|m| panic!("{table}: {m}"));
            }
            if !index.dict.is_clust() {
                let name = index.dict.name.to_string();
                indexed |= name == "by_v10";
                let sec = scan(e, &trx, &table, Some(&name)).await;
                assert!(sec == rows, "{table}.{name} differs from the rows");
            }
        }
        if validate {
            let mut m = srv.io.mtr().await.unwrap();
            waiting(&mut m, |io| {
                crate::fsp::fsp0fsp::fsp_validate(io, rt.dict.space)
            })
            .await
            .unwrap_or_else(|m| panic!("{table}: fsp_validate: {m:?}"));
            m.commit().await.unwrap();
        }
        found.insert(table, (indexed, rows));
    }
    trx.commit().await.unwrap();
}

// ---------------------------------------------------------------------
// The work.

/// Commits `trx`, which did `ops`, and tells the model.
async fn commit(
    e: &Engine,
    m: &Shared,
    k: usize,
    trx: Trx,
    ops: Vec<Op>,
) -> Result<(), Error> {
    let before = e.current_lsn().unwrap();
    let c = Commit { ops, before, done: None };
    m.lock().tasks[k].commits.push(c);
    let lsn = trx.commit_with_lsn().await?.unwrap_or(before);
    let mut m = m.lock();
    m.n_commits += 1;
    let t = &mut m.tasks[k];
    t.commits.last_mut().unwrap().done = Some((lsn, Instant::now()));
    Ok(())
}

/// Transactions of task `k` on its rows of the shared tables.
async fn dml_task(
    e: Engine,
    m: Shared,
    k: u32,
    mut rng: Rng,
    n_trx: u64,
) -> Result<(), Error> {
    let large = m.lock().large_values;
    let mut tables = m.lock().tasks[k as usize].base.clone();
    for _ in 0..n_trx {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
        let mut after = tables.clone();
        let mut ops = Vec::new();
        let mut conflict = false;
        for _ in 0..1 + rng.below(6) {
            let table = SHARED[usize::from(rng.below(4) == 0)].0.to_owned();
            let mine = &after[&table].1;
            let pick = (!mine.is_empty()).then(|| {
                let n = rng.below(mine.len() as u64) as usize;
                mine.iter().nth(n).map(|(id, r)| (*id, *r)).unwrap()
            });
            let (op, exists) = match (rng.below(10), pick) {
                (0..=4, _) | (_, None) => {
                    let id = rng.below(100_000) as u32 * DML_TASKS + k;
                    (
                        Op::Put(table, id, new_row(&mut rng, large)),
                        mine.contains_key(&id),
                    )
                }
                (5..=7, Some((id, old))) => {
                    let new = new_row(&mut rng, large);
                    // One column or both.
                    let row = [(new.0, old.1), (old.0, new.1), new]
                        [rng.below(3) as usize];
                    (Op::Put(table, id, row), true)
                }
                (_, Some((id, _))) => (Op::Del(table, id), true),
            };
            match dml(&e, &trx, &op, exists).await {
                Ok(()) => {
                    apply(&mut after, &op);
                    ops.push(op);
                }
                Err(err) => match err.code() {
                    DbErr::Deadlock | DbErr::LockWaitTimeout => {
                        conflict = true;
                        break;
                    }
                    _ => {
                        trx.rollback().await?;
                        return Err(err);
                    }
                },
            }
        }
        if conflict || rng.below(5) == 0 {
            trx.rollback().await?;
        } else {
            commit(&e, &m, k as usize, trx, ops).await?;
            tables = after;
        }
        if rng.below(4) == 0 {
            tokio::time::sleep(Duration::from_millis(rng.below(50))).await;
        }
    }
    Ok(())
}

/// Reads the shared tables again and again in views that stay open for a
/// while. A view sees the same rows each time, through every index, whatever
/// is committed and purged in the meantime.
async fn reader_task(e: Engine, mut rng: Rng, n_trx: u64) {
    for _ in 0..n_trx {
        let trx = begin(&e).await;
        let mut seen = Vec::new();
        for (table, _) in SHARED {
            seen.push(scan(&e, &trx, table, None).await);
        }
        for _ in 0..1 + rng.below(3) {
            tokio::time::sleep(Duration::from_millis(rng.below(1000))).await;
            for ((table, _), seen) in SHARED.iter().zip(&seen) {
                let index = [None, Some("by_v")][rng.below(2) as usize];
                let now = scan(&e, &trx, table, index).await;
                assert!(now == *seen, "{table} has changed in an old view");
            }
        }
        trx.commit().await.unwrap();
    }
}

/// Creates, fills, indexes, renames and drops tables of its own.
async fn ddl_task(
    e: Engine,
    m: Shared,
    mut rng: Rng,
    n_trx: u64,
) -> Result<(), Error> {
    let mut tables = m.lock().tasks[DDL_TASK].base.clone();
    for _ in 0..n_trx {
        tokio::time::sleep(Duration::from_millis(rng.below(200))).await;
        let new = {
            let mut m = m.lock();
            m.next_table += 1;
            format!("db/d{}", m.next_table)
        };
        let pick = (!tables.is_empty()).then(|| {
            let n = rng.below(tables.len() as u64) as usize;
            tables.keys().nth(n).unwrap().clone()
        });
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
        let mut ops = Vec::new();
        let kind = rng.below(8);
        match (kind, pick) {
            (0..=2, _) | (_, None) => {
                let per_table = CfgValue::Bool(rng.below(3) > 0);
                e.cfg_set("file_per_table", per_table).unwrap();
                trx.schema_lock_exclusive().await?;
                let fmt = SHARED[rng.below(2) as usize].1;
                create_table(&trx, &new, fmt).await?;
                ops.push(Op::Create(new));
            }
            (3..=4, Some(name)) => {
                let next = tables[&name].1.len() as u32;
                for id in next..next + 5 + rng.below(20) as u32 {
                    let op =
                        Op::Put(name.clone(), id, new_row(&mut rng, false));
                    dml(&e, &trx, &op, false).await?;
                    ops.push(op);
                }
            }
            (5, Some(name)) if !tables[&name].0 => {
                trx.schema_lock_exclusive().await?;
                let mut i = trx.index_schema_create("by_v10", &name).await?;
                i.add_col("v", 10).unwrap();
                trx.index_create(&i).await?;
                ops.push(Op::Index(name));
            }
            (6, Some(name)) => {
                trx.schema_lock_exclusive().await?;
                trx.table_rename(&name, &new).await?;
                ops.push(Op::Rename(name, new));
            }
            (_, Some(name)) => {
                trx.schema_lock_exclusive().await?;
                trx.table_drop(&name).await?;
                ops.push(Op::Drop(name));
            }
        }
        for op in &ops {
            apply(&mut tables, op);
        }
        commit(&e, &m, DDL_TASK, trx, ops).await?;
    }
    Ok(())
}

/// Changes the size of the buffer pool again and again, until the shutdown.
/// Some of the calls are dropped. The engine accepts no size into which the
/// tables don't fit, so half of the calls go to the pool itself.
async fn resize_task(e: Engine, m: Shared, mut rng: Rng) {
    let page = UNIV_PAGE_SIZE as u64;
    let limits = e.buffer_pool_limits().unwrap();
    let (min, max) = (limits.start() / page, limits.end() / page);
    assert!(min < max, "from {min} to {max} pages");
    let srv = e.srv().unwrap().clone();
    let size = || srv.stack.pool.stats().pages_total as u64;
    loop {
        tokio::time::sleep(Duration::from_millis(rng.below(10))).await;
        let before = size();
        let few = rng.below(2) == 0;
        let n = if few {
            MIN_PAGES as u64 + rng.below(32)
        } else {
            min + rng.below(max - min + 1)
        };
        m.lock().shrinking = n < before;
        let resize = async {
            if few {
                srv.stack.pool.resize_to_few(n as usize).await?;
                srv.ibuf.pool_resized(n as usize);
                return Ok(());
            }
            let r = e.resize_buffer_pool(n * page).await;
            r.map_err(|e| e.resize_error().expect("a reason").clone())
        };
        let wait = [1, 5, 60_000][rng.below(3) as usize];
        let wait = Duration::from_millis(wait);
        let r = tokio::time::timeout(wait, resize).await;
        m.lock().shrinking = false;
        match r {
            Ok(Ok(())) => {
                assert_eq!(size(), n);
                m.lock().n_shrinks += usize::from(n < before);
            }
            Ok(Err(ResizeError::ShuttingDown)) => return,
            Ok(Err(ResizeError::Busy { .. })) | Err(_) => {
                assert_eq!(size(), before);
            }
            Ok(Err(e)) => panic!("{before} to {n} pages: {e:?}"),
        }
    }
}

/// The settings of a run.
#[derive(Clone)]
pub(super) struct Setup {
    pub(super) mode: u64,
    flush_method: &'static str,
    /// The disk fails now and then.
    errors: bool,
    pub(super) disk: Disk,
    readers: bool,
    /// Shut down before the work of each round, not only of some.
    shutdown: bool,
    /// [`Options::resizes`].
    resizes: bool,
    /// [`Options::own_threads`].
    own_threads: bool,
    /// With a doublewrite buffer.
    doublewrite: bool,
    special: Special,
}

/// What is special about the engine of a [`Machine`].
#[derive(Clone, Copy, Default)]
pub(super) struct Special {
    /// [`Options::small_log`].
    pub(super) small_log: bool,
    /// The system tablespace has two files.
    pub(super) two_files: bool,
    /// The format of the pages of new indexes, and how they are split.
    /// Otherwise the environment decides.
    pub(super) pages: Option<(PageFormat, PageSplit)>,
    /// The setting `open_files`.
    pub(super) open_files: Option<u64>,
    /// The setting `read_ahead`. Otherwise the environment decides.
    pub(super) read_ahead: Option<ReadAhead>,
    /// It has no log.
    pub(super) no_log: bool,
    /// Otherwise the environment decides.
    pub(super) pool: Option<PoolImpl>,
}

impl Setup {
    fn log_file_size(&self) -> u64 {
        if self.special.small_log { LOG_FILE_SIZE / 2 } else { LOG_FILE_SIZE }
    }

    pub(super) async fn start(&self) -> Engine {
        self.try_start().await.unwrap_or_else(|e| panic!("startup: {e:?}"))
    }

    async fn try_start(&self) -> Result<Engine, Error> {
        let mut c = config(self.mode, self.flush_method, self.log_file_size());
        if !self.doublewrite {
            c.set_bool_off("doublewrite").unwrap();
        }
        if self.resizes {
            c.set_int("buffer_pool_size_max", 10 << 20).unwrap();
        }
        if self.special.two_files {
            let files = "ibdata1:10M;ibdata2:1M:autoextend";
            c.set_text("data_file_path", files).unwrap();
        }
        if let Some(n) = self.special.open_files {
            c.set_int("open_files", n).unwrap();
        }
        let Special { pages, read_ahead, no_log, .. } = self.special;
        if pages.is_some() || read_ahead.is_some() || no_log {
            // The environment is the same for all tests of the process.
            settings_from_env(&mut c).unwrap();
            let mut s = srv_startup(&c, 1).unwrap();
            s.cfg.pool_impl = pool_from_env();
            s.cfg.redo_log = !no_log;
            s.cfg.read_ahead = read_ahead.unwrap_or(s.cfg.read_ahead);
            if let Some((format, split)) = pages {
                s.cfg.page_format = format;
                s.cfg.page_split = split;
            }
            let srv = Srv::startup_with_backend(s, self.disk.backend())
                .await
                .unwrap_or_else(|e| panic!("startup: {e:?}"));
            c.mark_started();
            let config = Mutex::new(c).into();
            let inner = EngineInner { config, srv: Some(srv) };
            return Ok(Engine { inner: Arc::new(inner) });
        }
        let pool =
            self.resizes.then_some(PoolImpl::VmCache).or(self.special.pool);
        start_engine(c, pool, &self.disk).await
    }

    /// Creates the database and the shared tables.
    async fn create_database(self) {
        let e = self.start().await;
        e.database_create("db").await.unwrap();
        let trx = begin(&e).await;
        trx.schema_lock_exclusive().await.unwrap();
        for (name, fmt) in SHARED {
            create_table(&trx, name, fmt).await.unwrap();
        }
        trx.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }

    /// One start of the engine, until the power fails, or (`last`) until
    /// its work is done.
    async fn round(self, m: Shared, mut rng: Rng, last: bool) {
        let mode = self.mode;
        let errors = self.errors && !last;
        if errors && rng.below(4) == 0 {
            // In the start. What such an engine has is looked at by the
            // next one.
            self.disk.fail_at_random();
            let _engine = self.try_start().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.disk.cut_power();
            std::future::pending::<()>().await;
        }
        let mut e = self.start().await;
        // At once, while recovered transactions may be rolled back.
        let found = read_all(&e, false).await;
        m.lock().check(found, mode);
        if last || rng.below(3) == 0 || self.shutdown {
            e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();
            e = self.start().await;
            let found = read_all(&e, true).await;
            m.lock().check(found, mode);
        }

        if errors {
            self.disk.fail_at_random();
        }
        m.lock().log = Some(e.srv().unwrap().log.clone());
        let n_trx = if last { 30 } else { u64::MAX };
        let mut tasks = Vec::new();
        for k in 0..DML_TASKS {
            let rng = Rng::new(rng.next());
            let work = dml_task(e.clone(), m.clone(), k, rng, n_trx);
            tasks.push(tokio::spawn(on_own_thread(self.own_threads, work)));
        }
        let ddl_rng = Rng::new(rng.next());
        let work = ddl_task(e.clone(), m.clone(), ddl_rng, n_trx);
        tasks.push(tokio::spawn(on_own_thread(self.own_threads, work)));
        if self.readers {
            for _ in 0..READERS {
                let rng = Rng::new(rng.next());
                let n_trx = if last { 3 } else { u64::MAX };
                let read = reader_task(e.clone(), rng, n_trx);
                tasks.push(tokio::spawn(async move {
                    read.await;
                    Ok(())
                }));
            }
        }
        let disk = self.disk.clone();
        let resizes = self.resizes.then(|| {
            let rng = Rng::new(rng.next());
            tokio::spawn(resize_task(e.clone(), m.clone(), rng))
        });
        let srv = e.srv().unwrap().clone();
        let checkpoints = tokio::spawn(async move {
            if !self.special.small_log {
                make_checkpoints(srv, rng, errors).await;
            }
        });
        for t in tasks {
            // Without I/O errors they only end in the last round.
            let r = t.await.unwrap();
            assert!(disk.n_errors() > 0 || r.is_ok(), "{r:?}");
        }
        checkpoints.abort();
        let _ = checkpoints.await;
        let r = e.shutdown(ShutdownMode::Normal).await;
        if errors {
            self.disk.cut_power();
            std::future::pending::<()>().await;
        }
        r.unwrap();
        if let Some(t) = resizes {
            t.await.unwrap();
        }
        let e = self.start().await;
        let found = read_all(&e, true).await;
        // Nothing may be missing after a shutdown.
        m.lock().check(found, 1);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// Writes checkpoints at random times. With `errors` they can fail.
pub(super) async fn make_checkpoints(
    srv: Arc<Srv>,
    mut rng: Rng,
    errors: bool,
) {
    // Some bugs need a long log after the checkpoint.
    let max_ms = if rng.below(4) == 0 { 2000 } else { 500 };
    loop {
        let ms = 100 + rng.below(max_ms);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let pool = &srv.stack.pool;
        let r = srv.log.make_checkpoint_at(pool, None, true).await;
        assert!(errors || r.is_ok(), "{r:?}");
    }
}

// ---------------------------------------------------------------------
// Runs.

/// Lets the machine run `work` until that is done or the power fails, and
/// then turns it off. If `kill`, only the process ends. Returns when the power
/// failed, or before that the log: from then on nothing becomes durable.
fn live(
    disk: &Disk,
    events: &Recorder,
    work: impl Future<Output = ()>,
    kill: bool,
) -> Option<Instant> {
    let failed_at = disk
        .live(async {
            events.new_life();
            work.await
        })
        .err()
        .map(|now| disk.log_failed_at().unwrap_or(now));
    events.end_life();
    if kill {
        disk.kill();
    } else {
        disk.power_off();
    }
    failed_at
}

/// [`live`] for the tests with a [`Machine`]: many of them run in one process,
/// so it frees the memory. (A run of a seed doesn't: the files that are closed
/// there would change what the seed does.)
fn live_and_free(
    disk: &Disk,
    events: &Recorder,
    work: impl Future<Output = ()>,
    kill: bool,
) {
    let work = async {
        events.new_life();
        work.await
    };
    let off = || {
        events.end_life();
        if kill {
            disk.kill();
        } else {
            disk.power_off();
        }
    };
    let _ = disk.live_and_free(work, off);
}

/// Does `work`, but cuts the power when the moment has `come`.
async fn until(come: impl Future, work: impl Future<Output = ()>, disk: Disk) {
    tokio::select! {
        biased;
        _stopped = come => {
            disk.cut_power();
            std::future::pending().await
        }
        _ = work => {}
    }
}

/// What happens at the next `probe!(step)`, as `rng` decides: usually nothing,
/// often other tasks run or some time passes, and one time in `cut` the power
/// fails.
///
/// Before that the log is flushed, as it is every second. So the disk has the
/// steps so far, but not the rest of the statement.
fn between_steps(
    disk: &Disk,
    rng: &mut Rng,
    cut: Option<u64>,
) -> Option<BoxFuture<'static, ()>> {
    if let Some(n) = cut
        && rng.below(n) == 0
    {
        let disk = disk.clone();
        return Some(Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            disk.cut_power();
            std::future::pending().await
        }));
    }
    match rng.below(8) {
        0..=3 => None,
        4..=6 => {
            let n = 1 + rng.below(20);
            Some(Box::pin(async move {
                for _ in 0..n {
                    tokio::task::yield_now().await;
                }
            }))
        }
        _ => {
            let time = Duration::from_millis(rng.below(20));
            Some(Box::pin(tokio::time::sleep(time)))
        }
    }
}

/// The moment for the power failures of `seed`, with [`Options::at_moment`].
fn moment_of(seed: u64) -> Moment {
    MOMENTS[seed as usize % MOMENTS.len()]
}

/// Runs `seed` on this thread, which must be new. Panics if a check fails.
fn simulate(seed: u64, opts: Options) -> String {
    seed_thread(seed);
    let mut rng = Rng::new(seed);
    let mode = [1, 1, 1, 0, 2][rng.below(5) as usize];
    let flush_method = ["fsync", "fsync", "O_DSYNC"][rng.below(3) as usize];
    let disk = Disk::new(seed, Path::new(HOME), opts);
    let events = Recorder::default();
    let _listening = events.listen();
    test0rules::plant(opts.plant);
    // So steps stop although nearly all pages are in the pool.
    let _missing = opts.steps.then(|| test0missing::at_random(seed, 20));
    if opts.trace {
        events.print();
    }
    let model = Shared::default();
    model.lock().large_values = opts.small_log;
    model.lock().tasks.resize_with(DDL_TASK + 1, Task::default);
    for t in &mut model.lock().tasks[..DDL_TASK] {
        for (name, _) in SHARED {
            t.base.insert(name.into(), (false, Rows::new()));
        }
    }
    let ddl = test0sim_ddl::Shared::default();
    let moment = moment_of(seed);
    // The first round creates the database, without a power failure: as with
    // 1.0.6, half a database does not start.
    for round in 0..=ROUNDS + 1 {
        let last = round > ROUNDS;
        // Short lives often end in recovery.
        let max = 1 << (3 + rng.below(10));
        // The log is only full in long ones.
        let max = if opts.small_log { 1 << 12 } else { max };
        if round > 0 && !last {
            disk.fail_after(1 + rng.below(max));
        }
        // Only then, or all other runs would become different ones.
        let pages = opts.mixed.then(|| {
            use {PageFormat::*, PageSplit::*};
            let format = [Plain, Prefix, Truncated][rng.below(3) as usize];
            (format, [Old, New][rng.below(2) as usize])
        });
        let setup = Setup {
            mode,
            flush_method,
            disk: disk.clone(),
            readers: opts.readers,
            shutdown: opts.at_moment && moment.is_in_shutdown(),
            special: Special {
                small_log: opts.small_log,
                pages,
                ..Default::default()
            },
            resizes: opts.resizes,
            own_threads: opts.own_threads,
            doublewrite: true,
            errors: opts.errors.is_some(),
        };
        let work_rng = Rng::new(rng.next());
        let work: Pin<Box<dyn Future<Output = ()>>> = if round == 0 {
            Box::pin(setup.create_database())
        } else if opts.ddl {
            Box::pin(test0sim_ddl::round(setup, ddl.clone(), work_rng, last))
        } else {
            Box::pin(setup.round(model.clone(), work_rng, last))
        };
        let work = if opts.at_moment && round > 0 && !last {
            disk.fail_after(MOMENT_STEPS * (2 - round % 2));
            let rng = Rng::new(rng.next());
            let (events, model) = (events.clone(), model.clone());
            let now =
                if round % 2 == 1 { moment.prepared_by() } else { moment };
            let come = async move {
                let stopped = now.comes(events, rng, LOG_FILE_SIZE).await;
                model.lock().n_moments += usize::from(now == moment);
                stopped
            };
            Box::pin(until(come, work, disk.clone()))
        } else {
            work
        };
        if opts.steps && round > 0 {
            let mut rng = Rng::new(rng.next());
            let cut = (!last).then(|| 1 << (3 + rng.below(8)));
            let disk = disk.clone();
            events.between_steps(move || between_steps(&disk, &mut rng, cut));
        }
        let kill = if opts.at_moment {
            round % 2 == 1 && !last && moment.is_after_kill()
        } else {
            round > 0 && !last && rng.below(4) == 0
        };
        if let Some(now) = live(&disk, &events, work, kill) {
            // (Unless it was in the check after an earlier one.)
            model.lock().failed_at.get_or_insert(now);
        }
        {
            let mut m = model.lock();
            m.n_cut_shrinks += usize::from(m.shrinking);
            m.shrinking = false;
        }
        if !opts.only_contents {
            test0rules::check(&events.trace());
        }
    }
    let at_moment = if opts.at_moment {
        format!("; {} cuts at {moment:?}", model.lock().n_moments)
    } else {
        String::new()
    };
    let resizes = if opts.resizes {
        let m = model.lock();
        format!("; {} shrinks, {} cut", m.n_shrinks, m.n_cut_shrinks)
    } else {
        String::new()
    };
    let ddl = if opts.ddl { ddl.lock().report() } else { String::new() };
    format!(
        "seed {seed}: hash {:016x}, {} steps, {} commits, \
         flush_log_at_trx_commit={mode}, {flush_method}; {}{at_moment}{resizes}{ddl}",
        disk.hash(),
        disk.steps(),
        model.lock().n_commits,
        test0cases::report(&events.trace())
    )
}

/// A machine for tests that say themselves when the power fails, with a
/// database that has the shared tables.
#[derive(Clone)]
pub(super) struct Machine {
    pub(super) disk: Disk,
    /// What happened on it so far.
    pub(super) events: Recorder,
    pub(super) special: Special,
    pub(super) flush_method: &'static str,
    /// With a doublewrite buffer.
    pub(super) doublewrite: bool,
}

impl Machine {
    /// Calls `test` with a new machine, on a thread of its own.
    pub(super) fn run(test: impl FnOnce(Machine) + Send) {
        Self::run_with(None, Special::default(), test);
    }

    /// The same with a log of half the size.
    pub(super) fn run_with_small_log(test: impl FnOnce(Machine) + Send) {
        let special = Special { small_log: true, ..Default::default() };
        Self::run_with(None, special, test);
    }

    /// The same with a system tablespace of two files.
    pub(super) fn run_with_two_files(test: impl FnOnce(Machine) + Send) {
        let special = Special { two_files: true, ..Default::default() };
        Self::run_with(None, special, test);
    }

    /// The same with a machine that has these `files`.
    pub(super) fn run_on(
        files: Option<&Files>,
        test: impl FnOnce(Machine) + Send,
    ) {
        Self::run_with(files, Special::default(), test);
    }

    /// The same with a machine whose disk can fail.
    pub(super) fn run_with_errors(test: impl FnOnce(Machine) + Send) {
        let errors = Some(Errors::All);
        let opts = Options { errors, ..Options::default() };
        Self::run_with_disk(None, opts, Special::default(), test);
    }

    /// The same, and files take their space only when something is written.
    pub(super) fn run_on_sparse_files(test: impl FnOnce(Machine) + Send) {
        let errors = Some(Errors::All);
        let opts = Options { errors, sparse: true, ..Options::default() };
        Self::run_with_disk(None, opts, Special::default(), test);
    }

    /// The same with a machine whose engine is `special`.
    pub(super) fn run_with(
        files: Option<&Files>,
        special: Special,
        test: impl FnOnce(Machine) + Send,
    ) {
        Self::run_with_disk(files, Options::default(), special, test);
    }

    fn run_with_disk(
        files: Option<&Files>,
        opts: Options,
        special: Special,
        test: impl FnOnce(Machine) + Send,
    ) {
        let test = || {
            seed_thread(1);
            let home = Path::new(HOME);
            let disk = match files {
                Some(files) => Disk::with_files(home, files, opts),
                None => {
                    let opts = Options { no_hash: true, ..opts };
                    Disk::new(1, home, opts)
                }
            };
            let events = Recorder::default();
            let m = Machine {
                disk,
                events: events.clone(),
                special,
                flush_method: "fsync",
                doublewrite: true,
            };
            let _listening = m.events.listen();
            if files.is_none() {
                live_and_free(
                    &m.disk,
                    &m.events,
                    m.setup().create_database(),
                    false,
                );
            }
            test(m);
            test0rules::calls_end_before_a_shutdown(&events.trace());
        };
        std::thread::scope(|s| {
            let thread = std::thread::Builder::new().stack_size(64 << 20);
            let r = thread.spawn_scoped(s, test).unwrap().join();
            r.unwrap_or_else(|e| std::panic::resume_unwind(e));
        });
    }

    /// Another machine without a database, on the same thread.
    pub(super) fn empty_disk(&self) -> Machine {
        let disk = Disk::new(1, Path::new(HOME), self.disk.options());
        Machine { disk, ..self.clone() }
    }

    /// The names of the files on its disk.
    pub(super) fn files(&self) -> BTreeSet<String> {
        self.disk.names_in(Path::new(HOME))
    }

    /// Deletes a file while the engine is off.
    pub(super) fn remove(&self, name: &str) {
        self.disk.remove(&Path::new(HOME).join(name));
    }

    /// From now on it starts with a second file of the system tablespace.
    pub(super) fn add_a_file(&mut self) {
        self.special.two_files = true;
    }

    /// Another machine, on the same thread, with these `files`.
    pub(super) fn with_files(&self, files: &Files) -> Machine {
        let opts = self.disk.options();
        let disk = Disk::with_files(Path::new(HOME), files, opts);
        Machine { disk, ..self.clone() }
    }

    /// Another machine, on the same thread.
    pub(super) fn new_disk(&self) -> Machine {
        let m = self.empty_disk();
        live_and_free(&m.disk, &m.events, m.setup().create_database(), false);
        m
    }

    fn setup(&self) -> Setup {
        let disk = self.disk.clone();
        Setup {
            mode: 1,
            flush_method: self.flush_method,
            disk,
            readers: false,
            shutdown: false,
            special: self.special,
            resizes: false,
            own_threads: false,
            doublewrite: self.doublewrite,
            errors: false,
        }
    }

    /// Switches the machine on, starts the engine, and does `work` until it
    /// ends or cuts the power ([`Disk::cut_power`]). Either way the engine
    /// is not shut down.
    pub(super) fn live(&self, work: impl AsyncFnOnce(Engine)) {
        self.live_until(false, async |e| work(e.unwrap()).await);
    }

    /// [`Machine::live`], but only the process ends, and the power stays on.
    pub(super) fn live_and_kill(&self, work: impl AsyncFnOnce(Engine)) {
        self.live_until(true, async |e| work(e.unwrap()).await);
    }

    /// Starts the engine, and cuts the power when that step has `come`.
    pub(super) fn cut_power_in_start(&self, come: impl Future) {
        let start = async {
            self.setup().start().await;
        };
        let work = until(come, start, self.disk.clone());
        live_and_free(&self.disk, &self.events, work, false);
    }

    /// The same, but the start can fail, and at the end only the process is
    /// killed if `kill`.
    pub(super) fn live_until(
        &self,
        kill: bool,
        work: impl AsyncFnOnce(Result<Engine, Error>),
    ) {
        let work = async { work(self.setup().try_start().await).await };
        live_and_free(&self.disk, &self.events, work, kill);
    }

    /// Starts the engine, does `work`, and shuts down.
    pub(super) fn look(self, work: impl AsyncFnOnce(Engine)) {
        let setup = self.setup();
        let work = async {
            let e = setup.start().await;
            work(e.clone()).await;
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        };
        let _ = self.disk.live_and_free(work, || ());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        test0event::{
            ChangeUndone, CheckpointDone, LogDurable, PageWritten,
            TrxCommitted,
        },
        test0machine::use_one_processor,
        test0rules::Plant,
    };

    /// The seed of a run, for [`child`].
    const RUN_ENV: &str = "TURMOIL_RUN";
    /// The run hangs on purpose: `busy`, `still` or `sleeps`.
    const HANG_ENV: &str = "TURMOIL_HANG";
    /// How many times shorter the limits of a run that hangs are.
    const FASTER_ENV: &str = "TURMOIL_HANG_FASTER";

    fn env(name: &str) -> Option<u64> {
        let v = std::env::var(name).ok()?;
        Some(v.parse().unwrap_or_else(|_| panic!("{name}={v}: not a number")))
    }

    /// `opts` as the value of `TURMOIL_OPTS`.
    fn opts_to_env(opts: Options) -> String {
        let only = if opts.only_contents { "OnlyContents" } else { "" };
        let readers = if opts.readers { "Readers" } else { "" };
        let at_moment = if opts.at_moment { "AtMoment" } else { "" };
        let small_log = if opts.small_log { "SmallLog" } else { "" };
        let resizes = if opts.resizes { "Resizes" } else { "" };
        let own = if opts.own_threads { "OwnThreads" } else { "" };
        let ddl = if opts.ddl { "Ddl" } else { "" };
        let steps = if opts.steps { "Steps" } else { "" };
        let mixed = if opts.mixed { "Mixed" } else { "" };
        format!(
            "{:?} {:?} {:?} {only} {readers} {at_moment} {small_log} \
             {resizes} {own} {ddl} {mixed} {steps}",
            opts.skip, opts.plant, opts.errors
        )
    }

    fn opts_from_env() -> Options {
        let v = std::env::var("TURMOIL_OPTS").unwrap_or_default();
        let has = |x: &str| v.contains(x);
        Options {
            skip: [Skip::Log, Skip::Data, Skip::Doublewrite, Skip::Names]
                .into_iter()
                .find(|s| has(&format!("{:?}", Some(s)))),
            plant: [
                Plant::PageBeforeLog,
                Plant::CommitBeforeSync,
                Plant::CheckpointTooFar,
                Plant::PurgeIgnoresViews,
                Plant::RecoveryWithoutCopies,
                Plant::OneOfNeighboursRestored,
                Plant::RecoveryWithoutLogSync,
                Plant::NoLogMargin,
                Plant::CheckpointNotSynced,
                Plant::RecoveryCommitsOpenTrx,
                Plant::UndoNeedsAllEntries,
                Plant::IndexTreeLeft,
                Plant::LeftIndexesForgotten,
                Plant::CreatedFileLeft,
                Plant::NewFileNameLeft,
                Plant::DefinitionNotReloaded,
                Plant::ParentNotRenamed,
                Plant::ConstraintKeepsIndex,
                Plant::ConstraintNotReloaded,
            ]
            .into_iter()
            .find(|s| has(&format!("{:?}", Some(s)))),
            errors: [Errors::NoReads, Errors::All]
                .into_iter()
                .find(|s| has(&format!("{:?}", Some(s)))),
            only_contents: has("OnlyContents"),
            readers: has("Readers"),
            at_moment: has("AtMoment"),
            small_log: has("SmallLog"),
            resizes: has("Resizes"),
            own_threads: has("OwnThreads"),
            ddl: has("Ddl"),
            steps: has("Steps"),
            format: None,
            mixed: has("Mixed"),
            trace: std::env::var_os("TURMOIL_TRACE").is_some(),
            no_hash: false,
            sparse: false,
        }
    }

    /// The processor time of this process, or only of this thread.
    fn processor_time(clock: libc::clockid_t) -> Duration {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `t` is a valid place for the result.
        assert_eq!(unsafe { libc::clock_gettime(clock, &mut t) }, 0);
        Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    }

    /// Returns only if the run doesn't come to an end, and then says why. All
    /// limits are `faster` times shorter.
    ///
    /// A slow run on a busy machine is no failure, and neither is one that was
    /// paused. So this looks at the processor time that the other threads have
    /// used, and counts its own naps instead of reading a clock.
    fn wait_for_a_hang(faster: u32) -> &'static str {
        const NAP: Duration = Duration::from_secs(1);
        /// A healthy run takes up to two minutes.
        const BUSY: Duration = Duration::from_secs(600);
        /// So many naps with less than `NOTHING` are a standstill.
        const STILL: u32 = 300;
        const NOTHING: Duration = Duration::from_millis(100);
        /// For a loop that sleeps most of the time.
        const ALL: u32 = 3600;
        // The busy loop of the test may get little of a crowded processor, and
        // must be found for its own reason.
        let busy = std::env::var(HANG_ENV).is_ok_and(|kind| kind == "busy");
        let all = if busy { u32::MAX } else { ALL };
        let (mut since, mut then) = (0, Duration::ZERO);
        for nap in 1..=all {
            std::thread::sleep(NAP / faster);
            let used = processor_time(libc::CLOCK_PROCESS_CPUTIME_ID)
                .saturating_sub(processor_time(libc::CLOCK_THREAD_CPUTIME_ID));
            if used > BUSY / faster {
                return "no end after 600 s of processor time: a busy loop?";
            }
            if used > then + NOTHING / faster {
                (since, then) = (nap, used);
            } else if nap - since >= STILL {
                return "nothing has run for 300 s: a deadlock?";
            }
        }
        "no end after an hour: a loop that sleeps?"
    }

    /// Hangs as [`HANG_ENV`] says.
    fn hang(kind: &str) {
        match kind {
            "busy" => loop {
                std::hint::spin_loop();
            },
            "still" => loop {
                std::thread::park();
            },
            "sleeps" => loop {
                std::thread::sleep(Duration::from_millis(1));
            },
            _ => panic!("{HANG_ENV}={kind}"),
        }
    }

    /// Each way to hang is found, and for the right reason.
    #[test]
    fn a_run_that_does_not_end_is_found() {
        std::thread::scope(|s| {
            for (kind, why) in [
                ("busy", "processor time"),
                ("still", "nothing has run"),
                ("sleeps", "an hour"),
            ] {
                s.spawn(move || {
                    let mut c = command(1, Options::default());
                    c.env(HANG_ENV, kind).env(FASTER_ENV, "200");
                    let out = result(c).unwrap_err();
                    assert!(reason(&out).contains(why), "{kind}: {out}");
                });
            }
        });
    }

    /// The process of one run; does nothing in a normal test run.
    #[test]
    fn child() {
        let Some(seed) = env(RUN_ENV) else { return };
        let opts = opts_from_env();
        use_one_processor();
        // A panic in any task ends the run.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            println!("\nFAILED {info}");
            hook(info);
            std::process::exit(101);
        }));
        // Time does not pass in a simulation while a task runs in circles.
        std::thread::spawn(|| {
            let why = wait_for_a_hang(env(FASTER_ENV).unwrap_or(1) as u32);
            println!("\nFAILED {why}");
            std::process::exit(101);
        });
        let run = std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                if let Ok(kind) = std::env::var(HANG_ENV) {
                    hang(&kind);
                }
                simulate(seed, opts)
            })
            .unwrap();
        println!("\nPASSED {}", run.join().unwrap());
    }

    /// Runs `seed` in a process of its own; returns its result, or its
    /// output if it failed.
    fn run(seed: u64, opts: Options) -> Result<String, String> {
        run_with_pool(seed, opts, None)
    }

    /// The same with the buffer pool called `pool`, or else with the one of
    /// this process.
    fn run_with_pool(
        seed: u64,
        opts: Options,
        pool: Option<&str>,
    ) -> Result<String, String> {
        let mut c = command(seed, opts);
        if let Some(pool) = pool {
            c.env("INNODB_POOL_IMPL", pool);
        }
        if let Some(format) = opts.format {
            let name = format!("{format:?}").to_lowercase();
            c.env("INNODB_PAGE_FORMAT", name);
            // Both ways to split, or the one that is asked for.
            if std::env::var_os("INNODB_PAGE_SPLIT").is_none() {
                let split = if seed.is_multiple_of(2) { "old" } else { "new" };
                c.env("INNODB_PAGE_SPLIT", split);
            }
        }
        result(c)
    }

    fn command(seed: u64, opts: Options) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "tests::test0sim_engine::tests::child"]);
        c.args(["--nocapture", "--test-threads=1"]);
        c.env(RUN_ENV, seed.to_string());
        c.env("TURMOIL_OPTS", opts_to_env(opts));
        c
    }

    fn result(mut c: Command) -> Result<String, String> {
        let out = c.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        match text.lines().find_map(|l| l.strip_prefix("PASSED ")) {
            Some(l) if out.status.success() => Ok(l.to_owned()),
            _ => Err(text + &String::from_utf8_lossy(&out.stderr)),
        }
    }

    /// The line of the output of a failed run that says why.
    fn reason(out: &str) -> &str {
        let i = out.find("\nFAILED ").expect("a run that failed a check");
        out[i + 1..].split("\n\n").next().unwrap()
    }

    /// The same with the hash pool. The order of the I/O depends on the pool,
    /// and with it which seeds find a planted mistake.
    fn run_with_hash(seed: u64, opts: Options) -> Result<String, String> {
        run_with_pool(seed, opts, Some("hash"))
    }

    /// Runs seeds 1 to `n`, or `TURMOIL_SEED` alone, on several processors.
    /// Fails if one fails, or if a rare case came up in none of them.
    fn run_all(n: u64, opts: Options) {
        let one = env("TURMOIL_SEED");
        let mut passed = run_seeds(one.map_or(1..=n, |s| s..=s), opts);
        if opts.at_moment && one.is_none() {
            // Each moment must come. Some need more than one seed.
            let mut next = n + 1..;
            for _ in 0..test0moments::ENOUGH_RUNS {
                let missing = test0moments::missing(&passed);
                let seeds = next.by_ref().take(MOMENTS.len());
                let seeds: Vec<_> = seeds
                    .filter(|s| missing.contains(&moment_of(*s)))
                    .collect();
                passed.extend(run_seeds(seeds.into_iter(), opts));
            }
            test0moments::check(&passed);
        }
        test0cases::check(&passed);
        if opts.ddl && passed.len() >= 20 {
            test0sim_ddl::check_runs(&passed);
        }
        if opts.resizes {
            // Or the runs don't test what they are for.
            let some = |none| passed.iter().any(|r| !r.contains(none));
            assert!(some("; 0 shrinks"), "no shrink");
            let few = passed.len() < 40;
            assert!(few || some(" 0 cut"), "no power failure in a shrink");
        }
    }

    /// Runs `seeds`, which must all pass. Returns the line that each ends
    /// with.
    fn run_seeds(
        seeds: impl Iterator<Item = u64> + Send,
        opts: Options,
    ) -> Vec<String> {
        let next = Mutex::new(seeds);
        let failed = Mutex::new(BTreeSet::new());
        let passed = Mutex::new(Vec::new());
        let n = std::thread::available_parallelism().map_or(2, |n| n.get());
        std::thread::scope(|s| {
            for _ in 0..n.min(8) {
                s.spawn(|| {
                    loop {
                        let Some(seed) = next.lock().next() else { return };
                        match run(seed, opts) {
                            Ok(line) => {
                                println!("{line}");
                                passed.lock().push(line);
                            }
                            Err(out) => {
                                println!("seed {seed} failed:\n{out}");
                                failed.lock().insert(seed);
                            }
                        }
                    }
                });
            }
        });
        let failed = failed.into_inner();
        assert!(
            failed.is_empty(),
            "seeds {failed:?} failed; run one again with TURMOIL_SEED"
        );
        passed.into_inner()
    }

    fn n_seeds() -> u64 {
        env("TURMOIL_SEEDS").unwrap_or(DEFAULT_SEEDS)
    }

    /// The same, but between two steps of a statement other tasks run, and
    /// the power often fails there. Now and then a step doesn't find a page.
    #[test]
    fn power_failures_between_steps() {
        run_all(
            n_seeds().div_ceil(4),
            Options { steps: true, ..Options::default() },
        );
    }

    /// The same with random I/O errors, and at times a full disk.
    #[test]
    fn io_errors() {
        let errors = Some(Errors::NoReads);
        run_all(n_seeds(), Options { errors, ..Options::default() });
    }

    #[test]
    fn power_failures() {
        run_all(n_seeds(), Options::default());
    }

    /// The same with readers whose views are old, while purge removes what
    /// others have deleted.
    #[test]
    fn power_failures_with_old_views() {
        let opts = Options { readers: true, ..Options::default() };
        run_all(n_seeds().div_ceil(4), opts);
    }

    /// The same, but the power fails where it is most dangerous. Each seed
    /// has one [`Moment`] for all its failures.
    #[test]
    fn power_failures_at_moments() {
        let opts =
            Options { at_moment: true, readers: true, ..Default::default() };
        run_all(n_seeds().div_ceil(2), opts);
    }

    /// Recovery needs the doublewrite buffer for its own writes. If it does
    /// without, only a power failure in just these writes shows it. (Of 20
    /// random seeds none does.)
    #[test]
    fn a_crash_in_recovery_finds_pages_without_copies() {
        let plant = Some(Plant::RecoveryWithoutCopies);
        let opts = Options { plant, at_moment: true, ..Default::default() };
        // One seed in three of this moment finds it.
        let first = 84;
        let moment = MOMENTS[first % MOMENTS.len()];
        assert_eq!(moment, Moment::RecoveredPages);
        let seeds = (first as u64..).step_by(MOMENTS.len());
        a_rule_finds(opts, seeds, "startup: DB_CORRUPTION");
    }

    /// The power fails while neighbours are written together. Any of them can be
    /// torn then, not just the first or the last one.
    #[test]
    fn a_torn_page_behind_another_one_needs_its_copy() {
        let plant = Some(Plant::OneOfNeighboursRestored);
        let opts = Options { plant, ..Default::default() };
        a_rule_finds(opts, 1.., "DB_CORRUPTION");
    }

    /// The same with commits that begin to write the log themselves, as those
    /// of C calls do.
    #[test]
    fn power_failures_with_own_threads() {
        let opts = Options { own_threads: true, ..Options::default() };
        run_all(n_seeds().div_ceil(4), opts);
    }

    /// The same with a log that is often full: the engine has to make room
    /// before it writes over the old part.
    #[test]
    fn power_failures_with_a_small_log() {
        let opts = Options { small_log: true, ..Options::default() };
        run_all(n_seeds().div_ceil(8), opts);
    }

    /// The same while the buffer pool of the virtual memory kind grows and
    /// shrinks.
    #[test]
    fn power_failures_while_the_pool_is_resized() {
        let opts = Options { resizes: true, ..Options::default() };
        run_all(n_seeds().div_ceil(4), opts);
    }

    /// `INNODB_POOL_IMPL` is not ignored: [`start_engine`] compares it with the
    /// pool that the engine has.
    #[test]
    fn a_run_uses_the_pool_that_is_asked_for() {
        for pool in ["hash", "vmcache", "array"] {
            run_with_pool(1, Options::default(), Some(pool)).unwrap();
        }
    }

    /// Transactions with several DDL statements, in all page formats.
    #[test]
    fn power_failures_with_random_ddl() {
        // In all page formats, or in the one that is asked for.
        let asked = std::env::var_os("INNODB_PAGE_FORMAT").is_some();
        let all =
            [PageFormat::Plain, PageFormat::Prefix, PageFormat::Truncated];
        let formats = if asked { vec![None] } else { all.map(Some).to_vec() };
        for format in formats {
            let opts = Options { ddl: true, format, ..Options::default() };
            run_all(n_seeds().div_ceil(2), opts);
        }
    }

    /// A file that the start had deleted came back after a power failure, when
    /// another table had its space.
    #[test]
    fn a_file_that_the_start_deletes_stays_away() {
        let format = Some(PageFormat::Truncated);
        let opts = Options { ddl: true, format, ..Options::default() };
        if let Err(out) = run_with_hash(4275790251, opts) {
            panic!("{}", reason(&out));
        }
    }

    /// The tables of one database have different page formats.
    #[test]
    fn power_failures_with_tables_in_all_formats() {
        let opts = Options { ddl: true, mixed: true, ..Options::default() };
        run_all(n_seeds().div_ceil(4), opts);
    }

    /// The same seed gives the same operations and files; another one does
    /// not.
    #[test]
    fn a_run_is_a_function_of_its_seed() {
        let results = Mutex::new(BTreeSet::new());
        std::thread::scope(|s| {
            for seed in 1..=4 {
                let results = &results;
                s.spawn(move || {
                    let first = run(seed, Options::default()).unwrap();
                    assert_eq!(run(seed, Options::default()).unwrap(), first);
                    let hash = first.split("hash ").nth(1).unwrap();
                    let new = results.lock().insert(hash[..16].to_owned());
                    assert!(new, "{first}");
                });
            }
        });
    }

    /// Leaving out an fsync is found in the contents of the tables: a run
    /// fails, twice in the same way, and only without the fsync. `first` is
    /// the seed of such a run. After a change of the I/O order it can be a
    /// later one, which takes longer to find.
    fn finds(skip: Skip, first: u64) {
        let opts = Options {
            skip: Some(skip),
            only_contents: true,
            ..Options::default()
        };
        let (seed, out) = (first..first + 100)
            .find_map(|seed| Some((seed, run_with_hash(seed, opts).err()?)))
            .expect("not found");
        println!("{skip:?}, seed {seed}: {}", reason(&out));
        let again = run_with_hash(seed, opts).unwrap_err();
        assert_eq!(reason(&again), reason(&out));
        run_with_hash(seed, Options::default()).unwrap();
    }

    #[test]
    fn finds_a_missing_fsync_of_the_log() {
        finds(Skip::Log, 2);
    }

    #[test]
    fn finds_a_missing_fsync_of_the_data_files() {
        finds(Skip::Data, 1);
    }

    #[test]
    fn finds_a_missing_fsync_of_the_doublewrite_buffer() {
        finds(Skip::Doublewrite, 31);
    }

    #[test]
    fn finds_a_missing_fsync_of_a_directory() {
        finds(Skip::Names, 1);
    }

    /// A rule finds what `opts` breaks, and says `why`, in the first of
    /// `seeds`. After a change of the I/O order it can be a later one.
    fn a_rule_finds(
        opts: Options,
        seeds: impl Iterator<Item = u64>,
        why: &str,
    ) {
        let seeds: Vec<_> = seeds.take(300).collect();
        let find = |seed: &u64| {
            let out = run_with_hash(*seed, opts).err()?;
            reason(&out).contains(why).then_some((*seed, out))
        };
        // Which seeds find it changes with the order of the I/O, and for some
        // mistakes it is one in fifty.
        let (seed, out) = seeds
            .chunks(8)
            .find_map(|seeds| {
                std::thread::scope(|s| {
                    let runs = seeds.iter().map(|seed| s.spawn(|| find(seed)));
                    let runs: Vec<_> = runs.collect();
                    runs.into_iter().filter_map(|r| r.join().unwrap()).next()
                })
            })
            .expect("not found");
        println!("seed {seed}: {}", reason(&out));
    }

    #[test]
    fn a_rule_finds_a_page_written_before_its_log() {
        let plant = Some(Plant::PageBeforeLog);
        let why = "but the log is only synced up to";
        a_rule_finds(Options { plant, ..Default::default() }, 1.., why);
    }

    #[test]
    fn a_rule_finds_a_commit_before_its_fsync() {
        let plant = Some(Plant::CommitBeforeSync);
        let why = "has committed at LSN";
        a_rule_finds(Options { plant, ..Default::default() }, 1.., why);
    }

    #[test]
    fn a_rule_finds_a_checkpoint_past_an_unwritten_change() {
        let plant = Some(Plant::CheckpointTooFar);
        let why = "passes a change at LSN";
        a_rule_finds(Options { plant, ..Default::default() }, 1.., why);
    }

    /// Only after a kill can recovery read log that is not synced. (Of 40
    /// random runs only one had a power failure soon after that.)
    #[test]
    fn a_rule_finds_a_recovery_that_does_not_sync_the_log() {
        let plant = Some(Plant::RecoveryWithoutLogSync);
        let opts = Options { plant, at_moment: true, ..Default::default() };
        // One seed in ten of this moment finds it: the unsynced log must be
        // in the second file, because recovery syncs the first one anyway.
        let first = 1518;
        let moment = MOMENTS[first % MOMENTS.len()];
        assert_eq!(moment, Moment::LogOfKilledProcess);
        let seeds = (first as u64..).step_by(MOMENTS.len());
        a_rule_finds(opts, seeds, "but the log is only synced up to");
    }

    #[test]
    fn a_rule_finds_writes_over_log_that_is_still_needed() {
        for (plant, first) in
            [(Plant::NoLogMargin, 1), (Plant::CheckpointNotSynced, 56)]
        {
            let plant = Some(plant);
            let opts =
                Options { plant, small_log: true, ..Default::default() };
            a_rule_finds(opts, first.., "but recovery would start");
        }
    }

    #[test]
    fn a_rule_finds_a_purge_that_ignores_views() {
        let plant = Some(Plant::PurgeIgnoresViews);
        let opts = Options { plant, readers: true, ..Default::default() };
        a_rule_finds(opts, 7.., "but an open view needs the undo logs from");
    }

    /// A crash in the middle of an insert. With stops between its steps, half
    /// of the seeds make one. Without them it was one in ten.
    #[test]
    fn a_crash_between_steps_finds_an_undo_that_needs_all_of_them() {
        let plant = Some(Plant::UndoNeedsAllEntries);
        let opts = Options { plant, steps: true, ..Default::default() };
        a_rule_finds(opts, 1.., "Corruption");
    }

    /// The checks of the random DDL find mistakes in its undo and after its
    /// commit.
    #[test]
    fn random_ddl_finds_planted_bugs() {
        for (plant, first, why) in [
            (Plant::RecoveryCommitsOpenTrx, 6, "no commit explains"),
            (Plant::IndexTreeLeft, 1, "belong to no index"),
            (Plant::LeftIndexesForgotten, 8, "are never freed"),
            (Plant::CreatedFileLeft, 1, "files are left"),
            (Plant::NewFileNameLeft, 1, "files are missing: [\""),
            (Plant::DefinitionNotReloaded, 2, "DB_TABLE_NOT_FOUND"),
            (Plant::ParentNotRenamed, 2, "is not cached"),
            (Plant::ConstraintKeepsIndex, 4, "uses an index that"),
            (Plant::ConstraintNotReloaded, 2, "the constraint None"),
        ] {
            let plant = Some(plant);
            let opts = Options { plant, ddl: true, ..Default::default() };
            a_rule_finds(opts, first.., why);
        }
    }

    /// If the disk doesn't sync what the engine believes it did, the
    /// engine's own events look right. Those of the disk don't.
    #[test]
    fn a_rule_finds_an_fsync_that_did_nothing() {
        for (skip, why) in [
            (Skip::Log, "but the log is only synced up to"),
            (Skip::Data, "which is not synced"),
        ] {
            let skip = Some(skip);
            a_rule_finds(Options { skip, ..Default::default() }, 1.., why);
        }
    }

    /// Inserts row `id` into the first shared table, and commits.
    async fn insert(e: Engine, id: u32) {
        let trx = begin(&e).await;
        let op = Op::Put(SHARED[0].0.into(), id, (1, 0));
        dml(&e, &trx, &op, false).await.unwrap();
        trx.commit().await.unwrap();
    }

    /// The ids of the rows in the first shared table.
    async fn ids(e: &Engine) -> Vec<u32> {
        let trx = begin(e).await;
        let rows = scan(e, &trx, SHARED[0].0, None).await;
        trx.commit().await.unwrap();
        rows.into_keys().collect()
    }

    /// The power fails just after the log of a commit is durable, and
    /// before the commit returns. The row is there: nobody was told, but
    /// nothing is missing either.
    #[test]
    fn a_crash_between_the_log_and_the_answer() {
        Machine::run(|m| {
            m.live(async |e| {
                insert(e.clone(), 1).await;
                let end = e.current_lsn().unwrap();
                let durable =
                    m.events.pause_at(move |d: &LogDurable| d.up_to > end);
                tokio::spawn(insert(e, 2));
                let _stopped = durable.reached().await;
                let trace = m.events.trace();
                let mut confirmed = trace.all::<TrxCommitted>();
                assert!(confirmed.all(|c| c.lsn <= Some(end)));
                m.disk.cut_power();
            });
            m.live(async |e| assert_eq!(ids(&e).await, [1, 2]));
        });
    }

    /// The power fails when a checkpoint has written its first page. That
    /// page is not synced yet, and the checkpoint is not in the log.
    #[test]
    fn a_crash_in_a_checkpoint() {
        Machine::run(|m| {
            m.live(async |e| {
                insert(e.clone(), 1).await;
                let done = m.events.trace().all::<CheckpointDone>().count();
                let written = m.events.pause_at(|_: &PageWritten| true);
                tokio::spawn(async move {
                    let srv = e.srv().unwrap().clone();
                    let pool = &srv.stack.pool;
                    srv.log.make_checkpoint_at(pool, None, true).await
                });
                let _stopped = written.reached().await;
                m.disk.cut_power();
                let now = m.events.trace().all::<CheckpointDone>().count();
                assert_eq!(now, done);
            });
            m.live(async |e| assert_eq!(ids(&e).await, [1]));
        });
    }

    /// The process is killed when it has written pages but not synced them.
    /// Recovery finds their changes in the files already and writes nothing.
    /// It must still sync them, because the next checkpoint lets go of their
    /// log, and then a power failure would take them.
    #[test]
    fn a_killed_process_leaves_pages_that_are_not_synced() {
        Machine::run(|m| {
            m.live_and_kill(async |e| {
                insert(e.clone(), 1).await;
                let srv = e.srv().unwrap().clone();
                // Both pages of the table that the insert has changed. If
                // one were missing, recovery would write it, and sync the
                // file for that reason alone.
                let mut n = 0;
                let written = m.events.pause_at(move |w: &PageWritten| {
                    n += u32::from(w.page.space_id != 0);
                    n == 2
                });
                tokio::spawn(async move {
                    let pool = &srv.stack.pool;
                    srv.log.make_checkpoint_at(pool, None, true).await
                });
                let _stopped = written.reached().await;
                m.disk.cut_power();
            });
            m.live(async |e| {
                assert_eq!(ids(&e).await, [1]);
                let srv = e.srv().unwrap().clone();
                let pool = &srv.stack.pool;
                srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
                m.disk.cut_power();
            });
            m.live(async |e| assert_eq!(ids(&e).await, [1]));
        });
    }

    /// The power fails when recovery has undone half of an open transaction,
    /// and somebody else has committed in the meantime.
    #[test]
    fn a_crash_while_recovery_rolls_back() {
        Machine::run(|m| {
            m.live(async |e| {
                let trx = begin(&e).await;
                for id in 1..=10 {
                    let op = Op::Put(SHARED[0].0.into(), id, (1, 0));
                    dml(&e, &trx, &op, false).await.unwrap();
                }
                // Makes the log of the other one durable, too.
                insert(e.clone(), 100).await;
                m.disk.cut_power();
                std::future::pending().await
            });
            let half = m.events.pause_at(|c: &ChangeUndone| c.undo_no == 5);
            m.live(async |e| {
                let _stopped = half.reached().await;
                insert(e, 200).await;
                m.disk.cut_power();
            });
            m.live(async |e| {
                assert_eq!(ids(&e).await, [100, 200]);
                let srv = e.srv().unwrap();
                srv.wait_for_recovered_rollback().await.unwrap();
                assert_eq!(ids(&e).await, [100, 200]);
            });
        });
    }

    /// A crash after a rename that is not committed. Recovery undoes it
    /// before the tables are loaded, since the transaction is marked as one
    /// on the dictionary. Without the mark, the loaded table kept the new
    /// name, and opening it by its right name failed with
    /// `DB_DUPLICATE_KEY`.
    #[test]
    fn unfinished_rename_after_recovery() {
        run(4114, Options::default()).unwrap();
    }

    /// Tasks that wait for each other's checkpoint all come to an end. (The
    /// simulation found that they did not, in a run with few checkpoints,
    /// where the tasks waited in `free_check`.)
    #[tokio::test]
    async fn concurrent_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config(1, "fsync", LOG_FILE_SIZE);
        let home = format!("{}/", dir.path().display());
        c.set_text("data_home_dir", &home).unwrap();
        c.set_text("log_group_home_dir", &home).unwrap();
        let e = Engine::startup(c, None).await.unwrap();
        let srv = e.srv().unwrap().clone();
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let srv = srv.clone();
                tokio::spawn(async move {
                    let pool = &srv.stack.pool;
                    for _ in 0..100 {
                        srv.log
                            .make_checkpoint_at(pool, None, true)
                            .await
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in tasks {
            let end = tokio::time::timeout(Duration::from_secs(60), t).await;
            end.expect("a checkpoint takes forever").unwrap();
        }
        drop(srv);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}
