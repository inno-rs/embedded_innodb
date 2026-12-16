# Buffer pool redesign: hash table and vmcache

> Status: **approved**. The full design, with rationale, alternatives, the
> testing plan and the resolved decisions, is in
> [`docs/design/buffer-pool.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/design/buffer-pool.md).
> This chapter summarizes it. Where the two differ, the design document wins.

The [current `buf` layer](buf.md) has several defects: a miss panics, latches
are never released, there is no pin or dirty tracking, it hands out `&mut`
from `&self`, and it holds locks across I/O. It will be replaced with **one
`BufferPool` interface and two implementations** that can be selected by
configuration:

| | `HashPool` | `VmPool` |
|---|---|---|
| Idea | classic frame array plus sharded page hash | vmcache (Leis et al., SIGMOD'23): anonymous virtual memory; `page_no → address` is arithmetic |
| Platforms | all | Linux (fast path); macOS tested but not officially supported; falls back to `HashPool` if VM pages are larger than 16 KiB or the address space cannot be reserved |
| Replacement | InnoDB midpoint LRU (3/8 old) | clock with marking, 64-page batch eviction |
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

## Order of work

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
