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
  reads, which aren't built yet. Latches give writers priority, as in InnoDB.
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

YCSB C (only reads) on 200 000 rows that fit into a pool of 1 GB, on a Threadripper 3970X
with the files in memory. Both versions are 1747e205, one of them with the hints. They ran seven times each in random order,
and the values are medians of the operations per second. The last column has the median of the differences within a round, with the lowest and the highest:

|Threads|Keys|Shards only|With hints|Difference|
|---:|---|---:|---:|---:|
| 8 | uniform | 979 458 | 1 105 773 | +12.9 % (+11.4 to +15.1) |
| 8 | zipfian | 1 031 540 | 1 216 245 | +17.9 % (+15.3 to +20.6) |
| 1 | uniform | 151 978 | 154 978 | +1.8 % (+1.5 to +4.0) |

With one thread, a read needs 19 469 instead of 19 819 instructions, and 122 instead of 134 of them lock a cache line. The gain with eight threads is larger because
these lines no longer move between the cores.

More than 8 threads, workloads that write, and pools that are smaller than the data haven't been measured yet.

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
