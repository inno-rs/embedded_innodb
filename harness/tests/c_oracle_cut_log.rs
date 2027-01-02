//! Crashes between any two mini-transactions, recovered by the other engine:
//! the original Embedded InnoDB 1.0.6 C library recovers what our engine left
//! behind, and our engine what the C library left behind.
//!
//! 1. The C engine creates three tables (REDUNDANT, COMPACT and COMPRESSED)
//!    with a `BLOB` column and a secondary index, fills them and shuts down.
//! 2. One engine makes a checkpoint, the files are copied (1.0.6 takes the
//!    highest transaction id from the page on the disk and not from the log,
//!    see `c_oracle_roundtrip`), and it runs
//!    transactions that split pages, store, replace and free long values,
//!    fill many undo pages, and are committed or rolled back. It shuts down
//!    normally, so the log also holds the purge.
//! 3. The log is cut after a mini-transaction and put next to the copied
//!    files. That is what a crash at this moment leaves if no page was
//!    written since the checkpoint.
//! 4. Each engine recovers its own copy of that. It must find the rows of the
//!    first `k` committed transactions through both indexes, where `k` never
//!    falls from one cut to the next. Then our engine checks the trees and the
//!    tablespaces, deletes all rows, and shuts down with a full purge. No page
//!    of a long value may still be in use after that.
//!
//! Every step runs in a child process, because the C engine starts once per
//! process.
//!
//! Key format: typed ([`TYPED`]) only, because the C engine opens the files.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_cut_log
//! CUT_LOG_CUTS=1000 cargo test -p harness --features c-oracle \
//!     --test c_oracle_cut_log -- --nocapture
//! ```
//!
//! With more cuts than mini-transactions, there is one after each of them,
//! which takes hours. `CUT_LOG_PART=2/8` makes only the second eighth of the
//! cuts, and the last one of all.
#![cfg(feature = "c-oracle")]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use harness::formats::{TYPED, rerun_in};
use innodb::{
    api::{
        Config, Cursor as RCursor, DbErr, Engine, Error, LckMode,
        ShutdownMode, SrchMode, TrxLevel as RTrxLevel,
    },
    buf::pool::PoolImpl,
    fut::fut0fut::waiting,
    log::{
        log0block::{
            log_block_get_first_rec_group, log_block_set_data_len,
            log_block_set_first_rec_group, log_block_store_checksum,
        },
        log0group::{LogGroupGeometry, recv_find_max_checkpoint},
        log0recv::{ScannedGroup, recv_scan_log},
        log0types::LOG_BLOCK_SIZE,
    },
    tests::UPDATES_WITHOUT_WAITING,
};
use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, LockMode, Oracle, SearchMode,
    TableFormat, TrxLevel,
};

const ROLE_ENV: &str = "CUT_LOG_ROLE";
/// How many cuts to make, evenly over the log.
const CUTS_ENV: &str = "CUT_LOG_CUTS";
/// Which part of the cuts to make: `<part>/<number of parts>`, from 1.
const PART_ENV: &str = "CUT_LOG_PART";
const DB: &str = "cut";
const TABLES: [(&str, TableFormat, u64); 3] = [
    ("t_red", TableFormat::Redundant, 0),
    ("t_comp", TableFormat::Compact, 0),
    ("t_zip", TableFormat::Compressed, 8),
];
/// The oracle's files (oracle/innodb-oracle/src/lib.rs).
const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
const N_LOGS: u64 = 2;
const LOG_FILE_SIZE: u64 = 4 << 20;
/// The offset of the log blocks in the first log file.
const LOG_FILE_HDR: usize = 2048;
const THREADS: usize = 4;
/// Cuts of a normal run.
const CUTS: usize = 60;

fn table(i: usize) -> String {
    format!("{DB}/{}", TABLES[i].0)
}

// ---------------------------------------------------------------------
// Rows and transactions, the same on both sides.

/// `(v, b)`
type Row = (Vec<u8>, Option<Vec<u8>>);
type Model = BTreeMap<u32, Row>;

/// Bytes that don't compress well.
fn bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 11) as u8
        })
        .collect()
}

fn row(seed: u32, blob: usize) -> Row {
    let v = bytes(seed, 40 + (seed as usize * 37) % 240);
    (v, (blob > 0).then(|| bytes(!seed, blob)))
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u32, Row),
    Update(u32, Row),
    Delete(u32),
}

