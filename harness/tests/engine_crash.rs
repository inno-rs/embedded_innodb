//! Crash tests of the whole engine through `innodb::api`, under both
//! buffer pool implementations: the engine process is killed
//! (`SIGKILL`) at a random moment of a concurrent workload, restarted on
//! what it left on disk, and checked.
//!
//! 1. A prepared database (made once per test): a COMPACT table with a
//!    few thousand rows and a REDUNDANT one, each with a `BLOB` column and
//!    a secondary index on a random key. The buffer pool is small, so
//!    most secondary inserts go to the insert buffer.
//! 2. A child process (this binary re-executed) starts the engine on a
//!    copy and runs, until it is killed: DML tasks running transactions
//!    of inserts, updates (secondary keys changed, `BLOB`s of up to
//!    several pages written, replaced and kept) and deletes on rows they
//!    own, committed or rolled back (and rolled back by deadlocks and lock
//!    wait timeouts, since their gaps interleave); a DDL task creating
//!    tables (COMPACT and REDUNDANT, in `.ibd` files and in the system
//!    tablespace), filling them, adding indexes (and dropping tables, see
//!    [`DROP_TABLES`]); and a
//!    task forcing a full flush and checkpoint now and then, so that some
//!    kills land in one; and a task writing batches as for a full log, which
//!    use both blocks of the doublewrite buffer. Every operation is reported on stdout after it
//!    succeeded, every commit before it starts and after it returned.
//! 3. The test kills the child after a random delay, every other time just after
//!    such a batch has begun, and rebuilds from its
//!    report what must be on disk: every reported commit, and possibly the
//!    one in flight in each task.
//! 4. The engine restarts on the files: redo recovery, doublewrite
//!    restore, the background rollback of the transactions that were
//!    open. The shared tables are read at once with a consistent read
//!    (while the rollback may still run), then after a restart every index
//!    of every table must pass `btr_validate_index`, every tablespace
//!    `fsp_validate`, and every secondary index must hold the clustered
//!    index's rows, which must match the report. The engine then keeps
//!    working, shuts down normally and restarts without recovery.
//!
//! A killed process keeps what it wrote to the OS, so no write is torn
//! here; `src/row/row0pool_tests.rs` covers torn and lost writes with a
//! crash-simulating I/O backend.
//!
//! Key format: every one ([`FORMATS`]).
//!
//! ```sh
//! cargo test -p harness --test engine_crash -- --nocapture
//! ```

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufRead, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use harness::{
    Dump,
    dump::assert_same,
    formats::{FORMATS, rerun_in},
};
use innodb::{
    api::{
        CfgValue, ColAttr, ColType, Config, Cursor, DbErr, Engine, Error,
        LckMode, ShutdownMode, SrchMode, TableSchema, TblFmt, TrxLevel,
    },
    buf::pool::{BufferPool, PoolImpl},
};

const ROLE_ENV: &str = "ENGINE_CRASH_ROLE";
const DIR_ENV: &str = "ENGINE_CRASH_DIR";
const SEED_ENV: &str = "ENGINE_CRASH_SEED";
const POOL_ENV: &str = "ENGINE_CRASH_POOL";

/// The shared tables.
const T_COMP: &str = "db/t_comp";
const T_RED: &str = "db/t_red";
/// Rows of the prepared tables.
const BASE_COMP: u32 = 4000;
const BASE_RED: u32 = 400;
/// DML tasks; task `k` owns the prepared rows `k * n / DML_TASKS ..` of
/// each table and the new ids from `(k + 1) * NEW_IDS`. The DDL task is
/// task `DML_TASKS`.
const DML_TASKS: u32 = 3;
const DDL_TASK: u32 = DML_TASKS;
const NEW_IDS: u32 = 1_000_000;
/// Whether the DDL task drops tables. A kill in the middle of DROP
/// TABLE leaves the index trees freed (`SYS_INDEXES.PAGE_NO` is
/// `FIL_NULL`, not undo-logged, as in 1.0.6) while recovery rolls the
/// rows back; recovery then drops the table of the rolled-back dictionary
/// transaction (`trx_rollback_active`), so it is gone, as if the drop had
/// committed.
const DROP_TABLES: bool = true;

