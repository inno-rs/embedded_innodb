//! How many MB/s one thread scans (issue #725), alone and while other
//! threads work.
//!
//! This is the program for one run. `benches/round.py` builds it, makes the
//! files, sets the limits, and has a step for it.
//!
//! ```text
//! scan_speed load DIR MB ROW TABLES
//! scan_speed run  DIR MB ROW SCAN POOL_MB SECONDS OTHERS THREADS
//! ```
//!
//! * `MB` (1,000,000 bytes) of rows, each with `ROW` bytes in its columns. Rows
//!   of more than 8 KB have most of their long column in pages of its own.
//! * `TABLES`: `one`; `index`, with a secondary index; or `two`, with another
//!   table that is six times as large.
//! * `SCAN`: `forward` or `backward` by primary key, `index` through the
//!   secondary index alone, or `index-rows` through it with the whole row.
//! * `OTHERS`: what `THREADS` other threads do meanwhile: `nothing`, `reads`
//!   and `updates` of single rows, `inserts` between the rows, or
//!   `other-table`, reads of the other table.
//!
//! `run` changes the files in `DIR`: give it a copy. It scans the table once
//! to warm up, and then again and again, always to the end, until `SECONDS`
//! are over. Each scan has a transaction of its own, so old versions pile up
//! for one scan at most. If the pool is smaller than one of the tables that are
//! read, the files are taken out of the system's page cache before each scan,
//! outside the measured time.
//!
//! The scanning thread has a core of its own. All other threads, also those of
//! the engine, run on one hardware thread of each other core.
//!
//! The result is one line of JSON:
//!
//! * `mb_s`: bytes of the columns that the scan returned.
//! * `pages_mb_s`: the pages that the first scan reads from the files. Not
//!   with `inserts`, where the table grows.
//! * `rows_s`, and `cpu_ns`: CPU time of the scanning thread for each row.
//! * `scans`, and `view_s`: the longest scan, and so the age of its view.
//! * `others_s`: operations of the other threads, and `alone_s`: the same
//!   before the scans began.
//! * `engine_cpus`: how many CPUs the engine's own tasks used.
//! * `disk_mb_s`: what the process read from a disk.
//! * `memory_max`, `io_max`: the limits of the cgroup, or `none`.

use std::{
    collections::BTreeSet,
    fs,
    hint::black_box,
    os::fd::AsRawFd,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread::Scope,
    time::{Duration, Instant},
};

use innodb::api::{
    ColAttr, ColType, Config, Cursor, DbErr, Engine, LckMode, ShutdownMode,
    SrchMode, TableSchema, TblFmt, TrxLevel,
};
use rand::Rng;
use tokio::runtime::Handle;

const TABLE: &str = "bench/t";
const OTHER: &str = "bench/other";
/// The other table has this many times the rows.
const OTHER_SIZE: u64 = 6;
/// Names of the threads that aren't the engine's.
const SCAN: &str = "scan";
const OTHERS: &str = "others";

/// The key of the `i`th loaded row. There is room for new rows between them.
fn key(i: u64) -> u64 {
    i << 32
}

/// The key in the secondary index: in another order than the primary key.
fn index_key(key: u64) -> u64 {
    key.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

async fn start(dir: &str, pool: u64) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("buffer_pool_size", pool).unwrap();
    c.set_int("log_file_size", 256 << 20).unwrap();
    c.set_int("log_buffer_size", 16 << 20).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    Engine::startup(c, None).await.unwrap()
}

