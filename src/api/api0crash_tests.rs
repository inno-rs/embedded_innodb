//! End-to-end crash tests of the engine through the public API, under
//! both buffer pool implementations.
//!
//! Each case starts the engine on a copy of a prepared database (a
//! COMPACT table with a few thousand rows and a REDUNDANT one, each with a
//! `BLOB` column and a secondary index; the pool is small, so most
//! secondary inserts go to the insert buffer) with all file I/O going
//! through [`CrashIo`]. Concurrent tasks then run transactions through
//! `innodb::api`: inserts, updates (secondary keys changed, `BLOB`s of up
//! to several pages written and replaced) and deletes, committed or
//! rolled back, while a DDL task creates tables (in `.ibd` files and in
//! the system tablespace, COMPACT and REDUNDANT), fills them, adds
//! indexes and drops tables. At a random point of the workload the power
//! fails: one of the next writes (of any file, or of a data page only) is
//! torn and every later write is lost; in some cases a full flush and
//! checkpoint is running at that moment.
//!
//! The engine restarts on what reached the disk: redo recovery, the
//! doublewrite restore, the rollback of the transactions that were open.
//! Then every index of every table must pass `btr_validate_index`, every
//! tablespace `fsp_validate`, and the rows (read through the clustered
//! and every secondary index) must be those of the transactions that
//! committed, where a commit the crash interrupted may or may not have
//! survived. The engine must then keep working, shut down normally and
//! restart without recovery.
//!
//! ```sh
//! cargo test -p innodb --lib api0crash_tests -- --nocapture
//! ```

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::*;
use crate::{
    buf::pool::api::PoolImpl, srv::srv0engine::Srv,
    tests::test0crash::CrashIo,
};

/// A row: `(v, b)`; the key is the map key.
type Row = (Vec<u8>, Option<Vec<u8>>);
type Rows = BTreeMap<u32, Row>;

/// The shared tables.
const T_COMP: &str = "db/t_comp";
const T_RED: &str = "db/t_red";
/// Rows of the prepared tables.
const BASE_COMP: u32 = 4000;
const BASE_RED: u32 = 400;
/// DML tasks; task `k` owns base rows `k * n / DML_TASKS ..` and new ids
/// from `(k + 1) * NEW_IDS`.
const DML_TASKS: u32 = 3;
const NEW_IDS: u32 = 1_000_000;
const DML_ROUNDS: u32 = 10;
const DDL_STEPS: u32 = 8;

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
}

/// `v`: a random secondary key (an 8-digit prefix) and a filler.
fn v_of(rng: &mut Rng) -> Vec<u8> {
    let k = rng.below(100_000_000);
    let len = 8 + rng.below(240) as usize;
    let mut v = format!("{k:08}").into_bytes();
    v.extend((8..len).map(|i| b'a' + ((k as usize + i) % 26) as u8));
    v
}

/// `b`: NULL, a short value, or (rarely) one of several pages.
fn b_of(rng: &mut Rng) -> Option<Vec<u8>> {
    let len = match rng.below(12) {
        0..=2 => return None,
        3 => 9_000 + rng.below(30_000) as usize,
        _ => rng.below(300) as usize,
    };
    let s = rng.next();
    Some((0..len).map(|i| (s as usize).wrapping_add(i * 31) as u8).collect())
}

fn row_of(rng: &mut Rng) -> Row {
    (v_of(rng), b_of(rng))
}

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

fn is_conflict(e: &Error) -> bool {
    matches!(e.code(), DbErr::Deadlock | DbErr::LockWaitTimeout)
}

// ---------------------------------------------------------------------
// Operations through the API.