// ---------------------------------------------------------------------
// Rows.

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    /// A non-zero seed.
    fn seed(&mut self) -> u64 {
        self.next() | 1
    }
}

/// A row as the seeds of its columns: `v` from the first, `b` from the
/// second (0: NULL).
type Row = (u64, u64);
type Rows = BTreeMap<u32, Row>;

/// `v`: a random secondary key (an 8-digit prefix) and a filler.
fn v_of(seed: u64) -> Vec<u8> {
    let mut r = Rng::new(seed);
    let k = r.below(100_000_000);
    let len = 8 + r.below(240) as usize;
    let mut v = format!("{k:08}").into_bytes();
    v.extend((8..len).map(|i| b'a' + ((k as usize + i) % 26) as u8));
    v
}

/// `b`: NULL, a short value or (one seed in 12) one of several pages.
fn b_of(seed: u64) -> Option<Vec<u8>> {
    if seed == 0 {
        return None;
    }
    let mut r = Rng::new(seed);
    let len = if seed % 12 == 3 {
        9_000 + r.below(30_000) as usize
    } else {
        r.below(300) as usize
    };
    let s = r.next() as usize;
    Some((0..len).map(|i| s.wrapping_add(i * 31) as u8).collect())
}

fn new_row(rng: &mut Rng) -> Row {
    (rng.seed(), if rng.below(4) == 0 { 0 } else { rng.seed() })
}

/// The prepared rows of `table` (no multi-page `BLOB`s).
fn base_rows(table: &str) -> Rows {
    let n = if table == T_COMP { BASE_COMP } else { BASE_RED };
    let mut rng = Rng::new(if table == T_COMP { 11 } else { 12 });
    (0..n)
        .map(|id| {
            let (v, mut b) = new_row(&mut rng);
            if b % 12 == 3 {
                b += 1;
            }
            (id, (v, b))
        })
        .collect()
}

fn owner(table: &str, id: u32) -> u32 {
    if id >= NEW_IDS {
        return id / NEW_IDS - 1;
    }
    let n = if table == T_COMP { BASE_COMP } else { BASE_RED };
    id * DML_TASKS / n
}

fn part(table: &str, rows: &Rows, k: u32) -> Rows {
    rows.iter()
        .filter(|(id, _)| owner(table, **id) == k)
        .map(|(a, b)| (*a, *b))
        .collect()
}

// ---------------------------------------------------------------------
// Operations through the API.

/// Files in `dir`, small logs, a small buffer pool.
fn config_in(dir: &Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c.set_int("buffer_pool_size", 5 << 20).unwrap();
    c.set_int("lock_wait_timeout", 2).unwrap();
    c.set_bool_on("file_per_table").unwrap();
    c
}

async fn start(dir: &Path, imp: PoolImpl) -> Engine {
    Engine::startup_with_pool(config_in(dir), Some("Barracuda"), Some(imp))
        .await
        .unwrap_or_else(|e| panic!("{imp:?}: startup: {e:?}"))
}

