//! Buffer pool benchmarks (docs/design/buffer-pool.md 7.3).
//!
//! * `hit_latency`: one S (or X) fix + unfix of a resident page, the shape
//!   of [VMC] Table 2. Variants: a raw array read (baseline), `HashPool`,
//!   `VmPool`, and both through the `BufPool` enum (the 2% dispatch gate of
//!   design 2.1 / Q2). Working sets: 2 pages (32 KiB, cache resident) and
//!   16 Ki pages (256 MiB, beyond the LLC).
//! * `miss_evict`: sequential scan of a 128 MiB file through a 16 MiB
//!   pool, so every access is a miss plus an eviction (pages/s).
//! * `vm_release`: drop + refault of 64-page batches through each `VmOps`.
//!
//! Pages are zero-filled and checksums are off, so the numbers measure the
//! pool, not checksum computation.

use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use innodb::buf::pool::{
    BufPool, BufPoolConfig, BufferPool, GetMode, HashPool, LatchMode,
    PoolDeps, VmPool,
    runtime::TokioRuntime,
    vm_bench::{BenchSpace, PageId, UNIV_PAGE_SIZE},
    vm_ops::{VmOps, VmOpsKind},
};
use rand::seq::SliceRandom;
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};

type Env = BenchSpace;

fn env(pages: u32) -> Env {
    BenchSpace::new(pages)
}

fn cfg(frames: usize) -> BufPoolConfig {
    let mut c = BufPoolConfig::with_frames(frames);
    c.use_checksums = false;
    c
}

fn deps(e: &Env, rt: &tokio::runtime::Runtime) -> PoolDeps {
    let mut d = PoolDeps::new(e.fil.clone());
    d.runtime = TokioRuntime::new(rt.handle().clone());
    d.background_flusher = false;
    d
}

fn vm(frames: usize, e: &Env, rt: &tokio::runtime::Runtime) -> VmPool {
    let mut c = cfg(frames);
    c.vm.space.arena_bytes = 1 << 34;
    c.vm.space.reserve_bytes = 1 << 36;
    VmPool::new(c, deps(e, rt)).unwrap()
}

fn ids(n: u32) -> Vec<PageId> {
    let mut v: Vec<PageId> =
        (0..n).map(|p| PageId { space_id: 1, page_no: p }).collect();
    v.shuffle(&mut ChaCha8Rng::seed_from_u64(7));
    v
}

/// `iters` fix+unfix operations on `ids` (cycled), timed.
async fn run_gets<P: BufferPool>(
    p: &P,
    ids: &[PageId],
    latch: LatchMode,
    iters: u64,
) -> Duration {
    let t = Instant::now();
    let mut i = 0;
    for _ in 0..iters {
        let g = p.get(ids[i], latch, GetMode::Always).await.unwrap().unwrap();
        black_box(g.as_ref()[100]);
        drop(g);
        i += 1;
        if i == ids.len() {
            i = 0;
        }
    }
    t.elapsed()
}

async fn preload<P: BufferPool>(p: &P, ids: &[PageId]) {
    for &id in ids {
        drop(p.get(id, LatchMode::Shared, GetMode::Always).await.unwrap());
    }
}

fn hit_latency(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut g = c.benchmark_group("hit_latency");
    g.measurement_time(Duration::from_secs(3));
    g.warm_up_time(Duration::from_secs(1));
    g.sample_size(30);
    for pages in [2u32, 16384] {
        let e = env(pages);
        let frames = pages as usize + 64;
        let ids = ids(pages);
        g.throughput(Throughput::Elements(1));

        // Baseline: read one byte of a random page of a plain array.
        let arr = vec![1u8; pages as usize * UNIV_PAGE_SIZE];
        let offs: Vec<usize> = ids
            .iter()
            .map(|i| i.page_no as usize * UNIV_PAGE_SIZE + 100)
            .collect();
        g.bench_function(BenchmarkId::new("raw_array", pages), |b| {
            b.iter_custom(|iters| {
                let t = Instant::now();
                let mut i = 0;
                for _ in 0..iters {
                    black_box(arr[offs[i]]);
                    i = if i + 1 == offs.len() { 0 } else { i + 1 };
                }
                t.elapsed()
            })
        });
        drop(arr);

        let h = rt.block_on(async {
            HashPool::new(cfg(frames), deps(&e, &rt)).unwrap()
        });
        rt.block_on(preload(&h, &ids));
        let v = rt.block_on(async { vm(frames, &e, &rt) });
        rt.block_on(preload(&v, &ids));
        for (name, latch) in
            [("S", LatchMode::Shared), ("X", LatchMode::Exclusive)]
        {
            g.bench_function(
                BenchmarkId::new(format!("hash_{name}"), pages),
                |b| {
                    b.iter_custom(|n| {
                        rt.block_on(run_gets(&h, &ids, latch, n))
                    })
                },
            );
            g.bench_function(
                BenchmarkId::new(format!("vm_{name}"), pages),
                |b| {
                    b.iter_custom(|n| {
                        rt.block_on(run_gets(&v, &ids, latch, n))
                    })
                },
            );
        }
        // try_get: the synchronous latch path, no future.
        g.bench_function(BenchmarkId::new("hash_try_S", pages), |b| {
            b.iter_custom(|n| try_gets(&h, &ids, n))
        });
        g.bench_function(BenchmarkId::new("vm_try_S", pages), |b| {
            b.iter_custom(|n| try_gets(&v, &ids, n))
        });
        // Enum dispatch (design 2.1: <= 2% over direct calls).
        let he = BufPool::Hash(h);
        let ve = BufPool::Vm(v);
        g.bench_function(BenchmarkId::new("enum_hash_S", pages), |b| {
            b.iter_custom(|n| {
                rt.block_on(run_gets(&he, &ids, LatchMode::Shared, n))
            })
        });
        g.bench_function(BenchmarkId::new("enum_vm_S", pages), |b| {
            b.iter_custom(|n| {
                rt.block_on(run_gets(&ve, &ids, LatchMode::Shared, n))
            })
        });
        drop((he, ve));
    }
    g.finish();
}

