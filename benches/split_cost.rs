//! What page splits and the exclusive index latch cost when many threads
//! insert (step 4 of issue #308; results in `docs/design/split-cost.md`).
//!
//! This is the program for one run. `benches/split_cost/run.py` builds it,
//! runs all configurations in turns and prints the tables:
//!
//! ```text
//! python3 benches/split_cost/run.py
//! ```
//!
//! ```text
//! split_cost load DIR ORDER ROW TABLES RSEGS
//! split_cost run  DIR ORDER ROW TABLES READS SECONDS THREADS...
//! ```
//!
//! * `ORDER`: `random` or `rising`, the order of the keys.
//! * `ROW`: bytes of a row, the 8 bytes of the key included.
//! * `TABLES`: 1 (all threads share one table), or a number of tables;
//!   thread `i` then uses table `i` only.
//! * `RSEGS`: rollback segments. With 1 all transactions share one.
//! * `READS`: percentage of operations that read a row by its key.
//!
//! Two environment variables change what is loaded, and have to be the same
//! for `load` and `run`:
//!
//! * `SPLIT_COST_LOAD_MB`: user bytes loaded before the measurement, 200 MB
//!   if not set.
//! * `SPLIT_COST_INDEX=1`: the table has a secondary index, and reads go
//!   through it.
//!
//! `run` changes the files in `DIR`: give it a copy. It measures every
//! thread count of the list in turn, on the same growing tables. Every
//! operation is a transaction, as in YCSB.

