//! Round trips of whole databases between the original Embedded InnoDB
//! 1.0.6 C library and our engine (`innodb::api`), both ways, through
//! clean and unclean shutdowns on each side, with our engine on both
//! buffer pool implementations.
//!
//! Two tables, COMPACT and REDUNDANT: an `INT UNSIGNED` key, a `VARBINARY`
//! with a prefix secondary index and a `BLOB` (NULL, short, or several
//! pages). Every step of a chain runs a deterministic round of inserts,
//! updates (`BLOB`s replaced, kept, set to NULL) and deletes, commits it,
//! and may leave the next round open in a transaction when it stops
//! uncleanly: the C engine is aborted, our engine is shut down with
//! `IB_SHUTDOWN_NO_BUFPOOL_FLUSH` (only the log is written; the next
//! start runs crash recovery) with its transaction still open. Each step
//! first reads every row through both indexes with a consistent read
//! (while the rollback of the recovered transactions may still be
//! running) and checks them against the model of the committed rounds;
//! our engine also validates every tree (`btr_validate_index`) and
//! tablespace (`fsp_validate`).
//!
//! - **C first:** C creates the tables and crashes; we recover, write and
//!   crash; C recovers, writes and shuts down cleanly; we open, check,
//!   write and shut down cleanly; C checks.
//! - **Ours first:** we create the database and tables and crash; C
//!   recovers, writes and crashes; we recover, write and shut down
//!   cleanly; C checks, writes and shuts down cleanly; we check.
//!
//! Every C step runs in a child process (this test binary re-executed),
//! because the C engine starts once per process.
//!
//! Our engine creates 64 rollback segments, so C works on files with undo logs
//! in several of them.
//!
//! Key format: "C first" runs with every one ([`FORMATS`]), as the C
//! engine creates the indexes, which stay typed. "Ours first" runs with the
//! typed one ([`TYPED`]) only, because the C engine opens the indexes we
//! create.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_roundtrip -- --nocapture
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    collections::BTreeMap, io::Write as _, path::Path, process::Command,
    time::Duration,
};

use harness::formats::{FORMATS, TYPED, rerun_in};
use innodb::{
    api::{
        ColAttr as RColAttr, ColType as RColType, Config, Cursor as RCursor,
        DbErr, Engine, Error, LckMode, ShutdownMode, SrchMode, TableSchema,
        TblFmt, TrxLevel as RTrxLevel,
    },
    buf::pool::PoolImpl,
    fut::{
        fut0fut::{FilePages, waiting},
        fut0lst::FilAddr,
    },
    page::page0types::PageWrite,
    trx::{
        trx0rseg::RsegHeader,
        trx0undo::{TRX_UNDO_DEL_MARKS, TRX_UNDO_HISTORY_NODE},
    },
};
use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, LockMode, Oracle, SearchMode,
    TableFormat, TrxLevel,
};

const ROLE_ENV: &str = "ROUNDTRIP_ORACLE_ROLE";
const ARGS_ENV: &str = "ROUNDTRIP_ORACLE_ARGS";
/// The database of the tables.
const DB: &str = "rt";
/// The oracle's files (oracle/innodb-oracle/src/lib.rs).
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
/// Rows of the first round.
const N: u32 = 300;

const TABLES: [&str; 2] = ["t_comp", "t_red"];

fn table(t: &str) -> String {
    format!("{DB}/{t}")
}

// ---------------------------------------------------------------------
// Rows and rounds, the same on both sides.

/// A row: `(v, b)`.
type Row = (Vec<u8>, Option<Vec<u8>>);
type Model = BTreeMap<u32, Row>;

fn v_of(id: u32, round: u32) -> Vec<u8> {
    let len =
        (id.wrapping_mul(2654435761).wrapping_add(round * 97) % 280) as usize;
    (0..len)
        .map(|i| b'a' + ((id as usize + i + round as usize) % 26) as u8)
        .collect()
}

