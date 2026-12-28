//! The replacement policies against each other: the midpoint LRU list and
//! the clock, each in the hash-table pool and in the vmcache pool.
//!
//! ```text
//! cargo bench --bench eviction            # everything, about 4 minutes
//! cargo bench --bench eviction -- ratio   # one part: ratio, hits, misses,
//!                                         # check, scans, sizes, rules,
//!                                         # moved, rows
//! ```
//!
//! * `ratio`: the share of accesses served from the pool, by access
//!   pattern. One task per pool and a fixed trace, so the numbers are
//!   repeatable (but for the row with a recency, which is a time).
//! * `hits`: accesses per second with every page resident, by number of
//!   threads: what the policy costs when it has nothing to do. The pool
//!   has evicted before, because without that no pool moves pages.
//! * `misses`: accesses per second on a Zipfian trace over 4 times the
//!   pool, by number of threads. The data file is in the OS page cache, so
//!   this measures the pool and not a device.
//!
//! * `scans`: what scans do to the searches beside them and to themselves,
//!   by policy, also for policies that the engine doesn't have. They are
//!   simulated ([`sim`]) with fixed traces. Not part of "everything".
//! * `check`: the simulation of today's policy against the real pool.
//! * `rules`: what the pool can count cheaply, and the choices around it.
//! * `moved`: limits for the pages that move from a scan to the others.
//! * `rows`: what scans of an index that fetch whole rows do to the searches
//!   beside them, by policy.
//! * `sizes`: the same policies with other sizes of their parts.
//!
//! Throughputs are medians of rounds in which the pools take turns; the
//! spread is min..max.

use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use innodb::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, Eviction, GetMode, LatchMode,
    PoolDeps, PoolImpl,
    runtime::TokioRuntime,
    vm_bench::{BenchSpace, PageId},
};
use rand::{Rng, seq::SliceRandom};
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};

/// Pool size: 64 MiB.
const FRAMES: usize = 4096;
const ROUNDS: usize = 5;
const RUN: Duration = Duration::from_millis(400);

#[path = "eviction/sim.rs"]
mod sim;
use sim::{
    Admit, Budget, Clock, Common, Counts, Policy, Rows, SKETCH, Seen, Share,
    Visit,
};

const POOLS: [(&str, PoolImpl, Eviction); 6] = [
    ("hash+lru", PoolImpl::Hash, Eviction::Lru),
    ("hash+clock", PoolImpl::Hash, Eviction::Clock),
    ("vm+lru", PoolImpl::VmCache, Eviction::Lru),
    ("vm+clock", PoolImpl::VmCache, Eviction::Clock),
    ("array+lru", PoolImpl::Array, Eviction::Lru),
    ("array+clock", PoolImpl::Array, Eviction::Clock),
];

fn runtime(threads: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .unwrap()
}

fn pool(
    e: &BenchSpace,
    rt: &tokio::runtime::Runtime,
    (_, imp, eviction): (&str, PoolImpl, Eviction),
    recency_ms: u32,
) -> Arc<BufPool> {
    let mut c = BufPoolConfig::with_frames(FRAMES);
    c.use_checksums = false;
    c.pool_impl = imp;
    c.eviction = eviction;
    c.lru_old_threshold_ms = recency_ms;
    c.vm.space.arena_bytes = 1 << 34;
    c.vm.space.reserve_bytes = 1 << 36;
    let mut d = PoolDeps::new(e.fil.clone());
    d.runtime = TokioRuntime::new(rt.handle().clone());
    d.background_flusher = false;
    let p = BufPool::new(c, d).unwrap();
    assert_eq!(p.is_vm(), imp == PoolImpl::VmCache);
    Arc::new(p)
}

/// Zipfian page numbers (theta 0.99, as YCSB) over `n` pages, the popular
/// ones scattered over the file.
struct Zipf {
    cdf: Vec<f64>,
    page: Vec<u32>,
}

impl Zipf {
    fn new(n: usize) -> Self {
        let mut sum = 0.0;
        let mut cdf: Vec<f64> = (1..=n)
            .map(|i| {
                sum += (i as f64).powf(-0.99);
                sum
            })
            .collect();
        cdf.iter_mut().for_each(|c| *c /= sum);
        let mut page: Vec<u32> = (0..n as u32).collect();
        page.shuffle(&mut ChaCha8Rng::seed_from_u64(7));
        Self { cdf, page }
    }

    fn draw(&self, rng: &mut ChaCha8Rng) -> u32 {
        let u: f64 = rng.random();
        let i = self.cdf.partition_point(|&c| c < u);
        self.page[i.min(self.page.len() - 1)]
    }
}

async fn read(p: &BufPool, page_no: u32) {
    read_with(p, page_no, GetMode::Always).await;
}

async fn read_with(p: &BufPool, page_no: u32, mode: GetMode) {
    let id = PageId { space_id: 1, page_no };
    let g = p.get(id, LatchMode::Shared, mode).await;
    black_box(g.unwrap().unwrap().as_ref()[100]);
}

// ---------------------------------------------------------------------
// ratio

