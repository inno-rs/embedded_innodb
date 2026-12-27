//! What the I/O backends cost (issue #758): reads that miss the buffer pool,
//! commits with a sync, both together, and flushing many changed pages.
//!
//! This is the program for one run. `benches/round.py` builds it, makes the
//! files, sets the limit of the memory, and has a step for it.
//!
//! ```text
//! io_speed load  DIR MB
//! io_speed run   DIR MB POOL_MB SECONDS READERS WRITERS [NAME=VALUE...]
//! io_speed flush DIR MB POOL_MB [NAME=VALUE...]
//! ```
//!
//! * `load` makes a table with `MB` of rows of 1 KB, and a small one.
//! * `run`: `READERS` tasks read single rows from random places of the large
//!   table. `WRITERS` threads each update one row of the small table, which
//!   stays in the pool, and commit with a sync of the log. The pool should be
//!   much smaller than the large table. The warm-up takes a fifth of `SECONDS`
//!   in addition.
//! * `flush` changes a row in each of many pages, and then writes these pages
//!   with a checkpoint. Only the checkpoint is measured. The pool should hold
//!   the whole table.
//! * `NAME=VALUE`: settings of the engine, such as `io_backend=io_uring` and
//!   `flush_method=O_DIRECT`. The run fails if the system has no `io_uring` or
//!   no `O_DIRECT`, instead of measuring something else.
//!
//! `run` and `flush` change the files in `DIR`: give them a copy.
//!
//! The result is one line of JSON:
//!
//! * `reads_s`, `read_us`, `read_us_p99`: reads per second, and the median and
//!   the 99th percentile of their times. `commits_s` and the others are the
//!   same for the commits.
//! * `disk_kb`: what the process read from the disk for each read. It is less
//!   than a page if the page cache answered some of them.
//! * `pages_s`: pages written per second, and `pages`, how many there were.
//! * `cpu_us`: CPU time of the process for each operation, or for each page
//!   written. It has the threads of the kernel that work for the ring.
//! * `memory_max`: the limit of the cgroup, or `none`.

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use innodb::api::{
    CfgValue, ColAttr, ColType, Config, Engine, LckMode, ShutdownMode,
    SrchMode, TableSchema, TblFmt, TrxLevel,
};
use tokio::runtime::Handle;

const MB: u64 = 1 << 20;
const LARGE: &str = "bench/large";
const SMALL: &str = "bench/small";
const PAYLOAD: usize = 1000;
/// Rows of the small table that belong to one writer.
const OWN_ROWS: u64 = 50;
const MAX_WRITERS: u64 = 64;
/// Threads that load the table, or change its rows before a flush.
const LOADERS: u64 = 16;
/// `flush` changes every so many rows. At most 15 are in a page, so it changes
/// about every sixth page.
const STEP: u64 = 90;
/// How often `flush` writes the pages. An SSD can become slow after a few GB.
const FLUSHES: usize = 3;

/// Reads in one transaction.
const READS: usize = 100;

// The phases of `run`.
const WARM_UP: u8 = 0;
const MEASURE: u8 = 1;
const STOP: u8 = 2;

/// Rows of a table with `mb` of them.
fn rows(mb: u64) -> u64 {
    mb * MB / 1024
}

async fn start(dir: &str, pool_mb: u64, settings: &[String]) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("buffer_pool_size", pool_mb * MB).unwrap();
    c.set_int("log_file_size", 256 * MB).unwrap();
    c.set_int("log_buffer_size", 16 * MB).unwrap();
    c.set_int("flush_log_at_trx_commit", 1).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    for s in settings {
        let (name, value) = s.split_once('=').expect("NAME=VALUE");
        c.set_text(name, value).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    Engine::startup(c, None).await.unwrap()
}

