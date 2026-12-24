//! Commit durability under `flush_log_at_trx_commit` 0, 1 and 2, as
//! 1.0.6's `trx_commit_off_kernel` and the master thread's once-a-second
//! log sync (`srv_sync_log_buffer_in_background`):
//!
//! * 1: the commit writes and flushes the log up to the commit record;
//! * 2: the commit only writes it (it survives a process crash, not an OS
//!   crash, until the background flush);
//! * 0: the commit leaves it in the log buffer: a process killed right
//!   after the commit loses the transaction, one killed after the next
//!   background write and flush (at most about a second later) keeps it.
//!
//! A child process (this binary re-executed) creates a table with the
//! default setting, switches to the mode under test with `ib_cfg_set` on
//! the running engine, commits a transaction of [`ROWS`] inserts,
//! reports the log positions and is killed with `SIGKILL`; the engine
//! then recovers on its files and the rows are counted.
//!
//! ```sh
//! cargo test -p harness --test engine_durability -- --nocapture
//! ```

use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use innodb::api::{
    CfgValue, ColAttr, ColType, Config, DbErr, Engine, LckMode, ShutdownMode,
    TableSchema, TblFmt, TrxLevel,
};

const ROLE_ENV: &str = "ENGINE_DURABILITY_ROLE";
const DIR_ENV: &str = "ENGINE_DURABILITY_DIR";
const MODE_ENV: &str = "ENGINE_DURABILITY_MODE";
const WAIT_ENV: &str = "ENGINE_DURABILITY_WAIT";

const TABLE: &str = "db/t";
const ROWS: u32 = 100;

fn config_in(dir: &Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c.set_int("buffer_pool_size", 8 << 20).unwrap();
    c.set_bool_on("file_per_table").unwrap();
    c
}

async fn start(dir: &Path) -> Engine {
    Engine::startup(config_in(dir), Some("Barracuda")).await.unwrap()
}

/// The log positions: current, written, flushed.
fn log_positions(e: &Engine) -> (u64, u64, u64) {
    let log = &e.srv().unwrap().log;
    (log.get_lsn(), log.written_to_all_lsn(), log.flushed_to_disk_lsn())
}

/// The child: commits [`ROWS`] rows under the mode of [`MODE_ENV`],
/// reports, and waits to be killed.
async fn child() {
    let dir = std::env::var(DIR_ENV).unwrap();
    let mode: u64 = std::env::var(MODE_ENV).unwrap().parse().unwrap();
    let wait = std::env::var(WAIT_ENV).as_deref() == Ok("1");
    let e = start(Path::new(&dir)).await;
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut s = TableSchema::new(TABLE, TblFmt::Compact, 0).unwrap();
    s.add_col("id", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 0, 4)
        .unwrap();
    s.add_index("PRIMARY").unwrap().add_col("id", 0).unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    // The table is durable (mode 1); now the mode under test, set on the
    // running engine.
    e.cfg_set("flush_log_at_trx_commit", CfgValue::Ulong(mode)).unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let mut c = e.open_table(TABLE, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut t = c.clust_read_tuple_create();
        for id in 1..=ROWS {
            t.write_u32(0, id).unwrap();
            c.insert_row(&t).await.unwrap();
            t.clear();
        }
    }
    trx.commit().await.unwrap();
    let (lsn, written, flushed) = log_positions(&e);
    println!("COMMIT {lsn} {written} {flushed}");
    if wait {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let (_, written, flushed) = log_positions(&e);
        println!("AFTER {lsn} {written} {flushed}");
    }
    println!("READY");
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// The positions a child reported on a line starting with `tag`.
fn parse(out: &str, tag: &str) -> (u64, u64, u64) {
    let l = out
        .lines()
        .find_map(|l| l.split_once(tag).map(|(_, r)| r.to_owned()))
        .unwrap_or_else(|| panic!("no {tag} in {out}"));
    let v: Vec<u64> =
        l.split_whitespace().map(|x| x.parse().unwrap()).collect();
    (v[0], v[1], v[2])
}

/// Runs the child in `dir` under `mode` until it is ready; returns it and
/// its report.
fn run_child(dir: &Path, mode: u64, wait: bool) -> (Child, String) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, "work")
        .env(DIR_ENV, dir)
        .env(MODE_ENV, mode.to_string())
        .env(WAIT_ENV, if wait { "1" } else { "0" })
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut out = String::new();
    for l in BufReader::new(child.stdout.take().unwrap()).lines() {
        let l = l.unwrap();
        out.push_str(&l);
        out.push('\n');
        if l.ends_with("READY") {
            break;
        }
    }
    (child, out)
}