async fn create_table(
    trx: &innodb::api::Trx,
    name: &str,
    fmt: TblFmt,
) -> Result<(), Error> {
    let mut s = TableSchema::new(name, fmt, 0)?;
    s.add_col(
        "id",
        ColType::Int,
        ColAttr::NOT_NULL | ColAttr::UNSIGNED,
        0,
        4,
    )?;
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

fn fill(t: &mut innodb::api::Tuple, id: u32, r: Row) -> Result<(), Error> {
    t.write_u32(0, id)?;
    t.col_set_value(1, Some(&v_of(r.0)))?;
    t.col_set_value(2, b_of(r.1).as_deref())
}

async fn insert(
    e: &Engine,
    trx: &innodb::api::Trx,
    table: &str,
    id: u32,
    r: Row,
) -> Result<(), Error> {
    let mut c = e.open_table(table, Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    let mut t = c.clust_read_tuple_create();
    fill(&mut t, id, r)?;
    c.insert_row(&t).await
}

/// Positions `c` (X-locking) on row `id`, which must exist.
async fn seek(c: &mut Cursor<'_>, id: u32) -> Result<(), Error> {
    c.lock(LckMode::Ix).await?;
    c.set_lock_mode(LckMode::X).await?;
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, id)?;
    let r = c.moveto(&k, SrchMode::Ge).await.into_result()?;
    assert_eq!(r, 0, "row {id} not found");
    Ok(())
}

async fn update(
    e: &Engine,
    trx: &innodb::api::Trx,
    table: &str,
    id: u32,
    r: Row,
) -> Result<(), Error> {
    let mut c = e.open_table(table, Some(trx)).await?;
    seek(&mut c, id).await?;
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    let mut new = c.clust_read_tuple_create();
    fill(&mut new, id, r)?;
    c.update_row(&old, &new).await
}

async fn delete(
    e: &Engine,
    trx: &innodb::api::Trx,
    table: &str,
    id: u32,
) -> Result<(), Error> {
    let mut c = e.open_table(table, Some(trx)).await?;
    seek(&mut c, id).await?;
    c.delete_row().await
}

/// A row read back: `(id, v, b)`.
type ReadRow = (u32, Vec<u8>, Option<Vec<u8>>);

/// The rows of `table` read through `index` (`None`: the clustered
/// index) with a consistent read, in index order.
async fn scan(e: &Engine, table: &str, index: Option<&str>) -> Vec<ReadRow> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut out = Vec::new();
    {
        let cur = e.open_table(table, Some(&trx)).await.unwrap();
        let mut c = match index {
            Some(i) => {
                let mut s = cur.open_index_using_name(i).await.unwrap();
                s.set_cluster_access();
                s
            }
            None => cur.open_index_using_name(cur.index_name()).await.unwrap(),
        };
        let mut t = cur.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut t).await.unwrap();
            let id = t.read_u32(0).unwrap().unwrap();
            let v = t.col_get_value(1).unwrap().unwrap().to_vec();
            let b = t.col_get_value(2).unwrap().map(<[u8]>::to_vec);
            out.push((id, v, b));
            t.clear();
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert!(
            matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound),
            "{table} {index:?}: {err:?}"
        );
    }
    trx.commit().await.unwrap();
    out
}

/// Whether `got` holds exactly the rows of `want`.
fn rows_match(got: &[ReadRow], want: &Rows) -> bool {
    got.len() == want.len()
        && got.iter().zip(want).all(|(g, (id, r))| {
            g.0 == *id && g.1 == v_of(r.0) && g.2 == b_of(r.1)
        })
}

/// Reads `table` through every index and checks that they agree;
/// with `validate`, also checks every tree and the tablespace. Returns
/// the rows and the secondary index names.
async fn check_table(
    e: &Engine,
    table: &str,
    validate: bool,
) -> (Vec<ReadRow>, BTreeSet<String>) {
    let rows = scan(e, table, None).await;
    assert!(rows.windows(2).all(|w| w[0].0 < w[1].0), "{table}: order");
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut names = BTreeSet::new();
    for index in &rt.indexes {
        if validate {
            let mut io = srv.io.mtr().await.unwrap();
            innodb::btr::btr0btr::btr_validate_index(&mut io, &index.def)
                .await
                .unwrap_or_else(|m| panic!("{table}: {m}"));
        }
        if index.dict.is_clust() {
            continue;
        }
        let name =
            String::from_utf8(index.dict.name.as_bytes().to_vec()).unwrap();
        let mut sec = scan(e, table, Some(&name)).await;
        // In key order (the 8-digit prefix decides): by_v10 indexes
        // the first 10 bytes.
        assert!(
            sec.windows(2).all(|w| w[0].1[..8] <= w[1].1[..8]),
            "{table}.{name}: not in key order"
        );
        sec.sort_by_key(|r| r.0);
        assert!(
            sec == rows,
            "{table}.{name}: {} rows, clustered {}",
            sec.len(),
            rows.len()
        );
        names.insert(name);
    }
    if validate {
        let mut m = srv.io.mtr().await.unwrap();
        innodb::fut::fut0fut::waiting(&mut m, |io| {
            innodb::fsp::fsp0fsp::fsp_validate(io, rt.dict.space)
        })
        .await
        .unwrap_or_else(|err| panic!("{table}: fsp_validate {err:?}"));
        m.commit().await.unwrap();
    }
    (rows, names)
}

