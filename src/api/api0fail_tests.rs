//! Random DDL in which single reads fail and calls are dropped. A statement
//! that fails has done nothing, a transaction can always be ended, and after
//! each one the tables, files, rows, indexes and the constraint are those of
//! the last commit.
//!
//! `INNODB_DDL_SEED` is the first seed, `INNODB_DDL_SEEDS` the number of them,
//! and `INNODB_DDL_TRACE=1` prints every step.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::poll_fn,
    path::Path,
    pin::pin,
    task::Poll,
    time::Duration,
};

use rstest::rstest;

use super::{
    api0ddl::pack_index_id,
    api0force_tests::{Db, POOL, Rows, copy, start_as_asked, value},
    *,
};
use crate::{
    dict::dict0crea::ForeignKeySpec,
    srv::srv0dict::SrvDdl,
    tests::test0rules::{Plant, plant},
};

/// A table of [`random_ddl_and_failed_reads`].
#[derive(Clone, Debug, PartialEq)]
struct Tab {
    rows: Rows,
    indexes: BTreeSet<&'static str>,
    /// `Some(true)` for the parent of the constraint on `v`.
    parent: Option<bool>,
}

type Tabs = BTreeMap<String, Tab>;

const SECS: [&str; 3] = ["by_v", "by_w", "by_x"];
const NAMES: [&str; 6] = ["db/a", "db/b", "db/c", "db/d", "db/e", "db/f"];

struct Dice(u64);