async fn create_table(engine: &Engine, name: &str, index: bool) {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u64_notnull_col("k").unwrap();
    if index {
        // The scan of an index only gets columns with small numbers.
        s.add_u64_notnull_col("s").unwrap();
    }
    s.add_col("v", ColType::Blob, ColAttr::NONE, 0, 0).unwrap();
    let mut primary = s.add_index("PRIMARY").unwrap();
    primary.add_col("k", 0).unwrap();
    primary.set_clustered();
    if index {
        s.add_index("s").unwrap().add_col("s", 0).unwrap();
    }
    let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Inserts rows with these keys in one transaction.
async fn insert(
    engine: &Engine,
    table: &str,
    row_bytes: usize,
    index: bool,
    keys: impl Iterator<Item = u64>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let numbers = 1 + usize::from(index);
    let long = vec![b'x'; row_bytes - 8 * numbers];
    row.col_set_value(numbers, Some(&long)).unwrap();
    for k in keys {
        row.write_u64(0, k).unwrap();
        if index {
            row.write_u64(1, index_key(k)).unwrap();
        }
        c.insert_row(&row).await.unwrap();
    }
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Reads the row with key `k`, and updates it if there is a `new` value.
async fn access(
    engine: &Engine,
    table: &str,
    k: u64,
    new: Option<(u8, usize)>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
    if new.is_some() {
        c.set_lock_mode(LckMode::X).await.unwrap();
    }
    let mut key = c.clust_search_tuple_create();
    key.write_u64(0, k).unwrap();
    let m = c.moveto(&key, SrchMode::Ge).await;
    assert_eq!(m.into_result().unwrap(), 0);
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    if let Some((byte, row_bytes)) = new {
        let mut changed = c.clust_read_tuple_create();
        changed.write_u64(0, k).unwrap();
        changed.col_set_value(1, Some(&vec![byte; row_bytes - 8])).unwrap();
        c.update_row(&row, &changed).await.unwrap();
    }
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Loads the rows in the order of their keys with one thread, so that they
/// are in this order in the file, too.
async fn load(
    engine: &Engine,
    name: &str,
    rows: u64,
    row: usize,
    index: bool,
) {
    create_table(engine, name, index).await;
    for from in (0..rows).step_by(1000) {
        let keys = (from..(from + 1000).min(rows)).map(key);
        insert(engine, name, row, index, keys).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Forward,
    Backward,
    Index,
    IndexRows,
}

/// Scans the table, and checks that no loaded row is missing. Returns the
/// rows and their bytes, with those that were inserted since.
async fn scan(engine: &Engine, scan: Scan, loaded: u64) -> (u64, u64) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let table = engine.open_table(TABLE, Some(&trx)).await.unwrap();
    let mut c: Cursor<'_> = match scan {
        Scan::Forward | Scan::Backward => table,
        _ => {
            let index = table.open_index_using_name("s").await.unwrap();
            table.close().await.unwrap();
            index
        }
    };
    let mut row = match scan {
        Scan::Index => c.sec_read_tuple_create(),
        _ => c.clust_read_tuple_create(),
    };
    if scan == Scan::IndexRows {
        c.set_cluster_access();
    }
    let (mut rows, mut bytes) = (0, 0);
    let (mut old_rows, mut sum) = (0, 0);
    let mut at = match scan {
        Scan::Backward => c.last().await,
        _ => c.first().await,
    };
    while at.is_ok() {
        c.read_row(&mut row).await.unwrap();
        // An entry of the index has the key and its own column.
        for column in 0..row.n_user_cols().min(row.n_cols()) {
            let value = black_box(row.col_get_value(column).unwrap());
            bytes += value.unwrap().len() as u64;
        }
        rows += 1;
        let k = row.read_u64(0).unwrap().unwrap();
        if k == key(k >> 32) {
            old_rows += 1;
            sum += k >> 32;
        }
        at = match scan {
            Scan::Backward => c.prev().await,
            _ => c.next().await,
        };
    }
    assert_eq!(at.unwrap_err().code(), DbErr::EndOfIndex);
    assert_eq!((old_rows, sum), (loaded, loaded * (loaded - 1) / 2));
    c.close().await.unwrap();
    trx.commit().await.unwrap();
    (rows, bytes)
}

/// The CPUs this thread may use.
fn allowed_cpus() -> BTreeSet<usize> {
    // SAFETY: an empty set is all zeros, and the kernel fills it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let size = size_of_val(&set);
        assert_eq!(libc::sched_getaffinity(0, size, &mut set), 0);
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&i| libc::CPU_ISSET(i, &set))
            .collect()
    }
}

/// Pins this thread. Threads that it starts inherit that.
fn pin(cpus: &BTreeSet<usize>) {
    // SAFETY: as above.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        cpus.iter().for_each(|&i| libc::CPU_SET(i, &mut set));
        assert_eq!(libc::sched_setaffinity(0, size_of_val(&set), &set), 0);
    }
    assert_eq!(&allowed_cpus(), cpus);
}

/// The first hardware thread of the core that `cpu` is on.
fn core_of(cpu: usize) -> usize {
    let file = format!(
        "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
    );
    let list = fs::read_to_string(file).unwrap();
    list.split([',', '-']).next().unwrap().trim().parse().unwrap()
}

/// A CPU for the scan, and those for everybody else: one hardware thread of
/// each other core.
fn divide_cpus() -> (BTreeSet<usize>, BTreeSet<usize>) {
    let mut cores = BTreeSet::new();
    let mut cpus = allowed_cpus();
    cpus.retain(|&cpu| cores.insert(core_of(cpu)));
    let scan = cpus.pop_last().unwrap();
    assert!(!cpus.is_empty(), "the scan needs a core of its own");
    ([scan].into(), cpus)
}