/// The tables of database `db`.
async fn list_tables(e: &Engine) -> BTreeSet<String> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut names = BTreeSet::new();
    trx.schema_tables_iterate(&mut |n| {
        if n.starts_with("db/") {
            names.insert(n.to_owned());
        }
        std::ops::ControlFlow::Continue(())
    })
    .await
    .unwrap();
    trx.commit().await.unwrap();
    names
}

// ---------------------------------------------------------------------
// The child: the workload, reported line by line.

/// Reports one line on stdout (whole lines, flushed: a kill loses
/// nothing that was reported).
fn report(line: String) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").unwrap();
    out.flush().unwrap();
}

fn is_conflict(e: &Error) -> bool {
    matches!(e.code(), DbErr::Deadlock | DbErr::LockWaitTimeout)
}

/// DML task `k`: transactions on its rows, until the process is killed.
async fn dml_task(e: Engine, k: u32, seed: u64) {
    let mut rng = Rng::new(seed ^ (u64::from(k) << 32));
    let mut rows = [
        part(T_COMP, &base_rows(T_COMP), k),
        part(T_RED, &base_rows(T_RED), k),
    ];
    let mut next_id = (k + 1) * NEW_IDS;
    for txn in 0u64.. {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        report(format!("B {k} {txn}"));
        let mut m = rows.clone();
        let mut conflict = false;
        for _ in 0..1 + rng.below(6) {
            let t = usize::from(rng.below(4) == 0);
            let table = [T_COMP, T_RED][t];
            let mine = &mut m[t];
            let pick = (!mine.is_empty()).then(|| {
                *mine
                    .keys()
                    .nth(rng.below(mine.len() as u64) as usize)
                    .unwrap()
            });
            let (r, line) = match (rng.below(10), pick) {
                (0..=4, _) | (_, None) => {
                    let id = next_id;
                    next_id += 1;
                    let row = new_row(&mut rng);
                    mine.insert(id, row);
                    let r = insert(&e, &trx, table, id, row).await;
                    (
                        r,
                        format!(
                            "I {k} {txn} {table} {id} {} {}",
                            row.0, row.1
                        ),
                    )
                }
                (5..=7, Some(id)) => {
                    let mut row = mine[&id];
                    match rng.below(3) {
                        // The secondary key only: the BLOB is kept.
                        0 => row.0 = rng.seed(),
                        // The BLOB only.
                        1 => {
                            row.1 =
                                if rng.below(4) == 0 { 0 } else { rng.seed() }
                        }
                        _ => row = new_row(&mut rng),
                    }
                    mine.insert(id, row);
                    let r = update(&e, &trx, table, id, row).await;
                    (
                        r,
                        format!(
                            "U {k} {txn} {table} {id} {} {}",
                            row.0, row.1
                        ),
                    )
                }
                (_, Some(id)) => {
                    mine.remove(&id);
                    let r = delete(&e, &trx, table, id).await;
                    (r, format!("D {k} {txn} {table} {id}"))
                }
            };
            match r {
                Ok(()) => report(line),
                // The transaction was rolled back.
                Err(err) if is_conflict(&err) => {
                    conflict = true;
                    break;
                }
                Err(err) => panic!("task {k}: {err:?}"),
            }
        }
        if conflict || rng.below(5) == 0 {
            report(format!("X {k} {txn}"));
            trx.rollback().await.unwrap();
            continue;
        }
        report(format!("C {k} {txn}"));
        trx.commit().await.unwrap();
        report(format!("K {k} {txn}"));
        rows = m;
    }
}

/// Runs `f` in a reported DDL transaction holding the exclusive schema
/// lock.
async fn ddl<F>(e: &Engine, txn: u64, f: F)
where
    F: AsyncFnOnce(&innodb::api::Trx) -> String,
{
    let k = DDL_TASK;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    report(format!("B {k} {txn}"));
    trx.schema_lock_exclusive().await.unwrap();
    let line = f(&trx).await;
    report(line);
    report(format!("C {k} {txn}"));
    trx.commit().await.unwrap();
    report(format!("K {k} {txn}"));
}

