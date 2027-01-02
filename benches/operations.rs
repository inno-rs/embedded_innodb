//! How long the work around the statements takes (issue #341): growing and
//! shrinking the buffer pool (#371), many tablespaces (#486), and the start
//! after a crash (#366). And what old versions cost: reading them, and how many
//! are waiting for purge (#828).
//!
//! This is the program for one run. `benches/round.py` builds it, makes the
//! files, and has a step for each of them.
//!
//! ```text
//! operations load    DIR MB
//! operations resize  DIR MB THREADS SECONDS SMALL_MB LARGE_MB...
//! operations create  DIR TABLES
//! operations open    DIR TABLES
//! operations crash   DIR MB LOG_MB POOL_MB
//! operations recover DIR LOG_MB [NAME=VALUE...]
//! operations insert  DIR LOG_MB THREADS SECONDS
//! operations insert-random DIR LOG_MB THREADS SECONDS
//! operations past    DIR ROWS CHANGES COMMITS
//! operations history DIR THREADS SECONDS
//! ```
//!
//! * `load` makes a table with `MB` of rows of 1 KB, for `resize`.
//! * `resize` grows the pool from `SMALL_MB` to each `LARGE_MB` and shrinks
//!   it again, first with nothing else going on, and then while `THREADS`
//!   threads run YCSB A: half reads and half updates of one row, with Zipfian
//!   keys. The large pool is filled before it shrinks. In between, the
//!   operations are measured for `SECONDS` without a resize.
//! * `create` creates tables, each with a file and a transaction of its own.
//!   `open` starts with them, and then opens and closes each.
//! * `crash` loads a table as `load` does, and updates its rows until there
//!   are `LOG_MB` of log since the checkpoint. Then the process ends. With a
//!   small pool, most of the changed pages have been written by then, and with
//!   a large one hardly any.
//! * `recover` starts the engine after that, with settings such as
//!   `io_backend=io_uring`, and also prints the CPU time of the process and
//!   the I/O backend that really runs.
//! * `insert` inserts rows into a new table, in the order of their keys, and
//!   `insert-random` in random order, with two log files of `LOG_MB`. At three
//!   quarters of the log, the engine is about to write changed pages to make
//!   room. From then on, the inserts are measured for `SECONDS`. It also
//!   prints `MEASURED BEGIN END`, in seconds since 1970, for the state of the
//!   disk: the writes before that can make an SSD slow for a while.
//! * `past` changes each of `ROWS` rows `CHANGES` times, with everything in
//!   memory. Then it scans them as they are now and as they were before the
//!   changes. After `COMMITS` more transactions, it opens views of the first
//!   moment.
//! * `history` lets threads update random rows for `SECONDS`, each in a
//!   transaction, and prints the largest number of undo logs that weren't
//!   purged.
//!
//! `resize`, `open` and `recover` change the files in `DIR`: give them a copy.
//! The results are lines `RESULT NAME NUMBER WHAT`. Memory is the resident
//! memory of the process, buffer pool included.

use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant, SystemTime},
};

use innodb::api::{
    ColAttr, ColType, Config, DbErr, Engine, HistoryRetention, LckMode,
    ShutdownMode, SrchMode, TableSchema, TblFmt, Trx, TrxLevel,
};
use rand::Rng;
use tokio::runtime::Handle;

const MB: u64 = 1 << 20;
const TABLE: &str = "bench/t";
const PAYLOAD: usize = 1000;
/// Threads that load the table, or read all of it.
const LOADERS: u64 = 16;

/// Rows of a table with `mb` of them.
fn rows(mb: u64) -> u64 {
    mb * MB / 1024
}

/// Starts the engine with sizes in MB, and with settings `NAME=VALUE`.
async fn start(
    dir: &str,
    settings: &[(&str, u64)],
    texts: &[String],
) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("log_buffer_size", 16 * MB).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    for (name, mb) in settings {
        c.set_int(name, mb * MB).unwrap();
        if *name == "buffer_pool_size_max" {
            c.set_text("buffer_pool_impl", "vmcache").unwrap();
        }
    }
    for s in texts {
        let (name, value) = s.split_once('=').unwrap();
        c.set_text(name, value).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    Engine::startup(c, None).await.unwrap()
}