impl Dice {
    fn roll(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

fn schema_of(name: &str) -> TableSchema {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 400).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    s
}

/// `db/a` and `db/b` with a constraint from `b.v` to `a.v`, `db/c`, and
/// `db/big`, which is larger than the pool.
async fn files_for_random_ddl() -> (tempfile::TempDir, Tabs) {
    let dir = tempfile::tempdir().unwrap();
    let db = start_as_asked(dir.path(), POOL, true).await.unwrap();
    db.engine.database_create("db").await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    for t in ["db/a", "db/b", "db/c", "db/big"] {
        trx.table_create(&schema_of(t)).await.unwrap();
    }
    trx.commit().await.unwrap();
    let mut tabs = Tabs::new();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    for (t, parent) in
        [("db/a", Some(true)), ("db/b", Some(false)), ("db/c", None)]
    {
        let rows: Rows = (0..60).map(|id| (id, value(id, 0))).collect();
        for (id, v) in &rows {
            db.insert_into(t, &trx, *id, v).await.unwrap();
        }
        let indexes = ["by_v"].into();
        tabs.insert(t.into(), Tab { rows, indexes, parent });
    }
    for id in 0..3000 {
        db.insert_into("db/big", &trx, id, &value(id, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    let srv = db.engine.srv().unwrap().clone();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    {
        let ops = SrvDdl::new(&srv, trx.itrx().unwrap()).await.unwrap();
        let taken = trx.take_latch();
        let spec = ForeignKeySpec::new(&["v"], "db/a", &["v"]);
        ops.ddl()
            .add_foreign_constraints(
                taken.get().unwrap(),
                &ops.dtrx,
                b"db/b",
                &[spec],
            )
            .await
            .unwrap();
    }
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
    (dir, tabs)
}

async fn read_rows(db: &Db, table: &str, index: &str) -> Result<Rows> {
    let trx = db.engine.trx_begin(TrxLevel::RepeatableRead).await?;
    read_rows_in(db, &trx, table, index).await
}

async fn read_rows_in(
    db: &Db,
    trx: &Trx,
    table: &str,
    index: &str,
) -> Result<Rows> {
    let t = db.engine.open_table(table, Some(trx)).await?;
    let mut c = t.open_index_using_name(index).await?;
    c.set_cluster_access();
    let mut found = Rows::new();
    let mut r = c.first().await;
    loop {
        match r {
            Err(e) if e.code() == DbErr::EndOfIndex => return Ok(found),
            r => r?,
        }
        let mut t = c.clust_read_tuple_create();
        c.read_row(&mut t).await?;
        let v = t.col_get_value(1)?.unwrap().to_vec();
        let id = t.read_u32(0)?.unwrap();
        assert!(found.insert(id, String::from_utf8(v).unwrap()).is_none());
        r = c.next().await;
    }
}

/// Whether tables, files, indexes, rows and the constraint are those of
/// `tabs`.
async fn differs(db: &Db, dir: &Path, tabs: &Tabs) -> Option<String> {
    let mut want: Vec<_> = tabs.keys().map(|t| format!("{t}.ibd")).collect();
    want.push("db/big.ibd".into());
    want.sort();
    // The background task tries again to delete the file of a dropped table.
    let mut found = Vec::new();
    for _ in 0..40 {
        found = std::fs::read_dir(dir.join("db"))
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .filter(|f| f.ends_with(".ibd"))
            .map(|f| format!("db/{f}"))
            .collect();
        found.sort();
        if found == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if found != want {
        return Some(format!("files {found:?}, not {want:?}"));
    }
    for name in NAMES {
        let Some(t) = tabs.get(name) else {
            if db.engine.open_table(name, None).await.is_ok() {
                return Some(format!("{name} is there"));
            }
            continue;
        };
        match read_rows(db, name, "PRIMARY").await {
            Ok(r) if r == t.rows => {}
            Ok(r) => {
                return Some(format!(
                    "{name}: {} rows, not {}",
                    r.len(),
                    t.rows.len()
                ));
            }
            Err(e) => return Some(format!("{name}: {e:?}")),
        }
        for i in SECS {
            let r = read_rows(db, name, i).await;
            match (r, t.indexes.contains(i)) {
                (Ok(r), true) if r == t.rows => {}
                (Err(e), false) if e.code() != DbErr::Corruption => {}
                (r, want) => {
                    let r = r.map(|r| r.len());
                    return Some(format!("{name}.{i} ({want}): {r:?}"));
                }
            }
        }
        if t.parent == Some(false) {
            let trx = db.begin(TrxLevel::RepeatableRead).await;
            let r = db.insert_into(name, &trx, 70_000, "no parent").await;
            let code = r.err().map(|e| e.code());
            if let Err(e) = trx.rollback().await {
                return Some(format!("{name}: rollback: {e:?}"));
            }
            if code != Some(DbErr::NoReferencedRow) {
                return Some(format!("{name}: no constraint, {code:?}"));
            }
        }
    }
    None
}

/// What a run did. With `INNODB_DDL_TRACE` it is printed at once.
struct Trace(Vec<String>);

impl Trace {
    fn push(&mut self, s: String) {
        if std::env::var_os("INNODB_DDL_TRACE").is_some() {
            println!("{s}");
        }
        self.0.push(s);
    }
}

#[derive(Debug, Clone)]
enum Op {
    Insert(String, u32, String),
    Create(String),
    Rename(String, String),
    Drop(String),
    CreateIndex(String, &'static str),
    DropIndex(String, &'static str),
    /// Commits the transaction, too.
    Truncate(String),
}

async fn run_op(db: &Db, trx: &Trx, op: &Op) -> Result<()> {
    match op {
        Op::Insert(t, id, v) => db.insert_into(t, trx, *id, v).await,
        Op::Create(t) => trx.table_create(&schema_of(t)).await.map(|_| ()),
        Op::Rename(a, b) => trx.table_rename(a, b).await,
        Op::Drop(t) => trx.table_drop(t).await,
        Op::CreateIndex(t, i) => {
            let mut s = trx.index_schema_create(i, t).await?;
            s.add_col("v", 0)?;
            trx.index_create(&s).await.map(|_| ())
        }
        Op::DropIndex(t, i) => {
            drop(db.engine.open_table(t, Some(trx)).await?);
            let dict = &db.engine.srv().unwrap().dict;
            let t = dict.table_check_if_in_cache(t.as_bytes()).unwrap();
            let i = i.as_bytes();
            // A dropped index of that name can still be there.
            let i = t
                .indexes
                .iter()
                .find(|x| x.name.as_bytes() == i && !x.to_be_dropped);
            let id = pack_index_id(t.id, i.unwrap().id)?;
            trx.index_drop(IndexId(id)).await
        }
        Op::Truncate(t) => {
            let c = db.engine.open_table(t, Some(trx)).await?;
            c.truncate().await.map(|_| ())
        }
    }
}

fn apply(tabs: &mut Tabs, op: &Op) {
    match op {
        Op::Insert(t, id, v) => {
            tabs.get_mut(t).unwrap().rows.insert(*id, v.clone());
        }
        Op::Create(t) => {
            let indexes = ["by_v"].into();
            let t0 = Tab { rows: Rows::new(), indexes, parent: None };
            tabs.insert(t.clone(), t0);
        }
        Op::Rename(a, b) => {
            let t = tabs.remove(a).unwrap();
            tabs.insert(b.clone(), t);
        }
        Op::Drop(t) => {
            tabs.remove(t);
        }
        Op::CreateIndex(t, i) => {
            tabs.get_mut(t).unwrap().indexes.insert(i);
        }
        Op::DropIndex(t, i) => {
            tabs.get_mut(t).unwrap().indexes.remove(i);
        }
        Op::Truncate(t) => tabs.get_mut(t).unwrap().rows.clear(),
    }
}

fn random_op(d: &mut Dice, tabs: &Tabs, next: &mut u32) -> Op {
    loop {
        let names: Vec<&String> = tabs.keys().collect();
        let t = names[d.roll(names.len() as u64) as usize].clone();
        let tab = &tabs[&t];
        let i = SECS[d.roll(3) as usize];
        let other = NAMES[d.roll(6) as usize].to_owned();
        match d.roll(8) {
            0 | 1 if tab.parent != Some(false) => {
                *next += 1;
                return Op::Insert(t, *next, value(*next, 1));
            }
            2 if !tabs.contains_key(&other) => return Op::Create(other),
            3 if !tabs.contains_key(&other) => return Op::Rename(t, other),
            4 if !tab.indexes.contains(i) => return Op::CreateIndex(t, i),
            5 if tab.indexes.contains(i)
                && (tab.parent.is_none() || tab.indexes.len() > 1) =>
            {
                return Op::DropIndex(t, i);
            }
            6 if tabs.len() > 1 && tab.parent != Some(true) => {
                return Op::Drop(t);
            }
            7 if tab.parent != Some(true) => return Op::Truncate(t),
            _ => {}
        }
    }
}

/// How often something happened in a run.
#[derive(Debug, Default)]
struct Counts {
    failed: u32,
    failed_ends: u32,
    stops: u32,
    commits: u32,
    restarts: u32,
    dropped: u32,
    truncates: u32,
}

/// Random transactions with DDL, in which single reads fail. A statement that
/// gets the error is undone, and the transaction goes on or can be rolled
/// back. If the engine stops, a restart finds the last commit.
async fn random_ddl_and_failed_reads(
    files: &Path,
    tabs: &Tabs,
    seed: u64,
    redo_log: bool,
) -> std::result::Result<Counts, String> {
    let dir = copy(files);
    let mut d = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut next = 1000;
    let mut tabs = tabs.clone();
    let mut trace = Trace(Vec::new());
    let mut n = Counts::default();
    let mut db = start_as_asked(dir.path(), 64 << 14, redo_log).await.unwrap();
    db.io.suspend();
    for round in 0..12 {
        let mut now = tabs.clone();
        let mut saved: Option<Tabs> = None;
        // The tables if a TRUNCATE has committed the transaction, although it
        // was dropped or got an error.
        let mut truncated: Option<Tabs> = None;
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        trx.schema_lock_exclusive().await.unwrap();
        trace.push(format!("begin {round}"));
        for _ in 0..1 + d.roll(6) {
            if trx.state() != TrxState::Active {
                break;
            }
            let what = d.roll(8);
            if d.roll(3) > 0 {
                let _ = read_rows_in(&db, &trx, "db/big", "PRIMARY").await;
            }
            db.io.fail_read(match d.roll(2) {
                0 => d.roll(30),
                _ => u64::MAX,
            });
            if what == 0 {
                let r = trx.savepoint_take(b"s").await;
                trace.push(format!("savepoint {r:?}"));
                if r.is_ok() {
                    saved = Some(now.clone());
                }
                continue;
            }
            if what == 1
                && let Some(s) = &saved
            {
                let mut r = trx.savepoint_rollback(Some(b"s")).await;
                trace.push(format!("back {r:?}"));
                if r.is_err() {
                    db.io.fail_read(u64::MAX);
                    r = trx.savepoint_rollback(Some(b"s")).await;
                    trace.push(format!("back again {r:?}"));
                }
                if r.is_err() {
                    break;
                }
                now = s.clone();
                continue;
            }
            let op = random_op(&mut d, &now, &mut next);
            trace.push(format!("{op:?}"));
            // Every operation on a file is a point where the call can be
            // dropped.
            let ddl = !matches!(op, Op::Insert(..));
            let truncate = matches!(op, Op::Truncate(_));
            if truncate {
                let mut t = now.clone();
                apply(&mut t, &op);
                truncated = Some(t);
            }
            let r = if ddl && d.roll(5) == 0 {
                let mut call = pin!(run_op(&db, &trx, &op));
                let mut left = d.roll(60);
                poll_fn(|cx| {
                    let r = call.as_mut().poll(cx);
                    left = left.saturating_sub(1);
                    match r {
                        Poll::Pending if left == 0 => Poll::Ready(None),
                        r => r.map(Some),
                    }
                })
                .await
            } else {
                Some(run_op(&db, &trx, &op).await)
            };
            let Some(r) = r else {
                n.dropped += 1;
                trace.push("  dropped".into());
                // Its undo is over when the next call has its turn.
                let r = trx.savepoint_take(b"t").await;
                let failed = db.io.read_failed();
                trace.push(format!("  {r:?} {failed}"));
                if r.is_err() && failed {
                    n.failed += 1;
                }
                if truncate {
                    break;
                }
                continue;
            };
            let failed = db.io.read_failed();
            trace.push(format!("  {r:?} {failed}"));
            match &r {
                Ok(()) => apply(&mut now, &op),
                Err(e) if !failed => {
                    // An earlier failure can have left something to undo.
                    if n.failed == 0 {
                        return Err(format!("{e:?} without a failed read"));
                    }
                }
                Err(_) => n.failed += 1,
            }
            if truncate && r.is_ok() {
                n.truncates += 1;
                tabs = now.clone();
                break;
            }
            if truncate && trx.state() != TrxState::Active {
                // All of it is undone or committed.
                now = tabs.clone();
                break;
            }
            if truncate {
                truncated = None;
            }
        }
        if d.roll(2) == 0 {
            let _ = read_rows_in(&db, &trx, "db/big", "PRIMARY").await;
        }
        db.io.fail_read(match d.roll(3) {
            0 => u64::MAX,
            _ => d.roll(20),
        });
        let mut either = None;
        trace.push("end".into());
        match d.roll(4) {
            0 | 1 => {
                let r = trx.commit().await;
                trace.push(format!("commit {r:?}"));
                match r {
                    Ok(()) => {
                        tabs = now;
                        n.commits += 1;
                    }
                    Err(_) => {
                        n.failed_ends += 1;
                        either = Some(now);
                    }
                }
            }
            2 => {
                let r = trx.rollback().await;
                trace.push(format!("rollback {r:?}"));
                n.failed_ends += u32::from(r.is_err());
            }
            _ => {
                trace.push("drop".into());
                drop(trx);
            }
        }
        let srv = db.engine.srv().unwrap().clone();
        for i in 0.. {
            if srv.trx_sys.trx_list().is_empty()
                || srv.fil.flush(0).await.is_err()
            {
                break;
            }
            if i == 500 {
                let log = trace.0.join("\n");
                let locks = srv.lock_sys.n_locks();
                let open = srv.trx_sys.trx_list();
                return Err(format!(
                    "a transaction stays open: {open:?}, {locks} locks\n{log}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        db.io.fail_read(u64::MAX);
        let stopped = srv.fil.flush(0).await.is_err();
        drop(srv);
        n.stops += u32::from(stopped);
        if !stopped
            && let Some(t) = &truncated
            && differs(&db, dir.path(), &tabs).await.is_some()
        {
            tabs = t.clone();
        }
        if !stopped && let Some(e) = differs(&db, dir.path(), &tabs).await {
            let log = trace.0.join("\n");
            return Err(format!("{e}\n{log}"));
        }
        if stopped || d.roll(4) == 0 {
            n.restarts += 1;
            let crash = stopped || d.roll(2) == 0;
            trace.push(format!("restart, crash {crash}"));
            if stopped && !redo_log {
                // The shutdown can't make the files whole.
                if db.shutdown().await.is_ok() {
                    let log = trace.0.join("\n");
                    return Err(format!("a shutdown after a stop\n{log}"));
                }
            } else if crash {
                db.crash().await;
            } else if let Err(e) = db.shutdown().await {
                let log = trace.0.join("\n");
                return Err(format!("shutdown: {e:?}\n{log}"));
            }
            let r = start_as_asked(dir.path(), 64 << 14, redo_log).await;
            if crash && !redo_log {
                // The files can miss anything, and the start says so.
                return match r {
                    Err(e) if e.code() == DbErr::Corruption => Ok(n),
                    r => Err(format!(
                        "a start after a crash: {:?}\n{}",
                        r.err(),
                        trace.0.join("\n")
                    )),
                };
            }
            db = match r {
                Ok(db) => db,
                Err(e) => {
                    let log = trace.0.join("\n");
                    return Err(format!("start: {e:?}\n{log}"));
                }
            };
            db.io.suspend();
            let _ = db.recovered().await;
            if let Some(e) = differs(&db, dir.path(), &tabs).await {
                let mut found = false;
                for t in either.into_iter().chain(truncated) {
                    if stopped
                        && !found
                        && differs(&db, dir.path(), &t).await.is_none()
                    {
                        (tabs, found) = (t, true);
                    }
                }
                if !found {
                    let log = trace.0.join("\n");
                    return Err(format!("after a restart: {e}\n{log}"));
                }
            }
        }
    }
    db.shutdown().await.map_err(|e| format!("the end: {e:?}"))?;
    Ok(n)
}

async fn run_seeds(redo_log: bool, seeds: u64) -> Vec<u64> {
    let get = |k: &str, or: u64| {
        std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(or)
    };
    let (files, tabs) = files_for_random_ddl().await;
    let first = get("INNODB_DDL_SEED", 1);
    let mut bad = Vec::new();
    for seed in first..first + get("INNODB_DDL_SEEDS", seeds) {
        let run =
            random_ddl_and_failed_reads(files.path(), &tabs, seed, redo_log);
        match run.await {
            Ok(n) => println!("seed {seed}: {n:?}"),
            Err(e) => {
                println!("== seed {seed}: {e}");
                bad.push(seed);
            }
        }
    }
    bad
}

#[rstest]
#[tokio::test]
async fn failed_reads_meet_random_ddl(#[values(true, false)] redo_log: bool) {
    let bad = run_seeds(redo_log, 2).await;
    assert!(bad.is_empty(), "seeds {bad:?}");
}

/// The dictionary isn't loaded again after an undone DDL.
#[tokio::test]
async fn a_planted_mistake_is_found_by_random_ddl() {
    plant(Some(Plant::DefinitionNotReloaded));
    let bad = run_seeds(true, 2).await;
    plant(None);
    assert!(!bad.is_empty());
}

/// One read fails in a CREATE DATABASE whose directory was still to be
/// deleted. It leaves no transaction behind, and the next one works.
#[tokio::test]
async fn a_database_create_and_one_failed_read() {
    let (files, _) = files_for_random_ddl().await;
    let mut bad = Vec::new();
    for n in 0..40 {
        let dir = copy(files.path());
        let db = start_as_asked(dir.path(), 64 << 14, true).await.unwrap();
        let srv = db.engine.srv().unwrap().clone();
        db.engine.database_create("x").await.unwrap();
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&schema_of("x/t")).await.unwrap();
        trx.commit().await.unwrap();
        let c = db.engine.open_table("x/t", None).await.unwrap();
        db.engine.database_drop("x").await.unwrap();
        // The pages of the system tables leave the pool.
        let other = db.begin(TrxLevel::RepeatableRead).await;
        for id in 3000..6000 {
            let v = value(id, 0);
            db.insert_into("db/big", &other, id, &v).await.unwrap();
        }
        other.commit().await.unwrap();
        db.io.fail_read(n);
        let r = db.engine.database_create("x").await;
        let failed = db.io.read_failed();
        // Only the first one meets it, also if it has read fewer pages.
        db.io.fail_read(u64::MAX);
        let mut open = true;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            open = !srv.trx_sys.trx_list().is_empty();
            if !open {
                break;
            }
        }
        let again = db.engine.database_create("x").await;
        println!("read {n} {failed}: {r:?}, open {open}, {again:?}");
        if open || again.is_err() {
            bad.push(n);
        }
        drop(c);
        let _ = db.shutdown().await;
        if !failed {
            break;
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