/// The DDL task, until the process is killed.
async fn ddl_task(e: Engine, seed: u64) {
    let k = DDL_TASK;
    let mut rng = Rng::new(seed ^ 0xDD1);
    let mut tables: BTreeMap<String, bool> = BTreeMap::new();
    let mut n_created = 0;
    for txn in (0u64..).step_by(2) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let names: Vec<String> = tables.keys().cloned().collect();
        let pick = (!names.is_empty())
            .then(|| names[rng.below(names.len() as u64) as usize].clone());
        match (rng.below(6), pick) {
            (0..=2, _) | (_, None) => {
                // CREATE TABLE, alternately in a file of its own and in
                // the system tablespace, then rows.
                let name = format!("db/d{n_created}");
                let fmt = if n_created % 3 == 1 {
                    TblFmt::Redundant
                } else {
                    TblFmt::Compact
                };
                e.cfg_set(
                    "file_per_table",
                    CfgValue::Bool(n_created % 2 == 0),
                )
                .unwrap();
                n_created += 1;
                report(format!("A {k} {txn} create {name}"));
                ddl(&e, txn, async |trx| {
                    create_table(trx, &name, fmt).await.unwrap();
                    format!("T {k} {txn} {name}")
                })
                .await;
                tables.insert(name.clone(), false);
                let txn = txn + 1;
                let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
                report(format!("B {k} {txn}"));
                for id in 0..10 + rng.below(40) as u32 {
                    let row = new_row(&mut rng);
                    insert(&e, &trx, &name, id, row).await.unwrap();
                    report(format!(
                        "I {k} {txn} {name} {id} {} {}",
                        row.0, row.1
                    ));
                }
                report(format!("C {k} {txn}"));
                trx.commit().await.unwrap();
                report(format!("K {k} {txn}"));
            }
            (3..=4, Some(name)) if !tables[&name] => {
                // CREATE INDEX on a table with rows.
                report(format!("A {k} {txn} index {name}"));
                ddl(&e, txn, async |trx| {
                    let mut idx = trx
                        .index_schema_create("by_v10", &name)
                        .await
                        .unwrap();
                    idx.add_col("v", 10).unwrap();
                    trx.index_create(&idx).await.unwrap();
                    format!("N {k} {txn} {name}")
                })
                .await;
                tables.insert(name, true);
            }
            (_, Some(name)) if DROP_TABLES => {
                report(format!("A {k} {txn} drop {name}"));
                ddl(&e, txn, async |trx| {
                    trx.table_drop(&name).await.unwrap();
                    format!("P {k} {txn} {name}")
                })
                .await;
                tables.remove(&name);
            }
            _ => {}
        }
    }
}

/// Writes a batch now and then as if the log had no room, until the process is
/// killed.
async fn batch_task(e: Engine) {
    let srv = e.srv().unwrap().clone();
    let pool = &srv.stack.pool;
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let before = pool.stats();
        let Some(oldest) = pool.oldest_modification() else { continue };
        if before.pages_dirty < 100 {
            continue;
        }
        report("BATCH".into());
        pool.preflush(oldest + 1, true).await.unwrap();
        let now = pool.stats();
        let pages = now.dblwr_pages_written - before.dblwr_pages_written;
        if pages > 64 * (now.dblwr_writes - before.dblwr_writes) {
            report("BOTH".into());
        }
    }
}

fn child() {
    let dir = PathBuf::from(std::env::var(DIR_ENV).unwrap());
    let seed: u64 = std::env::var(SEED_ENV).unwrap().parse().unwrap();
    let imp = pool_of(&std::env::var(POOL_ENV).unwrap());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let e = start(&dir, imp).await;
        let srv = e.srv().unwrap().clone();
        report("READY".into());
        for k in 0..DML_TASKS {
            tokio::spawn(dml_task(e.clone(), k, seed));
        }
        tokio::spawn(ddl_task(e.clone(), seed));
        tokio::spawn(batch_task(e.clone()));
        // Checkpoints now and then; the insert buffer's activity.
        let mut rng = Rng::new(seed ^ 0xC4EC);
        loop {
            tokio::time::sleep(Duration::from_millis(50 + rng.below(300)))
                .await;
            report(format!("IBUF {}", srv.ibuf.data().n_inserts));
            if rng.below(3) == 0 {
                srv.log
                    .make_checkpoint_at(&srv.stack.pool, None, true)
                    .await
                    .unwrap();
            }
        }
    })
}