/// Runs the child in `dir` under `mode` and kills it once it is ready;
/// returns its report.
fn run_and_kill(dir: &Path, mode: u64, wait: bool) -> String {
    let (mut child, out) = run_child(dir, mode, wait);
    child.kill().unwrap();
    child.wait().unwrap();
    out
}

/// Recovers the engine in `dir` and counts the rows of the table.
async fn recovered_rows(dir: &Path) -> u32 {
    let e = start(dir).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut n = 0;
    {
        let mut c = e.open_table(TABLE, Some(&trx)).await.unwrap();
        let mut r = c.first().await;
        while r.is_ok() {
            n += 1;
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert!(matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound));
    }
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    n
}

/// One run: the report and the rows found after recovery.
fn run(mode: u64, wait: bool) -> (String, u32) {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_and_kill(tmp.path(), mode, wait);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let n = rt.block_on(recovered_rows(tmp.path()));
    assert!(n == 0 || n == ROWS, "mode {mode}: {n} rows: not atomic");
    (out, n)
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child_entry() {
    if std::env::var(ROLE_ENV).as_deref() == Ok("work") {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(child());
    }
}

/// A second process can't open the database of a running one (tables D19).
/// It can as soon as the first one is dead.
#[test]
fn a_second_process_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, _) = run_child(tmp.path(), 1, false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let second =
        rt.block_on(Engine::startup(config_in(tmp.path()), Some("Barracuda")));
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(second.err().map(|e| e.code()), Some(DbErr::Error));
    assert_eq!(rt.block_on(recovered_rows(tmp.path())), ROWS);
}

#[test]
fn mode_1_commit_writes_and_flushes() {
    let (out, n) = run(1, false);
    let (lsn, written, flushed) = parse(&out, "COMMIT ");
    assert!(written >= lsn && flushed >= lsn, "{out}");
    assert_eq!(n, ROWS, "{out}");
}

#[test]
fn mode_2_commit_writes_and_survives_a_process_kill() {
    let (out, n) = run(2, false);
    let (lsn, written, _) = parse(&out, "COMMIT ");
    assert!(written >= lsn, "{out}");
    assert_eq!(n, ROWS, "{out}");
}

#[test]
fn mode_2_background_flushes_within_a_second() {
    let (out, n) = run(2, true);
    let (lsn, _, flushed) = parse(&out, "AFTER ");
    assert!(flushed >= lsn, "{out}");
    assert_eq!(n, ROWS, "{out}");
}

#[test]
fn mode_0_commit_leaves_the_log_to_the_background_task() {
    // The once-a-second background write may land between the commit and
    // the kill: a few tries, of which one must lose the transaction.
    let mut lost = false;
    for _ in 0..4 {
        let (out, n) = run(0, false);
        let (lsn, written, _) = parse(&out, "COMMIT ");
        if written < lsn && n == 0 {
            lost = true;
            break;
        }
    }
    assert!(lost, "a commit with flush_log_at_trx_commit = 0 was written");
}

#[test]
fn mode_0_background_writes_and_flushes_within_a_second() {
    let (out, n) = run(0, true);
    let (lsn, written, flushed) = parse(&out, "AFTER ");
    assert!(written >= lsn && flushed >= lsn, "{out}");
    assert_eq!(n, ROWS, "{out}");
}