/// Fails if the engine doesn't use the files as `settings` say. The large
/// table has been read.
fn check_settings(engine: &Engine, dir: &str, settings: &[String]) {
    for s in settings {
        // The environment can be stronger.
        let (name, value) = s.split_once('=').unwrap();
        let now = engine.cfg_get(name).unwrap();
        assert_eq!(now, CfgValue::Text(value.into()), "{name}");
    }
    let has = |s: &str| settings.iter().any(|x| x == s);
    let backend = format!("{:?}", engine.srv().unwrap().backend);
    let std = backend.contains("StdIoBackend");
    assert!(!(has("io_backend=io_uring") && std), "no io_uring: {backend}");
    let table = fs::canonicalize(format!("{dir}/{LARGE}.ibd")).unwrap();
    let mut open = 0;
    for fd in fs::read_dir("/proc/self/fd").unwrap() {
        let fd = fd.unwrap();
        if fs::read_link(fd.path()).is_ok_and(|p| p == table) {
            let info = fd.file_name().into_string().unwrap();
            let info = fs::read_to_string(format!("/proc/self/fdinfo/{info}"));
            let info = info.unwrap();
            let flags = info.lines().find_map(|l| l.strip_prefix("flags:"));
            let flags = i32::from_str_radix(flags.unwrap().trim(), 8).unwrap();
            let direct = flags & libc::O_DIRECT != 0;
            assert_eq!(direct, has("flush_method=O_DIRECT"), "O_DIRECT");
            open += 1;
        }
    }
    assert!(open > 0, "the table isn't open");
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

fn load(rt: &Handle, engine: &Engine, table: &str, rows: u64) {
    rt.block_on(create_table(engine, table));
    on_threads(LOADERS, |i| {
        rt.block_on(async {
            let keys = rows * i / LOADERS..rows * (i + 1) / LOADERS;
            for from in keys.clone().step_by(1000) {
                let level = TrxLevel::RepeatableRead;
                let trx = engine.trx_begin(level).await.unwrap();
                let mut c =
                    engine.open_table(table, Some(&trx)).await.unwrap();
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
    table: &str,
    keys: impl Iterator<Item = u64>,
    new: Option<u8>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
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

/// CPU time of the whole process, also of threads that have ended.
fn cpu() -> Duration {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Bytes that this process has read from a disk.
fn disk_bytes() -> u64 {
    let io = fs::read_to_string("/proc/self/io").unwrap();
    let line = io.lines().find_map(|l| l.strip_prefix("read_bytes: "));
    line.unwrap().parse().unwrap()
}

/// The limit of the memory that is in force, or `none`.
fn memory_max() -> String {
    let groups = fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = groups.lines().find_map(|l| l.strip_prefix("0::"));
    let file = format!("/sys/fs/cgroup{}/memory.max", group.unwrap_or(""));
    match fs::read_to_string(file).unwrap_or_default().trim() {
        "" | "max" => "none".into(),
        limit => limit.into(),
    }
}

/// The times of the operations that began and ended while the phase was
/// `MEASURE`.
struct Times<'a> {
    phase: &'a AtomicU8,
    times: Vec<Duration>,
}

impl Times<'_> {
    fn stop(&self) -> bool {
        self.phase.load(Relaxed) == STOP
    }

    async fn of<T>(&mut self, operation: impl Future<Output = T>) -> T {
        let (before, begin) = (self.phase.load(Relaxed), Instant::now());
        let result = operation.await;
        if before == MEASURE && self.phase.load(Relaxed) == MEASURE {
            self.times.push(begin.elapsed());
        }
        result
    }
}

/// Reads rows from random places until the phase is `STOP`. A transaction and
/// an open table are for many reads, because they cost more CPU time than a
/// read of a page.
async fn read(
    engine: Engine,
    rows: u64,
    phase: Arc<AtomicU8>,
) -> Vec<Duration> {
    let mut times = Times { phase: &phase, times: Vec::new() };
    while !times.stop() {
        let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = engine.open_table(LARGE, Some(&trx)).await.unwrap();
        let mut key = c.clust_search_tuple_create();
        let mut row = c.clust_read_tuple_create();
        for _ in 0..READS {
            if times.stop() {
                break;
            }
            key.write_u64(0, rand::random_range(0..rows)).unwrap();
            times
                .of(async {
                    let m = c.moveto(&key, SrchMode::Ge).await;
                    assert_eq!(m.into_result().unwrap(), 0);
                    c.read_row(&mut row).await.unwrap();
                })
                .await;
        }
        c.close().await.unwrap();
        trx.commit().await.unwrap();
    }
    times.times
}

/// Updates one of the rows of writer `i` and commits, until the phase is
/// `STOP`.
async fn write(engine: &Engine, i: u64, phase: &AtomicU8) -> Vec<Duration> {
    let mut times = Times { phase, times: Vec::new() };
    while !times.stop() {
        let key = i * OWN_ROWS + rand::random_range(0..OWN_ROWS);
        let new = Some(rand::random());
        times.of(access(engine, SMALL, [key].into_iter(), new)).await;
    }
    times.times
}

/// Prints how many operations there were each second, and their times.
fn report(what: &str, mut times: Vec<Duration>, seconds: f64) {
    if times.is_empty() {
        return;
    }
    times.sort_unstable();
    let us = |percent: usize| {
        times[(times.len() - 1) * percent / 100].as_secs_f64() * 1e6
    };
    print!("\"{what}s_s\": {:.1}, ", times.len() as f64 / seconds);
    print!("\"{what}_us\": {:.1}, ", us(50));
    print!("\"{what}_us_p99\": {:.1}, ", us(99));
}

fn run(
    rt: &Handle,
    engine: &Engine,
    rows: u64,
    time: Duration,
    (readers, writers): (u64, u64),
    check: impl Fn(),
) {
    assert!(writers <= MAX_WRITERS);
    rt.block_on(access(engine, LARGE, [0].into_iter(), None));
    check();
    let phase = Arc::new(AtomicU8::new(WARM_UP));
    let reads: Vec<_> = (0..readers)
        .map(|_| rt.spawn(read(engine.clone(), rows, phase.clone())))
        .collect();
    let commits = std::sync::Mutex::new(Vec::new());
    let (mut seconds, mut cpu_time, mut disk) = (0.0, Duration::ZERO, 0);
    std::thread::scope(|s| {
        s.spawn(|| {
            on_threads(writers, |i| {
                let times = rt.block_on(write(engine, i, &phase));
                commits.lock().unwrap().extend(times);
            })
        });
        std::thread::sleep(time / 5);
        let (cpu_0, disk_0, begin) = (cpu(), disk_bytes(), Instant::now());
        phase.store(MEASURE, Relaxed);
        std::thread::sleep(time);
        phase.store(STOP, Relaxed);
        seconds = begin.elapsed().as_secs_f64();
        cpu_time = cpu() - cpu_0;
        disk = disk_bytes() - disk_0;
    });
    let mut times = Vec::new();
    for r in reads {
        times.extend(rt.block_on(r).unwrap());
    }
    let commits = commits.into_inner().unwrap();
    let (n_reads, n) = (times.len(), times.len() + commits.len());
    report("read", times, seconds);
    report("commit", commits, seconds);
    if n_reads > 0 {
        print!("\"disk_kb\": {:.2}, ", disk as f64 / 1024.0 / n_reads as f64);
    }
    println!(
        "\"cpu_us\": {:.2}, \"memory_max\": \"{}\"}}",
        cpu_time.as_secs_f64() * 1e6 / n as f64,
        memory_max()
    );
}

fn flush(rt: &Handle, engine: &Engine, rows: u64, check: impl Fn()) {
    let srv = engine.srv().unwrap();
    let checkpoint = || {
        rt.block_on(srv.log.make_checkpoint_at(&srv.stack.pool, None, true))
            .unwrap();
    };
    let written =
        || engine.status_get_i64("buffer_pool_pages_written").unwrap();
    let (mut time, mut cpu_time, mut pages) =
        (Duration::ZERO, Duration::ZERO, 0);
    // The first one isn't measured. It has read the table.
    for i in 0..=FLUSHES {
        on_threads(LOADERS, |t| {
            let keys = rows * t / LOADERS..rows * (t + 1) / LOADERS;
            // Different rows of the same pages.
            let keys = keys.skip(i).step_by(STEP as usize);
            rt.block_on(access(engine, LARGE, keys, Some(i as u8)));
        });
        if i == 0 {
            check();
            checkpoint();
            continue;
        }
        let (pages_0, cpu_0, begin) = (written(), cpu(), Instant::now());
        checkpoint();
        time += begin.elapsed();
        cpu_time += cpu() - cpu_0;
        pages += written() - pages_0;
    }
    println!(
        "\"pages_s\": {:.0}, \"pages\": {pages}, \"cpu_us\": {:.2}, \
         \"memory_max\": \"{}\"}}",
        pages as f64 / time.as_secs_f64(),
        cpu_time.as_secs_f64() * 1e6 / pages as f64,
        memory_max()
    );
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
        .worker_threads(8)
        .thread_stack_size(16 << 20)
        .enable_all()
        .build()
        .unwrap();
    let rt = runtime.handle();
    let dir = args[1].as_str();
    let n = |i: usize| args[i].parse::<u64>().unwrap();
    let rows = rows(n(2));
    let start = |pool, settings| rt.block_on(start(dir, pool, settings));
    match args[0].as_str() {
        "load" => {
            let engine = start(1024, &[]);
            rt.block_on(engine.database_create("bench")).unwrap();
            load(rt, &engine, LARGE, rows);
            load(rt, &engine, SMALL, MAX_WRITERS * OWN_ROWS);
            rt.block_on(engine.shutdown(ShutdownMode::Normal)).unwrap();
        }
        "run" => {
            let settings = &args[7..];
            let engine = start(n(3), settings);
            let time = Duration::from_secs(n(4));
            print!("{{");
            run(rt, &engine, rows, time, (n(5), n(6)), || {
                check_settings(&engine, dir, settings)
            });
        }
        "flush" => {
            let settings = &args[4..];
            let engine = start(n(3), settings);
            print!("{{");
            flush(rt, &engine, rows, || {
                check_settings(&engine, dir, settings)
            });
        }
        c => panic!("no command {c}"),
    }
    // The files are thrown away: no orderly shutdown.
    std::process::exit(0);
}