fn b_of(id: u32, round: u32) -> Option<Vec<u8>> {
    if (id + round) % 3 == 1 {
        return None;
    }
    let len = if (id + round) % 11 == 0 {
        20_000 + id as usize % 1000 * 7
    } else {
        (id as usize * 13 + round as usize) % 200
    };
    Some(
        (0..len)
            .map(|i| ((i * 31 + id as usize + round as usize * 7) % 251) as u8)
            .collect(),
    )
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Insert(u32, u32),
    /// `(id, round, keep_v)`: `keep_v` changes only the `BLOB`.
    Update(u32, u32, bool),
    Delete(u32),
}

/// Round `round` on a table whose rows are `model`.
fn ops_for(model: &Model, round: u32) -> Vec<Op> {
    if round == 0 {
        // Scattered insert order.
        return (0..N).map(|i| Op::Insert(i * 7 % N, 0)).collect();
    }
    let ids: Vec<u32> = model.keys().copied().collect();
    let mut ops = Vec::new();
    for (i, &id) in ids.iter().enumerate() {
        let i = i as u32;
        if i % 5 == round % 5 {
            ops.push(Op::Update(id, round, i % 2 == 0));
        } else if i % 9 == round % 9 {
            ops.push(Op::Delete(id));
        }
    }
    for i in 0..40 {
        ops.push(Op::Insert(10_000 * round + i * 3, round));
    }
    ops
}

fn new_row(model: &Model, op: Op) -> Option<Row> {
    match op {
        Op::Insert(id, r) => Some((v_of(id, r), b_of(id, r))),
        Op::Update(id, r, keep_v) => {
            let v = if keep_v { model[&id].0.clone() } else { v_of(id, r) };
            Some((v, b_of(id, r)))
        }
        Op::Delete(_) => None,
    }
}

fn apply(model: &mut Model, ops: &[Op]) {
    for &op in ops {
        match op {
            Op::Insert(id, _) | Op::Update(id, ..) => {
                let r = new_row(model, op).unwrap();
                model.insert(id, r);
            }
            Op::Delete(id) => {
                model.remove(&id);
            }
        }
    }
}

/// A short, stable description of a row, as both sides print it.
fn describe(id: u32, r: &Row) -> String {
    let h = |d: &[u8]| {
        d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
        })
    };
    match &r.1 {
        None => format!("{id} {} {:x} null", r.0.len(), h(&r.0)),
        Some(b) => {
            format!("{id} {} {:x} {} {:x}", r.0.len(), h(&r.0), b.len(), h(b))
        }
    }
}

fn describe_all(m: &Model) -> Vec<String> {
    m.iter().map(|(id, r)| describe(*id, r)).collect()
}

/// What a step does: check the rows against the model of `rounds_before`
/// committed rounds, commit round `commit`, leave round `open` open, and
/// stop cleanly or not.
#[derive(Debug, Clone, Copy)]
struct Step {
    create: bool,
    commit: Option<u32>,
    open: Option<u32>,
    clean: bool,
}

impl Step {
    fn encode(&self) -> String {
        let o = |x: Option<u32>| x.map_or("-".into(), |r| r.to_string());
        format!(
            "{} {} {} {}",
            self.create,
            o(self.commit),
            o(self.open),
            self.clean
        )
    }

    fn decode(s: &str) -> Step {
        let p: Vec<&str> = s.split(' ').collect();
        let o = |x: &str| (x != "-").then(|| x.parse().unwrap());
        Step {
            create: p[0] == "true",
            commit: o(p[1]),
            open: o(p[2]),
            clean: p[3] == "true",
        }
    }
}

// ---------------------------------------------------------------------
// The C side (child processes).

fn c_create_table(o: &Oracle, name: &str, format: TableFormat) {
    let mut sch = o.table_schema(name, format, 0).unwrap();
    sch.add_col(
        "id",
        ColType::Int,
        ColAttr(ColAttr::NOT_NULL.0 | ColAttr::UNSIGNED.0),
        4,
    )
    .unwrap();
    sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 300).unwrap();
    sch.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
    {
        let mut idx = sch.add_index("PRIMARY").unwrap();
        idx.add_col("id", 0).unwrap();
        idx.set_clustered().unwrap();
    }
    {
        let mut idx = sch.add_index("v_idx").unwrap();
        idx.add_col("v", 20).unwrap();
    }
    o.create_table(&sch).unwrap();
}