/// An access, and whether it counts (the pages of a scan don't).
type Trace = Vec<(u32, bool)>;

fn traces() -> Vec<(&'static str, u32, Trace)> {
    const N: usize = 400_000;
    let f = FRAMES;
    let zipf = |times: usize| -> Trace {
        let z = Zipf::new(times * f);
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        (0..N).map(|_| (z.draw(&mut rng), true)).collect()
    };
    // After every 4096 accesses of the working set, a pool's worth of
    // other pages is read once.
    let scans = || -> Trace {
        let z = Zipf::new(2 * f);
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut scan = (2 * f as u32..8 * f as u32).cycle();
        let mut t = Trace::new();
        while t.len() < 2 * N {
            t.extend((0..f).map(|_| (z.draw(&mut rng), true)));
            t.extend(scan.by_ref().take(f).map(|p| (p, false)));
        }
        t
    };
    // The popular pages change completely every 50,000 accesses.
    let shifting = || -> Trace {
        let z = Zipf::new(4 * f);
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        (0..N)
            .map(|i| {
                let shift = (i / 50_000) * 2801;
                let p = z.draw(&mut rng) as usize + shift;
                ((p % (4 * f)) as u32, true)
            })
            .collect()
    };
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let uniform =
        (0..N).map(|_| (rng.random_range(0..2 * f as u32), true)).collect();
    let cycle = (0..N).map(|i| ((i % (f * 5 / 4)) as u32, true)).collect();
    vec![
        ("zipf, data = 2x pool", 0, zipf(2)),
        ("zipf, data = 4x pool", 0, zipf(4)),
        ("zipf, data = 10x pool", 0, zipf(10)),
        ("shifting zipf, data = 4x pool", 0, shifting()),
        ("uniform, data = 2x pool", 0, uniform),
        ("cycle over 1.25x pool", 0, cycle),
        ("zipf 2x with scans, recency 0", 0, scans()),
        ("zipf 2x with scans, recency 1 s", 1000, scans()),
    ]
}

/// The share of counted accesses that `kind` serves from the pool.
fn hit_ratio(
    e: &BenchSpace,
    kind: (&str, PoolImpl, Eviction),
    recency_ms: u32,
    trace: &Trace,
) -> f64 {
    let rt = runtime(1);
    let (mut hits, mut n) = (0u64, 0u64);
    rt.block_on(async {
        let p = pool(e, &rt, kind, recency_ms);
        for (i, &(page_no, counts)) in trace.iter().enumerate() {
            // The first quarter warms the pool up.
            if counts && i >= trace.len() / 4 {
                n += 1;
                hits += u64::from(p.peek(PageId { space_id: 1, page_no }));
            }
            read(&p, page_no).await;
        }
    });
    hits as f64 / n as f64
}

fn ratio(e: &BenchSpace) {
    println!("\nratio: accesses served from the pool, %");
    header("");
    let traces = traces();
    std::thread::scope(|s| {
        let rows: Vec<_> = traces
            .iter()
            .map(|(name, recency_ms, trace)| {
                let cells = POOLS.map(|kind| {
                    s.spawn(move || hit_ratio(e, kind, *recency_ms, trace))
                });
                (name, cells)
            })
            .collect();
        for (name, cells) in rows {
            print!("{name:32}");
            for c in cells {
                print!("{:>21.1}", 100.0 * c.join().unwrap());
            }
            println!();
        }
    });
}

// ---------------------------------------------------------------------
// scans, check, sizes

/// A table that is scanned again and again.
struct Scans {
    table: (u32, u32),
    next: u32,
    id: u32,
}

/// `searches` single rows by `row`, and after each of them `pages` pages of
/// the scans in turn.
fn mix(
    out: &mut Vec<Visit>,
    searches: usize,
    row: &mut dyn FnMut() -> u32,
    pages: usize,
    scans: &mut [Scans],
) {
    let mut turn = 0;
    for _ in 0..searches {
        out.push(Visit {
            page: row(),
            scan: 0,
            table: (0, 0),
            last: false,
            lookup: false,
        });
        for _ in 0..pages {
            scan_page(out, scans, turn);
            turn += 1;
        }
    }
}

fn scan_page(out: &mut Vec<Visit>, scans: &mut [Scans], turn: usize) {
    let n = scans.len();
    let s = &mut scans[turn % n];
    let last = s.next + 1 == s.table.1;
    out.push(Visit {
        page: s.next,
        scan: s.id,
        table: s.table,
        last,
        lookup: false,
    });
    s.next += 1;
    if last {
        s.next = s.table.0;
        // No other scan has this number.
        s.id += n as u32;
    }
}