async fn create_table(engine: &Engine, name: &str) {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u64_notnull_col("k").unwrap();
    let len = PAYLOAD as u32;
    s.add_col("v", ColType::Varbinary, ColAttr::NONE, 0, len).unwrap();
    let mut key = s.add_index("PRIMARY").unwrap();
    key.add_col("k", 0).unwrap();
    key.set_clustered();
    let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Runs `f(i)` for `i` in `0..n`, each on an OS thread with a large stack.
fn on_threads(n: u64, f: impl Fn(u64) + Sync) {
    let f = &f;
    std::thread::scope(|s| {
        for i in 0..n {
            std::thread::Builder::new()
                .stack_size(16 << 20)
                .spawn_scoped(s, move || f(i))
                .unwrap();
        }
    });
}

fn load(rt: &Handle, engine: &Engine, rows: u64) {
    rt.block_on(async {
        engine.database_create("bench").await.unwrap();
        create_table(engine, TABLE).await;
    });
    on_threads(LOADERS, |i| {
        rt.block_on(async {
            let keys = rows * i / LOADERS..rows * (i + 1) / LOADERS;
            for from in keys.clone().step_by(1000) {
                let level = TrxLevel::RepeatableRead;
                let trx = engine.trx_begin(level).await.unwrap();
                let mut c =
                    engine.open_table(TABLE, Some(&trx)).await.unwrap();
                let mut row = c.clust_read_tuple_create();
                row.col_set_value(1, Some(&[b'x'; PAYLOAD])).unwrap();
                for key in from..(from + 1000).min(keys.end) {
                    row.write_u64(0, key).unwrap();
                    c.insert_row(&row).await.unwrap();
                }
                c.close().await.unwrap();
                trx.commit().await.unwrap();
            }
        })
    });
}

/// Reads the rows with `keys` in one transaction, and updates them if there
/// is a `new` value.
async fn access(
    engine: &Engine,
    keys: impl Iterator<Item = u64>,
    new: Option<u8>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(TABLE, Some(&trx)).await.unwrap();
    if new.is_some() {
        c.set_lock_mode(LckMode::X).await.unwrap();
    }
    let mut key = c.clust_search_tuple_create();
    let mut row = c.clust_read_tuple_create();
    let mut changed = c.clust_read_tuple_create();
    for k in keys {
        key.write_u64(0, k).unwrap();
        let m = c.moveto(&key, SrchMode::Ge).await;
        assert_eq!(m.into_result().unwrap(), 0);
        c.read_row(&mut row).await.unwrap();
        if let Some(byte) = new {
            changed.write_u64(0, k).unwrap();
            changed.col_set_value(1, Some(&[byte; PAYLOAD])).unwrap();
            c.update_row(&row, &changed).await.unwrap();
        }
    }
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Reads a few rows of every page, so that the pages are in the buffer pool.
fn fill_pool(rt: &Handle, engine: &Engine, rows: u64) {
    on_threads(LOADERS, |i| {
        let keys = rows * i / LOADERS..rows * (i + 1) / LOADERS;
        rt.block_on(access(engine, keys.step_by(5), None));
    });
}

/// The Zipfian keys of YCSB, as in `capi/ctest/c/ycsb.c`.
struct Zipf {
    n: f64,
    zeta: f64,
    eta: f64,
}

impl Zipf {
    const THETA: f64 = 0.99;

    fn new(n: u64) -> Self {
        let zeta = |n| (1..=n).map(|i| (i as f64).powf(-Self::THETA)).sum();
        let (two, zeta): (f64, f64) = (zeta(2), zeta(n));
        let n = n as f64;
        let eta =
            (1.0 - (2.0 / n).powf(1.0 - Self::THETA)) / (1.0 - two / zeta);
        Zipf { n, zeta, eta }
    }

    fn next(&self, rng: &mut impl Rng) -> u64 {
        let u: f64 = rng.random();
        if u * self.zeta < 1.0 {
            return 0;
        }
        if u * self.zeta < 1.0 + 0.5f64.powf(Self::THETA) {
            return 1;
        }
        let x =
            (self.eta * u - self.eta + 1.0).powf(1.0 / (1.0 - Self::THETA));
        (self.n * x).min(self.n - 1.0) as u64
    }
}

/// When an operation began, and when it ended.
type Op = (Instant, Instant);

/// Something that was measured, and when.
struct Phase {
    what: String,
    resize: bool,
    begin: Instant,
    end: Instant,
}

struct Resizes<'a> {
    rt: &'a Handle,
    engine: &'a Engine,
    rows: u64,
    pause: Duration,
    small: u64,
    large: &'a [u64],
}

impl Resizes<'_> {
    /// Changes the size of the pool, again if it is too busy.
    fn resize(&self, mb: u64) {
        while let Err(e) =
            self.rt.block_on(self.engine.resize_buffer_pool(mb * MB))
        {
            println!("resize to {mb} MB: {e}, again");
        }
    }

    /// Grows and shrinks the pool. With `load`, also measures how long the
    /// operations take without a resize.
    fn run(&self, load: bool) -> Vec<Phase> {
        let mut phases = Vec::new();
        let mut phase = |what: String, resize, f: &dyn Fn()| {
            let begin = Instant::now();
            f();
            phases.push(Phase { what, resize, begin, end: Instant::now() });
        };
        let state = if load { "under YCSB" } else { "idle" };
        let small = self.small;
        let pause = || std::thread::sleep(self.pause);
        if load {
            phase(format!("no resize, {small} MB"), false, &pause);
        }
        for &large in self.large {
            let what = format!("{small} to {large} MB, {state}");
            phase(what, true, &|| self.resize(large));
            fill_pool(self.rt, self.engine, self.rows);
            if load {
                phase(format!("no resize, {large} MB"), false, &pause);
            }
            let what = format!("{large} to {small} MB, {state}");
            phase(what, true, &|| self.resize(small));
        }
        phases
    }
}