fn c_fill(tpl: &mut innodb_oracle::Tuple<'_>, id: u32, r: &Row) {
    tpl.write_u32(0, id).unwrap();
    tpl.set_bytes(1, &r.0).unwrap();
    match &r.1 {
        Some(b) => tpl.set_bytes(2, b).unwrap(),
        None => tpl.set_null(2).unwrap(),
    }
}

fn c_seek(crsr: &Cursor<'_>, id: u32) -> Result<(), IbErr> {
    let mut key = crsr.clust_search_tuple();
    key.write_u32(0, id).unwrap();
    let r = crsr.moveto(&key, SearchMode::Ge)?;
    assert_eq!(r, 0, "row {id}");
    Ok(())
}

/// Runs `ops` on table `name` in `trx`.
fn c_run(
    trx: &innodb_oracle::Trx<'_>,
    name: &str,
    model: &Model,
    ops: &[Op],
) -> Result<(), IbErr> {
    let crsr = trx.open_table(name).unwrap();
    crsr.lock(LockMode::IntentionExclusive)?;
    crsr.set_lock_mode(LockMode::Exclusive)?;
    let mut m = model.clone();
    for &op in ops {
        let row = new_row(&m, op);
        match op {
            Op::Insert(id, _) => {
                let mut tpl = crsr.clust_read_tuple();
                c_fill(&mut tpl, id, row.as_ref().unwrap());
                crsr.insert_row(&tpl)?;
            }
            Op::Update(id, ..) => {
                c_seek(&crsr, id)?;
                let mut old = crsr.clust_read_tuple();
                crsr.read_row(&mut old)?;
                let mut new = crsr.clust_read_tuple();
                c_fill(&mut new, id, row.as_ref().unwrap());
                crsr.update_row(&old, &new)?;
            }
            Op::Delete(id) => {
                c_seek(&crsr, id)?;
                crsr.delete_row()?;
            }
        }
        apply(&mut m, &[op]);
    }
    Ok(())
}

/// Reads the rows of `crsr`'s index (a secondary index with cluster
/// access) in index order.
fn c_dump(crsr: &Cursor<'_>) -> Vec<(u32, Row)> {
    let mut out = Vec::new();
    let mut tpl = crsr.clust_read_tuple();
    let done =
        |e: &IbErr| matches!(e, IbErr::RecordNotFound | IbErr::EndOfIndex);
    match crsr.first() {
        Ok(()) => loop {
            match crsr.read_row(&mut tpl) {
                Ok(()) => {}
                Err(e) if done(&e) => break,
                Err(e) => panic!("read_row: {e}"),
            }
            let id = tpl.read_u32(0).unwrap();
            let v = tpl.get_bytes(1).unwrap_or_default();
            out.push((id, (v, tpl.get_bytes(2))));
            match crsr.next() {
                Ok(()) => {}
                Err(e) if done(&e) => break,
                Err(e) => panic!("next: {e}"),
            }
            tpl.clear();
        },
        Err(e) if done(&e) => {}
        Err(e) => panic!("first: {e}"),
    }
    out
}

/// The rows of table `name` through both indexes (consistent read),
/// which must agree.
fn c_rows(o: &Oracle, name: &str) -> Model {
    let trx = o.begin(TrxLevel::RepeatableRead);
    let rows = {
        let crsr = trx.open_table(name).unwrap();
        let rows = c_dump(&crsr);
        let sec = crsr.open_index("v_idx").unwrap();
        sec.set_cluster_access();
        let mut by_v = c_dump(&sec);
        assert!(
            by_v.windows(2).all(|w| w[0].1.0[..w[0].1.0.len().min(20)]
                <= w[1].1.0[..w[1].1.0.len().min(20)]),
            "{name}: v_idx is not in key order"
        );
        by_v.sort_by_key(|r| r.0);
        assert!(by_v == rows, "{name}: the secondary index disagrees");
        rows
    };
    trx.commit().unwrap();
    rows.into_iter().collect()
}