fn apply(m: &mut Model, op: &Op) {
    match op.clone() {
        Op::Insert(id, r) | Op::Update(id, r) => {
            m.insert(id, r);
        }
        Op::Delete(id) => {
            m.remove(&id);
        }
    }
}

/// The rows that the tables start with.
fn base() -> Model {
    (1..=120)
        .map(|i| (i * 100, row(i, if i % 20 == 0 { 40_000 } else { 0 })))
        .collect()
}

/// The transactions, each with whether it commits.
fn transactions() -> Vec<(Vec<Op>, bool)> {
    let many = |from: u32, seed: u32| {
        (0..40).map(move |i| Op::Insert(from + i, row(seed + i, 0)))
    };
    vec![
        // Long values that are stored page by page.
        (vec![Op::Insert(1050, row(1000, 60_000))], true),
        // Splits, in the middle of the tree.
        (many(3001, 2000).collect(), true),
        // A long value is replaced, one gets short, and one is new.
        (
            vec![
                Op::Update(2000, row(1001, 70_000)),
                Op::Update(4000, row(1002, 0)),
                Op::Update(4100, row(1003, 50_000)),
            ],
            true,
        ),
        // The same, but rolled back, with splits.
        (
            [
                Op::Insert(1060, row(1004, 60_000)),
                Op::Update(1050, row(1005, 50_000)),
                Op::Update(6000, row(1006, 0)),
                Op::Delete(8000),
            ]
            .into_iter()
            .chain(many(5001, 3000))
            .collect(),
            false,
        ),
        // Many undo pages of updates, which the purge frees.
        (
            (1..=110).map(|i| Op::Update(i * 100, row(4000 + i, 0))).collect(),
            true,
        ),
        // And which a rollback frees.
        (
            (1..=110).map(|i| Op::Update(i * 100, row(5000 + i, 0))).collect(),
            false,
        ),
        // `v` changes, but not its length ([`SAME_LENGTH`]).
        (
            (1..=30).map(|i| Op::Update(i * 100, row(4240 + i, 0))).collect(),
            true,
        ),
        (
            (1..=30).map(|i| Op::Update(i * 100, row(4480 + i, 0))).collect(),
            false,
        ),
        // Pages get empty, and long values are freed by the purge.
        (
            (20..=120)
                .map(|i| Op::Delete(i * 100))
                .chain([Op::Delete(1050)])
                .collect(),
            true,
        ),
    ]
}

/// The numbers of the transactions whose updates keep the length of each row.
/// Our engine changes the record and the entry in `v_idx` without waiting then,
/// but not in a compressed table.
const SAME_LENGTH: [usize; 2] = [6, 7];

/// The steps of the workload: each transaction on each table.
fn steps() -> Vec<(usize, Vec<Op>, bool)> {
    transactions()
        .into_iter()
        .flat_map(|(ops, commit)| {
            (0..TABLES.len()).map(move |t| (t, ops.clone(), commit))
        })
        .collect()
}

/// The rows of all tables after 0, 1, ... committed steps.
fn states() -> Vec<Vec<Model>> {
    let mut now = vec![base(); TABLES.len()];
    let mut all = vec![now.clone()];
    for (t, ops, commit) in steps() {
        if commit {
            ops.iter().for_each(|op| apply(&mut now[t], op));
            all.push(now.clone());
        }
    }
    all
}

/// Prints which of [`states`] the rows are.
fn report_state(found: &[Model]) {
    match states().iter().position(|s| s == found) {
        Some(k) => println!("STATE {k}"),
        None => {
            let near = states()
                .iter()
                .enumerate()
                .map(|(k, s)| {
                    let n = (0..TABLES.len())
                        .map(|t| differences(&s[t], &found[t]))
                        .collect::<Vec<_>>();
                    (n.iter().map(Vec::len).sum::<usize>(), k, n)
                })
                .min()
                .unwrap();
            panic!("the rows are of no state; the nearest: {near:?}");
        }
    }
}

fn differences(a: &Model, b: &Model) -> Vec<String> {
    let lens =
        |r: Option<&Row>| r.map(|r| (r.0.len(), r.1.as_ref().map(Vec::len)));
    let ids: std::collections::BTreeSet<_> =
        a.keys().chain(b.keys()).collect();
    ids.into_iter()
        .filter(|id| a.get(id) != b.get(id))
        .map(|id| {
            format!("{id}: {:?} is {:?}", lens(a.get(id)), lens(b.get(id)))
        })
        .collect()
}