// ---------------------------------------------------------------------
// The test.

fn pool_of(s: &str) -> PoolImpl {
    match s {
        "Hash" => PoolImpl::Hash,
        "VmCache" => PoolImpl::VmCache,
        "Array" => PoolImpl::Array,
        _ => panic!("pool {s}"),
    }
}

/// The state that must be on disk: per table, its secondary indexes and
/// rows (the shared tables split by owner task).
type State = BTreeMap<String, (BTreeSet<String>, Rows)>;

/// One task's committed state, and the state if its commit in flight
/// survived.
#[derive(Debug, Clone, Default)]
struct Outcome {
    committed: State,
    alt: Option<State>,
}

/// Applies one reported operation to `s`.
fn apply(s: &mut State, op: &[&str]) {
    let num = |i: usize| op[i].parse::<u64>().unwrap();
    match op[0] {
        "I" | "U" => {
            let t = s.get_mut(op[3]).unwrap_or_else(|| panic!("{op:?}"));
            t.1.insert(num(4) as u32, (num(5), num(6)));
        }
        "D" => {
            s.get_mut(op[3]).unwrap().1.remove(&(num(4) as u32));
        }
        "T" => {
            s.insert(
                op[3].to_owned(),
                (["by_v".to_owned()].into(), Rows::new()),
            );
        }
        "N" => {
            s.get_mut(op[3]).unwrap().0.insert("by_v10".to_owned());
        }
        "P" => {
            s.remove(op[3]);
        }
        _ => panic!("{op:?}"),
    }
}

/// Rebuilds the task outcomes from the child's report.
fn outcomes(out: &str) -> (Vec<Outcome>, u64) {
    let mut res: Vec<Outcome> = (0..=DDL_TASK)
        .map(|k| {
            let mut committed = State::new();
            if k < DML_TASKS {
                for t in [T_COMP, T_RED] {
                    let by_v = ["by_v".to_owned()].into();
                    committed.insert(
                        t.to_owned(),
                        (by_v, part(t, &base_rows(t), k)),
                    );
                }
            }
            Outcome { committed, alt: None }
        })
        .collect();
    let mut open: HashMap<u32, (Vec<Vec<&str>>, bool)> = HashMap::new();
    // The table of the DROP TABLE the DDL task was running, if any.
    let mut dropping: Option<&str> = None;
    let mut ibuf = 0;
    for line in out.lines() {
        let op: Vec<&str> = line.split(' ').collect();
        if op[0] == "IBUF" {
            ibuf = op[1].parse().unwrap();
            continue;
        }
        let known = ["A", "B", "X", "C", "K", "I", "U", "D", "T", "N", "P"];
        if op.len() < 3 || !known.contains(&op[0]) {
            continue;
        }
        if op[0] == "A" {
            if op.len() == 5 && op[3] == "drop" {
                dropping = Some(op[4]);
            }
            continue;
        }
        let Ok(k) = op[1].parse::<u32>() else { continue };
        if op[0] == "K" && k == DDL_TASK {
            dropping = None;
        }
        match op[0] {
            "B" => {
                open.insert(k, (Vec::new(), false));
            }
            "X" => {
                open.remove(&k);
            }
            "C" => open.get_mut(&k).unwrap().1 = true,
            "K" => {
                let (ops, _) = open.remove(&k).unwrap();
                for op in ops {
                    apply(&mut res[k as usize].committed, &op);
                }
            }
            _ => open.get_mut(&k).unwrap().0.push(op),
        }
    }
    for (k, (ops, committing)) in open {
        if committing {
            let mut alt = res[k as usize].committed.clone();
            for op in ops {
                apply(&mut alt, &op);
            }
            res[k as usize].alt = Some(alt);
        }
    }
    // A DROP TABLE killed before its commit is rolled back, and recovery
    // then drops the table of the rolled-back dictionary transaction
    // (`trx_rollback_active`): either way the table may be gone.
    let ddl = &mut res[DDL_TASK as usize];
    if let Some(name) = dropping
        && ddl.alt.is_none()
    {
        let mut alt = ddl.committed.clone();
        alt.remove(name);
        ddl.alt = Some(alt);
    }
    (res, ibuf)
}