/// The traces for a pool of `f` pages. The searches use the first `2 * f`
/// pages, if nothing else is said, and the scanned tables follow.
fn scan_traces(f: usize) -> Vec<sim::Trace> {
    let n = 100 * f;
    let z = Zipf::new(2 * f);
    let z4 = Zipf::new(4 * f);
    let table = |from: f64, pages: f64| {
        let from = (from * f as f64) as u32;
        (from, from + (pages * f as f64) as u32)
    };
    let one = |from, pages| {
        let table = table(from, pages);
        vec![Scans { table, next: table.0, id: 1 }]
    };
    let many = |k: u32, tables: u32, pages: f64, lag: Option<u32>| {
        (0..k)
            .map(|i| {
                let t = table(2.0 + f64::from(i % tables) * pages, pages);
                let size = t.1 - t.0;
                let at = lag.unwrap_or(size / k) * i % size;
                Scans { table: t, next: t.0 + at, id: i + 1 }
            })
            .collect::<Vec<_>>()
    };
    let mut all = Vec::new();
    // Searches first, and then searches and scans.
    let mut beside = |name, pages: usize, mut scans: Vec<Scans>| {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut row = || z.draw(&mut rng);
        let mut v = Vec::new();
        mix(&mut v, n / 4, &mut row, 0, &mut []);
        let from = v.len();
        mix(&mut v, n * 3 / 4 / pages.max(1), &mut row, pages, &mut scans);
        all.push(sim::Trace { name, visits: v, from });
    };
    beside("no scan, rows in 2x pool", 0, vec![]);
    beside("8x table, again and again", 1, one(2.0, 8.0));
    beside("the same, 10 pages for each search", 10, one(2.0, 8.0));
    beside("the table of the searches (2x)", 1, one(0.0, 2.0));
    beside("0.2x table, again and again", 1, one(2.0, 0.2));
    beside("0.25x table, again and again", 1, one(2.0, 0.25));
    beside("0.5x table, again and again", 1, one(2.0, 0.5));
    beside("0.75x table, again and again", 1, one(2.0, 0.75));
    beside("0.9x table, again and again", 1, one(2.0, 0.9));
    beside("0.9x table, 10 pages for a search", 10, one(2.0, 0.9));
    beside("1.1x table, again and again", 1, one(2.0, 1.1));
    beside("1.5x table, again and again", 1, one(2.0, 1.5));
    beside("2.5x table, again and again", 1, one(2.0, 2.5));
    beside("4 scans of an 8x table, close", 1, many(4, 1, 8.0, Some(16)));
    beside("4 scans of an 8x table, apart", 1, many(4, 1, 8.0, None));
    beside("16 scans of four 2x tables", 1, many(16, 4, 2.0, None));
    beside("64 scans of four 2x tables", 1, many(64, 4, 2.0, None));
    beside("16 scans, 10 pages for a search", 10, many(16, 4, 2.0, None));
    beside("64 scans, 10 pages for a search", 10, many(64, 4, 2.0, None));

    // One scan, and what is left of the pool after it.
    for (name, pages) in
        [("one scan of an 8x table", 8.0), ("one scan of a 0.9x table", 0.9)]
    {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut row = || z.draw(&mut rng);
        let mut v = Vec::new();
        mix(&mut v, n / 4, &mut row, 0, &mut []);
        let from = v.len();
        let size = (pages * f as f64) as usize;
        mix(&mut v, size, &mut row, 1, &mut one(2.0, pages));
        mix(&mut v, 2 * f, &mut row, 0, &mut []);
        all.push(sim::Trace { name, visits: v, from });
    }
    // Scans alone, in a pool that is full of pages that nobody needs now.
    let alone = |name, tables: &[(f64, f64)]| {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut v = Vec::new();
        mix(&mut v, n / 4, &mut || z.draw(&mut rng), 0, &mut []);
        let from = v.len();
        for (i, &(start, pages)) in tables.iter().enumerate() {
            let mut s = one(start, pages);
            s[0].id += 1000 * i as u32;
            let size = (s[0].table.1 - s[0].table.0) as usize;
            (0..20 * size).for_each(|t| scan_page(&mut v, &mut s, t));
        }
        sim::Trace { name, visits: v, from }
    };
    all.push(alone("0.2x table 20 times, alone", &[(2.0, 0.2)]));
    all.push(alone("0.25x table 20 times, alone", &[(2.0, 0.25)]));
    all.push(alone("0.5x table 20 times, alone", &[(2.0, 0.5)]));
    all.push(alone("0.75x table 20 times, alone", &[(2.0, 0.75)]));
    all.push(alone("0.9x table 20 times, alone", &[(2.0, 0.9)]));
    all.push(alone("1.1x table 20 times, alone", &[(2.0, 1.1)]));
    all.push(alone("1.5x table 20 times, alone", &[(2.0, 1.5)]));
    all.push(alone("2.5x table 20 times, alone", &[(2.0, 2.5)]));
    all.push(alone(
        "0.9x table 20 times, then another",
        &[(2.0, 0.9), (3.0, 0.9)],
    ));
    // The popular rows change completely now and then.
    for (name, pages) in [
        ("popular rows change (4x), no scan", 0),
        ("popular rows change (4x), 6x table", 1),
    ] {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut i = 0;
        let mut row = || {
            i += 1;
            let shift = i / (12 * f) * 2801;
            ((z4.draw(&mut rng) as usize + shift) % (4 * f)) as u32
        };
        let mut v = Vec::new();
        mix(&mut v, n, &mut row, pages, &mut one(4.0, 6.0));
        let from = v.len() / 4;
        all.push(sim::Trace { name, visits: v, from });
    }
    all
}