// ---------------------------------------------------------------------
// The C side.

fn c_fill(tpl: &mut innodb_oracle::Tuple<'_>, id: u32, r: &Row) {
    tpl.write_u32(0, id).unwrap();
    tpl.set_bytes(1, &r.0).unwrap();
    match &r.1 {
        Some(b) => tpl.set_bytes(2, b).unwrap(),
        None => tpl.set_null(2).unwrap(),
    }
}

fn c_run(crsr: &Cursor<'_>, op: &Op) -> Result<(), IbErr> {
    let seek = |id: u32| -> Result<(), IbErr> {
        let mut key = crsr.clust_search_tuple();
        key.write_u32(0, id).unwrap();
        assert_eq!(crsr.moveto(&key, SearchMode::Ge)?, 0, "row {id}");
        Ok(())
    };
    match op {
        Op::Insert(id, r) => {
            let mut t = crsr.clust_read_tuple();
            c_fill(&mut t, *id, r);
            crsr.insert_row(&t)
        }
        Op::Update(id, r) => {
            seek(*id)?;
            let mut old = crsr.clust_read_tuple();
            crsr.read_row(&mut old)?;
            let mut new = crsr.clust_read_tuple();
            c_fill(&mut new, *id, r);
            crsr.update_row(&old, &new)
        }
        Op::Delete(id) => {
            seek(*id)?;
            crsr.delete_row()
        }
    }
}

fn c_transaction(o: &Oracle, t: usize, ops: &[Op], commit: bool) {
    let trx = o.begin(TrxLevel::RepeatableRead);
    {
        let crsr = trx.open_table(&table(t)).unwrap();
        crsr.lock(LockMode::IntentionExclusive).unwrap();
        crsr.set_lock_mode(LockMode::Exclusive).unwrap();
        for op in ops {
            c_run(&crsr, op).unwrap();
        }
    }
    if commit { trx.commit().unwrap() } else { trx.rollback().unwrap() }
}

fn c_base() {
    let o = Oracle::acquire();
    assert!(o.create_database(DB));
    for (t, (_, format, kb)) in TABLES.iter().enumerate() {
        let mut sch = o.table_schema(&table(t), *format, *kb).unwrap();
        let key = ColAttr(ColAttr::NOT_NULL.0 | ColAttr::UNSIGNED.0);
        sch.add_col("id", ColType::Int, key, 4).unwrap();
        sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 300).unwrap();
        sch.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
        {
            let mut idx = sch.add_index("PRIMARY").unwrap();
            idx.add_col("id", 0).unwrap();
            idx.set_clustered().unwrap();
        }
        sch.add_index("v_idx").unwrap().add_col("v", 20).unwrap();
        o.create_table(&sch).unwrap();
        let ops: Vec<Op> =
            base().into_iter().map(|(id, r)| Op::Insert(id, r)).collect();
        c_transaction(&o, t, &ops, true);
    }
}

unsafe extern "C" {
    fn log_make_checkpoint_at(lsn: u64, write_always: std::os::raw::c_ulong);
}

fn c_work(dir: &Path) {
    let o = Oracle::acquire();
    // SAFETY: the engine runs, and no transaction is open.
    unsafe { log_make_checkpoint_at(u64::MAX, 1) };
    copy_dir(dir, &dir.with_extension("before"));
    for (t, ops, commit) in steps() {
        c_transaction(&o, t, &ops, commit);
    }
}

fn c_dump(crsr: &Cursor<'_>) -> Vec<(u32, Row)> {
    let mut out = Vec::new();
    let mut tpl = crsr.clust_read_tuple();
    let mut r = crsr.first();
    while r.is_ok() {
        crsr.read_row(&mut tpl).unwrap();
        let v = tpl.get_bytes(1).unwrap_or_default();
        out.push((tpl.read_u32(0).unwrap(), (v, tpl.get_bytes(2))));
        tpl.clear();
        r = crsr.next();
    }
    assert!(
        matches!(r, Err(IbErr::RecordNotFound | IbErr::EndOfIndex)),
        "{r:?}"
    );
    out
}

