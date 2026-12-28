//! What `scan_pages` gains and costs (issue #888): scans of tables of different
//! sizes, alone and beside one thread of lookups.
//!
//! ```text
//! scan_pages load DIR POOL_MB
//! scan_pages run  DIR POOL_MB CASE SECONDS [NAME=VALUE...]
//! ```
//!
//! `load` makes five tables: `large` has 8 times the size of the pool, `more`
//! 1.1 times, `fits` half of it, and `hot` twice its size. `indexed` is as large
//! as `large`, and has an index in which its rows are in random order.
//! `NAME=VALUE` are settings of the engine. `CASE` is one of
//!
//! * `beside-N`: lookups in `hot` beside N scans of `large`, which begin at
//!   different places and go round and round, for `SECONDS`. With `beside-0`
//!   the lookups are alone;
//! * `rows-N`: the same beside N scans of `indexed` by its index, which look up
//!   whole rows;
//! * `more-alone` and `more-beside`: 20 scans of `more`, one after the other,
//!   the second one beside lookups in `hot`. With a pool of 512 MB or more, 6;
//! * `large`: one scan of `large`, alone;
//! * `fits`: as many scans of `fits`;
//! * `memory`: lookups in `fits`, all in memory, for `SECONDS`.
//!
//! Of the lookups in `hot`, 80 % are for the first 20 % of the rows, which are
//! 0.4 times the pool. Before the measured time, these rows are read into the
//! pool and the pool is filled, and then everything runs for a quarter of
//! `SECONDS`.
//!
//! The result is one line of JSON: `lookups_s`, `hit_rate`, `p50_us` and
//! `p99_us` of the lookups, `scan_mb_s` of all scans together, `read_mb`, which
//! the pool has read, `waited_mb`, the part of it that wasn't read ahead, and
//! `scan_s`, the time of each scan, except with `beside-N` and `rows-N`. A lookup counts as a
//! hit if it took less than 35 µs. The disk needs longer, and so this holds only
//! with `flush_method=O_DIRECT`.

use std::{
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant},
};