fn try_gets<P: BufferPool>(p: &P, ids: &[PageId], iters: u64) -> Duration {
    let t = Instant::now();
    let mut i = 0;
    for _ in 0..iters {
        let g = p.try_get(ids[i], LatchMode::Shared).unwrap();
        black_box(g.as_ref()[100]);
        drop(g);
        i = if i + 1 == ids.len() { 0 } else { i + 1 };
    }
    t.elapsed()
}

/// Sequential scans of 8 Ki pages through a 1 Ki-frame pool.
fn miss_evict(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let pages = 8192u32;
    let e = env(pages);
    let mut g = c.benchmark_group("miss_evict");
    g.sample_size(10);
    g.measurement_time(Duration::from_secs(8));
    g.throughput(Throughput::Elements(u64::from(pages)));
    let scan_ids: Vec<PageId> =
        (0..pages).map(|p| PageId { space_id: 1, page_no: p }).collect();
    let h =
        Arc::new(rt.block_on(async {
            HashPool::new(cfg(1024), deps(&e, &rt)).unwrap()
        }));
    let v = Arc::new(rt.block_on(async { vm(1024, &e, &rt) }));
    for tasks in [1usize, 4] {
        g.bench_function(BenchmarkId::new("hash", tasks), |b| {
            b.iter_custom(|n| {
                rt.block_on(scan(h.clone(), &scan_ids, tasks, n))
            })
        });
        g.bench_function(BenchmarkId::new("vm", tasks), |b| {
            b.iter_custom(|n| {
                rt.block_on(scan(v.clone(), &scan_ids, tasks, n))
            })
        });
    }
    g.finish();
}

async fn scan<P: BufferPool>(
    p: Arc<P>,
    ids: &[PageId],
    tasks: usize,
    iters: u64,
) -> Duration {
    let t = Instant::now();
    for _ in 0..iters {
        let mut hs = Vec::new();
        for k in 0..tasks {
            let p = p.clone();
            let mine: Vec<PageId> =
                ids.iter().copied().skip(k).step_by(tasks).collect();
            hs.push(tokio::spawn(async move {
                for id in mine {
                    let g = p
                        .get(id, LatchMode::Shared, GetMode::Always)
                        .await
                        .unwrap()
                        .unwrap();
                    black_box(g.as_ref()[0]);
                }
            }));
        }
        for h in hs {
            h.await.unwrap();
        }
    }
    t.elapsed()
}

/// Release + refault of 64-page (1 MiB) batches.
fn vm_release(c: &mut Criterion) {
    let mut g = c.benchmark_group("vm_release");
    g.sample_size(20);
    g.measurement_time(Duration::from_secs(3));
    g.throughput(Throughput::Elements(64));
    let mut kinds = vec![VmOpsKind::Default, VmOpsKind::HeapMock];
    if cfg!(target_os = "macos") {
        kinds.push(VmOpsKind::DarwinFreeReusable);
    }
    for kind in kinds {
        let ops: Arc<dyn VmOps> = kind.build().unwrap();
        let len = 64 * UNIV_PAGE_SIZE;
        let base = ops.reserve(len).unwrap();
        g.bench_function(BenchmarkId::new(ops.name(), 64), |b| {
            b.iter(|| {
                for k in 0..64 {
                    // SAFETY: inside the reservation, used only here.
                    unsafe { base.as_ptr().add(k * UNIV_PAGE_SIZE).write(1) };
                }
                // SAFETY: nothing references the range.
                unsafe {
                    ops.prepare_reuse(base, len);
                    ops.release(&[(base, len)]);
                }
            })
        });
        // SAFETY: the reservation is no longer used.
        unsafe { ops.unreserve(base, len) };
    }
    g.finish();
}

criterion_group!(benches, hit_latency, miss_evict, vm_release);
criterion_main!(benches);