fn c_check() {
    let o = Oracle::acquire();
    let trx = o.begin(TrxLevel::RepeatableRead);
    let mut found = Vec::new();
    for t in 0..TABLES.len() {
        let crsr = trx.open_table(&table(t)).unwrap();
        let rows = c_dump(&crsr);
        let sec = crsr.open_index("v_idx").unwrap();
        sec.set_cluster_access();
        let mut by_v = c_dump(&sec);
        by_v.sort();
        assert!(by_v == rows, "{}: v_idx disagrees", table(t));
        found.push(rows.into_iter().collect());
    }
    trx.commit().unwrap();
    report_state(&found);
}

// ---------------------------------------------------------------------
// Our side.

async fn start(dir: &Path) -> Engine {
    let mut cfg = Config::new();
    let home = format!("{}/", dir.display());
    cfg.set_text("data_home_dir", &home).unwrap();
    cfg.set_text("log_group_home_dir", &home).unwrap();
    cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
    cfg.set_int("log_files_in_group", N_LOGS).unwrap();
    cfg.set_int("log_file_size", LOG_FILE_SIZE).unwrap();
    cfg.set_int("log_buffer_size", 384 << 10).unwrap();
    cfg.set_int("lock_wait_timeout", 3).unwrap();
    cfg.set_bool_on("file_per_table").unwrap();
    Engine::startup_with_pool(cfg, Some("Barracuda"), Some(PoolImpl::Hash))
        .await
        .unwrap()
}

async fn r_run(c: &mut RCursor<'_>, op: &Op) -> Result<(), Error> {
    async fn seek(c: &mut RCursor<'_>, id: u32) -> Result<(), Error> {
        let mut k = c.clust_search_tuple_create();
        k.write_u32(0, id)?;
        let r = c.moveto(&k, SrchMode::Ge).await.into_result()?;
        assert_eq!(r, 0, "row {id}");
        Ok(())
    }
    fn fill(
        t: &mut innodb::api::Tuple,
        id: u32,
        r: &Row,
    ) -> Result<(), Error> {
        t.write_u32(0, id)?;
        t.col_set_value(1, Some(&r.0))?;
        t.col_set_value(2, r.1.as_deref())
    }
    match op {
        Op::Insert(id, r) => {
            let mut t = c.clust_read_tuple_create();
            fill(&mut t, *id, r)?;
            c.insert_row(&t).await
        }
        Op::Update(id, r) => {
            seek(c, *id).await?;
            let mut old = c.clust_read_tuple_create();
            c.read_row(&mut old).await?;
            let mut new = c.clust_read_tuple_create();
            fill(&mut new, *id, r)?;
            c.update_row(&old, &new).await
        }
        Op::Delete(id) => {
            seek(c, *id).await?;
            c.delete_row().await
        }
    }
}