/// YCSB A, until `stop`.
fn ycsb(
    rt: &Handle,
    engine: &Engine,
    zipf: &Zipf,
    stop: &AtomicBool,
) -> Vec<Op> {
    let (mut rng, mut ops) = (rand::rng(), Vec::new());
    while !stop.load(Relaxed) {
        let key = std::iter::once(zipf.next(&mut rng));
        let new = rng.random::<bool>().then(|| rng.random());
        let begin = Instant::now();
        rt.block_on(access(engine, key, new));
        ops.push((begin, Instant::now()));
    }
    ops
}

fn resize(rt: &Handle, engine: &Engine, threads: u64, resizes: &Resizes<'_>) {
    fill_pool(rt, engine, resizes.rows);
    report(&resizes.run(false), &[]);
    let (zipf, stop) = (Zipf::new(resizes.rows), AtomicBool::new(false));
    let ops = std::sync::Mutex::new(Vec::new());
    let phases = std::thread::scope(|s| {
        s.spawn(|| {
            on_threads(threads, |_| {
                let done = ycsb(rt, engine, &zipf, &stop);
                ops.lock().unwrap().extend(done);
            })
        });
        std::thread::sleep(resizes.pause);
        let phases = resizes.run(true);
        stop.store(true, Relaxed);
        phases
    });
    report(&phases, &ops.into_inner().unwrap());
}

/// Prints how long each phase took, and the operations that ran in it, also
/// for a part of their time.
fn report(phases: &[Phase], ops: &[Op]) {
    for Phase { what, resize, begin, end } in phases {
        if *resize {
            let ms = (*end - *begin).as_secs_f64() * 1e3;
            println!("RESULT ms {ms:.3} {what}");
        }
        let mut us: Vec<_> = ops
            .iter()
            .filter(|(b, e)| b < end && e > begin)
            .map(|(b, e)| (*e - *b).as_micros())
            .collect();
        if us.is_empty() {
            continue;
        }
        us.sort_unstable();
        println!("RESULT operations {} {what}", us.len());
        println!("RESULT p99_us {} {what}", us[(us.len() - 1) * 99 / 100]);
        println!("RESULT longest_us {} {what}", us[us.len() - 1]);
    }
}