/// Scans of an index in random order that fetch each row from the table,
/// with 16 rows in a page of the table and 500 entries in one of the index.
fn lookup_traces(f: usize) -> Vec<sim::Trace> {
    [
        ("whole rows by an index, table 2x", 2),
        ("whole rows by an index, table 10x", 10),
    ]
    .into_iter()
    .map(|(name, times)| {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let z = Zipf::new(2 * f);
        let mut v = Vec::new();
        mix(&mut v, 25 * f, &mut || z.draw(&mut rng), 0, &mut []);
        let from = v.len();
        let start = 2 * f as u32;
        let end = start + (times * f) as u32;
        let mut rows: Vec<u32> = (start..end).flat_map(|p| [p; 16]).collect();
        rows.shuffle(&mut rng);
        let table = (end, end + rows.len().div_ceil(500) as u32);
        for (i, rows) in rows.chunks(500).enumerate() {
            let page = table.0 + i as u32;
            let visit = |page, lookup| Visit {
                page,
                scan: 1,
                table,
                last: false,
                lookup,
            };
            v.push(visit(page, false));
            v.extend(rows.iter().map(|&p| visit(p, true)));
        }
        v.last_mut().unwrap().last = true;
        sim::Trace { name, visits: v, from }
    })
    .collect()
}

/// Runs a trace in a real pool. Also returns when each visit was, in ms.
fn real(
    e: &BenchSpace,
    kind: (&str, PoolImpl, Eviction),
    recency_ms: u32,
    trace: &sim::Trace,
    of_rows: GetMode,
) -> (Counts, Vec<u32>) {
    let rt = runtime(1);
    let mut c = Counts::default();
    let mut ms = Vec::with_capacity(trace.visits.len());
    rt.block_on(async {
        let p = pool(e, &rt, kind, recency_ms);
        let start = Instant::now();
        for (i, v) in trace.visits.iter().enumerate() {
            let hit = p.peek(PageId { space_id: 1, page_no: v.page });
            if i >= trace.from && v.scan == 0 {
                c.searches += 1;
                c.search_hits += u64::from(hit);
            } else if i >= trace.from {
                c.scanned += 1;
                c.scan_hits += u64::from(hit);
            }
            // Only for a table that is larger than the pool, as in the engine.
            let is_large = p.is_large((v.table.1 - v.table.0) as usize);
            let mode =
                if v.lookup && is_large { of_rows } else { GetMode::Always };
            read_with(&p, v.page, mode).await;
            ms.push(start.elapsed().as_millis() as u32 + 1);
        }
    });
    (c, ms)
}

fn percent(hits: u64, all: u64) -> String {
    if all == 0 {
        return "-".into();
    }
    format!("{:.1}", 100.0 * hits as f64 / all as f64)
}

/// One trace at a time in the real pool, so that its clock is right.
fn check(e: &BenchSpace) {
    println!("\ncheck: hits of searches and scans in %, hash+lru");
    println!("{:38}{:>9}{:>16}{:>16}", "", "recency", "pool", "simulation");
    let mut traces = scan_traces(FRAMES);
    traces.extend(old_scan_trace());
    for t in &traces {
        for recency_ms in [0, 1000] {
            let (r, ms) = real(e, POOLS[0], recency_ms, t, GetMode::Always);
            let recency_us = u64::from(recency_ms) * 1000;
            let p = policy(Common::Lru { recency_us }, None);
            let s = sim::run(FRAMES, &p, t, Clock::Measured(&ms));
            let cell = |c: Counts| {
                let hits = percent(c.search_hits, c.searches);
                format!("{hits} / {}", percent(c.scan_hits, c.scanned))
            };
            println!(
                "{:38}{recency_ms:>9}{:>16}{:>16}  {:.1} s",
                t.name,
                cell(r),
                cell(s),
                f64::from(*ms.last().unwrap()) / 1000.0
            );
        }
    }
}

/// "zipf 2x with scans" of the part `ratio`.
fn old_scan_trace() -> Option<sim::Trace> {
    let (_, _, t) =
        traces().into_iter().find(|(n, ..)| n.contains("scans"))?;
    let visits: Vec<_> = t
        .iter()
        .map(|&(page, counts)| Visit {
            page,
            scan: u32::from(!counts),
            table: (0, 0),
            last: false,
            lookup: false,
        })
        .collect();
    let from = visits.len() / 4;
    Some(sim::Trace { name: "zipf 2x with scans (part ratio)", visits, from })
}

/// The time in a pool of 64 MB that is like 1 s in one of `mb`: as many
/// times its size can be read.
const fn second_with(mb: u64) -> u64 {
    1_000_000 * 64 / mb
}

const fn policy(common: Common, budget: Option<Budget>) -> Policy {
    Policy {
        common,
        budget,
        ahead: 0,
        sketch: SKETCH,
        rows: Rows::LikeSearches,
        rows_ahead: 0,
    }
}