fn state_line(s: &State) -> Vec<(String, usize, usize)> {
    s.iter().map(|(n, (i, r))| (n.clone(), i.len(), r.len())).collect()
}

/// Checks the shared tables (and with `full`, every table, validating
/// the trees) against the outcomes.
async fn verify(e: &Engine, res: &[Outcome], full: bool, ctx: &str) {
    let mut shared = BTreeMap::new();
    for t in [T_COMP, T_RED] {
        shared.insert(t, check_table(e, t, full).await.0);
    }
    for (k, o) in res.iter().take(DML_TASKS as usize).enumerate() {
        let k = k as u32;
        let fits = |s: &State| {
            [T_COMP, T_RED].iter().all(|t| {
                let mine: Vec<ReadRow> = shared[t]
                    .iter()
                    .filter(|r| owner(t, r.0) == k)
                    .cloned()
                    .collect();
                rows_match(&mine, &s[*t].1)
            })
        };
        assert!(
            fits(&o.committed) || o.alt.as_ref().is_some_and(fits),
            "{ctx}: task {k}: committed {:?}, alt {:?}, on disk {:?}",
            state_line(&o.committed),
            o.alt.as_ref().map(state_line),
            shared
                .iter()
                .map(|(t, r)| (
                    t,
                    r.iter().filter(|r| owner(t, r.0) == k).count()
                ))
                .collect::<Vec<_>>()
        );
    }
    for (t, rows) in &shared {
        assert!(rows.iter().all(|r| owner(t, r.0) < DML_TASKS), "{ctx}: {t}");
    }
    if !full {
        return;
    }
    let mut got = BTreeMap::new();
    for name in list_tables(e).await {
        if name != T_COMP && name != T_RED {
            got.insert(name.clone(), check_table(e, &name, true).await);
        }
    }
    let o = &res[DDL_TASK as usize];
    let fits = |s: &State| {
        s.len() == got.len()
            && s.iter().all(|(n, (idx, rows))| {
                got.get(n)
                    .is_some_and(|g| g.1 == *idx && rows_match(&g.0, rows))
            })
    };
    assert!(
        fits(&o.committed) || o.alt.as_ref().is_some_and(fits),
        "{ctx}: DDL tables on disk {:?}, committed {:?}, alt {:?}",
        got.iter()
            .map(|(n, (r, i))| (n, i.len(), r.len()))
            .collect::<Vec<_>>(),
        state_line(&o.committed),
        o.alt.as_ref().map(state_line)
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

/// Creates the prepared database in `dir`.
async fn prepare(dir: &Path) {
    let e = start(dir, PoolImpl::Hash).await;
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    create_table(&trx, T_COMP, TblFmt::Compact).await.unwrap();
    create_table(&trx, T_RED, TblFmt::Redundant).await.unwrap();
    trx.commit().await.unwrap();
    for t in [T_COMP, T_RED] {
        let rows = base_rows(t);
        let n = rows.len() as u32;
        // Ids in a scattered order.
        let ids: Vec<u32> = (0..n).map(|i| i.wrapping_mul(7919) % n).collect();
        for chunk in ids.chunks(500) {
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            for id in chunk {
                insert(&e, &trx, t, *id, rows[id]).await.unwrap();
            }
            trx.commit().await.unwrap();
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Runs the child on a copy of `template` and kills it after a random
/// delay; returns its report.
fn run_and_kill(dir: &Path, imp: PoolImpl, seed: u64) -> String {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, "work")
        .env(DIR_ENV, dir)
        .env(SEED_ENV, seed.to_string())
        .env(POOL_ENV, format!("{imp:?}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines = Arc::new(Mutex::new(String::new()));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (batch_tx, batch_rx) = std::sync::mpsc::channel();
    let reader = {
        let lines = lines.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(stdout).lines() {
                let l = l.unwrap();
                // (libtest may print "test child_entry ... " first.)
                if l.ends_with("READY") {
                    let _ = ready_tx.send(());
                }
                if l == "BATCH" {
                    let _ = batch_tx.send(());
                }
                let mut s = lines.lock().unwrap();
                s.push_str(&l);
                s.push('\n');
            }
        })
    };
    ready_rx.recv_timeout(Duration::from_secs(120)).unwrap_or_else(|_| {
        panic!("{imp:?} seed {seed}: the child did not start")
    });
    let mut rng = Rng::new(seed ^ 0x4B11);
    if seed % 2 == 0 {
        for _ in 0..2 + rng.below(10) {
            batch_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        }
        std::thread::sleep(Duration::from_micros(rng.below(4000)));
    } else {
        std::thread::sleep(Duration::from_millis(200 + rng.below(2500)));
    }
    if let Ok(Some(status)) = child.try_wait() {
        panic!("{imp:?} seed {seed}: the child exited early: {status}");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    reader.join().unwrap();
    std::mem::take(&mut *lines.lock().unwrap())
}

fn crash_matrix(imp: PoolImpl) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let template = tmp.path().join("template");
    std::fs::create_dir_all(&template).unwrap();
    rt.block_on(prepare(&template));
    let mut ibuf_total = 0;
    let mut both_total = 0;
    for seed in 1..=6u64 {
        let ctx = format!("{imp:?} seed {seed}");
        let dir = tmp.path().join(format!("s{seed}"));
        copy_dir(&template, &dir);
        let out = run_and_kill(&dir, imp, seed);
        if let Ok(keep) = std::env::var("ENGINE_CRASH_KEEP") {
            let k = Path::new(&keep).join(format!("{imp:?}-{seed}"));
            let _ = std::fs::remove_dir_all(&k);
            copy_dir(&dir, &k);
            std::fs::write(k.join("report.txt"), &out).unwrap();
        }
        let (res, ibuf) = outcomes(&out);
        ibuf_total += ibuf;
        let both = out.lines().filter(|l| *l == "BOTH").count();
        both_total += both;
        let commits = out.lines().filter(|l| l.starts_with("K ")).count();
        let in_flight = res.iter().filter(|o| o.alt.is_some()).count();
        rt.block_on(async {
            // Recovery; the shared tables at once (the rollback of the
            // open transactions may still be running).
            let e = start(&dir, imp).await;
            verify(&e, &res, false, &ctx).await;
            e.shutdown(ShutdownMode::NoIbufmergePurge).await.unwrap();
            // Everything, every tree validated.
            let e = start(&dir, imp).await;
            verify(&e, &res, true, &ctx).await;
            // The engine keeps working.
            let row = (7, 3);
            let id = (DML_TASKS + 1) * NEW_IDS;
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            insert(&e, &trx, T_COMP, id, row).await.unwrap();
            trx.commit().await.unwrap();
            let before = Dump::of(&e).await;
            e.shutdown(ShutdownMode::Normal).await.unwrap();
            let e = start(&dir, imp).await;
            let after = Dump::of(&e).await;
            assert_same(("before", &before), ("after a restart", &after));
            let rows = check_table(&e, T_COMP, true).await.0;
            assert!(
                rows_match(&rows[rows.len() - 1..], &[(id, row)].into()),
                "{ctx}"
            );
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        println!(
            "{ctx}: {commits} commits, {in_flight} commits in flight at the kill, {} DDL tables, {ibuf} ibuf inserts, {both} batches in both blocks",
            res[DDL_TASK as usize].committed.len()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(ibuf_total > 0, "{imp:?}: the insert buffer was never used");
    assert!(both_total > 0, "{imp:?}: no batch had both blocks");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child_entry() {
    if std::env::var(ROLE_ENV).as_deref() == Ok("work") {
        child();
    }
}

#[test]
fn engine_crash_recovery_on_the_hash_pool() {
    if rerun_in(FORMATS, "engine_crash_recovery_on_the_hash_pool") {
        return;
    }
    crash_matrix(PoolImpl::Hash);
}

#[test]
fn engine_crash_recovery_on_the_vm_pool() {
    if rerun_in(FORMATS, "engine_crash_recovery_on_the_vm_pool") {
        return;
    }
    crash_matrix(PoolImpl::VmCache);
}

#[test]
fn engine_crash_recovery_on_the_array_pool() {
    if rerun_in(FORMATS, "engine_crash_recovery_on_the_array_pool") {
        return;
    }
    crash_matrix(PoolImpl::Array);
}