/// CPU time in ns of the threads for which `which` is true for the name. Only
/// for threads that don't end meanwhile.
fn cpu_ns(which: impl Fn(&str) -> bool) -> u64 {
    let mut ns = 0;
    for task in fs::read_dir("/proc/self/task").unwrap() {
        let read =
            |f| fs::read_to_string(task.as_ref().unwrap().path().join(f));
        // A thread may have ended.
        if let (Ok(name), Ok(stat)) = (read("comm"), read("schedstat"))
            && which(name.trim())
        {
            ns += stat.split(' ').next().unwrap().parse::<u64>().unwrap();
        }
    }
    ns
}

/// CPU time in ns of the whole process, also of threads that have ended: those
/// that read files end when they had nothing to do for ten seconds.
fn process_cpu_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Bytes that this process has read from a disk.
fn disk_bytes() -> u64 {
    let io = fs::read_to_string("/proc/self/io").unwrap();
    let line = io.lines().find_map(|l| l.strip_prefix("read_bytes: "));
    line.unwrap().parse().unwrap()
}

/// A limit of the cgroup that is in force, or `none`.
fn limit(file: &str) -> String {
    let groups = fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = groups.lines().find_map(|l| l.strip_prefix("0::"));
    let file = format!("/sys/fs/cgroup{}/{file}", group.unwrap_or(""));
    match fs::read_to_string(file).unwrap_or_default().trim() {
        "" | "max" => "none".into(),
        limit => limit.into(),
    }
}

/// Takes the files out of the page cache. Only what is on the disk can go.
fn drop_page_cache(dir: &str) {
    for f in fs::read_dir(dir).unwrap() {
        let path = f.unwrap().path();
        if path.is_dir() {
            drop_page_cache(path.to_str().unwrap());
            continue;
        }
        let f = fs::File::open(path).unwrap();
        f.sync_all().unwrap();
        let advice = libc::POSIX_FADV_DONTNEED;
        // SAFETY: the descriptor is open.
        let r = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, advice) };
        assert_eq!(r, 0);
    }
}

struct Run<'a> {
    rt: &'a Handle,
    engine: &'a Engine,
    dir: &'a str,
    rows: u64,
    row: usize,
    scan: Scan,
    from_disk: bool,
    time: Duration,
    others: &'a str,
    threads: usize,
    /// The CPUs of all threads but the one that scans.
    cpus: BTreeSet<usize>,
    /// Operations of the other threads.
    ops: AtomicU64,
    stop: AtomicBool,
}