const LRU: Common = Common::Lru { recency_us: 0 };
const S3: Common = Common::S3Fifo { latches: 1 };
/// Rows of 100 bytes, of which a scan takes up to 15 with one latch.
const S3_LATCHES: Common = Common::S3Fifo { latches: 10 };

fn budget(f: usize, admit: Admit, above: usize) -> Option<Budget> {
    Some(Budget { above, ..Budget::new(f / 16, f / 4, admit) })
}

/// All traces with all of the policies, 8 at a time.
fn compare(f: usize, traces: &[sim::Trace], policies: &[(String, Policy)]) {
    println!("\nA pool of {f} pages. Hits in %, and pages in thousands.");
    let jobs: Vec<_> = traces
        .iter()
        .flat_map(|t| policies.iter().map(move |p| (t, p)))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::Mutex::new(vec![Counts::default(); jobs.len()]);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let i = next
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((t, (_, p))) = jobs.get(i) else {
                        return;
                    };
                    let c = sim::run(f, p, t, Clock::Disk);
                    done.lock().unwrap()[i] = c;
                }
            });
        }
    });
    let done = done.into_inner().unwrap();
    for (t, counts) in traces.iter().zip(done.chunks(policies.len())) {
        println!(
            "\n{:44}{:>10}{:>10}{:>14}{:>14}",
            t.name, "searches", "scans", "scans read", "all read"
        );
        for ((name, ..), c) in policies.iter().zip(counts) {
            let scans = c.scanned - c.scan_hits + c.ahead;
            let all = scans + c.searches - c.search_hits;
            println!(
                "  {name:42}{:>10}{:>10}{:>14.1}{:>14.1}",
                percent(c.search_hits, c.searches),
                percent(c.scan_hits, c.scanned),
                scans as f64 / 1000.0,
                all as f64 / 1000.0,
            );
        }
    }
}

/// The policies that are compared in a pool of `f` pages.
fn policies(f: usize) -> Vec<(String, Policy)> {
    let recency =
        |mb| policy(Common::Lru { recency_us: second_with(mb) }, None);
    let with = |common, admit, above| policy(common, budget(f, admit, above));
    let lfu = |window| Common::TinyLfu { window };
    [
        ("today", policy(LRU, None)),
        ("1000 ms, pool of 64 MB", recency(64)),
        ("1000 ms, pool of 1 GB", recency(1024)),
        ("1000 ms, pool of 16 GB", recency(16 * 1024)),
        ("budget", with(LRU, Admit::Never, 0)),
        ("budget, tables over 1/4 pool", with(LRU, Admit::Never, f / 4)),
        ("budget, tables over the pool", with(LRU, Admit::Never, f)),
        ("budget, limit 2", with(LRU, Admit::Limit(2), 0)),
        ("budget, limit 4", with(LRU, Admit::Limit(4), 0)),
        ("budget, comparison", with(LRU, Admit::Compare, 0)),
        ("2Q", policy(Common::TwoQ, None)),
        ("W-TinyLFU, window 1 %", policy(lfu(10), None)),
        ("W-TinyLFU, window 6 %", policy(lfu(63), None)),
        ("S3-FIFO", policy(S3, None)),
        ("S3-FIFO, every latch counts", policy(S3_LATCHES, None)),
        ("S3-FIFO and budget", with(S3, Admit::Never, 0)),
        ("S3-FIFO and budget, ghost", with(S3, Admit::Ghost, 0)),
    ]
    .map(|(name, p)| (name.into(), p))
    .into()
}

fn scans(f: usize) {
    let all = scan_traces(f);
    compare(f, &all, &policies(f));
    // The largest window is 256 pages, 1/16 of a pool of 64 MB and 1/256 of
    // one of 1 GB.
    for part in [16, 256] {
        println!("\nEach scan reads {} pages ahead.", f / part);
        let mut p = policies(f);
        p.iter_mut().for_each(|(_, p)| p.ahead = f / part);
        compare(f, &all, &p);
    }
}