/// A C step: prints the rows it finds, runs its rounds, stops.
fn c_step() {
    let step = Step::decode(&std::env::var(ARGS_ENV).unwrap());
    let o = Oracle::acquire();
    if step.create {
        assert!(o.create_database(DB));
        c_create_table(&o, &table("t_comp"), TableFormat::Compact);
        c_create_table(&o, &table("t_red"), TableFormat::Redundant);
    }
    let mut models = Vec::new();
    for t in TABLES {
        let m = c_rows(&o, &table(t));
        for r in describe_all(&m) {
            println!("ROW {t} {r}");
        }
        models.push(m);
    }
    if let Some(round) = step.commit {
        for (t, m) in TABLES.iter().zip(&mut models) {
            let ops = ops_for(m, round);
            // Rows of the recovered transactions stay locked until their
            // rollback, which runs in the background: retry.
            let mut tries = 0;
            loop {
                let trx = o.begin(TrxLevel::RepeatableRead);
                match c_run(&trx, &table(t), m, &ops) {
                    Ok(()) => {
                        trx.commit().unwrap();
                        break;
                    }
                    Err(IbErr::LockWaitTimeout | IbErr::Deadlock)
                        if tries < 20 =>
                    {
                        let _ = trx.rollback();
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    Err(e) => panic!("{t}: {e}"),
                }
            }
            apply(m, &ops);
        }
    }
    let mut open = Vec::new();
    if let Some(round) = step.open {
        for (t, m) in TABLES.iter().zip(&models) {
            let trx = o.begin(TrxLevel::RepeatableRead);
            c_run(&trx, &table(t), m, &ops_for(m, round)).unwrap();
            open.push(trx);
        }
    }
    if !step.clean {
        // Make the open transactions' redo reach the log files
        // (flush_log_at_trx_commit is 2: written at commit).
        o.begin(TrxLevel::RepeatableRead).commit().unwrap();
        println!("CRASH");
        std::io::stdout().flush().unwrap();
        std::mem::forget(open);
        std::mem::forget(o);
        std::process::abort();
    }
    drop(open);
    println!("DONE");
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child() {
    if std::env::var(ROLE_ENV).as_deref() == Ok("c") {
        c_step();
    }
}

/// Runs a C step on the files in `dir`; returns the rows it found.
fn run_c(dir: &Path, step: Step) -> Vec<Model> {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, "c")
        .env(ARGS_ENV, step.encode())
        .env(innodb_oracle::DATA_DIR_ENV, dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let ok = if step.clean {
        out.status.success() && stdout.contains("DONE")
    } else {
        stdout.contains("CRASH")
    };
    assert!(
        ok,
        "C step {step:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The rows as descriptions, keyed by id.
    TABLES
        .iter()
        .map(|t| {
            let p = format!("ROW {t} ");
            stdout
                .lines()
                .filter_map(|l| {
                    l.find(&p).map(|i| l[i + p.len()..].to_owned())
                })
                .map(|d| (d.split(' ').next().unwrap().parse().unwrap(), d))
                .collect::<BTreeMap<u32, String>>()
        })
        .map(|m| {
            m.into_iter().map(|(id, d)| (id, (d.into_bytes(), None))).collect()
        })
        .collect()
}

/// Whether the rows a C step printed are those of `model`.
fn c_saw(got: &Model, model: &Model) -> bool {
    got.values()
        .map(|r| String::from_utf8(r.0.clone()).unwrap())
        .collect::<Vec<_>>()
        == describe_all(model)
}

// ---------------------------------------------------------------------
// Our side.

fn config_in(dir: &Path) -> Config {
    let mut cfg = Config::new();
    let home = format!("{}/", dir.display());
    cfg.set_text("data_home_dir", &home).unwrap();
    cfg.set_text("log_group_home_dir", &home).unwrap();
    cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
    cfg.set_int("log_files_in_group", 2).unwrap();
    cfg.set_int("log_file_size", 4 << 20).unwrap();
    cfg.set_int("log_buffer_size", 384 << 10).unwrap();
    cfg.set_int("lock_wait_timeout", 2).unwrap();
    cfg.set_bool_on("file_per_table").unwrap();
    cfg
}

async fn r_create(e: &Engine) {
    e.database_create(DB).await.unwrap();
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    for (t, fmt) in [("t_comp", TblFmt::Compact), ("t_red", TblFmt::Redundant)]
    {
        let mut s = TableSchema::new(&table(t), fmt, 0).unwrap();
        s.add_col(
            "id",
            RColType::Int,
            RColAttr::NOT_NULL | RColAttr::UNSIGNED,
            0,
            4,
        )
        .unwrap();
        s.add_col("v", RColType::Varbinary, RColAttr::NONE, 0, 300).unwrap();
        s.add_blob_col("b").unwrap();
        {
            let mut pk = s.add_index("PRIMARY").unwrap();
            pk.add_col("id", 0).unwrap();
            pk.set_clustered();
        }
        s.add_index("v_idx").unwrap().add_col("v", 20).unwrap();
        trx.table_create(&s).await.unwrap();
    }
    trx.commit().await.unwrap();
}

fn r_fill(t: &mut innodb::api::Tuple, id: u32, r: &Row) -> Result<(), Error> {
    t.write_u32(0, id)?;
    t.col_set_value(1, Some(&r.0))?;
    t.col_set_value(2, r.1.as_deref())
}

async fn r_seek(c: &mut RCursor<'_>, id: u32) -> Result<(), Error> {
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, id)?;
    let r = c.moveto(&k, SrchMode::Ge).await.into_result()?;
    assert_eq!(r, 0, "row {id}");
    Ok(())
}

async fn r_run(
    e: &Engine,
    trx: &innodb::api::Trx,
    name: &str,
    model: &Model,
    ops: &[Op],
) -> Result<(), Error> {
    let mut c = e.open_table(name, Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    c.set_lock_mode(LckMode::X).await?;
    let mut m = model.clone();
    for &op in ops {
        let row = new_row(&m, op);
        match op {
            Op::Insert(id, _) => {
                let mut t = c.clust_read_tuple_create();
                r_fill(&mut t, id, row.as_ref().unwrap())?;
                c.insert_row(&t).await?;
            }
            Op::Update(id, ..) => {
                r_seek(&mut c, id).await?;
                let mut old = c.clust_read_tuple_create();
                c.read_row(&mut old).await?;
                let mut new = c.clust_read_tuple_create();
                r_fill(&mut new, id, row.as_ref().unwrap())?;
                c.update_row(&old, &new).await?;
            }
            Op::Delete(id) => {
                r_seek(&mut c, id).await?;
                c.delete_row().await?;
            }
        }
        apply(&mut m, &[op]);
    }
    Ok(())
}

async fn r_scan(
    e: &Engine,
    name: &str,
    index: Option<&str>,
) -> Vec<(u32, Row)> {
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    let mut out = Vec::new();
    {
        let cur = e.open_table(name, Some(&trx)).await.unwrap();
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
            let v = t.col_get_value(1).unwrap().unwrap_or_default().to_vec();
            let b = t.col_get_value(2).unwrap().map(<[u8]>::to_vec);
            out.push((id, (v, b)));
            t.clear();
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert!(
            matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound),
            "{err:?}"
        );
    }
    trx.commit().await.unwrap();
    out
}

/// The rows of `name` through both indexes, which must agree; with
/// `validate`, every tree and the tablespace are checked too.
async fn r_rows(e: &Engine, name: &str, validate: bool) -> Model {
    let rows = r_scan(e, name, None).await;
    let mut by_v = r_scan(e, name, Some("v_idx")).await;
    by_v.sort_by_key(|r| r.0);
    assert!(by_v == rows, "{name}: the secondary index disagrees");
    if validate {
        let srv = e.srv().unwrap();
        let id = e.table_get_id(name).await.unwrap();
        let rt = srv.adapters.row_env().table(id.0).unwrap();
        for index in &rt.indexes {
            let mut io = srv.io.mtr().await.unwrap();
            innodb::btr::btr0btr::btr_validate_index(&mut io, &index.def)
                .await
                .unwrap_or_else(|m| panic!("{name}: {m}"));
        }
        let mut m = srv.io.mtr().await.unwrap();
        waiting(&mut m, |io| {
            innodb::fsp::fsp0fsp::fsp_validate(io, rt.dict.space)
        })
        .await
        .unwrap_or_else(|err| panic!("{name}: fsp_validate {err:?}"));
        m.commit().await.unwrap();
    }
    rows.into_iter().collect()
}

/// One step of ours, like [`c_step`]; returns the rows it found.
async fn r_step(
    dir: &Path,
    imp: PoolImpl,
    step: Step,
    ctx: &str,
) -> Vec<Model> {
    let e = Engine::startup_with_pool(
        config_in(dir),
        Some("Barracuda"),
        Some(imp),
    )
    .await
    .unwrap_or_else(|err| panic!("{ctx}: startup {err:?}"));
    if step.create {
        r_create(&e).await;
    }
    let mut models = Vec::new();
    for t in TABLES {
        models.push(r_rows(&e, &table(t), true).await);
    }
    let found = models.clone();
    if let Some(round) = step.commit {
        for (t, m) in TABLES.iter().zip(&mut models) {
            let ops = ops_for(m, round);
            let mut tries = 0;
            loop {
                let trx =
                    e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
                match r_run(&e, &trx, &table(t), m, &ops).await {
                    Ok(()) => {
                        trx.commit().await.unwrap();
                        break;
                    }
                    Err(err)
                        if matches!(
                            err.code(),
                            DbErr::LockWaitTimeout | DbErr::Deadlock
                        ) && tries < 20 =>
                    {
                        let _ = trx.rollback().await;
                        tries += 1;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    Err(err) => panic!("{ctx} {t}: {err:?}"),
                }
            }
            apply(m, &ops);
            // Our writes read back, trees valid.
            assert!(r_rows(&e, &table(t), true).await == *m, "{ctx} {t}");
        }
    }
    if !step.clean {
        // A full flush and checkpoint, as the master thread makes every
        // few seconds: the trx sys page reaches the disk. 1.0.6 reads
        // `TRX_SYS_TRX_ID_STORE` at startup from a copy of the page
        // cached before recovery (`trx_sys_file_format_max_check` runs
        // before `recv_recovery_from_checkpoint_start`), so it ignores a
        // newer value that is only in the redo log; after a crash of a
        // session that wrote one and never flushed the page, it hands out
        // transaction ids again (and fails with `DB_MISSING_HISTORY`).
        // That holds for a C session as much as for ours.
        let srv = e.srv().unwrap();
        srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
    }
    let mut open = Vec::new();
    if let Some(round) = step.open {
        for (t, m) in TABLES.iter().zip(&models) {
            let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
            r_run(&e, &trx, &table(t), m, &ops_for(m, round)).await.unwrap();
            open.push(trx);
        }
    }
    // C has to find undo logs in several rollback segments.
    let sys = &e.srv().unwrap().trx_sys;
    let mut with_undo = 0;
    for &id in sys.rseg_ids() {
        let rseg = sys.rseg(id).unwrap().lock();
        // It has more than its header page.
        with_undo += usize::from(rseg.curr_size > 1);
    }
    assert_eq!(sys.rseg_ids().len(), 64, "{ctx}");
    assert!(with_undo >= 2 || step.commit.is_none(), "{ctx}: {with_undo}");
    if step.clean {
        for trx in open {
            trx.rollback().await.unwrap();
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    } else {
        // The open transactions stay open: only the log is written.
        std::mem::forget(open);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    }
    found
}

fn check(ctx: &str, who: &str, got: &[Model], want: &[Model], c: bool) {
    for ((t, g), w) in TABLES.iter().zip(got).zip(want) {
        let ok = if c { c_saw(g, w) } else { g == w };
        assert!(
            ok,
            "{ctx}: {who} read {} rows of {t}, expected {}",
            g.len(),
            w.len()
        );
    }
}

/// The models after rounds `rounds` committed in order.
fn models_after(rounds: &[u32]) -> Vec<Model> {
    let mut m = Model::new();
    for &r in rounds {
        let ops = ops_for(&m, r);
        apply(&mut m, &ops);
    }
    vec![m.clone(), m]
}

fn c_first(root: &Path, imp: PoolImpl, rt: &tokio::runtime::Runtime) {
    let ctx = format!("C first, {imp:?}");
    let dir = root.join(format!("c_first_{imp:?}"));
    std::fs::create_dir_all(&dir).unwrap();
    // C creates, commits rounds 0 and 1, crashes with 2 open.
    let got = run_c(
        &dir,
        Step { create: true, commit: Some(0), open: None, clean: true },
    );
    check(&ctx, "C", &got, &models_after(&[]), true);
    let got = run_c(
        &dir,
        Step { create: false, commit: Some(1), open: Some(2), clean: false },
    );
    check(&ctx, "C", &got, &models_after(&[0]), true);
    // We recover, commit 3, crash with 4 open.
    let s =
        Step { create: false, commit: Some(3), open: Some(4), clean: false };
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models_after(&[0, 1]), false);
    // C recovers, commits 5, shuts down.
    let got = run_c(
        &dir,
        Step { create: false, commit: Some(5), open: None, clean: true },
    );
    check(&ctx, "C", &got, &models_after(&[0, 1, 3]), true);
    // We open, commit 6, shut down.
    let s = Step { create: false, commit: Some(6), open: None, clean: true };
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models_after(&[0, 1, 3, 5]), false);
    let got = run_c(
        &dir,
        Step { create: false, commit: None, open: None, clean: true },
    );
    check(&ctx, "C", &got, &models_after(&[0, 1, 3, 5, 6]), true);
    println!(
        "{ctx}: {} rows per table after 5 rounds, through a crash of each engine",
        models_after(&[0, 1, 3, 5, 6])[0].len()
    );
}

fn ours_first(root: &Path, imp: PoolImpl, rt: &tokio::runtime::Runtime) {
    let ctx = format!("ours first, {imp:?}");
    let dir = root.join(format!("ours_first_{imp:?}"));
    std::fs::create_dir_all(&dir).unwrap();
    // We create, commit rounds 0 and 1, crash with 2 open.
    let s = Step { create: true, commit: Some(0), open: None, clean: true };
    rt.block_on(r_step(&dir, imp, s, &ctx));
    let s =
        Step { create: false, commit: Some(1), open: Some(2), clean: false };
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models_after(&[0]), false);
    // C recovers, commits 3, crashes with 4 open.
    let got = run_c(
        &dir,
        Step { create: false, commit: Some(3), open: Some(4), clean: false },
    );
    check(&ctx, "C", &got, &models_after(&[0, 1]), true);
    // We recover, commit 5, shut down.
    let s = Step { create: false, commit: Some(5), open: None, clean: true };
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models_after(&[0, 1, 3]), false);
    // C opens, commits 6, shuts down; we check.
    let got = run_c(
        &dir,
        Step { create: false, commit: Some(6), open: None, clean: true },
    );
    check(&ctx, "C", &got, &models_after(&[0, 1, 3, 5]), true);
    let s = Step { create: false, commit: None, open: None, clean: true };
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models_after(&[0, 1, 3, 5, 6]), false);
    println!(
        "{ctx}: {} rows per table after 5 rounds, through a crash of each engine",
        models_after(&[0, 1, 3, 5, 6])[0].len()
    );
}