async fn create_table(trx: &Trx, name: &str, fmt: TblFmt) -> Result<()> {
    let mut s = TableSchema::new(name, fmt, 0)?;
    s.add_col("id", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 0, 4)?;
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

fn fill(t: &mut Tuple, id: u32, r: &Row) -> Result<()> {
    t.write_u32(0, id)?;
    t.col_set_value(1, Some(&r.0))?;
    t.col_set_value(2, r.1.as_deref())
}

async fn insert(e: &Engine, trx: &Trx, table: &str, id: u32, r: &Row) -> Result<()> {
    let mut c = e.open_table(table, Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    let mut t = c.clust_read_tuple_create();
    fill(&mut t, id, r)?;
    c.insert_row(&t).await
}

/// Positions `c` (X-locking) on row `id`.
async fn seek(c: &mut Cursor<'_>, id: u32) -> Result<()> {
    c.lock(LckMode::Ix).await?;
    c.set_lock_mode(LckMode::X).await?;
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, id)?;
    match c.moveto(&k, SrchMode::Ge).await? {
        0 => Ok(()),
        _ => panic!("row {id} not found"),
    }
}

async fn update(e: &Engine, trx: &Trx, table: &str, id: u32, r: &Row) -> Result<()> {
    let mut c = e.open_table(table, Some(trx)).await?;
    seek(&mut c, id).await?;
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await?;
    let mut new = c.clust_read_tuple_create();
    fill(&mut new, id, r)?;
    c.update_row(&old, &new).await
}

async fn delete(e: &Engine, trx: &Trx, table: &str, id: u32) -> Result<()> {
    let mut c = e.open_table(table, Some(trx)).await?;
    seek(&mut c, id).await?;
    c.delete_row().await
}

/// The rows of `table` read through `index` (`None`: the clustered
/// index) with a consistent read, in index order.
async fn scan(e: &Engine, table: &str, index: Option<&str>) -> Vec<(u32, Row)> {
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
            out.push((id, (v, b)));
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

/// Reads `table` through every index, checks that they agree, validates
/// every tree and the tablespace; returns the rows and the index names.
async fn check_table(e: &Engine, table: &str) -> (Rows, BTreeSet<String>) {
    let rows: Rows = scan(e, table, None).await.into_iter().collect();
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut names = BTreeSet::new();
    for index in &rt.indexes {
        let mut io = srv.io.mtr().await.unwrap();
        crate::btr::btr0btr::btr_validate_index(&mut io, &index.def)
            .await
            .unwrap_or_else(|m| panic!("{table}: {m}"));
        drop(io);
        let name = String::from_utf8(index.dict.name.as_bytes().to_vec()).unwrap();
        if index.dict.is_clust() {
            continue;
        }
        let by_sec = scan(e, table, Some(&name)).await;
        // In secondary key order (the 8-digit prefix decides), and the
        // same rows.
        assert!(
            by_sec.windows(2).all(|w| w[0].1.0[..8] <= w[1].1.0[..8]),
            "{table}.{name}: not in key order"
        );
        let mut sec: Vec<_> = by_sec;
        sec.sort_by_key(|r| r.0);
        let clust: Vec<_> = rows.clone().into_iter().collect();
        assert!(sec == clust, "{table}.{name}: {} rows, clustered {}", sec.len(), clust.len());
        names.insert(name);
    }
    let mut m = srv.io.mtr().await.unwrap();
    crate::fsp::fsp0fsp::fsp_validate(&mut m, rt.dict.space)
        .await
        .unwrap_or_else(|err| panic!("{table}: fsp_validate {err:?}"));
    m.commit().await.unwrap();
    (rows, names)
}

/// Every table of database `db`.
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
// The prepared database.

/// Creates the shared tables and their rows in `dir`; returns the rows.
async fn prepare(dir: &Path) -> (Rows, Rows) {
    let e = Engine::startup_with_pool(config_in(dir), Some("Barracuda"), Some(PoolImpl::Hash))
        .await
        .unwrap();
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    create_table(&trx, T_COMP, TblFmt::Compact).await.unwrap();
    create_table(&trx, T_RED, TblFmt::Redundant).await.unwrap();
    trx.commit().await.unwrap();
    let mut rng = Rng::new(7);
    let mut models = Vec::new();
    for (t, n) in [(T_COMP, BASE_COMP), (T_RED, BASE_RED)] {
        let mut m = Rows::new();
        // Ids in a scattered order.
        let ids: Vec<u32> = (0..n).map(|i| i.wrapping_mul(7919) % n).collect();
        for chunk in ids.chunks(500) {
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            for &id in chunk {
                let mut r = row_of(&mut rng);
                // Keep the base small: no multi-page BLOBs.
                if r.1.as_ref().is_some_and(|b| b.len() > 300) {
                    r.1 = None;
                }
                insert(&e, &trx, t, id, &r).await.unwrap();
                m.insert(id, r);
            }
            trx.commit().await.unwrap();
        }
        models.push(m);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let red = models.pop().unwrap();
    (models.pop().unwrap(), red)
}

// ---------------------------------------------------------------------
// The workload.

/// What a task knows to be committed, and the state if the commit the
/// crash interrupted survived.
#[derive(Debug, Default, Clone)]
struct Outcome<T> {
    committed: T,
    alt: Option<T>,
}

/// The state of a DML task: its rows of both tables.
type DmlState = (Rows, Rows);
/// The state of the DDL task: its tables with their indexes and rows.
type DdlState = BTreeMap<String, (BTreeSet<String>, Rows)>;

/// Arms the crash when the shared operation counter reaches the chosen
/// point.
struct Trigger {
    io: CrashIo,
    ops: AtomicU64,
    at: u64,
    seed: u64,
    srv: Arc<Srv>,
}

impl Trigger {
    async fn tick(&self) {
        let n = self.ops.fetch_add(1, Ordering::SeqCst) + 1;
        if n != self.at {
            return;
        }
        let mut rng = Rng::new(self.seed ^ 0xC0FFEE);
        let data_only = rng.below(3) == 0;
        self.io.crash_after(1 + rng.below(24), self.seed, data_only);
        if rng.below(4) == 0 {
            // A full flush and checkpoint runs into the crash.
            let srv = self.srv.clone();
            tokio::spawn(async move {
                let _ = srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await;
            });
        }
    }
}

fn owner(table: &str, id: u32) -> u32 {
    if id >= NEW_IDS {
        return id / NEW_IDS - 1;
    }
    let n = if table == T_COMP { BASE_COMP } else { BASE_RED };
    id * DML_TASKS / n
}

/// One DML task: rounds of transactions on its own rows.
async fn dml_task(
    e: Engine,
    trig: Arc<Trigger>,
    k: u32,
    seed: u64,
    start: DmlState,
) -> Outcome<DmlState> {
    let mut rng = Rng::new(seed ^ (u64::from(k) << 32));
    let mut out = Outcome { committed: start, alt: None };
    let mut next_id = (k + 1) * NEW_IDS;
    for _ in 0..DML_ROUNDS {
        if trig.io.crashed() {
            break;
        }
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut m = out.committed.clone();
        let mut conflict = false;
        for _ in 0..1 + rng.below(6) {
            trig.tick().await;
            let comp = rng.below(4) != 0;
            let (table, rows) = if comp { (T_COMP, &mut m.0) } else { (T_RED, &mut m.1) };
            let pick = (!rows.is_empty())
                .then(|| *rows.keys().nth(rng.below(rows.len() as u64) as usize).unwrap());
            let r = match (rng.below(10), pick) {
                (0..=4, _) | (_, None) => {
                    let id = next_id;
                    next_id += 1;
                    let row = row_of(&mut rng);
                    let r = insert(&e, &trx, table, id, &row).await;
                    rows.insert(id, row);
                    r
                }
                (5..=7, Some(id)) => {
                    let mut row = rows[&id].clone();
                    match rng.below(3) {
                        0 => row.0 = v_of(&mut rng),
                        1 => row.1 = b_of(&mut rng),
                        _ => row = row_of(&mut rng),
                    }
                    let r = update(&e, &trx, table, id, &row).await;
                    rows.insert(id, row);
                    r
                }
                (_, Some(id)) => {
                    let r = delete(&e, &trx, table, id).await;
                    rows.remove(&id);
                    r
                }
            };
            match r {
                Ok(()) => {}
                // The transaction was rolled back.
                Err(err) if is_conflict(&err) => {
                    conflict = true;
                    break;
                }
                Err(err) => panic!("task {k}: {err:?}"),
            }
            if trig.io.crashed() {
                // Open at the crash.
                std::mem::forget(trx);
                return out;
            }
        }
        if conflict || rng.below(5) == 0 {
            trx.rollback().await.unwrap();
            continue;
        }
        trx.commit().await.unwrap();
        if trig.io.crashed() {
            out.alt = Some(m);
            break;
        }
        out.committed = m;
    }
    out
}

/// Runs `f` in a DDL transaction (exclusive schema lock).
async fn ddl<F>(e: &Engine, f: F) -> Result<()>
where
    F: AsyncFnOnce(&Trx) -> Result<()>,
{
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await?;
    trx.schema_lock_exclusive().await?;
    match f(&trx).await {
        Ok(()) => trx.commit().await,
        Err(err) => {
            trx.rollback().await?;
            Err(err)
        }
    }
}

/// The DDL task.
async fn ddl_task(e: Engine, trig: Arc<Trigger>, seed: u64) -> Outcome<DdlState> {
    let mut rng = Rng::new(seed ^ 0xDD1);
    let mut out: Outcome<DdlState> = Outcome::default();
    let mut n_created = 0;
    for _ in 0..DDL_STEPS {
        if trig.io.crashed() {
            break;
        }
        trig.tick().await;
        let mut m = out.committed.clone();
        let names: Vec<String> = m.keys().cloned().collect();
        let pick = (!names.is_empty()).then(|| names[rng.below(names.len() as u64) as usize].clone());
        match (rng.below(6), pick) {
            (0..=2, _) | (_, None) => {
                // CREATE TABLE, alternately in a file of its own and in
                // the system tablespace, then rows.
                let name = format!("db/d{n_created}");
                let fmt = if n_created % 3 == 1 { TblFmt::Redundant } else { TblFmt::Compact };
                e.cfg_set("file_per_table", CfgValue::Bool(n_created % 2 == 0)).unwrap();
                n_created += 1;
                ddl(&e, async |trx| create_table(trx, &name, fmt).await).await.unwrap();
                m.insert(name.clone(), (["by_v".to_owned()].into(), Rows::new()));
                if trig.io.crashed() {
                    out.alt = Some(m);
                    break;
                }
                out.committed = m.clone();
                let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
                let rows = &mut m.get_mut(&name).unwrap().1;
                for id in 0..10 + rng.below(40) as u32 {
                    let row = row_of(&mut rng);
                    insert(&e, &trx, &name, id, &row).await.unwrap();
                    rows.insert(id, row);
                }
                if trig.io.crashed() {
                    std::mem::forget(trx);
                    break;
                }
                trx.commit().await.unwrap();
            }
            (3..=4, Some(name)) if !m[&name].0.contains("by_v10") => {
                // CREATE INDEX on a table with rows.
                ddl(&e, async |trx| {
                    let mut idx = trx.index_schema_create("by_v10", &name).await?;
                    idx.add_col("v", 10)?;
                    trx.index_create(&idx).await.map(drop)
                })
                .await
                .unwrap();
                m.get_mut(&name).unwrap().0.insert("by_v10".to_owned());
            }
            (_, Some(name)) => {
                ddl(&e, async |trx| trx.table_drop(&name).await).await.unwrap();
                m.remove(&name);
            }
        }
        if trig.io.crashed() {
            out.alt = Some(m);
            break;
        }
        out.committed = m;
    }
    out
}

/// Checks the state after recovery against the task outcomes.
async fn verify(e: &Engine, base: &(Rows, Rows), dml: &[Outcome<DmlState>], ddl: &Outcome<DdlState>, ctx: &str) {
    let comp = check_table(e, T_COMP).await.0;
    let red = check_table(e, T_RED).await.0;
    for (k, o) in dml.iter().enumerate() {
        let k = k as u32;
        let part = |t: &str, rows: &Rows| -> Rows {
            rows.iter().filter(|(id, _)| owner(t, **id) == k).map(|(a, b)| (*a, b.clone())).collect()
        };
        let got = (part(T_COMP, &comp), part(T_RED, &red));
        let ok = got == o.committed || o.alt.as_ref() == Some(&got);
        assert!(
            ok,
            "{ctx}: task {k}: {}+{} rows, committed {}+{}, alt {:?}",
            got.0.len(),
            got.1.len(),
            o.committed.0.len(),
            o.committed.1.len(),
            o.alt.as_ref().map(|a| (a.0.len(), a.1.len()))
        );
    }
    // Nobody else's rows.
    let owned = |t: &str, id: u32| owner(t, id) < DML_TASKS;
    assert!(comp.keys().all(|id| owned(T_COMP, *id)) && red.keys().all(|id| owned(T_RED, *id)), "{ctx}");
    let _ = base;
    let mut got = DdlState::new();
    for name in list_tables(e).await {
        if name == T_COMP || name == T_RED {
            continue;
        }
        let (rows, idx) = check_table(e, &name).await;
        got.insert(name, (idx, rows));
    }
    let ok = got == ddl.committed || ddl.alt.as_ref() == Some(&got);
    assert!(
        ok,
        "{ctx}: DDL tables {:?}, committed {:?}, alt {:?}",
        got.iter().map(|(n, (i, r))| (n, i, r.len())).collect::<Vec<_>>(),
        ddl.committed.iter().map(|(n, (i, r))| (n, i, r.len())).collect::<Vec<_>>(),
        ddl.alt.as_ref().map(|a| a.iter().map(|(n, (i, r))| (n.clone(), i.clone(), r.len())).collect::<Vec<_>>())
    );
}

/// One crash case; returns a summary line and the inserts the insert
/// buffer took before the crash.
async fn crash_case(imp: PoolImpl, template: &Path, base: &(Rows, Rows), seed: u64) -> (String, u64) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    copy_dir(template, &dir);
    let io = CrashIo::new();
    let e = Engine::startup_on(config_in(&dir), Some("Barracuda"), Some(imp), Some(io.backend()))
        .await
        .unwrap();
    let srv = e.srv().unwrap().clone();
    let ibuf_before = srv.ibuf.data().n_inserts;
    let mut rng = Rng::new(seed);
    // About DML_TASKS * DML_ROUNDS * 3.5 + DDL_STEPS ticks in all.
    let total = u64::from(DML_TASKS * DML_ROUNDS) * 7 / 2 + u64::from(DDL_STEPS);
    let trig = Arc::new(Trigger { io: io.clone(), ops: AtomicU64::new(0), at: 1 + rng.below(total), seed, srv: srv.clone() });
    let mut handles = Vec::new();
    for k in 0..DML_TASKS {
        let part = |t: &str, rows: &Rows| -> Rows {
            rows.iter().filter(|(id, _)| owner(t, **id) == k).map(|(a, b)| (*a, b.clone())).collect()
        };
        let start = (part(T_COMP, &base.0), part(T_RED, &base.1));
        handles.push(tokio::spawn(dml_task(e.clone(), trig.clone(), k, seed, start)));
    }
    let ddl_h = tokio::spawn(ddl_task(e.clone(), trig.clone(), seed));
    let mut dml = Vec::new();
    for h in handles {
        dml.push(h.await.unwrap());
    }
    let ddl_out = ddl_h.await.unwrap();
    if !io.crashed() {
        io.crash_now();
    }
    let ibuf = srv.ibuf.data().n_inserts - ibuf_before;
    let stats = io.stats();
    let (ticks, at) = (trig.ops.load(Ordering::SeqCst), trig.at);
    drop(trig);
    drop(srv);
    // Whatever the engine does from now on is lost.
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    io.discard_volatile_files();

    let ctx = format!("{imp:?} seed {seed}");
    let start = |dir: &Path| Engine::startup_with_pool(config_in(dir), Some("Barracuda"), Some(imp));
    let e = start(&dir).await.unwrap_or_else(|err| panic!("{ctx}: restart: {err:?}"));
    e.srv().unwrap().wait_rollback_recovered().await.unwrap();
    verify(&e, base, &dml, &ddl_out, &ctx).await;
    // The engine keeps working.
    let row = (b"00000000after".to_vec(), Some(vec![7u8; 20_000]));
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    insert(&e, &trx, T_COMP, 3 * NEW_IDS + 999_999, &row).await.unwrap();
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    // A normal shutdown leaves nothing to recover.
    let e = start(&dir).await.unwrap();
    let rows = check_table(&e, T_COMP).await.0;
    assert_eq!(rows.get(&(3 * NEW_IDS + 999_999)), Some(&row), "{ctx}");
    check_table(&e, T_RED).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let line = format!(
        "{ctx}: crash armed at tick {at} of {ticks}, {} writes, torn {:?}{}, {} lost, {ibuf} ibuf inserts, {} interrupted commits",
        stats.writes,
        stats.torn,
        if stats.torn_log { " (log)" } else { "" },
        stats.lost,
        dml.iter().filter(|o| o.alt.is_some()).count() + usize::from(ddl_out.alt.is_some()),
    );
    (line, ibuf)
}

async fn crash_matrix(imp: PoolImpl) {
    let tmp = tempfile::tempdir().unwrap();
    let template = tmp.path().join("template");
    std::fs::create_dir_all(&template).unwrap();
    let base = prepare(&template).await;
    let mut ibuf = 0;
    for seed in 1..=8 {
        let (line, n) = crash_case(imp, &template, &base, seed).await;
        println!("{line}");
        ibuf += n;
    }
    assert!(ibuf > 0, "{imp:?}: the insert buffer was never used");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_crash_recovery_on_the_hash_pool() {
    crash_matrix(PoolImpl::Hash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_crash_recovery_on_the_vm_pool() {
    crash_matrix(PoolImpl::VmCache).await;
}