/// The rule for the engine: only what a pool can count cheaply. One thing at
/// a time is changed.
fn rules(f: usize) {
    let window = (f / 16).min(256);
    let start = Budget {
        seen: Seen::CheapAndYoung,
        search_moves: false,
        ended_at_tail: true,
        ..Budget::new(2 * window, f / 4, Admit::Compare)
    };
    let mut p: Vec<(String, Policy)> =
        vec![("today".into(), policy(LRU, None))];
    let mut add = |name: &str, b| {
        let ahead = window;
        p.push((name.into(), Policy { ahead, ..policy(LRU, Some(b)) }));
    };
    add("start values", start);
    add("every visit counts", Budget { seen: Seen::All, ..start });
    add("without the count for young", Budget { seen: Seen::Cheap, ..start });
    for n in [1, 3, 4, 8] {
        let b = Budget { pages: n * window, ..start };
        add(&format!("{n} windows for each scan"), b);
    }
    for n in [2, 8, 16] {
        let b = Budget { total: f / n, ..start };
        add(&format!("1/{n} for all scans"), b);
    }
    for least in [2, 3, 4, 6] {
        add(&format!("at least {least}"), Budget { least, ..start });
    }
    add("to the head", Budget { to_head: true, ..start });
    add("a search moves a page", Budget { search_moves: true, ..start });
    add("ended scans apart", Budget { ended_at_tail: false, ..start });
    add("scans don't touch", Budget { scans_touch: false, ..start });
    let adopt = Budget { adopt: true, scans_touch: false, ..start };
    add("scans take old pages back", adopt);
    let cheap = Budget { scans_touch: false, search_moves: true, ..start };
    add("no touch, a search moves a page", cheap);
    for (name, above) in
        [("1/4", f / 4), ("1/2", f / 2), ("3/4", f * 3 / 4), ("1", f)]
    {
        let b = Budget { above, ..start };
        add(&format!("tables over {name} of the pool"), b);
    }
    add("never", Budget { admit: Admit::Never, ..start });
    let never = Budget { admit: Admit::Never, above: f, ..start };
    add("never, tables over the pool", never);
    for (bytes, period) in
        [(1, 10), (2, 10), (8, 10), (4, 3), (4, 5), (4, 20), (4, 50)]
    {
        let sketch = sim::SketchSize { bytes, period };
        let name = format!("{} counters, halved after {period}", 2 * bytes);
        p.push((
            name,
            Policy { ahead: window, sketch, ..policy(LRU, Some(start)) },
        ));
    }
    // 8 counters for each frame, if nothing else is said.
    for (name, p) in &mut p {
        if !name.contains("counters") {
            p.sketch = sim::SketchSize { bytes: 4, period: 10 };
        }
        p.ahead = window;
    }
    compare(f, &scan_traces(f), &p);

    // The table's own budget: a scan by an index has only its leaves in it,
    // or also the pages of the table.
    let with = |name: &str, budget| {
        (name.to_string(), Policy { ahead: window, ..policy(LRU, budget) })
    };
    let own = Budget { lookups: true, ..start };
    compare(
        f,
        &lookup_traces(f),
        &[
            with("today", None),
            with("budget for the index only", Some(start)),
            with(
                "for both, never",
                Some(Budget { admit: Admit::Never, ..own }),
            ),
            with("for both, comparison", Some(own)),
        ],
    );
}

/// How to lose fewer hits of the searches with the counter: a cap on the
/// pages that have moved, and a page that has to be counted more often.
fn moved(f: usize) {
    let window = (f / 16).min(256);
    let start = Budget {
        above: f,
        seen: Seen::CheapAndYoung,
        search_moves: false,
        ended_at_tail: true,
        ..Budget::new(2 * window, f / 8, Admit::Compare)
    };
    let sketch = sim::SketchSize { bytes: 4, period: 10 };
    let with = |name: String, budget| {
        (name, Policy { ahead: window, sketch, ..policy(LRU, budget) })
    };
    let never = Budget { admit: Admit::Never, ..start };
    let mut p =
        vec![with("today".into(), None), with("never".into(), Some(never))];
    // As the engine does it: `scan_pages` = `own` and `counted`.
    let engine = Budget {
        share: Share::Even { least: 16 },
        scans_touch: false,
        ..start
    };
    p.push(with("engine, counted".into(), Some(engine)));
    let own = Budget { admit: Admit::Never, ..engine };
    p.push(with("engine, own".into(), Some(own)));
    for b in [engine, own] {
        for least in [4, 8, 32, 64] {
            let share = Share::Even { least };
            let name = format!("{:?}, at least {least}", b.admit);
            p.push(with(name, Some(Budget { share, ..b })));
        }
        let share = Share::FirstCome;
        let name = format!("{:?}, first come", b.admit);
        p.push(with(name, Some(Budget { share, ..b })));
    }
    for (touch, how) in [(true, ""), (false, ", scans don't touch")] {
        for times in [1, 2, 3] {
            for part in [1, 2, 4, 8, 16] {
                let moved = if part == 1 { usize::MAX } else { f / part };
                let b = Budget { times, moved, scans_touch: touch, ..start };
                let name = format!("{times}x, up to 1/{part}{how}");
                p.push(with(name, Some(b)));
            }
        }
    }
    compare(f, &scan_traces(f), &p);
}

/// The order of the rows in the index of [`row_traces`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    Random,
    /// The next row is always one of three distances away, as with `index` in
    /// `scan_speed.rs`.
    Jumps,
}

