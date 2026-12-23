//! The replacement policies against each other: the midpoint LRU list and
//! the clock, each in the hash-table pool and in the vmcache pool.
//!
//! ```text
//! cargo bench --bench eviction            # everything, about 4 minutes
//! cargo bench --bench eviction -- ratio   # one part: ratio, hits, misses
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
    let id = PageId { space_id: 1, page_no };
    let g = p.get(id, LatchMode::Shared, GetMode::Always).await;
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
    let e = BenchSpace::new(10 * FRAMES as u32);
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