use innodb::{
    api::{
        ColAttr, ColType, Config, Engine, ShutdownMode, SrchMode, TableSchema,
        TblFmt, TrxLevel,
    },
    buf::pool::BufferPool,
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use tokio::runtime::{Builder, Handle};

const ROW: usize = 1000;
/// Rows on a page that was filled in the order of the keys.
const ROWS_PER_PAGE: u64 = 15;
const HIT: Duration = Duration::from_micros(35);

fn rows(table: &str, pool: u64) -> u64 {
    let pages = pool / 16384;
    ROWS_PER_PAGE
        * match table {
            "large" | "indexed" => pages * 8,
            "more" => pages * 11 / 10,
            "fits" => pages / 2,
            "hot" => pages * 2,
            t => panic!("table {t}"),
        }
}

async fn start(dir: &str, pool: u64, settings: &[String]) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("buffer_pool_size", pool).unwrap();
    c.set_int("log_file_size", 256 << 20).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    for s in settings {
        let (name, value) = s.split_once('=').expect("NAME=VALUE");
        c.set_text(name, value).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    Engine::startup(c, None).await.unwrap()
}

async fn load(engine: &Engine, table: &str, n: u64) {
    let name = format!("bench/{table}");
    let mut s = TableSchema::new(&name, TblFmt::Compact, 0).unwrap();
    s.add_u64_notnull_col("k").unwrap();
    s.add_col("v", ColType::Blob, ColAttr::NONE, 0, 0).unwrap();
    let mut primary = s.add_index("PRIMARY").unwrap();
    primary.add_col("k", 0).unwrap();
    primary.set_clustered();
    let mut order: Vec<u64> = Vec::new();
    if table == "indexed" {
        s.add_u64_notnull_col("s").unwrap();
        s.add_index("s").unwrap().add_col("s", 0).unwrap();
        order.extend(0..n);
        order.shuffle(&mut StdRng::seed_from_u64(1));
    }
    let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let mut next = 0;
    while next < n {
        let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = engine.open_table(&name, Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.col_set_value(1, Some(&[b'x'; ROW])).unwrap();
        for k in next..n.min(next + 5000) {
            row.write_u64(0, k).unwrap();
            if let Some(&s) = order.get(k as usize) {
                row.write_u64(2, s).unwrap();
            }
            c.insert_row(&row).await.unwrap();
        }
        next += 5000;
        c.close().await.unwrap();
        trx.commit().await.unwrap();
    }
}

/// Reads the rows from `from` to the end, or until `stop`. Adds their bytes to
/// `bytes`. `indexed` is read in the order of its index, from its row `from` on.
async fn scan(
    engine: &Engine,
    table: &str,
    from: u64,
    stop: impl Fn(u64) -> bool,
    bytes: &AtomicU64,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let name = format!("bench/{table}");
    let mut c = engine.open_table(&name, Some(&trx)).await.unwrap();
    let mut key = if table == "indexed" {
        c = c.open_index_using_name("s").await.unwrap();
        c.set_cluster_access();
        c.sec_search_tuple_create()
    } else {
        c.clust_search_tuple_create()
    };
    key.write_u64(0, from).unwrap();
    let mut at = c.moveto(&key, SrchMode::Ge).await.into_result().map(|_| ());
    let mut row = c.clust_read_tuple_create();
    let (mut n, mut new) = (0, 0);
    while at.is_ok() && !stop(from + n) {
        c.read_row(&mut row).await.unwrap();
        new += black_box(row.col_get_value(1).unwrap()).unwrap().len() + 8;
        n += 1;
        if n % 1000 == 0 {
            bytes.fetch_add(std::mem::take(&mut new) as u64, Relaxed);
        }
        at = c.next().await;
    }
    bytes.fetch_add(new as u64, Relaxed);
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

async fn lookup(engine: &Engine, table: &str, k: u64) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u64(0, k).unwrap();
    let m = c.moveto(&key, SrchMode::Ge).await;
    assert_eq!(m.into_result().unwrap(), 0);
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    black_box(row.col_get_value(1).unwrap());
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Looks rows up until `stop`. Returns the times in ns of those lookups that
/// began while it `counts`.
fn lookups(
    rt: &Handle,
    engine: &Engine,
    table: &str,
    n: u64,
    counts: &AtomicBool,
    stop: &AtomicBool,
) -> Vec<u32> {
    let mut rng = StdRng::seed_from_u64(1);
    let mut times = Vec::new();
    let name = format!("bench/{table}");
    while !stop.load(Relaxed) {
        let k = match table {
            "hot" if rng.random_ratio(4, 5) => rng.random_range(0..n / 5),
            "hot" => rng.random_range(n / 5..n),
            _ => rng.random_range(0..n),
        };
        let is_counted = counts.load(Relaxed);
        let begin = Instant::now();
        rt.block_on(lookup(engine, &name, k));
        if is_counted {
            times.push(begin.elapsed().as_nanos() as u32);
        }
    }
    times
}

fn run(rt: &Handle, engine: &Engine, pool: u64, case: &str, time: Duration) {
    let (counts, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let bytes = AtomicU64::new(0);
    let reads = || {
        let s = engine.srv().unwrap().stack.pool.stats();
        (s.reads, s.read_ahead_pages)
    };
    let all = |_| false;
    let beside = match case.split_once('-') {
        Some(("beside", n)) => Some(("large", n.parse().unwrap())),
        Some(("rows", n)) => Some(("indexed", n.parse().unwrap())),
        _ => None,
    };
    let searched = match case {
        "memory" => Some("fits"),
        "more-beside" => Some("hot"),
        _ => beside.map(|_| "hot"),
    };
    rt.block_on(async {
        let ignored = AtomicU64::new(0);
        if case == "memory" {
            scan(engine, "fits", 0, all, &ignored).await;
        } else {
            // Fills the pool with pages that nobody needs.
            let n = rows("hot", pool);
            scan(engine, "hot", n / 5, all, &ignored).await;
        }
        if searched == Some("hot") {
            // One row of each page, and not with a scan: that would have pages
            // of its own, and wouldn't leave the others in the pool.
            let end = rows("hot", pool) / 5;
            for _ in 0..2 {
                for k in (0..end).step_by(ROWS_PER_PAGE as usize) {
                    lookup(engine, "bench/hot", k).await;
                }
            }
        }
    });
    // In a large pool, a scan takes seconds.
    let n_scans = if pool < 512 << 20 { 20 } else { 6 };
    let mut scan_s = Vec::new();
    let (times, elapsed, read, n_bytes) = std::thread::scope(|s| {
        let lookups = searched.map(|table| {
            let (counts, stop) = (&counts, &stop);
            let n = rows(table, pool);
            s.spawn(move || lookups(rt, engine, table, n, counts, stop))
        });
        let (scanned, n_beside) = beside.unwrap_or(("", 0));
        for i in 0..n_beside {
            let (stop, bytes) = (&stop, &bytes);
            let mut from = rows(scanned, pool) * i / n_beside;
            s.spawn(move || {
                while !stop.load(Relaxed) {
                    let end = |_| stop.load(Relaxed);
                    rt.block_on(scan(engine, scanned, from, end, bytes));
                    from = 0;
                }
            });
        }
        if searched.is_some() {
            std::thread::sleep(time / 4);
        }
        let before = (reads(), bytes.load(Relaxed));
        let begin = Instant::now();
        counts.store(true, Relaxed);
        let (table, n) = match case {
            "large" => ("large", 1),
            "fits" => ("fits", n_scans),
            "more-alone" | "more-beside" => ("more", n_scans),
            _ => ("", 0),
        };
        for _ in 0..n {
            let begin = Instant::now();
            rt.block_on(scan(engine, table, 0, all, &bytes));
            scan_s.push(format!("{:.4}", begin.elapsed().as_secs_f64()));
        }
        if n == 0 {
            std::thread::sleep(time);
        }
        let elapsed = begin.elapsed().as_secs_f64();
        let (now, was) = (reads(), before.0);
        let r = (now.0 - was.0, now.1 - was.1);
        let b = bytes.load(Relaxed) - before.1;
        counts.store(false, Relaxed);
        stop.store(true, Relaxed);
        let times = lookups.map(|l| l.join().unwrap()).unwrap_or_default();
        (times, elapsed, r, b)
    });
    let mb = |pages: u64| pages as f64 * 16384.0 / 1e6;
    let mut sorted = times;
    sorted.sort_unstable();
    let n = sorted.len();
    let hits = sorted.partition_point(|&t| u128::from(t) < HIT.as_nanos());
    let at =
        |p: usize| sorted.get(n * p / 100).map_or(0.0, |&t| t as f64 / 1e3);
    println!(
        "{{\"case\": \"{case}\", \"lookups_s\": {:.0}, \"hit_rate\": {:.4}, \
         \"p50_us\": {:.1}, \"p99_us\": {:.1}, \"scan_mb_s\": {:.1}, \
         \"read_mb\": {:.1}, \"waited_mb\": {:.1}, \"scan_s\": [{}]}}",
        n as f64 / elapsed,
        hits as f64 / n.max(1) as f64,
        at(50),
        at(99),
        n_bytes as f64 / 1e6 / elapsed,
        mb(read.0),
        mb(read.0.saturating_sub(read.1)),
        scan_s.join(", "),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let rt = Builder::new_multi_thread().enable_all().build().unwrap();
    match args[..] {
        ["load", dir, pool, ..] => rt.block_on(async {
            let pool = pool.parse::<u64>().unwrap() << 20;
            // More than the runs have, so that the load is fast.
            let engine = start(dir, pool.max(1 << 30), &[]).await;
            engine.database_create("bench").await.unwrap();
            for table in ["large", "more", "fits", "hot", "indexed"] {
                load(&engine, table, rows(table, pool)).await;
            }
            engine.shutdown(ShutdownMode::Normal).await.unwrap();
        }),
        ["run", dir, pool, case, seconds, ref settings @ ..] => {
            let settings: Vec<String> =
                settings.iter().map(|s| s.to_string()).collect();
            let pool = pool.parse::<u64>().unwrap() << 20;
            let time = Duration::from_secs_f64(seconds.parse().unwrap());
            let engine = rt.block_on(start(dir, pool, &settings));
            run(rt.handle(), &engine, pool, case, time);
            let end = engine.shutdown(ShutdownMode::Normal);
            rt.block_on(end).unwrap();
        }
        // `cargo test` and `cargo bench` without arguments.
        _ => println!("see the head of benches/scan_pages.rs"),
    }
}