/// Scans of an index that fetch each row from a table of `times` the pool,
/// `rows` rows for each search beside them (0: no searches). A leaf of the
/// table has 15 rows. Of the searches, 80 % are for 0.4 times the pool, as in
/// `scan_pages.rs`.
fn row_trace(
    f: usize,
    times: f64,
    order: Order,
    rows: usize,
    scans: usize,
) -> sim::Trace {
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let hot = (2 * f / 5) as u32;
    let search = |rng: &mut ChaCha8Rng| Visit {
        page: if rng.random_ratio(4, 5) {
            rng.random_range(0..hot)
        } else {
            rng.random_range(hot..2 * f as u32)
        },
        scan: 0,
        table: (0, 0),
        last: false,
        lookup: false,
    };
    let mut visits: Vec<Visit> =
        (0..25 * f).map(|_| search(&mut rng)).collect();
    let from = visits.len();
    let start = 2 * f as u32;
    let pages = (times * f as f64) as u32;
    let n = u64::from(pages) * 15;
    let mut order_of: Vec<u64> = (0..n).collect();
    match order {
        Order::Random => order_of.shuffle(&mut rng),
        Order::Jumps => order_of
            .sort_by_key(|&i| (i << 32).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
    }
    // Only the table: the few pages of the index don't matter.
    let table = (start, start + pages);
    let total = scans * order_of.len();
    for (i, &row) in order_of.iter().cycle().take(total).enumerate() {
        if rows > 0 && i % rows == 0 {
            visits.push(search(&mut rng));
        }
        visits.push(Visit {
            page: start + (row / 15) as u32,
            scan: 1,
            table,
            last: i + 1 == total,
            lookup: true,
        });
    }
    let name = format!("{times}x, {order:?}, {rows} rows for each search");
    sim::Trace { name: name.leak(), visits, from }
}

/// What a scan that fetches whole rows does to the searches beside it.
fn whole_rows(f: usize) {
    let window = (f / 16).min(256);
    let with = |name: &str, rows, budget| {
        let p = Policy { rows, rows_ahead: window, ..policy(LRU, budget) };
        (name.to_string(), p)
    };
    let own = Budget {
        above: f,
        lookups: true,
        seen: Seen::CheapAndYoung,
        search_moves: false,
        ended_at_tail: true,
        scans_touch: false,
        ..Budget::new(f / 8, f / 8, Admit::Never)
    };
    let p = [
        with("like searches", Rows::LikeSearches, None),
        with("second use", Rows::SecondUse, None),
        with("to the middle", Rows::Middle, None),
        with("the same beside others", Rows::MiddleBesideOthers, None),
        with("budget of 1/8", Rows::LikeSearches, Some(own)),
    ];
    let mut traces = Vec::new();
    for order in [Order::Random, Order::Jumps] {
        for (times, scans) in
            [(0.5, 3), (0.9, 3), (1.1, 2), (2.0, 2), (4.0, 1), (10.0, 1)]
        {
            for rows in [0, 1, 4, 30, 1000] {
                traces.push(row_trace(f, times, order, rows, scans));
            }
        }
    }
    compare(f, &traces, &p);
}

/// The rule of the engine in the real pools, without read-ahead (`rows 0`: only
/// this).
fn whole_rows_in_pools(e: &BenchSpace) {
    println!("\nHits of searches in %, and pages read by scans in thousands,");
    println!("without the rule and with it.");
    header("");
    let traces = [
        (Order::Random, 0.5, 3, 0),
        (Order::Random, 2.0, 1, 0),
        (Order::Random, 2.0, 1, 30),
        (Order::Random, 10.0, 1, 30),
        (Order::Jumps, 2.0, 1, 30),
        (Order::Jumps, 10.0, 1, 30),
    ]
    .map(|(o, times, scans, rows)| row_trace(FRAMES, times, o, rows, scans));
    for t in &traces {
        print!("{:32}", t.name.replace(" rows for each search", ""));
        let cells = std::thread::scope(|s| {
            POOLS
                .map(|kind| {
                    [GetMode::Always, GetMode::ForRows]
                        .map(|m| s.spawn(move || real(e, kind, 0, t, m).0))
                })
                .map(|c| c.map(|c| c.join().unwrap()))
        });
        for c in cells {
            let hits = c.map(|c| percent(c.search_hits, c.searches));
            let read = c.map(|c| (c.scanned - c.scan_hits) / 1000);
            let cell =
                format!("{}/{} {}/{}", hits[0], hits[1], read[0], read[1]);
            print!("{cell:>21}");
        }
        println!();
    }
}

fn sizes(f: usize) {
    let mut p = Vec::new();
    let mut add = |name: String, common, budget, bytes, period| {
        let sketch = sim::SketchSize { bytes, period };
        p.push((name, Policy { sketch, ..policy(common, budget) }));
    };
    let with = |pages, total, admit| Some(Budget::new(pages, total, admit));
    for admit in [Admit::Never, Admit::Compare] {
        for part in [256, 64, 32, 16, 8, 4] {
            let b = with(f / part, f / 4, admit);
            let name = format!("{admit:?}, 1/{part} for each, 1/4 for all");
            add(name, LRU, b, 8, 10);
        }
        for part in [16, 2] {
            let b = with(f / 16, f / part, admit);
            let name = format!("{admit:?}, 1/16 for each, 1/{part} for all");
            add(name, LRU, b, 8, 10);
        }
    }
    for limit in [2, 3, 4, 6, 8, 12] {
        let b = budget(f, Admit::Limit(limit), 0);
        add(format!("limit {limit}"), LRU, b, 8, 10);
    }
    for (bytes, period) in
        [(1, 10), (2, 10), (4, 10), (32, 10), (8, 3), (8, 5), (8, 20), (8, 50)]
    {
        let b = budget(f, Admit::Compare, 0);
        let name = format!("Compare, {bytes} bytes, halved after {period}x");
        add(name, LRU, b, bytes, period);
    }
    for window in [10, 63, 125, 250] {
        let name = format!("W-TinyLFU, window {:.1} %", window as f64 / 10.0);
        add(name, Common::TinyLfu { window }, None, 8, 10);
    }
    compare(f, &scan_traces(f), &p);

    // A budget against the pages that are read ahead, up to 1/16 of the pool.
    let ahead = |part: usize| {
        let pages = f / 128 * part;
        let total = f / 2;
        let b =
            Budget { fit: false, ..Budget::new(pages, total, Admit::Never) };
        let p = Policy { ahead: f / 16, ..policy(LRU, Some(b)) };
        (format!("read ahead {}, budget {pages}", f / 16), p)
    };
    let mut t = scan_traces(f);
    t.retain(|t| t.name.starts_with("8x"));
    compare(f, &t, &[4, 8, 10, 12, 13, 16, 24, 32].map(ahead));
}

// ---------------------------------------------------------------------
// hits, misses

fn header(first: &str) {
    print!("{first:32}");
    POOLS.iter().for_each(|(name, ..)| print!("{name:>21}"));
    println!();
}

/// Accesses per second of `threads` tasks that follow `traces`.
async fn run(p: &Arc<BufPool>, traces: &[Arc<Vec<u32>>]) -> f64 {
    let start = Instant::now();
    let tasks: Vec<_> = traces
        .iter()
        .cloned()
        .map(|trace| {
            let p = p.clone();
            tokio::spawn(async move {
                let mut n = 0u64;
                loop {
                    for chunk in trace.chunks(256) {
                        for &page_no in chunk {
                            read(&p, page_no).await;
                        }
                        n += chunk.len() as u64;
                        if start.elapsed() >= RUN {
                            return n;
                        }
                    }
                }
            })
        })
        .collect();
    let mut n = 0;
    for t in tasks {
        n += t.await.unwrap();
    }
    n as f64 / start.elapsed().as_secs_f64()
}

fn throughput(e: &BenchSpace, name: &str, pages: usize) {
    println!("\n{name}: million accesses per second, median (min..max)");
    header("threads");
    let z = Zipf::new(pages);
    for threads in [1usize, 2, 4, 8, 16, 32] {
        let rt = runtime(threads);
        let traces: Vec<_> = (0..threads as u64)
            .map(|t| {
                let mut rng = ChaCha8Rng::seed_from_u64(100 + t);
                Arc::new((0..1 << 17).map(|_| z.draw(&mut rng)).collect())
            })
            .collect();
        let pools = POOLS.map(|kind| {
            let p = rt.block_on(async { pool(e, &rt, kind, 0) });
            rt.block_on(async {
                // Evict something, then fill the pool.
                for page_no in (0..2 * FRAMES as u32).rev() {
                    read(&p, page_no).await;
                }
                for page_no in 0..2 * pages.min(FRAMES) as u32 {
                    read(&p, page_no % pages as u32).await;
                }
            });
            p
        });
        let mut rate = [(); POOLS.len()].map(|()| Vec::new());
        for round in 0..ROUNDS {
            for i in 0..POOLS.len() {
                let i = (i + round) % POOLS.len();
                rate[i].push(rt.block_on(run(&pools[i], &traces)) / 1e6);
            }
        }
        print!("{threads:<32}");
        for r in &mut rate {
            r.sort_by(f64::total_cmp);
            let s = format!(
                "{:.2} ({:.2}..{:.2})",
                r[ROUNDS / 2],
                r[0],
                r[ROUNDS - 1]
            );
            print!("{s:>21}");
        }
        println!();
    }
}

fn main() {
    // `cargo bench` passes `--bench`.
    let part = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    let wanted = |name| part.as_deref().is_none_or(|p| p == name);
    let e = BenchSpace::new(12 * FRAMES as u32);
    // With another size of the pool: `scans 65536`.
    let frames = std::env::args().filter_map(|a| a.parse().ok()).next();
    match part.as_deref() {
        Some("scans") => scans(frames.unwrap_or(FRAMES)),
        Some("sizes") => sizes(frames.unwrap_or(FRAMES)),
        Some("rules") => rules(frames.unwrap_or(FRAMES)),
        Some("moved") => moved(frames.unwrap_or(FRAMES)),
        Some("rows") => {
            if frames != Some(0) {
                whole_rows(frames.unwrap_or(FRAMES));
            }
            whole_rows_in_pools(&e);
        }
        Some("check") => check(&e),
        _ => {}
    }
    if wanted("ratio") {
        ratio(&e);
    }
    if wanted("hits") {
        throughput(&e, "hits", FRAMES * 9 / 10);
    }
    if wanted("misses") {
        throughput(&e, "misses", 4 * FRAMES);
    }
}