/// Prints the time since `begin`, and the resident memory.
fn report_tables(what: &str, begin: Instant) {
    let s = begin.elapsed().as_secs_f64();
    println!("RESULT {what}_s {s:.6}");
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let rss = status.lines().find(|l| l.starts_with("VmRSS")).unwrap();
    let kb: u64 = rss.split_whitespace().nth(1).unwrap().parse().unwrap();
    println!("RESULT {what}_mb {:.1}", kb as f64 / 1024.0);
}

fn table_name(i: u64) -> String {
    format!("bench/t{i}")
}

/// Updates rows until there are `log_mb` of log since the checkpoint.
async fn write_log(engine: &Engine, rows: u64, log_mb: u64) {
    let log = &engine.srv().unwrap().log;
    let begin = log.get_lsn();
    let since = || log.get_lsn() - log.last_checkpoint_lsn();
    while since() < log_mb * MB {
        assert!(
            log.get_lsn() - begin < 10 * log_mb * MB,
            "the checkpoint moves on"
        );
        // Row 0 is in every transaction. So its page always stays in the
        // pool, is never written, and holds up the checkpoint.
        let (key, new) = (rand::random_range(1..rows), rand::random());
        access(engine, [0, key].into_iter(), Some(new)).await;
    }
    log.flush_up_to(log.get_lsn()).await.unwrap();
    let written = engine.status_get_i64("buffer_pool_pages_written").unwrap();
    let dirty = engine.status_get_i64("buffer_pool_dirty_pages").unwrap();
    println!(
        "{} MB of log since the checkpoint, {written} pages written, \
         {dirty} not written",
        since() / MB
    );
}

/// Prints the I/O backend that really runs. Only the ring has this thread.
fn print_backend() {
    let ring = std::fs::read_dir("/proc/self/task").unwrap().any(|task| {
        // A thread may have ended.
        std::fs::read_to_string(task.unwrap().path().join("comm"))
            .is_ok_and(|name| name.trim() == "innodb-uring")
    });
    println!("I/O backend: {}", if ring { "io_uring" } else { "std" });
}

fn unix_seconds() -> f64 {
    let since = SystemTime::UNIX_EPOCH.elapsed();
    since.unwrap().as_secs_f64()
}