use std::{
    path::Path,
    sync::{
        Barrier,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use innodb::api::{
    ColAttr, ColType, Config, Cursor, Engine, ShutdownMode, SrchMode,
    TableSchema, TblFmt, Trx, TrxLevel, Tuple,
};
use rand::Rng;
use tokio::runtime::Handle;

const MAX_LOADED_ROWS: u64 = 1_000_000;
const WARM_UP: Duration = Duration::from_millis(150);

// `counters.patch` replaces these two: the engine it patches counts waits.
fn reset_counters() {}
fn counters() -> Vec<(&'static str, u64)> {
    Vec::new()
}

#[derive(Clone, Copy)]
struct Workload {
    rising: bool,
    row: usize,
    tables: usize,
    /// User bytes of the rows loaded before the measurement.
    loaded_bytes: u64,
    /// Whether there is a secondary index, for the reads.
    index: bool,
}

impl Workload {
    fn parse(a: &[String]) -> Self {
        assert!(a[0] == "random" || a[0] == "rising", "order: {}", a[0]);
        Workload {
            rising: a[0] == "rising",
            row: a[1].parse().unwrap(),
            tables: a[2].parse().unwrap(),
            loaded_bytes: std::env::var("SPLIT_COST_LOAD_MB")
                .map_or(200, |mb| mb.parse::<u64>().unwrap())
                << 20,
            index: std::env::var_os("SPLIT_COST_INDEX").is_some(),
        }
    }

    /// Rows loaded into each table.
    fn loaded(&self) -> u64 {
        (self.loaded_bytes / self.row as u64).min(MAX_LOADED_ROWS)
            / self.tables as u64
    }

    /// Bytes of a row beside its keys.
    fn payload(&self) -> usize {
        self.row - if self.index { 16 } else { 8 }
    }

    /// The key of the `i`th row. The mixing (the finalizer of SplitMix64)
    /// is a bijection, so random keys are never inserted twice.
    fn key(&self, i: u64) -> u64 {
        if self.rising {
            return i;
        }
        let z = (i ^ (i >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// The key in the secondary index of the row with `key`.
fn index_key(key: u64) -> u64 {
    key.reverse_bits()
}

fn table_name(t: usize) -> String {
    format!("bench/t{t}")
}

async fn start(dir: &Path) -> Engine {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    // Everything stays in memory, and the log is written once a second.
    c.set_int("buffer_pool_size", 3 << 30).unwrap();
    c.set_int("log_file_size", 256 << 20).unwrap();
    c.set_int("log_buffer_size", 64 << 20).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    Engine::startup(c, Some("Barracuda")).await.unwrap()
}

/// A cursor that is used by one transaction after another, as the YCSB
/// driver does with the C API.
struct Session<'e> {
    engine: &'e Engine,
    cursor: Cursor<'static>,
    /// On the secondary index, if there is one.
    index: Option<Cursor<'static>>,
    row: Tuple,
    key: Tuple,
    payload: Vec<u8>,
}

impl<'e> Session<'e> {
    async fn new(engine: &'e Engine, table: usize, w: Workload) -> Self {
        let cursor = engine.open_table(&table_name(table), None).await;
        let cursor = cursor.unwrap();
        let mut key = cursor.clust_search_tuple_create();
        let mut index = None;
        if w.index {
            let mut c = cursor.open_index_using_name("s").await.unwrap();
            c.set_cluster_access();
            key = c.sec_search_tuple_create();
            index = Some(c);
        }
        Session {
            engine,
            row: cursor.clust_read_tuple_create(),
            key,
            cursor,
            index,
            payload: vec![b'x'; w.payload()],
        }
    }

    /// Runs `ops` (key, whether to insert it) in a transaction.
    async fn transaction(&mut self, ops: impl Iterator<Item = (u64, bool)>) {
        let level = TrxLevel::RepeatableRead;
        let trx = Box::new(self.engine.trx_begin(level).await.unwrap());
        // SAFETY: `trx` outlives its use by the cursor: `reset` detaches it
        // below, and a panic before that ends the process (`main`).
        let t: &'static Trx = unsafe { &*std::ptr::from_ref(&*trx) };
        self.cursor.attach_trx(t).unwrap();
        if let Some(c) = &mut self.index {
            c.attach_trx(t).unwrap();
        }
        for (key, insert) in ops {
            if insert {
                self.row.write_u64(0, key).unwrap();
                self.row.col_set_value(1, Some(&self.payload)).unwrap();
                if self.index.is_some() {
                    self.row.write_u64(2, index_key(key)).unwrap();
                }
                self.cursor.insert_row(&self.row).await.unwrap();
            } else {
                let (cursor, k) = match &mut self.index {
                    Some(c) => (c, index_key(key)),
                    None => (&mut self.cursor, key),
                };
                self.key.write_u64(0, k).unwrap();
                let m = cursor.moveto(&self.key, SrchMode::Ge).await;
                m.status.unwrap();
                cursor.read_row(&mut self.row).await.unwrap();
                assert_eq!(self.row.read_u64(0).unwrap(), Some(key));
            }
        }
        self.cursor.reset().await.unwrap();
        if let Some(c) = &mut self.index {
            c.reset().await.unwrap();
        }
        trx.commit().await.unwrap();
    }
}

async fn create_tables(engine: &Engine, w: Workload) {
    engine.database_create("bench").await.unwrap();
    for t in 0..w.tables {
        let name = table_name(t);
        let mut s = TableSchema::new(&name, TblFmt::Compact, 0).unwrap();
        s.add_u64_notnull_col("k").unwrap();
        let len = w.payload() as u32;
        s.add_col("v", ColType::Varbinary, ColAttr::NONE, 0, len).unwrap();
        let mut key = s.add_index("PRIMARY").unwrap();
        key.add_col("k", 0).unwrap();
        key.set_clustered();
        if w.index {
            s.add_u64_notnull_col("s").unwrap();
            s.add_index("s").unwrap().add_col("s", 0).unwrap();
        }
        let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
    }
}

/// Runs `f(i)` for `i` in `0..n`, each on an OS thread with a large stack.
fn on_threads<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let f = &f;
    std::thread::scope(|s| {
        let spawn = |i| {
            std::thread::Builder::new()
                .stack_size(16 << 20)
                .spawn_scoped(s, move || f(i))
                .unwrap()
        };
        let handles: Vec<_> = (0..n).map(spawn).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn load(rt: &Handle, engine: &Engine, w: Workload) {
    rt.block_on(create_tables(engine, w));
    // One thread per table, so that rising keys fill the pages as one
    // thread would.
    let next = AtomicUsize::new(0);
    on_threads(w.tables.min(16), |_| {
        rt.block_on(async {
            loop {
                let t = next.fetch_add(1, Relaxed);
                if t >= w.tables {
                    break;
                }
                let mut s = Session::new(engine, t, w).await;
                let n = w.loaded();
                for from in (0..n).step_by(1000) {
                    let rows = from..(from + 1000).min(n);
                    s.transaction(rows.map(|i| (w.key(i), true))).await;
                }
            }
        })
    });
}

/// Reads a few rows of every page, so that the pages are in the buffer pool.
fn warm_up(rt: &Handle, engine: &Engine, w: Workload) {
    const THREADS: usize = 32;
    let step = (1500 / w.row).max(1) * THREADS;
    on_threads(THREADS, |i| {
        rt.block_on(async {
            for t in (i % w.tables..w.tables).step_by(THREADS) {
                let mut s = Session::new(engine, t, w).await;
                // With a table per thread, each reads its own.
                let (from, step) = match w.tables {
                    1 => (i * step / THREADS, step),
                    _ => (0, step / THREADS),
                };
                let rows = (from as u64..w.loaded()).step_by(step);
                s.transaction(rows.map(|i| (w.key(i), false))).await;
            }
        })
    });
}

fn thread_cpu_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// What one thread did.
#[derive(Default)]
struct Done {
    ops: u64,
    inserts: u64,
    wall_ns: u64,
    cpu_ns: u64,
    counters: Vec<(&'static str, u64)>,
}

struct Run<'a> {
    rt: &'a Handle,
    engine: &'a Engine,
    w: Workload,
    reads: u32,
    time: Duration,
    /// Rows of each table so far.
    rows: &'a [AtomicU64],
}

impl Run<'_> {
    fn measure(&self, threads: usize) -> Vec<Done> {
        let ready = Barrier::new(threads);
        on_threads(threads, |i| {
            let table = i % self.w.tables;
            let mut s =
                self.rt.block_on(Session::new(self.engine, table, self.w));
            let mut rng = rand::rng();
            ready.wait();
            let begin = Instant::now();
            while begin.elapsed() < WARM_UP {
                self.step(&mut s, table, &mut rng, &mut Done::default());
            }
            let mut d = Done::default();
            reset_counters();
            let (wall, cpu) = (Instant::now(), thread_cpu_ns());
            while wall.elapsed() < self.time {
                self.step(&mut s, table, &mut rng, &mut d);
            }
            d.wall_ns = wall.elapsed().as_nanos() as u64;
            d.cpu_ns = thread_cpu_ns() - cpu;
            d.counters = counters();
            d
        })
    }

    fn step(
        &self,
        s: &mut Session<'_>,
        table: usize,
        rng: &mut impl Rng,
        d: &mut Done,
    ) {
        let insert = rng.random_range(0..100) >= self.reads;
        let i = if insert {
            self.rows[table].fetch_add(1, Relaxed)
        } else {
            // One of the loaded rows: a later one may not be there yet.
            rng.random_range(0..self.w.loaded())
        };
        let op = (self.w.key(i), insert);
        self.rt.block_on(s.transaction(std::iter::once(op)));
        d.ops += 1;
        d.inserts += u64::from(insert);
    }

    fn report(&self, threads: usize, done: &[Done]) {
        let sum = |f: fn(&Done) -> u64| done.iter().map(f).sum::<u64>();
        // Each thread's own rate: they stop at slightly different times.
        let per_s: f64 =
            done.iter().map(|d| d.ops as f64 * 1e9 / d.wall_ns as f64).sum();
        print!(
            "RESULT threads={threads} per_s={per_s:.0} ops={} inserts={} \
             wall_ns={} cpu_ns={}",
            sum(|d| d.ops),
            sum(|d| d.inserts),
            sum(|d| d.wall_ns),
            sum(|d| d.cpu_ns),
        );
        for (i, (name, _)) in done[0].counters.iter().enumerate() {
            let n: u64 = done.iter().map(|d| d.counters[i].1).sum();
            print!(" {name}={n}");
        }
        println!();
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench") // `cargo bench` adds it
        .collect();
    if args.len() < 5 {
        println!("run benches/split_cost/run.py instead");
        return;
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        hook(p);
        std::process::exit(101);
    }));
    // `run` takes the rollback segments that `load` has created.
    let rsegs = if args[0] == "load" { &args[5] } else { "1" };
    // SAFETY: there is no other thread yet.
    unsafe { std::env::set_var("INNODB_ROLLBACK_SEGMENTS", rsegs) };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(16 << 20)
        .enable_all()
        .build()
        .unwrap();
    let dir = Path::new(&args[1]);
    let w = Workload::parse(&args[2..]);
    let engine = rt.block_on(start(dir));
    let n = |i: usize| args[i].parse::<usize>().unwrap();
    if args[0] == "load" {
        load(rt.handle(), &engine, w);
        rt.block_on(engine.shutdown(ShutdownMode::Normal)).unwrap();
        return;
    }
    assert_eq!(args[0], "run");
    warm_up(rt.handle(), &engine, w);
    let rows: Vec<_> =
        (0..w.tables).map(|_| AtomicU64::new(w.loaded())).collect();
    let run = Run {
        rt: rt.handle(),
        engine: &engine,
        w,
        reads: n(5) as u32,
        time: Duration::from_secs_f64(args[6].parse().unwrap()),
        rows: &rows,
    };
    for threads in args[7..].iter().map(|t| t.parse().unwrap()) {
        run.report(threads, &run.measure(threads));
    }
    // The files are thrown away: no orderly shutdown.
}
