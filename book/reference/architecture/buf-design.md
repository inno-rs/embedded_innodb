# buf: three pools from the same parts

The engine has three buffer pools, `HashPool`, `VmPool` and `ArrayPool`, behind one
interface, and the configuration selects one. This page describes how they are built today.
The chapter [Finding a page](../translation.html) and the pages behind it explain the ideas, and
[Which pool is the fastest?](../bench-pools.html) has the measurements.

The design, with its reasons and the alternatives, is in
[`docs/design/buffer-pool.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/design/buffer-pool.md).
It also has parts that aren't built, such as optimistic reads. What came before is in the
[history](history.md#buf-page-guards).

`HashPool` and `VmPool` came first, and [`ArrayPool`](#arraypool-as-implemented) came later.

| | `HashPool` | `VmPool` |
|---|---|---|
| Idea | classic frame array plus sharded page hash | vmcache (Leis et al., SIGMOD'23): anonymous virtual memory; `page_no → address` is arithmetic |
| Platforms | all | Linux (fast path); macOS tested but not officially supported; falls back to `HashPool` if VM pages are larger than 16 KiB or the address space cannot be reserved |
| Replacement (default) | InnoDB midpoint LRU (3/8 old) | clock with marking, 64-page batch eviction |
| Memory release | frame reuse | `VmOps`: `MADV_DONTNEED` (Linux) / `MAP_FIXED` remap (macOS) |

## What all of them share

- **A 64-bit state word per page.** It packs a 16-bit lock field (EVICTED,
  UNLOCKED, SHARED(n), MARKED, EXCLUSIVE), waiter bits (`W`, plus `XW` for writer priority) and a 46-bit version.
  The word is the latch and the residency state. The version is there for optimistic
  reads, which aren't built yet. Latches give writers priority, as in InnoDB, but readers
  may pass a writer that has just gone to sleep.
- **An async parking lot.** Waiting tasks park on a `Waker` keyed by the word's
  address. The latch has no thread affinity, so guards are `Send` and can be
  held across `.await` on Tokio's multi-thread runtime.
- **Misses read by a detached task that owns the X latch.** A cancelled
  requester can never leave a page half-read or locked. If somebody waits for the
  page, `spawn_read` first polls the read once on the thread of the caller. If the
  system has the page in its cache, that is enough, and no task is started. The same is
  true for a C call, which waits for the disk on its own thread. Otherwise
  this poll begins the read on the runtime of the pool, and the same future goes on
  as a task. So the read doesn't wait for a thread that runs the task. The
  task goes on even if the read is over at once, because a scan would overtake its
  read-ahead otherwise if there is only one thread. A merge of the insert buffer is
  always done by the task.
- **Flushing.** The flush list is ordered by `oldest_modification`. The WAL
  rule is enforced once per batch. The flusher drops its S latch right after
  copying a page. LSN and the 1.0.6 checksums are stamped on
  the doublewrite staging copy, never on the shared frame. Batches are 64 pages,
  one of the two doublewrite blocks (pages 64..191 of the system tablespace). A batch
  that the log asks for has up to 128 pages, if both blocks are free.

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
changed ones and freeing memory is the pool's work.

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

## The page table of `HashPool`

`HashPool` (`src/buf/pool/hash.rs`) has two ways from a page number to a frame. The first is the
table that decides, and it came with the pool. The second is a hint, which was added later for
searches that find their page in memory.

### The shards

The hash table is divided into shards, each with a read-write lock, four for each hardware thread. A search
takes the lock of one shard for reading, looks the page up, pins its frame, and gives the lock
back. Then it latches the page and takes the pin away. The pin keeps the page in its frame until
the latch does.

Nobody waits for anybody here if the page is in memory, and still the threads slow each other down. Taking a
lock for reading writes to it, and so does a pin. All searches go through the root of the same index, so all threads
write to the same two cache lines, and these move from core to core.

### The hints

```text
get(space, page):  hints[(space * constant + page) % size] -> frame     (no lock, no pin)
                   the descriptor of the frame has this page?           else: the shards
                   CAS on the frame's state word                        (the latch)
                   the descriptor still has this page?                  else: unlatch, try again
```

`hints` is an array with an entry of 4 bytes for each place, and an entry is the number of a frame. Its size is the next power of two from
the number of frames, times two. A pool of 1 GB has 65 536 frames and 131 072 entries, which is 512 KB or
0.05 % of the pool. It can't be more than 0.1 %. This memory comes from the ordinary heap, in addition to the configured
size of the pool.

- **A hint can be wrong.** The frames, their state words and their descriptors live as long as the pool. So
  an old hint leads to a frame with another page or with none, never to freed memory.
- **The look after the latch decides.** Without a pin, the frame can get another page between the
  first look and the latch. Evicting a page and using a frame again both need the exclusive latch, so once the search has the
  latch, the page in the frame stays the same. If it is the wrong one, the search gives the latch back and looks
  for its page again.
- **Who waits for a latch takes the old way**, with the shard and the pin. Waiting for the wrong page could
  close a circle of waiting tasks.
- **Two pages with the same place.** The page that came first keeps it while it is in the
  pool, and the other is found through its shard. If each of them took the place from the other, two pages
  that are used in turn would write to the entry again and again.
- **Eviction and dropping a tablespace don't touch the hints.** The entry is written when the next
  page for this place comes into the pool.

So a search that finds its page by the hint writes only to the latch.

### What it brings

YCSB with 200 000 rows, about 260 MB of data, on a Threadripper 3970X with the files in memory. Both versions are
79941f0f, one of them with the hints. They ran eight times each in random order, and the values are medians of the
operations per second. The last column has the median of the differences within a round, with the lowest and the highest:

|Workload|Keys|Threads|Pool|Shards only|With hints|Difference|
|---|---|---:|---:|---:|---:|---:|
| C (reads) | uniform | 32 | 1 GB | 2 406 914 | 3 054 544 | +26.9 % (+25.6 to +28.2) |
| C | zipfian | 32 | 1 GB | 2 217 039 | 2 882 061 | +29.4 % (+25.9 to +36.3) |
| C | uniform | 8 | 1 GB | 1 007 150 | 1 145 872 | +13.8 % (+12.4 to +16.1) |
| A (half updates) | zipfian | 8 | 1 GB | 334 899 | 346 459 | +4.3 % (+0.7 to +8.7) |
| A | zipfian | 32 | 1 GB | 152 928 | 156 806 | +2.3 % (+0.6 to +4.6) |
| C | uniform | 8 | 128 MB | 295 556 | 300 184 | +2.2 % (-1.9 to +4.6) |
| A | zipfian | 8 | 128 MB | 236 962 | 238 362 | +0.8 % (-2.9 to +5.3) |
| C | uniform | 32 | 128 MB | 191 374 | 159 814 | -18.5 % (-28.0 to -11.9) |

The place of the code in the program alone can change a time by up to [about 5 %](../performance/log.md#2026-12-31--how-exact-a-comparison-of-two-programs-is-901), so only the large differences count: reads with
all data in memory gain 14 to 29 %, and the last row loses. In an earlier run, one thread gained 1.8 %. With one thread, a read
needs 19 171 instead of 19 408 instructions.

### Why one case got slower

With 32 threads and a pool that holds only half of the data, the threads weren't held up by their searches but by the lock of the
LRU list. Every page that comes or goes needs this lock, and so does a page that has to move to the head. A thread that found it taken soon went to
sleep, for about 60 µs. In the version without hints, 75 to 80 % of the time asleep was for this lock, and with them 91 to 93 %.
The threads found their pages faster, so more of them stood before the lock at the same time. It wasn't a matter of which pages leave: both versions read
0.43 pages for each operation.

So the list got the kind of lock that the log and the transactions already have: a thread tries for 20 µs before it sleeps. These
are medians of four runs in reads per second, with 32 threads and a pool of 128 MB:

|Shards only|With hints|With hints and the new lock|
|---:|---:|---:|
| 178 800 | 154 100 | 307 800 |

An average read then takes 0.10 ms instead of 0.20 ms. The slowest 1 % take longer, 2.2 to 2.4 ms instead of 1.0 to 1.1 ms, because the
few threads that still go to sleep wait longer for their turn. With 8 threads, and with all data in memory, nothing changed.

The array pool uses the same list, so it has the new lock, too. The [clock](../concepts/buffer-pool.md#eviction-policies) has no list and needs no lock.

## `VmPool` as implemented

`VmPool` (`src/buf/pool/vm.rs`) is implemented. It is selected with
`BufPoolConfig::pool_impl = PoolImpl::VmCache`. The default, `Auto`,
builds `HashPool`.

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
  in pages). It can [change while the engine runs](../resize.html), only in this pool. A descriptor is bound to a page's state word and frame while the
  page is resident, so the flush list, the doublewrite path and the guards are
  the same code as in `HashPool`.
- **Eviction.** The clock hand sweeps the descriptor table, marking
  `UNLOCKED` pages and collecting `MARKED` ones, until it has enough clean
  ones or [a full batch of changed ones](../victims.html). Changed candidates are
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

`HashPool` and `VmPool` pass the same conformance suite, and a differential test runs them
side by side on random workloads; their data files must match byte for byte.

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