/// CPU time of the whole process, also of threads that have ended.
fn cpu() -> Duration {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Inserts rows with `threads`, and measures each insert for `time` once the
/// two log files of `log_mb` have been three quarters full.
fn insert(
    rt: &Handle,
    engine: &Engine,
    log_mb: u64,
    random: bool,
    threads: u64,
    time: Duration,
) {
    rt.block_on(async {
        engine.database_create("bench").await.unwrap();
        create_table(engine, TABLE).await;
    });
    let (measure, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let all = std::sync::Mutex::new(Vec::new());
    let written =
        || engine.status_get_i64("buffer_pool_pages_written").unwrap();
    let log = &engine.srv().unwrap().log;
    let (mut pages, mut used, mut seconds) = (0, Duration::ZERO, 0.0);
    std::thread::scope(|s| {
        s.spawn(|| {
            on_threads(threads, |i| {
                let times = rt.block_on(insert_until(
                    engine, i, random, &measure, &stop,
                ));
                all.lock().unwrap().extend(times);
            })
        });
        let begin = log.get_lsn();
        while log.get_lsn() - begin < 2 * log_mb * MB * 3 / 4 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let from = unix_seconds();
        let (pages_0, cpu_0, begin) = (written(), cpu(), Instant::now());
        measure.store(true, Relaxed);
        std::thread::sleep(time);
        measure.store(false, Relaxed);
        seconds = begin.elapsed().as_secs_f64();
        (pages, used) = (written() - pages_0, cpu() - cpu_0);
        stop.store(true, Relaxed);
        println!("MEASURED {from:.3} {:.3}", unix_seconds());
    });
    let mut times = all.into_inner().unwrap();
    times.sort_unstable();
    let ms = |part: f64| {
        times[((times.len() - 1) as f64 * part) as usize].as_secs_f64() * 1e3
    };
    println!("RESULT inserts_s {:.0}", times.len() as f64 / seconds);
    println!("RESULT insert_ms_p50 {:.4}", ms(0.5));
    println!("RESULT insert_ms_p99 {:.4}", ms(0.99));
    println!("RESULT insert_ms_p99.9 {:.4}", ms(0.999));
    println!("RESULT insert_ms_max {:.4}", ms(1.0));
    println!("RESULT pages_s {:.0}", pages as f64 / seconds);
    let us = used.as_secs_f64() * 1e6 / times.len() as f64;
    println!("RESULT cpu_us {us:.2}");
}

/// Inserts rows until `stop`. Returns the times of the inserts that ended
/// while they were measured. One that began before that counts with all its
/// time, and so does one that was still running at the end.
async fn insert_until(
    engine: &Engine,
    thread: u64,
    random: bool,
    measure: &AtomicBool,
    stop: &AtomicBool,
) -> Vec<Duration> {
    let (mut times, mut next) = (Vec::new(), thread << 40);
    while !stop.load(Relaxed) {
        let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = engine.open_table(TABLE, Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.col_set_value(1, Some(&[b'x'; PAYLOAD])).unwrap();
        for _ in 0..100 {
            next += 1;
            // Different numbers stay different: the factor is odd.
            let key = match random {
                true => next.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                false => next,
            };
            row.write_u64(0, key).unwrap();
            let before = measure.load(Relaxed);
            let begin = Instant::now();
            c.insert_row(&row).await.unwrap();
            if before || measure.load(Relaxed) {
                times.push(begin.elapsed());
            }
        }
        c.close().await.unwrap();
        trx.commit().await.unwrap();
    }
    times
}

/// Reads all rows in the order of their keys.
async fn scan(engine: &Engine, trx: Trx) -> u64 {
    let mut c = engine.open_table(TABLE, Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let mut n = 0;
    let mut moved = c.first().await;
    while moved.is_ok() {
        c.read_row(&mut row).await.unwrap();
        n += 1;
        moved = c.next().await;
    }
    assert_eq!(moved.unwrap_err().code(), DbErr::EndOfIndex);
    c.close().await.unwrap();
    trx.commit().await.unwrap();
    n
}

async fn past(engine: &Engine, rows: u64, changes: u64, commits: u64) {
    let first = engine.current_lsn().unwrap();
    for i in 0..changes {
        access(engine, 0..rows, Some(i as u8)).await;
    }
    let level = TrxLevel::RepeatableRead;
    let (mut now_ms, mut past_ms) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        let now = engine.trx_begin(level).await.unwrap();
        let old = engine.trx_begin_at_lsn(first).await.unwrap();
        for (ms, trx) in [(&mut now_ms, now), (&mut past_ms, old)] {
            let begin = Instant::now();
            assert_eq!(scan(engine, trx).await, rows);
            ms.push(begin.elapsed().as_secs_f64() * 1e3);
        }
    }
    for i in 0..commits {
        access(engine, std::iter::once(i % rows), Some(i as u8)).await;
    }
    let mut view_us = Vec::new();
    for _ in 0..5 {
        let begin = Instant::now();
        let trx = engine.trx_begin_at_lsn(first).await.unwrap();
        view_us.push(begin.elapsed().as_secs_f64() * 1e6);
        trx.commit().await.unwrap();
    }
    for (name, mut times) in
        [("now_ms", now_ms), ("past_ms", past_ms), ("view_us", view_us)]
    {
        times.sort_by(f64::total_cmp);
        println!("RESULT {name} {:.3}", times[times.len() / 2]);
    }
}

/// Prints the longest history while `threads` update rows for `time`.
fn history(
    rt: &Handle,
    engine: &Engine,
    rows: u64,
    threads: u64,
    time: Duration,
) {
    let sys = &engine.srv().unwrap().trx_sys;
    let (updates, begin) = (AtomicU64::new(0), Instant::now());
    let mut longest = 0;
    std::thread::scope(|s| {
        s.spawn(|| {
            on_threads(threads, |_| {
                let mut rng = rand::rng();
                while begin.elapsed() < time {
                    let key = std::iter::once(rng.random_range(0..rows));
                    rt.block_on(access(engine, key, Some(rng.random())));
                    updates.fetch_add(1, Relaxed);
                }
            })
        });
        while begin.elapsed() < time {
            longest = longest.max(sys.history_len());
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    println!("RESULT longest_history {longest}");
    let s = time.as_secs_f64();
    println!("RESULT updates_s {:.0}", updates.into_inner() as f64 / s);
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench") // `cargo bench` adds it
        .collect();
    if args.len() < 3 {
        println!("run benches/round.py instead");
        return;
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        hook(p);
        std::process::exit(101);
    }));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(16 << 20)
        .enable_all()
        .build()
        .unwrap();
    let rt = runtime.handle();
    let (command, dir) = (args[0].as_str(), args[1].as_str());
    let (texts, n): (Vec<String>, Vec<String>) =
        args[2..].iter().cloned().partition(|a| a.contains('='));
    let n: Vec<u64> = n.iter().map(|a| a.parse().unwrap()).collect();
    let start = |s: &[(&str, u64)]| rt.block_on(start(dir, s, &texts));
    let shut_down =
        |e: Engine| rt.block_on(e.shutdown(ShutdownMode::Normal)).unwrap();
    const POOL: &str = "buffer_pool_size";
    const LOG: &str = "log_file_size";
    match command {
        "load" => {
            let engine = start(&[(POOL, 1024), (LOG, 256)]);
            load(rt, &engine, rows(n[0]));
            shut_down(engine);
        }
        "resize" => {
            let (small, large) = (n[3], &n[4..]);
            let max = *large.iter().max().unwrap();
            let engine = start(&[
                (POOL, small),
                ("buffer_pool_size_max", max),
                (LOG, 256),
            ]);
            let resizes = Resizes {
                rt,
                engine: &engine,
                rows: rows(n[0]),
                pause: Duration::from_secs(n[2]),
                small,
                large,
            };
            resize(rt, &engine, n[1], &resizes);
        }
        "insert" | "insert-random" => {
            let random = command == "insert-random";
            let engine = start(&[(POOL, 2048), (LOG, n[0])]);
            let time = Duration::from_secs(n[2]);
            insert(rt, &engine, n[0], random, n[1], time);
        }
        "past" => {
            let engine = start(&[(POOL, 2048), (LOG, 256)]);
            load(rt, &engine, n[0]);
            let all = HistoryRetention::UntilTrimmed;
            engine.set_history_retention(all).unwrap();
            rt.block_on(past(&engine, n[0], n[1], n[2]));
        }
        "history" => {
            const ROWS: u64 = 100_000;
            let engine = start(&[(POOL, 1024), (LOG, 256)]);
            load(rt, &engine, ROWS);
            let time = Duration::from_secs(n[1]);
            history(rt, &engine, ROWS, n[0], time);
        }
        "create" => {
            let engine = start(&[(POOL, 256), (LOG, 256)]);
            rt.block_on(engine.database_create("bench")).unwrap();
            let begin = Instant::now();
            for i in 0..n[0] {
                rt.block_on(create_table(&engine, &table_name(i)));
            }
            report_tables("create", begin);
            shut_down(engine);
        }
        "open" => {
            let begin = Instant::now();
            let engine = start(&[(POOL, 256), (LOG, 256)]);
            report_tables("start", begin);
            let begin = Instant::now();
            for i in 0..n[0] {
                rt.block_on(async {
                    let name = table_name(i);
                    let c = engine.open_table(&name, None).await.unwrap();
                    c.close().await.unwrap();
                });
            }
            report_tables("open", begin);
        }
        "crash" => {
            // With half as much, the checkpoint would have to move on.
            let log = (LOG, n[1].max(8));
            let engine = start(&[(POOL, 1024), log]);
            load(rt, &engine, rows(n[0]));
            shut_down(engine);
            let engine = start(&[(POOL, n[2]), log]);
            rt.block_on(write_log(&engine, rows(n[0]), n[1]));
        }
        "recover" => {
            let begin = Instant::now();
            let _engine = start(&[(POOL, 1024), (LOG, n[0].max(8))]);
            let ms = begin.elapsed().as_secs_f64() * 1e3;
            println!("RESULT start_ms {ms:.1}");
            println!("RESULT cpu_ms {:.1}", cpu().as_secs_f64() * 1e3);
            print_backend();
        }
        c => panic!("no command {c}"),
    }
    // The crash, or files that are thrown away: no orderly shutdown.
    std::process::exit(0);
}