/// Says in the header of every log in the history that purge must look at its
/// records. Returns in how many it didn't say so.
async fn mark_history(e: &Engine) -> usize {
    let srv = e.srv().unwrap();
    let sys = &srv.trx_sys;
    let mut n = 0;
    for &id in sys.rseg_ids() {
        let page_no = sys.rseg(id).unwrap().lock().page_no;
        let mut m = srv.io.mtr().await.unwrap();
        n += waiting(&mut m, |io| {
            let rseg = RsegHeader::new_checked(io.try_page(0, page_no)?)?;
            let mut node = rseg.history().first();
            let mut n = 0;
            while !node.is_null() {
                let mut p = io.try_page_mut(0, node.page_no)?;
                let next = FilAddr::read(p.as_ref(), node.off() + 6);
                let at = node.off() - TRX_UNDO_HISTORY_NODE;
                let at = at + TRX_UNDO_DEL_MARKS;
                n += usize::from(p.as_ref()[at..at + 2] == [0, 0]);
                p.write_u16(at, 1);
                node = next;
            }
            Ok(n)
        })
        .await
        .unwrap();
        m.commit().await.unwrap();
    }
    n
}

/// A transaction that we have recovered and that commits then, says in the
/// header of its log that purge must look at the records, also if none of them
/// needs it. 1.0.6 passes them.
fn ours_marked(root: &Path, imp: PoolImpl, rt: &tokio::runtime::Runtime) {
    let ctx = format!("ours marked, {imp:?}");
    let dir = root.join(format!("ours_marked_{imp:?}"));
    std::fs::create_dir_all(&dir).unwrap();
    let s = Step { create: true, commit: Some(0), open: None, clean: true };
    rt.block_on(r_step(&dir, imp, s, &ctx));
    let mut models = models_after(&[0]);
    rt.block_on(async {
        let e = Engine::startup_with_pool(
            config_in(&dir),
            Some("Barracuda"),
            Some(imp),
        )
        .await
        .unwrap();
        // Purge must leave the logs to 1.0.6.
        let old = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
        let name = table(TABLES[0]);
        let mut c = e.open_table(&name, Some(&old)).await.unwrap();
        c.first().await.unwrap();
        drop(c);
        for (t, m) in TABLES.iter().zip(&mut models) {
            for id in 0..60 {
                let op = [match id % 10 {
                    0 => Op::Delete(id),
                    _ => Op::Update(id, 1, true),
                }];
                let trx =
                    e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
                r_run(&e, &trx, &table(t), m, &op).await.unwrap();
                trx.commit().await.unwrap();
                apply(m, &op);
            }
        }
        let n = mark_history(&e).await;
        assert!(n > 60, "{ctx}: {n}");
        // See `r_step`.
        let srv = e.srv().unwrap();
        srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
        std::mem::forget(old);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    });
    let s = Step { create: false, commit: None, open: None, clean: true };
    check(&ctx, "C", &run_c(&dir, s), &models, true);
    let got = rt.block_on(r_step(&dir, imp, s, &ctx));
    check(&ctx, "we", &got, &models, false);
}

/// Runs `chain` on both buffer pools.
fn on_both_pools(chain: fn(&Path, PoolImpl, &tokio::runtime::Runtime)) {
    let root = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    for imp in [PoolImpl::Hash, PoolImpl::VmCache] {
        chain(root.path(), imp, &rt);
    }
}

#[test]
fn c_files_are_shared_through_crashes() {
    if rerun_in(FORMATS, "c_files_are_shared_through_crashes") {
        return;
    }
    on_both_pools(c_first);
}

#[test]
fn our_files_are_shared_through_crashes() {
    if rerun_in(&[TYPED], "our_files_are_shared_through_crashes") {
        return;
    }
    on_both_pools(ours_first);
}

#[test]
fn c_purges_our_logs_that_say_too_much() {
    if rerun_in(&[TYPED], "c_purges_our_logs_that_say_too_much") {
        return;
    }
    on_both_pools(ours_marked);
}