async fn r_transaction(
    e: &Engine,
    t: usize,
    ops: &[Op],
    commit: bool,
) -> Result<(), Error> {
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    let r = async {
        let mut c = e.open_table(&table(t), Some(&trx)).await?;
        c.lock(LckMode::Ix).await?;
        c.set_lock_mode(LckMode::X).await?;
        for op in ops {
            r_run(&mut c, op).await?;
        }
        Ok(())
    }
    .await;
    if commit && r.is_ok() {
        trx.commit().await.unwrap();
    } else {
        trx.rollback().await.unwrap();
    }
    r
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
        let index = index.unwrap_or(cur.index_name()).to_owned();
        let mut c = cur.open_index_using_name(&index).await.unwrap();
        c.set_cluster_access();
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

async fn r_work(dir: &Path) {
    let e = start(dir).await;
    let srv = e.srv().unwrap().clone();
    srv.log.make_checkpoint_at(&srv.stack.pool, None, true).await.unwrap();
    copy_dir(dir, &dir.with_extension("before"));
    for (i, (t, ops, commit)) in steps().into_iter().enumerate() {
        let before = UPDATES_WITHOUT_WAITING.load(Ordering::Relaxed);
        r_transaction(&e, t, &ops, commit).await.unwrap();
        let n = UPDATES_WITHOUT_WAITING.load(Ordering::Relaxed) - before;
        println!(
            "step {i}, {}: {n} of {} without waiting",
            table(t),
            ops.len()
        );
        let can = SAME_LENGTH.contains(&(i / TABLES.len()))
            && !matches!(TABLES[t].1, TableFormat::Compressed);
        // Purge can be in the way of some.
        let least = if can { ops.len() / 2 } else { 0 };
        let most = if can { ops.len() } else { 0 };
        assert!((least..=most).contains(&(n as usize)), "step {i}: {n}");
        if commit {
            println!("COMMIT {}", srv.log.get_lsn());
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Checks everything, and frees everything.
async fn r_check(dir: &Path) {
    let e = start(dir).await;
    let mut found = Vec::new();
    for t in 0..TABLES.len() {
        let rows = r_scan(&e, &table(t), None).await;
        let mut by_v = r_scan(&e, &table(t), Some("v_idx")).await;
        by_v.sort();
        assert!(by_v == rows, "{}: v_idx disagrees", table(t));
        found.push(rows.into_iter().collect::<Model>());
    }
    report_state(&found);
    r_validate(&e).await;
    for (t, rows) in found.iter().enumerate() {
        let ops: Vec<Op> = rows.keys().map(|id| Op::Delete(*id)).collect();
        // The rollback after the recovery may still have locks.
        let mut tries = 0;
        while let Err(err) = r_transaction(&e, t, &ops, true).await {
            assert!(
                matches!(err.code(), DbErr::LockWaitTimeout | DbErr::Deadlock)
                    && tries < 20,
                "{err:?}"
            );
            tries += 1;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    for t in 0..TABLES.len() {
        let left = pages_of_long_values(dir, t);
        assert!(
            left.is_empty(),
            "{}: pages {left:?} are never freed",
            table(t)
        );
    }
    let e = start(dir).await;
    r_validate(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn r_validate(e: &Engine) {
    let srv = e.srv().unwrap();
    let mut spaces = vec![0];
    for t in 0..TABLES.len() {
        let id = e.table_get_id(&table(t)).await.unwrap();
        let rt = srv.adapters.row_env().table(id.0).unwrap();
        for index in &rt.indexes {
            let mut io = srv.io.mtr().await.unwrap();
            innodb::btr::btr0btr::btr_validate_index(&mut io, &index.def)
                .await
                .unwrap_or_else(|m| panic!("{}: {m}", table(t)));
        }
        spaces.push(rt.dict.space);
    }
    for space in spaces {
        let mut m = srv.io.mtr().await.unwrap();
        waiting(&mut m, |io| innodb::fsp::fsp0fsp::fsp_validate(io, space))
            .await
            .unwrap_or_else(|err| panic!("space {space}: {err:?}"));
        m.commit().await.unwrap();
    }
}

/// The pages of table `t` that are in use and belong to a long value. The
/// file has less pages than one descriptor page describes.
fn pages_of_long_values(dir: &Path, t: usize) -> Vec<usize> {
    let (name, _, kb) = TABLES[t];
    let page = if kb == 0 { 16 << 10 } else { kb as usize * 1024 };
    let file = std::fs::read(dir.join(format!("{DB}/{name}.ibd"))).unwrap();
    file.chunks_exact(page)
        .enumerate()
        .filter(|(no, p)| {
            // `XDES_BITMAP`, two bits for each page, of which the lower
            // one says that the page is free.
            let xdes = 38 + 112 + no / 64 * 40 + 24;
            let used = file[xdes + no % 64 / 4] >> (no % 4 * 2) & 1 == 0;
            // FIL_PAGE_TYPE_BLOB, FIL_PAGE_TYPE_ZBLOB, FIL_PAGE_TYPE_ZBLOB2
            let ty = u16::from_be_bytes([p[24], p[25]]);
            used && (10..=12).contains(&ty)
        })
        .map(|(no, _)| no)
        .collect()
}

// ---------------------------------------------------------------------
// The files.

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let to = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &to);
        } else {
            std::fs::copy(&p, to).unwrap();
        }
    }
}

/// Makes the files of `dir` as long as those of `end`: a file grows before
/// the log says so.
fn grow_files(dir: &Path, end: &Path) {
    for e in std::fs::read_dir(end).unwrap() {
        let p = e.unwrap().path();
        let mine = dir.join(p.file_name().unwrap());
        if p.is_dir() {
            if mine.is_dir() {
                grow_files(&mine, &p);
            }
        } else if mine.exists() {
            let len = p.metadata().unwrap().len();
            let f = std::fs::File::options().write(true).open(&mine).unwrap();
            if f.metadata().unwrap().len() < len {
                f.set_len(len).unwrap();
            }
        }
    }
}

fn read_logs(dir: &Path) -> Vec<Vec<u8>> {
    (0..N_LOGS)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect()
}

/// What a workload leaves: the files at its checkpoint, and its whole log.
struct Left {
    before: PathBuf,
    end: PathBuf,
    logs: Vec<Vec<u8>>,
    geometry: LogGroupGeometry,
    /// LSN and offset of the checkpoint.
    anchor: (u64, u64),
    groups: Vec<ScannedGroup>,
}

impl Left {
    fn new(before: PathBuf, end: PathBuf) -> Left {
        let geometry = LogGroupGeometry::new(N_LOGS, LOG_FILE_SIZE);
        let (cp, _) =
            recv_find_max_checkpoint(&read_logs(&before)[0]).unwrap();
        let anchor = (cp.lsn, cp.offset as u64);
        let logs = read_logs(&end);
        let files: Vec<&[u8]> = logs.iter().map(Vec::as_slice).collect();
        let scan =
            recv_scan_log(&files, &geometry, anchor.0, anchor.1, cp.lsn)
                .unwrap();
        Left { before, end, logs, geometry, anchor, groups: scan.groups }
    }

    /// The files of a crash after the log was written up to `lsn`.
    fn cut(&self, lsn: u64, dir: &Path) {
        copy_dir(&self.before, dir);
        grow_files(dir, &self.end);
        let mut logs = read_logs(dir);
        logs[0][LOG_FILE_HDR..].fill(0);
        logs[1][LOG_FILE_HDR..].fill(0);
        let size = LOG_BLOCK_SIZE as u64;
        let mut at = self.anchor.0 - self.anchor.0 % size;
        while at < lsn {
            let off = self.geometry.calc_lsn_offset(
                at,
                self.anchor.0,
                self.anchor.1,
            );
            let (f, o) = self.geometry.file_and_offset(off);
            let range = o as usize..o as usize + LOG_BLOCK_SIZE;
            let mut block = self.logs[f as usize][range.clone()].to_vec();
            if at + size > lsn {
                let len = (lsn - at) as usize;
                block[len..].fill(0);
                log_block_set_data_len(&mut block, len);
                if log_block_get_first_rec_group(&block) >= len {
                    log_block_set_first_rec_group(&mut block, 0);
                }
                log_block_store_checksum(&mut block);
            }
            logs[f as usize][range].copy_from_slice(&block);
            at += size;
        }
        for (i, log) in logs.iter().enumerate() {
            std::fs::write(dir.join(format!("ib_logfile{i}")), log).unwrap();
        }
    }
}

// ---------------------------------------------------------------------
// The test.

#[test]
fn child() {
    let Ok(role) = std::env::var(ROLE_ENV) else { return };
    let dir =
        PathBuf::from(std::env::var_os(innodb_oracle::DATA_DIR_ENV).unwrap());
    let rt = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    if role.starts_with("r_") {
        // For the report of a cut that fails.
        tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_ansi(false)
            .init();
    }
    match role.as_str() {
        "c_base" => c_base(),
        "c_work" => c_work(&dir),
        "c_check" => c_check(),
        "r_work" => rt().block_on(r_work(&dir)),
        "r_check" => rt().block_on(r_check(&dir)),
        _ => panic!("role {role}"),
    }
}

/// Runs `role` on the files in `dir`; its output, or why it failed.
fn run(role: &str, dir: &Path) -> Result<String, String> {
    let log = dir.with_extension(format!("{role}.log"));
    let out = std::fs::File::create(&log).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, role)
        .env(innodb_oracle::DATA_DIR_ENV, dir)
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let begin = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s.to_string();
        }
        if begin.elapsed() > Duration::from_secs(180) {
            child.kill().unwrap();
            child.wait().unwrap();
            break "it hangs".into();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text =
        String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    std::fs::remove_file(&log).unwrap();
    // The C library ends the process with success after some errors.
    if text.contains("test result: ok. 1 passed") {
        Ok(text)
    } else {
        Err(format!("{role}, {status}:\n{text}"))
    }
}

fn state_of(out: &str) -> usize {
    let at = out.find("STATE ").unwrap() + 6;
    out[at..].lines().next().unwrap().trim().parse().unwrap()
}

/// Recovers a cut with C (and checks the result with our engine), or only
/// with our engine. Returns the state that was found.
fn recover(
    left: &Left,
    lsn: u64,
    dir: &Path,
    c: bool,
) -> Result<usize, String> {
    left.cut(lsn, dir);
    let r = (|| {
        let by_c =
            if c { Some(state_of(&run("c_check", dir)?)) } else { None };
        let k = state_of(&run("r_check", dir)?);
        match by_c {
            Some(n) if n != k => {
                Err(format!("C found state {n}, and then we found {k}"))
            }
            _ => Ok(k),
        }
    })();
    let _ = std::fs::remove_dir_all(dir);
    r
}

fn cut_everywhere(who: &str) {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let work = root.join("work");
    run("c_base", &work).unwrap();
    for i in 0..TABLES.len() {
        assert!(!pages_of_long_values(&work, i).is_empty(), "{}", table(i));
    }
    let out = run(who, &work).unwrap();
    // The LSN after each commit, if the engine tells it.
    let commits: Vec<u64> = out
        .lines()
        .filter_map(|l| l.split("COMMIT ").nth(1)?.trim().parse().ok())
        .collect();
    let left = Left::new(root.join("work.before"), work);
    let n = left.groups.len();
    let n_states = states().len();
    assert!(n > 1000, "{n} mini-transactions");
    let n_cuts = std::env::var(CUTS_ENV).map_or(CUTS, |s| s.parse().unwrap());
    let step = n.div_ceil(n_cuts);
    let mut cuts: Vec<usize> = (0..n).step_by(step).collect();
    if let Ok(part) = std::env::var(PART_ENV) {
        let (part, n_parts) = part.split_once('/').unwrap();
        let (part, n_parts): (usize, usize) =
            (part.parse().unwrap(), n_parts.parse().unwrap());
        assert!((1..=n_parts).contains(&part), "{PART_ENV}");
        let end = |part| cuts.len() * part / n_parts;
        cuts = cuts[end(part - 1)..end(part)].to_vec();
    }
    cuts.push(n - 1);
    println!("{who}: {n} mini-transactions, {} cuts", cuts.len());

    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for w in 0..THREADS {
            let (left, cuts, next, found) = (&left, &cuts, &next, &found);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&g) = cuts.get(i) else { break };
                    for c in [true, false] {
                        let dir = root.join(format!("cut_{w}"));
                        let lsn = left.groups[g].end_lsn;
                        let r = recover(left, lsn, &dir, c);
                        found.lock().unwrap().push((c, g, r));
                    }
                }
            });
        }
    });
    let mut found = found.into_inner().unwrap();
    found.sort_by_key(|(c, g, _)| (*c, *g));
    let mut failures = Vec::new();
    for by_c in [true, false] {
        let mut last = 0;
        for (_, g, r) in found.iter().filter(|(c, ..)| *c == by_c) {
            let group = &left.groups[*g];
            let least =
                commits.iter().filter(|lsn| **lsn <= group.end_lsn).count();
            let types: Vec<_> =
                group.group.records.iter().map(|r| r.ty).collect();
            let place = format!(
                "cut after {g} of {n} (LSN {}, {types:?}), recovered by {}",
                group.end_lsn,
                if by_c { "C" } else { "us" }
            );
            match r {
                Ok(k) if *k < last.max(least) => failures.push(format!(
                    "{place}: state {k}, but at least {} is committed",
                    last.max(least)
                )),
                Ok(k) => last = *k,
                Err(e) => failures.push(format!("{place}: {e}")),
            }
        }
        if last != n_states - 1 {
            failures.push(format!("the end of the log has only state {last}"));
        }
    }
    for f in failures.iter().take(40) {
        println!("FAILURE {f}");
    }
    assert!(failures.is_empty(), "{who}: {} failures", failures.len());
}

#[test]
fn c_recovers_our_log_cut_anywhere() {
    if rerun_in(&[TYPED], "c_recovers_our_log_cut_anywhere") {
        return;
    }
    cut_everywhere("r_work");
}

#[test]
fn we_recover_the_log_of_c_cut_anywhere() {
    if rerun_in(&[TYPED], "we_recover_the_log_of_c_cut_anywhere") {
        return;
    }
    cut_everywhere("c_work");
}
