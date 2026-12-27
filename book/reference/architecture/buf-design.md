# Buffer pool redesign: hash table and vmcache

> Status: **approved**. The full design, with rationale, alternatives, the
> testing plan and the resolved decisions, is in
> [`docs/design/buffer-pool.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/design/buffer-pool.md).
> This chapter summarizes it. Where the two differ, the design document wins.

The first `buf` layer had several defects: a miss panicked, latches
were never released, there was no pin or dirty tracking, it handed out `&mut`
from `&self`, and it held locks across I/O. It was replaced with **one
`BufferPool` interface and two implementations** that can be selected by
configuration. A third, [`ArrayPool`](#arraypool-as-implemented), came later.

| | `HashPool` | `VmPool` |
|---|---|---|
| Idea | classic frame array plus sharded page hash | vmcache (Leis et al., SIGMOD'23): anonymous virtual memory; `page_no → address` is arithmetic |
| Platforms | all | Linux (fast path); macOS tested but not officially supported; falls back to `HashPool` if VM pages are larger than 16 KiB or the address space cannot be reserved |
| Replacement (default) | InnoDB midpoint LRU (3/8 old) | clock with marking, 64-page batch eviction |
| Memory release | frame reuse | `VmOps`: `MADV_DONTNEED` (Linux) / `MAP_FIXED` remap (macOS) / exmap later, only without optimistic reads |

## What both share

- **A 64-bit state word per page.** It packs a 16-bit lock field (EVICTED,
  UNLOCKED, SHARED(n), MARKED, EXCLUSIVE), waiter bits (`W`, plus `XW` for writer priority) and a 46-bit version.
  The word is the latch, the residency state and the version for optimistic
  reads. Latches give writers priority, as in InnoDB.
- **An async parking lot.** Waiting tasks park on a `Waker` keyed by the word's
  address. The latch has no thread affinity, so guards are `Send` and can be
  held across `.await` on Tokio's multi-thread runtime.
- **Misses read by a detached task that owns the X latch.** A cancelled
  requester can never leave a page half-read or locked.
- **Flushing.** The flush list is ordered by `oldest_modification`. The WAL
  rule is enforced once per batch. The flusher drops its S latch right after
  copying a page. LSN and the 1.0.6 checksums are stamped on
  the doublewrite staging copy, never on the shared frame. Batches are 64 pages,
  one doublewrite block (pages 64..191 of the system tablespace).

## A pool is put together from parts

`Pool<B>` (`src/buf/pool/backend.rs`) is a complete buffer pool: misses,
waiting for latches and free frames, flushing, read-ahead, the background
flusher and shutdown. Two parts are exchangeable:

| Part | Trait | Decides | Implementations |
|---|---|---|---|
| Backend | `PoolBackend` | how a page is found, where its frame lives | `HashBackend`, `VmBackend`, `ArrayBackend` |
| Policy | `Evictor` (`evict.rs`) | which page leaves next | `MidpointLru`, `Clock` |

Every backend works with every policy: `HashPool` is
`Pool<HashBackend<MidpointLru>>`, `VmPool` is `Pool<VmBackend<Clock>>`,
`ArrayPool` is `Pool<ArrayBackend<MidpointLru>>`, and
`BufPoolConfig::eviction` selects the other pairings. The variable
`buffer_pool_impl` (`auto`, `hash`, `vmcache`, `array`) chooses the pool of an
engine. For experiments, the environment variables `INNODB_POOL_IMPL`, which
overrides it, and `INNODB_POOL_EVICTION` (`lru`, `clock`) do the same. The
[results log](../performance/log.md) compares the policies and the pools.

**To add a policy**, implement `Evictor`. The pool reports pages that enter,
are accessed and leave; the policy names victims. Latching them, writing the
dirty ones and freeing memory is the pool's work.

**To add a pool**, implement `PoolBackend` in `buf::pool`: `lookup`,
`publish`, `discard` and `evict` are the core of it.
`src/buf/pool/tests/fifo_tests.rs` has a small example of both. Run
`conformance_suite!` on it. A pool with an architecture of its own implements
`BufferPool` directly, in any crate.

**To plug a pool into the engine** without editing it, use the custom slot:

```rust,ignore
cfg.pool_impl = PoolImpl::Custom(PoolBuilder {
    name: "mine",
    build: |cfg, deps| Ok(BufPool::custom(MyPool::new(cfg, deps)?)),
});
```

A custom pool is called through a pointer and allocates a future per
asynchronous call. The built-in pools are called directly.

## Typed page views

Page bytes are reached only through `Page<B>`, a typed view over any byte
buffer, in the style of smoltcp packets:

```rust,ignore
pub struct Page<B> { buf: B }
impl<B: AsRef<[u8]>> Page<B> { /* read accessors (big-endian via mach) */ }
impl<B: AsRef<[u8]> + AsMut<[u8]>> Page<B> { /* pub(crate) raw setters */ }
```

`PageReadGuard` implements only `AsRef<[u8]>`, and `PageWriteGuard`
implements `AsRef + AsMut`. Writing under a shared latch is therefore a
compile error. Typed views (`IndexPage`, `FspHeader`, `Xdes`, `Inode`,
`FlstNode`, `Record`) sit on top. Ordinary modifications go through
`mtr.page_mut(slot)`, which writes and appends the matching redo record.

## `VmPool` as implemented

`VmPool` (`src/buf/pool/vm.rs`) is implemented. It is selected with
`BufPoolConfig::pool_impl = PoolImpl::VmCache`. The default, `Auto`, still
builds `HashPool` until the benchmark gates are met.

```text
arena (one MAP_NORESERVE reservation, 1 TiB by default, up to a 16 TiB reserve):
  [ frames: N x 16 KiB ][ state words: N x 8 B ][ descriptor index: N x 4 B ]

tablespace segment k = pages [64(2^k - 1), 64(2^(k+1) - 1)), one buddy block

get(space, page):  dir[space] -> segs[k] -> arena slot      (no hash, no mutex)
                   CAS on the page's own state word          (the latch)
```

- **Address space** (`vm_space.rs`). Each tablespace owns doubling segments
  handed out by a buddy allocator from a few large arenas, so a small table
  costs 1 MiB of address space, and the VMA count stays small. A multi-file
  system tablespace is one logical page range; only `fil` knows where the file
  boundaries are. Growing past the reserve returns `DB_OUT_OF_FILE_SPACE`.
- **Residency.** The memory limit is the number of descriptors (the pool size
  in pages). A descriptor is bound to a page's state word and frame while the
  page is resident, so the flush list, the doublewrite path and the guards are
  the same code as in `HashPool`.
- **Eviction.** The clock hand sweeps the descriptor table, marking
  `UNLOCKED` pages and collecting `MARKED` ones, until it has enough clean
  ones or [a full batch of dirty ones](../victims.html). Dirty candidates are
  written through the shared flush path. Every candidate is then *tried* X, and the
  memory of the whole batch is returned to the OS in one `VmOps::release`
  call, with adjacent pages coalesced.
- **Memory release** (`vm_ops.rs`). Linux uses `madvise(MADV_DONTNEED)`.
  macOS and other Unixes use `mmap(MAP_FIXED)` remap by default, or
  `MADV_FREE_REUSABLE` if chosen. `HeapMock` serves tests and Miri, and an
  exmap stub always refuses. If the VM page is larger than 16 KiB, or the
  reservation is refused, `BufPool::new` logs the reason and builds
  `HashPool` instead.
- **Misses** are claimed in the state word (`EVICTED -> X`) and read straight
  into the reserved frame by a detached task, as in `HashPool`. Frame memory is
  never released while that I/O is in flight.

Both pools pass the same conformance suite, and a differential test runs them
side by side on random workloads; their data files must match byte for byte.
Benchmark results are recorded in section 10 of the design document.

## `ArrayPool` as implemented

`ArrayPool` (`src/buf/pool/array.rs`) translates page numbers with an array,
after Calico ([arXiv 2604.00423](https://arxiv.org/abs/2604.00423)). It is
selected with `PoolImpl::Array`. The
chapter [Array translation](../array.html)
explains the idea step by step.

```text
get(space, page):  dir[space] -> segs[k] -> entry            (no hash, no mutex)
                   entry = 0: not in the pool, else frame + 1
                   CAS on the frame's state word             (the latch)
```

- **Frames** are those of `HashPool`: fixed, and reused without a system call.
- **Entries** have 4 bytes, because the version and the latch are in the
  frame's state word. Each tablespace has doubling segments of them, as in
  `VmPool`.
- **Memory** is at most 0.025 % of the data that has been used. So, unlike
  Calico, it doesn't give back pieces that have become empty. The segments of a
  dropped tablespace are reused by others.
- **Pins.** A frame can get another page between the lookup and the latch. A
  task that only tries the latch looks at the page again afterwards. A task
  that waits for the latch pins the frame first, because waiting for the wrong
  page could close a circle of waiting tasks. Eviction marks the entry, then
  checks for pins.

It passes the conformance suite, a differential test against `HashPool` and
the crash suites.

## Order of work

Steps 1 to 7 are done.

1. `Page<B>` views. Callers move off the unsound `Page { ptr }`.
2. Shared latch and guard core.
3. `HashPool`.
4. Flushing, doublewrite and `MtrPage`.
5. Switching callers and deleting the old pool.
6. Tablespaces and stats.
7. `VmPool`.
8. Optimistic reads for B-tree descent.
9. io_uring and exmap fast paths.

`VmPool` becomes the Linux default only after it passes the conformance,
differential and crash suites on both implementations and meets the benchmark
gates listed in the design document.