impl Run<'_> {
    /// One of the other threads.
    fn work(&self) {
        pin(&self.cpus);
        let (engine, mut rng) = (self.engine, rand::rng());
        while !self.stop.load(Relaxed) {
            let k = key(rng.random_range(0..self.rows));
            let n = self.ops.load(Relaxed);
            self.rt.block_on(async {
                match self.others {
                    "reads" => access(engine, TABLE, k, None).await,
                    "updates" => {
                        let new = Some((n as u8, self.row));
                        access(engine, TABLE, k, new).await
                    }
                    "inserts" => {
                        let k = k + rng.random_range(1..1 << 32);
                        let keys = std::iter::once(k);
                        insert(engine, TABLE, self.row, false, keys).await
                    }
                    "other-table" => {
                        let rows = self.rows * OTHER_SIZE;
                        let k = key(rng.random_range(0..rows));
                        access(engine, OTHER, k, None).await
                    }
                    o => panic!("others: {o}"),
                }
            });
            self.ops.fetch_add(1, Relaxed);
        }
    }

    /// The thread that scans. It starts the others in `scope`.
    fn measure<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        let one_scan =
            || self.rt.block_on(scan(self.engine, self.scan, self.rows));
        let pages_read =
            || self.engine.status_get_i64("bytes_total_read").unwrap();
        let before = pages_read();
        let (_, table_bytes) = one_scan();
        let pages = (pages_read() - before) as f64;

        for _ in 0..self.threads {
            thread(OTHERS).spawn_scoped(scope, || self.work()).unwrap();
        }
        let pause = self.time.min(Duration::from_secs(1));
        let mut alone = 0.0;
        if self.threads > 0 {
            std::thread::sleep(pause);
            let (n, begin) = (self.ops.load(Relaxed), Instant::now());
            std::thread::sleep(pause);
            alone = (self.ops.load(Relaxed) - n) as f64
                / begin.elapsed().as_secs_f64();
        }

        let engine_cpu = || {
            let not_engine = cpu_ns(|name| name == SCAN || name == OTHERS);
            process_cpu_ns().saturating_sub(not_engine)
        };
        let (ops, engine_before) = (self.ops.load(Relaxed), engine_cpu());
        let begin = Instant::now();
        let (mut time, mut view) = (Duration::ZERO, Duration::ZERO);
        let (mut scans, mut rows, mut bytes) = (0, 0, 0);
        let (mut cpu, mut disk) = (0, 0);
        while begin.elapsed() < self.time {
            if self.from_disk {
                drop_page_cache(self.dir);
            }
            let (disk_0, cpu_0) = (disk_bytes(), cpu_ns(|name| name == SCAN));
            let t = Instant::now();
            let n = one_scan();
            let t = t.elapsed();
            cpu += cpu_ns(|name| name == SCAN) - cpu_0;
            disk += disk_bytes() - disk_0;
            (scans, rows, bytes) = (scans + 1, rows + n.0, bytes + n.1);
            (time, view) = (time + t, view.max(t));
        }
        let wall = begin.elapsed().as_secs_f64();
        let others = (self.ops.load(Relaxed) - ops) as f64 / wall;
        let engine_cpus =
            engine_cpu().saturating_sub(engine_before) as f64 / wall / 1e9;
        self.stop.store(true, Relaxed);

        let s = time.as_secs_f64();
        let mb_s = bytes as f64 / 1e6 / s;
        print!("{{\"mb_s\": {mb_s:.1}");
        if self.others != "inserts" {
            print!(
                ", \"pages_mb_s\": {:.1}",
                mb_s * pages / table_bytes as f64
            );
        }
        print!(", \"rows_s\": {:.0}", rows as f64 / s);
        print!(", \"cpu_ns\": {:.1}", cpu as f64 / rows as f64);
        print!(", \"scans\": {scans}, \"view_s\": {:.3}", view.as_secs_f64());
        if self.threads > 0 {
            print!(", \"others_s\": {others:.0}, \"alone_s\": {alone:.0}");
        }
        print!(", \"engine_cpus\": {engine_cpus:.2}");
        print!(", \"disk_mb_s\": {:.1}", disk as f64 / 1e6 / s);
        println!(
            ", \"memory_max\": \"{}\", \"io_max\": \"{}\"}}",
            limit("memory.max"),
            limit("io.max")
        );
    }
}

fn thread(name: &str) -> std::thread::Builder {
    std::thread::Builder::new().name(name.into()).stack_size(16 << 20)
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench") // `cargo bench` adds it
        .collect();
    if args.len() < 5 {
        println!("run benches/round.py instead");
        return;
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        hook(p);
        std::process::exit(101);
    }));
    let (scan_cpu, cpus) = divide_cpus();
    pin(&cpus);
    let engine_cpus = cpus.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(16 << 20)
        .thread_name("engine")
        // The thread that scans may start a thread for a read of a file. It
        // would inherit the core.
        .on_thread_start(move || pin(&engine_cpus))
        .enable_all()
        .build()
        .unwrap();
    let dir = args[1].as_str();
    let n = |i: usize| args[i].parse::<u64>().unwrap();
    let (mb, row) = (n(2), n(3) as usize);
    let rows = mb * 1_000_000 / row as u64;
    if args[0] == "load" {
        rt.block_on(async {
            let engine = start(dir, 1 << 30).await;
            engine.database_create("bench").await.unwrap();
            load(&engine, TABLE, rows, row, args[4] == "index").await;
            if args[4] == "two" {
                load(&engine, OTHER, rows * OTHER_SIZE, row, false).await;
            }
            engine.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        return;
    }
    assert_eq!(args[0], "run");
    let scan = match args[4].as_str() {
        "forward" => Scan::Forward,
        "backward" => Scan::Backward,
        "index" => Scan::Index,
        "index-rows" => Scan::IndexRows,
        s => panic!("scan: {s}"),
    };
    let from_disk = n(5) < mb || args[7] == "other-table";
    if from_disk {
        drop_page_cache(dir);
    }
    let engine = rt.block_on(start(dir, n(5) * 1_000_000));
    let run = Run {
        rt: rt.handle(),
        engine: &engine,
        dir,
        rows,
        row,
        scan,
        from_disk,
        time: Duration::from_secs_f64(args[6].parse().unwrap()),
        others: &args[7],
        threads: n(8) as usize,
        cpus,
        ops: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    };
    std::thread::scope(|scope| {
        let measure = || {
            pin(&scan_cpu);
            run.measure(scope);
        };
        thread(SCAN).spawn_scoped(scope, measure).unwrap();
    });
    // The files are thrown away: no orderly shutdown.
    std::process::exit(0);
}
