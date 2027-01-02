# Buffer pool design: one interface, two implementations

Status: **approved** (design only; the open questions are resolved in section 9). Scope: layer L2 of
[ROADMAP.md](../compat/ROADMAP.md) (`src/buf`) and its contract with `fil` (L1), `mtr`/`log` (L3)
and every page-accessing layer above. Compressed pages are supported by both pools (a frame plus
a `PageZipDes` per descriptor, section 10.3). The adaptive hash index is out of scope for now
(resolved Q9).

This document fixes the `BufferPool` interface and the machinery behind it. It covers two
implementations:

- **`HashPool`**: the classic design, with a frame array and a page hash. It is portable and it is
  the default everywhere at first.
- **`VmPool`**: the vmcache design of Leis et al., *Virtual-Memory Assisted Buffer Management*,
  SIGMOD'23 (cited below as **[VMC]**). It is the fast path on Linux, chosen with a
  config option. On macOS it is tested in CI but not officially supported.

Both implementations satisfy the same trait. They return the same guard types and share the latch,
waiter, flush, doublewrite and I/O code. They differ only in four things: how a page id becomes a
frame address, where frames live, the replacement policy, and how memory goes back to the OS.

## 0. Summary of decisions

| # | Decision | Section |
|---|---|---|
| D1 | `trait BufferPool` uses static dispatch (RPITIT `-> impl Future + Send`). It is not object-safe. Upper layers use the concrete enum `BufPool { Hash(HashPool), Vm(VmPool) }`, which implements the trait. | 2.1 |
| D2 | One set of **concrete guard types** (`PageReadGuard<'p>`, `PageWriteGuard<'p>`, later `OptimisticRead<'p>`) is shared by both implementations. The guard does not depend on the implementation; releasing it is an atomic op on the page's state word. | 2.3 |
| D3 | Guards are **`Send`** and can be held across `.await` on the multi-thread runtime. Their type is `PageReadGuard<'p>`. The default `get` borrows the pool (`'p`), so no per-access `Arc` refcount traffic. `get_owned` returns `PageReadGuard<'static>`, which holds an `Arc` and can be moved into spawned tasks or stored. | 2.3 |
| D4 | Every page has one **64-bit state word**: 16-bit lock field, waiter bits `W` and `XW`, 46-bit version. The word is the latch, the residency state and the optimistic-read version, in both implementations. An all-zero word means `EVICTED`. | 3.1 |
| D5 | **Async parking lot** keyed by state-word address. Waiters store `Waker`s, and one bit in the word says "someone is parked". The latch is independent of the runtime and has no thread affinity, so it can be released from any thread. | 3.2 |
| D6 | **Misses are read by a detached completion task that owns the X latch.** A cancelled requester never leaves a page half-read or locked. Frame memory is never released while I/O is in flight. | 3.3 |
| D7 | **No `NO_LATCH` mode.** Reference callers that use `RW_NO_LATCH` under the index lock take S latches from P5 and optimistic reads from P8. | 2.2 |
| D8 | Flush list ordered by `oldest_modification`, kept under one mutex taken inside the log mutex at mtr commit (the 1.0.6 protocol). WAL rule: one `log.flush_up_to(max newest)` per write batch. | 3.4 |
| D9 | Pages are **stamped (LSN and both 1.0.6 checksums) on a copy**, the doublewrite staging buffer, never in the shared frame. Batches are at most 64 pages, one doublewrite block, matching the vmcache 64-page eviction batch. Only a batch that the log asks for has up to 128, in both blocks. | 3.5 |
| D10 | Replacement policy: `HashPool` uses InnoDB **midpoint LRU** (reusing `buf0lru` logic). `VmPool` uses **clock with marking** in the state word, plus "insert as marked" for scans and read-ahead. | 3.7, 4.4, 5.5 |
| D11 | `VmPool` uses a few huge `MAP_NORESERVE` **arenas**, each tablespace owning power-of-two **segments** with doubling growth. `page_no → address` is arithmetic. A dense **descriptor table** replaces the paper's residency hash table and holds per-resident metadata. | 5.2–5.4 |
| D12 | OS memory release goes behind a `VmOps` trait: Linux `MADV_DONTNEED`, Darwin `mmap MAP_FIXED` remap (macOS is tested, not officially supported), exmap later and only without optimistic reads. VM pages larger than 16 KiB mean `VmPool` cannot be used, and the pool falls back to `HashPool`. | 5.6 |
| D13 | Optimistic reads use **raw pointers and relaxed atomic loads, never references**. Once a page kind is read optimistically, all writes to it go through atomic-store helpers (seqlock rules, see Boehm 2012). | 6 |
| D14 | `auto` selects `VmPool` on Linux only after the gates in 7.4 pass. Until then the default is `hash` everywhere. | 7.4 |
| D15 | **User decision.** `Page<B>` is a typed view over bytes, in smoltcp-packet style. Reads are in `impl<B: AsRef<[u8]>>` and writes in `impl<B: AsMut<[u8]>>`. `PageReadGuard: AsRef` only and `PageWriteGuard: AsRef + AsMut`, so writing under S is a compile error. It replaces the unsound `Page { ptr }`. The page, rem, fut and fsp layers have zero `unsafe`. | 2.4 |
| D16 | Normal modifications go through the mtr. `mtr.page_mut(slot)` returns a `MtrPage` whose setters write *and* log. Raw setters are `pub(crate)`, for page create/init and redo apply only. Compound operations use `MtrPage::logged(rec, \|raw\| …)`. | 2.5 |
| D17 | The **first implementation PR is `Page<B>` plus caller migration**, done against the *current* pool through a temporary `&mut [u8]` bridge. The new pool comes after it. | 8 |
| D18 | **Writer-priority page latches**, as in InnoDB `rw_lock_t`: a waiting X blocks new S, but not while it sleeps for the first time (3.2, "Fairness"). Then only a reader that has just waited for the page may pass it, once ([rule 8](synchronous-core.md#rules)). A task never re-acquires S on a page its mtr already holds. | 3.1, 3.2 |
| D19 | The flusher **drops the S latch right after the staging copy**. Re-dirtying during the write is detected through `newest_modification`; at most one write per page is in flight. The format is unaffected. | 3.5 |

---

## 1. Context

### 1.1 Current code (main @ `e34224d`)

`BufPool::get(Request) -> Option<Arc<RwLock<BufBlock>>>` (`src/buf/buf0buf.rs:358`). Callers take a
short `std` read guard, pull out a raw `Page` pointer, and then read and write through it with no
latch. The rewrite has to remove these defects:

| Defect | Where | Designed out by |
|---|---|---|
| `get()` panics on miss (falls through to `some_or_panic!` with the stale `None`) | `buf0buf.rs:463`, `:419` | `Result`-returning async get; miss path in 3.3 |
| No pin count (`buf_page_io_fix_count()` getter where an increment was meant) | `buf0buf.rs:494` | state word S count (D4); `HashPool` fix count only while waiting (4.2) |
| Latches never released (`Mtr` release paths are TODO stubs) | `mtr0mtr.rs:162-165,234-237,312-318` | RAII guards owned by the mtr memo (D2) |
| Lock-order inversion (`block` → `inner` → `lru` vs `inner` → `lru` → `block`) | `buf0buf.rs:479,1182`; `buf0lru.rs:402,794` | single documented order (4.3); structural paths only *try* page latches |
| Double-load race (hash check and insert in separate critical sections; io_fix never set) | `buf0buf.rs:385,707,805` | publish-locked-then-read (3.3) |
| No dirty tracking (`add_to_flush_list` has no callers; two flush lists) | `buf0buf.rs:756`; `buf0flu.rs:45` | `note_modification` from mtr commit (3.4) |
| `&mut` from `&self` (`get_page_frame`, read-in under `read()`, stamping under S) | `buf0types.rs:719`; `buf0rea.rs:111`; `buf0flu.rs:354` | frame access only through guards (6); stamp on a copy (D9) |
| Locks across I/O (`buf_rea` mutex around reads; `inner`+`lru`+`flusher` around flushes; dblwr mutex across fsync) | `buf0buf.rs:429,284`; `buf0flu.rs:434,565` | rule L-IO (4.3): no pool-structure lock across `.await`/I/O |

Others: reads of space 0 are refused (`buf0rea.rs:102`); `init_for_read` leaks a block for a deleted
space; doublewrite writes over page 0 (ON_DISK.md section 10 row 5). There are about 41 `NoLatch`, 7
`SLatch` and 6 `XLatch` call sites across `btr`, `fsp`, `page`, `lock` and `fut`.

### 1.2 Inputs reused

- **I/O** (PR #175): `os0io.rs` `IoBackend`/`IoFile` (async, owned `Vec<u8>` buffers,
  `spawn_blocking` positional I/O, inline when no runtime, `IO_URING SLOT`); typed `OsError →
  DbErr`; `Arc<Fil>` is Send+Sync, and clippy `await_holding_lock` is denied crate-wide. PR #177
  adds `RawBuf`, `IoFile::read_exact_at_raw`/`write_all_at_raw` and `Fil::read_raw`/`write_raw`,
  which do I/O directly into frame memory with no bounce copy. When such a future is cancelled,
  dropping it **blocks until the operation finishes** and the buffer contents are undefined, so the
  page must stay non-resident (3.3). `legacy_block_on` is transitional; see 1.3 (8).
- **Checksums**: `buf0checksum.rs` (`buf_flush_init_for_writing`, `buf_page_check`,
  `PageCorruption`), all from PR #175.
- **WIP `wip/buf-guards-hashtable`** (`24e645c`, which does not compile). We reuse names: `GetMode`,
  `LatchMode`, `PageReadGuard`, `PageWriteGuard`, `WalFlush`, `BufPoolConfig`, `BlockId`, the
  index-based `Lru` (`OLD_RATIO=3/8`), `read_page_verified`, and `DoubleWrite` with
  `TRX_SYS_DOUBLEWRITE_BLOCK1=64`/`BLOCK2=128`. We do **not** reuse its
  `Arc<tokio::sync::RwLock<FrameBuf>>` per block or its `'static` `Owned*` guards (see D3 and D4 for
  why).
- **Target mtr** (`book/reference/architecture/mtr-log.md`): `Mtr<'p>` owns its guards in `memo:
  Vec<MemoEntry<'p>>` and its commit protocol sets LSNs while holding the log mutex. This design
  keeps that shape.

### 1.3 Lessons from the WIP hash-table branch, and how they are addressed

| # | Lesson | Answer here |
|---|---|---|
| 1 | One global mutex for the hash lookup *and* an LRU touch on every `get` is the bottleneck | Sharded page hash (read lock only); LRU touched only when "too old" (4.2, L-HIT); `VmPool` has no lookup structure at all |
| 2 | A heap `Arc<tokio::RwLock<Frame>>` per frame, plus 16 KiB copies on read and flush | 8-byte `PageWord` latch per page (3.1); raw I/O into frames (#177) removes the read copy; the flush copy is the doublewrite staging copy we need anyway (3.5) |
| 3 | Callers use unlatched raw-pointer `Page { ptr }` views. A bridge can pin but cannot enforce latching | `Page<B>` (2.4) is the first PR (D17). After it, the only way to reach bytes is through a guard or a slice |
| 4 | Without a working mtr and redo, dirty marking needed a fake LSN | **Interim LSN story** (3.4): until L3 writes redo, an `LsnSource` hands out monotonically increasing in-memory LSNs and the `WalFlush` impl is `NoRedo` (`flushed = current`). Flush order and WAL assertions are exercised for real; crash safety is explicitly not claimed until L3 |
| 5 | The flusher must never wait on a latch: it deadlocks with tasks that hold latches while waiting for a free block | Flusher, eviction and `ensure_free` only *try* latches (L-TRY, 3.5); a busy page is skipped |
| 6 | All frames pinned or latched with no free block needs timeout and error semantics (`VmPool` has the same issue) | `ensure_free` waits up to `alloc_wait`, then returns `DbErr::OutOfMemory` (3.9); this is the same for both implementations |
| 7 | Creating the doublewrite header needs fsp (L4) | Sequenced in 3.5 and P4 of 8: write/restore ships first; doublewrite is used only if the trx-sys magic is present (1.0.6-created dirs); creation lands with fsp |
| 8 | Who removes `legacy_block_on`, and when | The buf users go in P5 (old pool deleted); log users go in the L3 rewrite. A clippy `disallowed_methods` entry blocks new uses from P1 on |
| 9 | CI (`rust.yml`) runs only on PRs into `main` | Stacked PRs need the trigger widened (`pull_request: branches: [main, "stack/**"]`) or must be rebased onto main before review. This is noted in 8 |

---

## 2. The `BufferPool` API

### 2.1 Trait and dispatch

```rust,ignore
pub trait BufferPool: Send + Sync + 'static {
    // ---- page access (2.2) ----
    fn get<'p>(&'p self, id: PageId, latch: LatchMode, mode: GetMode)
        -> impl Future<Output = Result<Option<PageGuard<'p>>, DbErr>> + Send + 'p;
    fn create<'p>(&'p self, id: PageId)                 // buf_page_create: no read
        -> impl Future<Output = Result<PageWriteGuard<'p>, DbErr>> + Send + 'p;
    fn try_get<'p>(&'p self, id: PageId, latch: LatchMode)  // never waits, never reads
        -> Result<PageGuard<'p>, Stop>;
    fn keep<'p>(&'p self, id: PageId)                   // reads the page, pins it without a latch
        -> impl Future<Output = Result<KeptPage<'p>, DbErr>> + Send + 'p;
    fn peek(&self, id: PageId) -> bool;                 // buf_page_peek: residency hint only
    fn prefetch(&self, ids: &[PageId]);                 // read-ahead, fire-and-forget

    // ---- mtr hooks (3.4) ----
    fn note_modifications(&self, pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>, start: Lsn, end: Lsn);
    fn modify_clock_inc(&self, g: &PageWriteGuard<'_>);  // buf_block_modify_clock_inc

    // ---- flushing / checkpoint (3.4–3.6) ----
    fn oldest_modification(&self) -> Option<Lsn>;       // min over flush list
    fn flush_list_up_to(&self, lsn: Lsn, max_pages: usize)
        -> impl Future<Output = Result<FlushReport, DbErr>> + Send + '_;
    fn ensure_free(&self, n: usize)                     // evict (and flush) until n free
        -> impl Future<Output = Result<usize, DbErr>> + Send + '_;
    fn reserve<'p>(&'p self, n: usize)                  // the same, and nobody else gets them
        -> impl Future<Output = Result<FreeFrames<'p>, DbErr>> + Send + 'p;
    fn flush_all(&self) -> impl Future<Output = Result<(), DbErr>> + Send + '_;

    // ---- tablespaces (3.8) ----
    fn space_added(&self, space: SpaceId, size_pages: u32) -> Result<(), DbErr>;
    fn space_extended(&self, space: SpaceId, new_size_pages: u32) -> Result<(), DbErr>;
    fn drop_space(&self, space: SpaceId)                // discard, no write-back
        -> impl Future<Output = Result<(), DbErr>> + Send + '_;

    // ---- lifecycle / stats ----
    fn stats(&self) -> BufPoolStats;                    // snapshot (3.10)
    fn shutdown(&self, mode: ShutdownFlush) -> impl Future<Output = Result<(), DbErr>> + Send + '_;
}

pub enum BufPool { Hash(HashPool), Vm(VmPool) }         // impl BufferPool via match
```

**Static vs dynamic dispatch.** `dyn BufferPool` is not possible: methods return `impl Future`
(RPITIT) and the futures must be `Send`, which `async fn` in traits cannot promise without
return-type notation (unstable). Boxing every `get` future would cost an allocation per page access.
The options were:

| Option | Per-access cost | Runtime selectable | Code impact |
|---|---|---|---|
| A. `Box<dyn …>` with boxed futures | alloc + indirect call | yes | small |
| B. Generic `Engine<P: BufferPool>` all the way up | zero | only via enum at the API edge, engine compiled twice | `P` threads through btr/fsp/row/trx/dict |
| **C. Enum `BufPool` implementing the trait** | one predictable branch | yes | none above `buf` |

We choose **C**. The guard types are shared (D2), so the hit path through the enum is one
well-predicted branch plus the implementation's inlined lookup. The benchmark in 7.3 measures the
enum's overhead against direct `VmPool` calls. If the overhead is above 2% on the hit-latency
benchmark, we move to B. That move is mechanical, because all code already goes through the trait.
Tests and benchmarks use the concrete types directly through the trait.

### 2.2 Modes

```rust,ignore
pub enum LatchMode { Shared, Exclusive }                // RW_S_LATCH / RW_X_LATCH
pub enum GetMode {
    Always,          // BUF_GET: read on miss
    IfInPool,        // BUF_GET_IF_IN_POOL: Ok(None) on miss, waits if page is being read
    // BUF_GET_NO_LATCH: intentionally absent (D7)
}
pub enum PageGuard<'p> { Read(PageReadGuard<'p>), Write(PageWriteGuard<'p>) }
```

- `try_get` replaces `buf_page_try_get` and `buf_page_get_known_nowait`. It only tries to latch with
  a CAS. It never parks and never does I/O. It also serves latch-coupling fallbacks (try X on the
  right sibling, otherwise release and restart). If it can't latch the page, it returns a `Stop` with
  the reason: the page isn't in the pool, it is still being read (until the read hook has ended), its
  latch is busy, or nobody gets it because of an error.
  A mini-transaction whose try fails because of a busy latch waits for up to 20 µs until the latch
  looks free (`spin_for`), and tries again, unless it has an exclusive latch itself. Only then does it
  stop and sleep.
- `keep` is for the function around such a try. It reads the page, or waits for a writer, and returns
  a pin without a latch, so that the page is still there for the next try. An eviction passes over
  pinned pages, but dropping a tablespace doesn't. The page doesn't count as used, because the next
  try uses it.
- `create` corresponds to `buf_page_create`. If the page is absent, it takes the state to X without
  a read, zeroes the frame, writes FIL `PREV`/`NEXT=FIL_NULL` and `TYPE=ALLOCATED`, and zeroes
  FLUSH_LSN (ON_DISK.md section 2). If the page is resident, it X-latches and re-initializes. The
  fsp layer guarantees that the page is free on disk.
- **No `NO_LATCH` (D7).** In 1.0.6, `RW_NO_LATCH` is used mostly for non-leaf levels during
  `btr_cur_search_to_nth_level`, which is safe only because `index->lock` serializes structure
  changes. A latch-free `&[u8]` cannot be made sound by the type system, and in `VmPool` a "pin
  without latch" does not exist: the S count *is* the pin. P5 maps those calls to `Shared`,
  which costs one uncontended RMW per level. P8 replaces them with optimistic reads, which
  scale better than the C code (no shared-cache-line writes on the root). There is no pin-only
  mode (resolved Q1).
- **Optimistic hint (`HashPool` only).** Guards expose `hint() -> FrameHint`. `get_with_hint(id,
  hint, …)` latches the hinted frame directly and checks `meta.page_id == id`. If the check fails,
  it falls back to the hash lookup. This is the 1.0.6 `guess` argument. `VmPool` ignores hints,
  because its translation is already arithmetic.
- **`modify_clock`** is kept as per-frame metadata for `btr_pcur` restore
  (`buf_page_optimistic_get`). We do not reuse the state-word version for this, because the version
  bumps on every X release and would make cursor restore fail far more often than in 1.0.6.

### 2.3 Guards

```rust,ignore
pub struct PageReadGuard<'p>  { raw: RawGuard<'p> }     // S held
pub struct PageWriteGuard<'p> { raw: RawGuard<'p>, dirty: bool } // X held

struct RawGuard<'p> {
    pool:  PoolRef<'p>,           // Borrowed(&'p PoolCore) | Owned(Arc<PoolCore>) ('static)
    word:  NonNull<PageWord>,     // state word (3.1); kept alive by `pool`
    frame: NonNull<Frame>,        // 16 KiB, 16 KiB-aligned
    meta:  DescId,                // per-resident metadata slot (u32)
    id:    PageId,
}

impl AsRef<[u8]> for PageReadGuard<'_>  { /* frame bytes; S excludes writers (U2) */ }
impl AsRef<[u8]> for PageWriteGuard<'_> { .. }
impl AsMut<[u8]> for PageWriteGuard<'_> { /* sets dirty; X => unique (U3) */ }
// PageReadGuard has NO AsMut: Page<PageReadGuard>::set_* does not type-check.
impl Drop for RawGuard<'_> { fn drop(&mut self) { /* unlock word; if WAITERS, unpark */ } }

impl BufPool { pub fn get_owned(self: &Arc<Self>, ..) -> .. PageGuard<'static> .. }
```

- **One type for both implementations.** Releasing a guard is a state-word transition plus an
  optional unpark (3.2), and both are shared code. Nothing else has to happen at unlatch: in
  `HashPool` the fix count is dropped as soon as the latch is acquired (4.2), so no
  per-implementation `Drop` logic is needed and no enum match runs on release.
- **`Send`: yes.** The latch has no thread affinity (it is not a `parking_lot`/`std` guard), so a
  task can migrate between worker threads while it holds the guard. **`Sync`: yes** for both guard
  types. Shared access to a `PageWriteGuard` yields only `&[u8]`; mutation needs `&mut`.
- **Borrowed by default, owned on request (D3).** The user decision makes `Page<PageReadGuard>` an
  owning view that can be held across `.await`. Both guard flavours satisfy that:
  - **Borrowed** (`get`, `PoolRef::Borrowed`). The guard is `Send` and can be held across `.await`
    inside a task that owns the engine `Arc`: `async move { let e = engine; let g =
    e.pool.get(..).await?; io().await; }` is a `'static` future that owns the `Arc` and borrows from
    it (ordinary self-referential async). No refcount is touched per access.
  - **Owned** (`get_owned`, `PoolRef::Owned`). The guard is `'static` and can be sent to another
    task or stored. It costs one `Arc` increment and decrement on a pool-wide cache line per access,
    which is the kind of shared-write hot spot vmcache removes ([VMC] section 3.3). So it is not
    used on the B-tree hot path.

  The detached miss task (3.3) and the flusher hold an `Arc`. The C ABI is not affected: `ib_*`
  handles never hold latches across API calls (resolved Q10). 1.0.6 likewise commits the mtr before
  every call returns.
- **Mtr integration.** `Mtr<'p>` owns `MemoEntry::S(PageReadGuard<'p>)` / `X(PageWriteGuard<'p>)`
  and drops them in LIFO order at commit, or at `release_s_at` for latch coupling. The way to mutate
  a frame is `mtr.page_mut(slot)` (2.5). Writes set `dirty`, and commit calls `note_modification`
  (3.4) *before* releasing the guard, so a page is never unlatched dirty without an LSN.
- **Latch-order checks** (debug builds) live in the `Mtr`, not in a thread-local, because a task can
  change threads at any `.await`.

### 2.4 `Page<B>`: typed views over bytes (user decision, D15)

Today `Page` is `#[derive(Copy, Clone)] struct Page { ptr: *mut u8 }` (`page0page.rs:163`), with 58
constructor or `get_page()` sites across btr/buf/fsp/lock/mtr/page/rem/trx. It is `Copy`, it
outlives every latch, and it mutates through `&self`, so it is unsound by construction. It is
replaced with smoltcp-style views:

```rust,ignore
pub struct Page<B> { buf: B }

impl<B: AsRef<[u8]>> Page<B> {
    pub fn new_checked(buf: B) -> Result<Self, DbErr>;       // len == UNIV_PAGE_SIZE
    pub fn into_inner(self) -> B;
    // FIL header/trailer (ON_DISK.md section 2), big-endian via mach on slices:
    pub fn space_id(&self) -> SpaceId;  pub fn page_no(&self) -> u32;
    pub fn prev(&self) -> u32; pub fn next(&self) -> u32; pub fn page_type(&self) -> u16;
    pub fn lsn(&self) -> Lsn; pub fn as_bytes(&self) -> &[u8];
}
impl<B: AsRef<[u8]> + AsMut<[u8]>> Page<B> {
    pub(crate) fn set_prev(&mut self, v: u32); /* … raw setters, see 2.5 */
}

// Layered typed views, each validating type/bounds once in its constructor:
pub struct IndexPage<B>(Page<B>);   // page0page: header, directory, records (FIL_PAGE_INDEX)
pub struct FspHeader<B>(..);  pub struct Xdes<B>(..);  pub struct Inode<B>(..);   // fsp
pub struct FlstBase<B>(..);   pub struct FlstNode<B>(..);                         // fut, sub-slices
pub struct Record<B>(..);                                                         // rem, sub-slice
impl<B: AsRef<[u8]>> IndexPage<B> { pub fn new_checked(p: Page<B>) -> Result<Self, DbErr>; .. }
```

- **Buffer types.** `B` can be `&[u8]` (a short borrow from any guard), `&mut [u8]`,
  `PageReadGuard<'p>` or `PageWriteGuard<'p>` (an owning view, `Send`, holdable across `.await`), or
  `Vec<u8>` / `Box<[u8; 16384]>` in tests, the C-oracle file comparisons (PR #176) and redo-apply
  scratch.
- **Same views for both pool implementations.** Guards are just `AsRef`/`AsMut` providers.
- **Writing under S does not compile.** `PageReadGuard` has no `AsMut`, so
  `Page<PageReadGuard>::set_*` does not exist. Writes under X are dirty-tracked by
  `PageWriteGuard::as_mut`.
- **Zero `unsafe` in the page, rem, fut and fsp layers.** All parsing goes through slice `mach`
  helpers with bounds checks. Invariants checked once in `new_checked` (length, page type,
  `PAGE_N_DIR_SLOTS` in range, record offsets inside the page) allow `get_unchecked` only where a
  benchmark asks for it. Even then it is safe code with documented panics.
- **Sub-slice views.** `FlstNode<&[u8]>` and `Record<&[u8]>` borrow from the page view, so they
  cannot outlive the latch (U1 in 6.1 becomes a type-system fact).
- **Optimistic reads (deferred to P8).** `AsRef<[u8]>` must **never** be applied to memory that may
  be written concurrently, because that is a data race and UB. The plan is to copy the needed byte
  ranges (a node pointer, a slot, a key prefix) out with relaxed atomic loads into a stack buffer,
  `validate()`, then build `Page<&[u8]>` over the copy. If copying proves too slow, introduce
  `ReadBytes`/`WriteBytes` traits, blanket-implemented for `AsRef`/`AsMut` and implemented with
  atomic loads and stores by `OptimisticRead` and the OLC writer, and make the view impls generic
  over them. This is decided at P8 (6.2, U6).

### 2.5 Logged modification through the mtr (D16)

```rust,ignore
impl<'p> Mtr<'p> {
    pub async fn get_x(&mut self, id: PageId) -> Result<Slot, DbErr>;
    pub fn page(&self, s: Slot) -> Page<&[u8]>;                  // S or X
    pub fn page_mut(&mut self, s: Slot) -> MtrPage<'_, 'p>;      // X only (panics on S slot)
}
pub struct MtrPage<'m, 'p> { page: Page<&'m mut [u8]>, log: &'m mut MtrLog, id: PageId }
impl MtrPage<'_, '_> {
    pub fn write_u8 (&mut self, off: usize, v: u8);   // MLOG_1BYTE    (mlog_write_ulint)
    pub fn write_u16(&mut self, off: usize, v: u16);  // MLOG_2BYTES
    pub fn write_u32(&mut self, off: usize, v: u32);  // MLOG_4BYTES
    pub fn write_u64(&mut self, off: usize, v: u64);  // MLOG_8BYTES   (mlog_write_dulint)
    pub fn write_bytes(&mut self, off: usize, b: &[u8]); // MLOG_WRITE_STRING
    pub fn view(&self) -> Page<&[u8]>;
    /// Compound ops (rec insert/delete, page reorganize, fsp list ops): the closure
    /// performs the physical change that `rec` describes; `rec` is appended to the log.
    pub fn logged<R>(&mut self, rec: MlogRecord, f: impl FnOnce(&mut Page<&mut [u8]>) -> R) -> R;
}
// usage
let s = mtr.get_x(id).await?;
let mut p = mtr.page_mut(s);
p.write_u32(FIL_PAGE_NEXT, next);
IndexPage::new_checked(p.view())?.n_recs();
```

- **Why a `Slot` and not `&mut guard`.** The decision text sketched `mtr.page_mut(&mut guard)`. The
  latch must be held until `note_modification` has stamped the LSN at commit, and a guard owned by
  the caller could be dropped before that. Keeping X guards in the memo makes "released dirty
  without an LSN" impossible, so the slot API is the primary one. `mtr.adopt(guard) -> Slot` brings
  in a guard acquired elsewhere.
- **Raw setters** on `Page<B: AsMut>` are `pub(crate)`. Outside `MtrPage::logged` they are allowed
  only in three places: page create/init (`fsp_init_file_page`, `page_create`, which log their own
  `MLOG_INIT_FILE_PAGE` / `MLOG_COMP_PAGE_CREATE`), redo apply in recovery, and tests. Clippy
  `disallowed_methods` (in `clippy.toml`) denies them crate-wide, with `#[allow]` only in those
  modules. Redo for pages 64..191 of space 0 is suppressed while doublewrite is being created
  (ON_DISK.md section 6), through the mtr's log mode.
- **Ergonomics.** Typed mutators (for example `IndexPage::set_n_recs`) are built on the `MtrPage`
  methods, so a call writes and logs in one place, and fsp code reads like the C
  `mlog_write_ulint(..., mtr)` calls it ports.

---

## 3. Shared machinery

```
            +-----------------------------------------------------+
 upper      |  Mtr<'p> memo: PageReadGuard / PageWriteGuard (RAII) |
 layers     +---------------------------+-------------------------+
                                        | BufferPool (enum BufPool)
            +---------------+-----------+-----------+-------------+
            |   HashPool    |                       |   VmPool    |
            | page hash     |  shared (src/buf/...) | VM arenas   |
            | frame array   |  PageWord latch       | segments    |
            | midpoint LRU  |  ParkingLot           | clock       |
            +-------+-------+  DescTable (meta)     +------+------+
                    |          FlushList + Flusher         |
                    |          DoubleWrite + stamping      | VmOps
                    |          ReadIn (detached I/O)       | (madvise/...)
                    +----------+-----------+---------------+
                               | Fil (async)  ->  IoBackend (spawn_blocking | io_uring)
```

### 3.1 The state word (`PageWord`)

```
 63              48 47 46 45                                          0
+------------------+--+--+---------------------------------------------+
|   lock field L   |W |XW|               version (46 bits)              |
+------------------+--+--+---------------------------------------------+
L = 0x0000          EVICTED   (not resident / frame free)  <- all-zero word
L = 0x0001          UNLOCKED
L = 0x0002..0xFFFB  SHARED(n), n = L-1  (1 ..= 65_530 holders)
L = 0xFFFC          MARKED    (unlocked, clock eviction candidate)
L = 0xFFFD          EXCLUSIVE
L = 0xFFFE..0xFFFF  reserved (debug poison)
W                   WAITERS: parking lot may hold waiters for this word
XW                  X_WAITING: a parked X waiter may not be passed any more; new S must wait (D18)
```

Changes from [VMC] section 3.3 ("64-bit state entry": 8-bit state, 56-bit version):

1. **`EVICTED = 0`** instead of 255. `VmPool` state arrays are anonymous memory faulted in on first
   touch (5.3), so zero-filled must mean "not resident" and the arrays need no initialization.
2. **16-bit lock field** instead of 8. Async tasks hold S latches across `.await`. A B-tree descent
   can hold the root's S latch while a child read is in flight, so thousands of tasks can share a
   page, and the paper's limit of 252 readers would become a scalability cliff. With 16 bits,
   saturation (which parks the reader) is unreachable in practice.
3. **Waiter bits stolen from the version** ([VMC] section 3.3, "Parking lot"): `W`, plus `XW` for
   writer priority (D18). That leaves 46 bits of version, 7·10^13 X releases per page. The only risk
   from wrap-around is ABA on an optimistic reader that stalls through exactly 2^46 releases, which
   we accept.

Transitions (all are CAS on the whole word):

| Op | From | To | Version |
|---|---|---|---|
| S acquire | UNLOCKED, MARKED, SHARED(n<max), and `XW` clear | SHARED(n+1) | = |
| S release | SHARED(n) | SHARED(n-1) or UNLOCKED | = |
| X acquire | UNLOCKED, MARKED | EXCLUSIVE | = |
| X release | EXCLUSIVE | UNLOCKED | +1 |
| Miss claim | EVICTED | EXCLUSIVE | = |
| Evict | EXCLUSIVE | EVICTED | +1 |
| Mark (clock) | UNLOCKED | MARKED | = |
| Optimistic validate | any non-EXCLUSIVE, non-EVICTED with equal version (`W`/`XW` ignored) | — | — |

The version bumps on eviction as well as on modification ([VMC] section 3.3, "Note that the version
counter is incremented … when it is evicted"). An optimistic read of a page that is evicted before
validation therefore fails. Memory orderings: acquire CAS uses `Acquire`, release CAS uses
`Release`. The optimistic protocol is in section 6.2.

### 3.2 Async parking lot

[VMC] section 3.3 parks *threads* on condition variables. We park *tasks*:

```rust,ignore
struct ParkingLot { buckets: Box<[CachePadded<Mutex<Bucket>>]> }   // 4×ncpu, power of 2
struct Bucket { waiters: SmallVec<[Waiter; 4]> }                   // keyed by &PageWord addr
struct Waiter { key: usize, mode: WaitMode, waker: Waker, id: u64, notified: bool }
```

- **Acquire slow path** (the `LatchFuture::poll` method):
  1. Spin briefly, with a few CAS retries.
  2. Lock the bucket for the word's address.
  3. CAS the `W` bit on. If the word became acquirable in the meantime, take the latch instead and
     return `Ready`.
  4. Otherwise push a `Waiter` (or update its waker), unlock the bucket, and return `Pending`.
- **Release:** do the state CAS first. If the old word had `W`, lock the bucket. Wake all S waiters
  for the key, or the first X waiter if it heads the queue. If no waiters for the key remain, clear
  `W` with a CAS while still holding the bucket lock, so no wakeup is lost. Woken tasks re-run the
  CAS. An X waiter blocks new S through `XW`, at the latest after a while, so readers cannot starve it.
- **Cancellation:** `Drop for LatchFuture` removes its waiter. If it had already been `notified` but
  never acquired, it passes the notification on to the next waiter, so the wakeup is not lost.
  `loom` checks this (7.2).
- **Runtime coupling:** only `core::task::Waker`. The same lot serves Tokio, Monoio and the C ABI's
  `block_on`.
- **Fairness: writer priority (D18, resolved Q3)**, as in InnoDB's `rw_lock_t`, but not from the
  first moment. At first an X waiter set `XW` together with `W`. Then it slept, and when the page
  was free, nobody could read it until that waiter had been woken and ran. The readers tried in
  vain meanwhile and went to sleep as well, so there were more and more sleepers: with 32 threads
  and popular rows, readers were kept out of the busiest leaf for 48 % of the time by a writer that
  didn't have it. Now an X waiter sets only `W` at first, and new readers may pass it. It sets `XW`
  - when it was woken in vain, because somebody was faster (then it also tries for up to 20 µs
    before it sleeps again), or
  - at the first release after it has waited for 0.5 ms (`PASSED_FOR`).

  So readers pass it for a limited time only. Other writers can always be faster, with both rules.
  The latches of the index trees use the same lot, but with `XW` from the start
  (`ParkingLot::writers_first`): every operation has such a latch shared, so a writer would always
  have to wait for the whole 0.5 ms.

  While `XW` is set, new S acquisitions park, and `try_get`/flusher try-S
  fail. Release wakes the head X waiter first, and the last X waiter to leave clears `XW` under the
  bucket lock. Existing S holders drain, so the X waiter proceeds. **Recursive S is forbidden.** A
  task that holds S on a page and asks for S on it again would park behind the X waiter, which
  waits for that same task: a deadlock. So `Mtr::get_s` first looks the page up in its memo and
  returns the existing slot (InnoDB's `mtr_memo_contains` idiom). Debug builds assert that no latch
  is re-acquired on a held page.

### 3.3 Miss path, I/O-fix and cancellation safety

```
requester task                     pool                       detached ReadIn task
--------------                     ----                       --------------------
get(id, S) ─► lookup: EVICTED/absent
              claim: CAS EVICTED→X   (HashPool: alloc frame, publish in hash as X)
              spawn ReadIn{Arc<pool>, id, frame} ───────────► fil.read_raw(id, frame)
              await latch(S) on word  (parks)                 buf_page_check(frame)
                                                              ok:  X release (v+1), wake
                                                              err: mark meta.io_error,
                                                                   evict (v+1), wake
◄── woken, CAS S ok → guard
    (or: io_error → Err(DbErr::Corruption) / retry once)
```

- **No double load.** The page is published, either in the hash or in the state word, in X state
  *before* the read starts. Any concurrent requester finds it and parks on the latch ([VMC] Listing
  1: "This serializes page misses and prevents the same page from being read multiple times").
- **The first poll.** `ReadIn` is polled once by the requester before it is spawned, within the
  runtime of the pool. So the read begins at once, and also a page in the cache of the system needs no
  task. The task owns the read from then on, and polls it again, because that first poll wakes nobody.
  - After it has begun the read, the poll always ends without a result, even if the read is over by
    then. So the task has a turn. Without that, a scan on a runtime with one thread went on at once and
    overtook the task that reads its rows ahead: in a test on busy processors, fewer than half of the
    leaves were read ahead, instead of 85 %.
  - Measured (`benches/scan_pages.rs`, `HashPool`, `O_DIRECT`, one NVMe disk, a pool of 64 MB with its
    limit of 256 pages for the read-ahead, medians of five rounds; the change is the median within the
    rounds, with the lowest and the highest):

| | | In the task | At once | Change |
|---|---|---:|---:|---:|
| Lookups alone | lookups/s | 23,559 | 24,805 | +5.3 % (-24.7 to +6.4) |
| | mean miss, µs | 240.0 | 224.0 | -6.1 % (-7.2 to +40.3) |
| Lookups beside a scan for whole rows | lookups/s | 9,821 | 10,306 | +4.6 % (+2.8 to +6.3) |
| | mean miss, µs | 311.8 | 296.4 | -4.8 % (-6.7 to -3.4) |
| The scan beside the lookups | MB/s | 64.5 | 64.5 | +1.2 % (-1.5 to +1.9) |
| The scan alone | MB/s | 66.9 | 67.3 | +0.6 % (-0.3 to +3.0) |

  - One of the five rounds of the lookups alone was slow, and we don't know why. An earlier measurement
    without the turn for the task, and with a limit of 64 pages, had +6.7 % alone and +4.7 % beside
    a scan.

- **Cancellation safety.** The requester's future does no I/O after that poll. If it is dropped (by
  `select!`, a timeout, or a dropped `JoinHandle`), the `ReadIn` task still completes, verifies the
  page and releases X. Nobody observes a half-read frame, and the X latch cannot leak. The waiter
  registration is removed by `Drop` (3.2).
- **Memory lifetime.** `ReadIn` holds an `Arc` to the pool internals and the X latch on the frame,
  and it writes into frame memory through `RawBuf`/`read_exact_at_raw`. Eviction requires an X CAS,
  so it can never select a frame with I/O in flight. Pool shutdown first waits for `in_flight == 0`
  (counter plus `Notify`). Frame memory is unmapped only when the last `Arc` drops.
- **If `ReadIn` itself is dropped** (runtime shutdown), the `Fil::read_raw` future from #177 blocks
  in `Drop` until the operation finishes, and the frame contents are then undefined. `ReadIn`'s own
  drop guard therefore sets the word to `EVICTED` (v+1) and, in `HashPool`, unpublishes the hash
  entry. The page never becomes resident with undefined bytes. This is the WIP's "cancelled read-in
  unpublishes" rule.
- **Errors.** I/O errors and `PageCorruption` never panic. `meta.io_error` is set, the page is
  evicted, and the woken requester gets `Err(DbErr::Corruption | DbErr::Io)`. Other waiters retry
  the miss once themselves and so get their own error.
- **Batch misses.** `prefetch(ids)` claims every absent page, issues one `ReadIn` per contiguous run
  (vectored once io_uring lands), and inserts the pages as *old* (`HashPool`) or `MARKED`
  (`VmPool`), the midpoint-insertion analogue (D10). A background task does it, because the caller
  may hold latches: if no frame is free, it evicts pages and writes dirty ones, as
  `buf_page_init_for_read` does in 1.0.6. Everybody else goes first (`start_reads`): it leaves
  `free_low_watermark` frames free, and gives up if nothing can be evicted at once, if somebody
  waits for a frame, or while more than half of the pool is being read.

### 3.4 Dirty tracking, flush list, WAL

Each resident page has metadata in a **descriptor table** `DescTable`, an array of `FrameMeta`.
`HashPool` has one descriptor per frame. `VmPool` has one per resident page (5.4).

```rust,ignore
struct FrameMeta {
    page_id: AtomicU64,           // (space<<32)|page_no; valid while resident
    oldest_modification: AtomicU64,   // 0 = clean
    newest_modification: AtomicU64,
    modify_clock: AtomicU64,
    flush_prev: u32, flush_next: u32, // intrusive, guarded by FlushList mutex
    io_error: AtomicBool, flags: AtomicU8,  // in_flush_list, being_written, ...
}
```

**`note_modification(guard, start, end)`** is called by `Mtr::commit` while it holds the log mutex,
following the commit protocol in `book/.../mtr-log.md`: `newest = end`, and if `oldest == 0`, then
`oldest = start` and the page is pushed to the head of the flush list. Commits append under the log
mutex in LSN order, so the list stays sorted by `oldest_modification` with no sorting. This is the
1.0.6 design; the MySQL 8 lock-free "recent closed" scheme is listed as a later optimization.

**Checkpoint:** `oldest_modification()` returns the tail of the flush list, under the flush-list
mutex.

**WAL rule:** before any page in a batch is written, the flusher calls
`wal.flush_up_to(max(newest_modification in batch))` once (trait `WalFlush`, taken from the WIP
branch). The rule is also asserted in debug builds: `newest <= wal.flushed_lsn()` for every page at
write time.

**Interim, before L3 redo exists.** `Mtr::commit` takes `(start, end)` from an `LsnSource`, an
in-memory monotonic counter that will be the log's LSN later, and `WalFlush` is `NoRedo`
(`flushed_lsn() == current`). Flush-list order, checkpoint queries and the WAL assertion are all
exercised for real, unlike the WIP's constant `LEGACY_UNLOGGED_LSN = 1`. Page LSNs on disk grow
monotonically. Crash safety is **not** claimed until L3 swaps in the real log. The swap is a change
of trait impl only.

### 3.5 Write path: stamping, doublewrite, batches

```
select ≤64 dirty pages (flush list tail / LRU tail / clock marked)
  │  for each: try S latch (never wait); skip if X-held
  ▼
WAL: wal.flush_up_to(max newest)                        (3.4)
  ▼
copy frame → staging slot i; record copied_newest = newest; set being_written
release the S latch                                     (D19: writers may proceed)
stamp staging copy: buf_flush_init_for_writing(copy, copied_newest, use_checksums)
  ▼
doublewrite on:  write staging → space 0 pages 64.. (block1) or 128.. (block2), or both,
                 fsync space 0 once
  ▼
write all staging pages to their homes (space, page_no) at the same time,
                 neighbours in a file with one write, via write_all_at_raw; wait until every write has ended
fsync touched data files   (before this dblwr block can be reused)
  ▼
for each page: clear being_written;
               if newest == copied_newest → oldest=0, remove from flush list
               else keep it dirty, with oldest=copied_newest
(eviction path: try X; skip if newest != copied_newest; release memory, EVICTED)
```

- **Stamping on a copy (D9).** In 1.0.6, `buf_flush_init_for_writing` mutates the frame under S
  while other S holders read it. In Rust that is a data race, and it is the source of the current
  `&mut`-from-`&self` UB. The doublewrite path copies every page into its write buffer anyway, so
  stamping the copy is free. With doublewrite off, the flusher uses a pool of staging buffers.
  Stamping writes BE `FIL_PAGE_LSN` at 16 and the low 32 bits at 16380, then the new checksum at 0,
  then the old checksum at 16376, in that order (ON_DISK.md section 2). The new checksums of up to 8
  uncompressed pages of a batch are computed at the same time (`buf_flush_init_for_writing_all`),
  because in a single page each byte has to wait for the one before. With AVX2, a page that is
  alone, as after a read, is folded in 256 pieces (`ut0fold.rs`). The in-memory frame's
  `FIL_PAGE_LSN` is written by `note_modification` under X, so readers see the current LSN.
- **S latch released right after the copy (D19, resolved Q4).** 1.0.6 holds S plus
  `io_fix = BUF_IO_WRITE` until the write completes. We only need S for the 16 KiB copy, so writers
  are blocked for about a microsecond instead of an I/O round trip. Correctness comes from three
  rules:
  1. **WAL.** The copy's LSN (`copied_newest`) is already covered by the WAL force.
  2. **At most one write per page in flight.** Pages with `being_written` set are not selected
     again, so an older image can never overwrite a newer one on disk.
  3. **Re-dirty detection.** If the page was modified during the write, `newest !=
     copied_newest` and the page stays on the flush list. Its `oldest_modification` becomes
     `copied_newest`, because the file has all changes up to there, and the next one began at that
     LSN or later. At first it kept its old value, which is valid too, but expensive (#901): a page
     that is changed all the time, like a segment's inode page while a table is filled, stayed the
     oldest one. It was in nearly every batch, and because its last change was always new, each of
     those batches had to flush the log first. Without that, a fill of 800,000 rows needs about
     2,500 instead of 3,500 flushes of the disk and 5% less CPU time. It isn't faster on the two
     disks that we tried, because the inserting thread waits for its commits just as long.

  **Why `copied_newest` is old enough.** Recovery needs the log from the first change on that is
  not in the file. Let `T` be the first mini-transaction that changed the page after the copy was
  taken, and `S` the start LSN of its log. The new oldest LSN has to be at most `S`.

  - `T` got its X latch after the copy, because the copy is made under an S latch and a changed
    page stays latched until its commit. A commit appends its log before it releases its latches.
    So `T` appended after every mini-transaction whose changes are in the copy. The log hands out
    LSNs in the order of the appends, so `S` is at least the end LSN of each of those.
    `copied_newest` is the largest of these end LSNs, thus `copied_newest <= S`.
  - A mini-transaction that latched the page X before the copy and commits later can't exist: the
    flusher only tries to get S, and leaves out a page that is latched X.
  - If the page is changed several times during the write, `T` is the first of these changes. The
    later ones start after it. It doesn't matter when the write ends: `newest` at that time would
    be wrong, because it is the end of the last change.
  - If a write or an fsync fails, `complete` isn't called for any page of the batch. All keep their
    old oldest LSN, also those that were written.
  - The same is true for a page that is torn or only in the doublewrite buffer when the power
    fails. The oldest LSN goes up only after the fsync of the data file, and until then every
    checkpoint is at or before the old one. Recovery restores the copy and repeats the log from
    there.
  - If the page is dropped during the write, its descriptor can't hold another page when `complete`
    runs. `drop_space` looks at `being_written` under X and waits until it is cleared, which is
    the last thing that `complete` does, and evictions skip such pages. The LSN would be safe even
    without that: the first change of the other page is appended after the discard and so after
    the copy, thus `complete` could only lower its oldest LSN. But it would also clear
    `being_written` of the other page, so the wait is needed.

  **Why no checkpoint passes a page that moves.** The flush list is a set that is sorted by the
  oldest LSN, so a page that comes back is at its right place, also between others. It is taken out
  and put in again under one lock of the list. A checkpoint reads the first entry under the same
  lock, and finds the page either at the old or at the new place, and both are at most `S`. The
  page is never clean in between: its `oldest_modification` goes from one LSN to the other without
  a 0, so it can't be evicted either. A checkpoint also holds the mutex of the log while it reads
  the list, and a commit notes its pages under that mutex, so a change is on the list before
  a checkpoint can be made behind it.

  Shuttle checks both with a planted mistake each (`a_page_is_changed_while_it_is_written`), and
  `a_checkpoint_after_changes_during_a_page_write` lets the power fail during such a write and
  after the checkpoint that follows it.

  The format is unaffected. Pool-structure locks are never held across I/O.
- **Doublewrite (D9).** The area is fixed: `TRX_SYS_DOUBLEWRITE_BLOCK1 = 64`, `BLOCK2 = 128`, 64
  pages each, so pages 64..191 of space 0. The header sits at offset 16184 of page 5 with magic
  536853855 (ON_DISK.md section 7). Batches have up to 64 pages, which fill one block. That is both
  the [VMC] section 3.4 eviction batch size and `FSP_EXTENT_SIZE`. The `DoubleWrite` component has
  an async mutex for each block, so at most two batches are in flight. The mutex is held until the
  pages of the batch are durable at their own places, which is the one deliberate lock-across-I/O.
  It is an async mutex, so it only queues other batches and never blocks a worker thread. At
  startup, `DoubleWrite::restore` runs before redo recovery, and reads both blocks.
- **A batch in both blocks.** At first every batch had one block, so that an eviction can write
  while the background flusher does. 1.0.6 has a single buffer of 128 pages: it writes both blocks,
  then one fsync, and everybody else waits for the end. A batch that the log asks for (`preflush`)
  now does the same if both blocks are free, because then twice as many pages cost the same fsyncs.
  That holds for the one in the background and for the one that callers wait for. If only the
  second had 128 pages, every batch in the background would take the time of a full one for half
  the pages, and on a disk with a slow fsync the log would get room more slowly. On a simulated
  disk, where each fsync is a wait of 75 ms and the real one isn't called, 32 threads with a full
  log of 8 MB did 262 to 271 operations per second with 64 pages, 291 to 385 with 128 only in the
  batches that callers wait for, and 463 to 482 with 128 in both. (Three rounds in turn, just before
  the change.) On a real NVMe disk, with an fsync of 2.7 ms and one for each commit, the same full
  log gave 4,114 to 4,225 operations per second with 64 pages and 5,820 to 6,252 with 128 in both.
  The longest operation took 0.19 to 0.32 s before and 0.09 to 0.13 s after. With a log of 128 MB,
  8 and 32 threads were as fast as before. (Three rounds of 24 s in turn, pool of 256 MB.)
  With a log of 1 GB, both versions write the same number of pages up to the same LSN. All other
  batches still have at most 64 pages and one block: evictions, the background flusher, and single
  pages.

  - The batch for the log takes the first free block, as any other. It only tries to get the second
    one. If that is busy, it writes its pages in two rounds through the block that it has, as two
    batches did before. So nobody waits for a block while they have one, and there is no deadlock.
  - While it has both, an eviction or a single page waits until its pages are durable, which are as
    many fsyncs as for a batch of 64 pages. Whoever waits gets the next free block: the mutexes are
    fair, so another batch for the log can't take both again before them.
  - A page is torn at home only after all copies in both blocks are synced. If the power fails
    before, the copies can be torn, in both blocks, but then no page of the batch is written at its
    own place yet.
  - After a failed write, each block keeps the torn pages whose copies it has. If they were kept
    with the other one, a batch could replace the only good copies.
- **The home writes of a batch run at the same time,** so a disk with a deep queue has up to 128
  of them to do. They are futures that the one task of the batch polls, not tasks of their own, so a
  simulated run with a fixed seed stays reproducible. They write straight from the staging buffer,
  without a copy per page. If a write fails, the batch still waits for all others. Then it fsyncs
  what was written, and only then does it give back its doublewrite block. Several pages can be
  torn at once. The block keeps the copies of all of them until every one has been written again
  and is durable, and before that no batch writes anything (`DblwrSlot::keep`). If the runtime
  ends in the middle, nobody learns which pages are whole. That counts as a failed write, and
  nothing is written any more until the next start.
- **Neighbours are written together (#901).** The pages of a batch are copied in the order of their
  places, so pages that follow each other in a file also do so in the staging buffer. They go to the
  file with one write, of up to 128 pages (2 MiB). While a table is filled, nearly all pages of a
  batch are neighbours, and before this change each of them had a write of its own. With random
  changes there are few neighbours, and then only the sorting is added. Compressed pages, and spaces
  with several files, still have one write per page. A write of several pages can leave any of them
  torn, also one in the middle. So if it fails, the block keeps the copies of all its pages.
- **Sequencing doublewrite creation.** Creating the area (`trx_sys_create_doublewrite_buf`)
  allocates two extents through an fseg, which needs fsp (L4). So P4 ships write and `restore` only.
  Doublewrite is used when the trx-sys header magic is present, which is true for data dirs created
  by 1.0.6. Otherwise the pool runs with doublewrite off, exactly like 1.0.6 before the area exists.
  Creation lands with L4.
- **The flusher never waits on a page latch.** Every latch it takes is a *try*. Waiting would
  deadlock: user tasks hold latches while they await `ensure_free`, which waits for the flusher.
- **No page-at-a-time synchronous flushing** from user tasks. A task that needs a free frame awaits
  `ensure_free`, which runs or joins a batch.

### 3.6 Background flusher

One task per pool, started through a minimal runtime shim:

```rust,ignore
pub trait Spawner: Send + Sync { fn spawn(&self, f: BoxFuture<'static, ()>); }
pub trait Sleeper: Send + Sync { fn sleep(&self, d: Duration) -> BoxFuture<'static, ()>; }
```

The shim is implemented for Tokio now and Monoio later. It is the pool's only coupling to a runtime.

The flusher loop runs every second or when notified: (1) keep `free ≥ low_watermark` (1% of the
pool, at least 2×64) by evicting batches; (2) flush from the flush-list tail while dirty% >
`max_dirty_pages_pct` (default 90, API.md); (3) at shutdown, `flush_all()` for
`IB_SHUTDOWN_NORMAL`, nothing for `NO_BUFPOOL_FLUSH`.

Each round writes at most one batch for (2). If it has written something, the next round follows
without a sleep, until there are few enough dirty pages (#901). 1.0.6 does the same (`skip_sleep`
in `srv_master_thread`). With the sleep, one batch per second was far too little while a table was
filled: the free frames were used up, and the inserting task wrote the batches itself and waited for
them. The check for a shutdown comes before every round. A round that writes nothing, because the
pages are latched or a write fails, is followed by the sleep. As in 1.0.6, `io_capacity` doesn't
limit how fast the batches follow each other. But there is never more than one of them at a time.
With vmcache, YCSB A writes about 13 % more pages because of it (8.0 % more than before instead of
4.2 % fewer, both with the change of #924 below, medians of 4 runs), and that is accepted, because the
engine ignored its own limit before and 1.0.6 keeps to it in the same way.

The log asks for its oldest pages itself (`preflush`). Past the asynchronous limit of the age, the
caller starts one batch in the background and goes on. There is at most one for each pool. It has
up to 128 pages (see 3.5), and it is always filled with the next-oldest ones: the pages get too old
one after the other, so each caller would write a single one otherwise, with an fsync of the
doublewrite buffer and of the table for it (#774). If the batch fails, its pages stay dirty and the
next caller starts another one. A caller gets an error only once no data file can be written any
more.

Past the synchronous limit, callers wait for that batch. If the log still has no room, one of them
writes a batch, and the others wait for its end and get its error, too. This batch is also filled
with the next-oldest pages. As 1.0.6 does, the log asks for the pages that are less than twice as
far beyond the limit as the oldest. With many writers and a small log, all of them wait there, and
after a batch each writes one row before the limit is reached again. So the log always asked for
about the same short piece, whether 3 or 45 pages were in it. 1.0.6 writes the neighbours of each
page as well, which fills its batches. After each batch, everybody looks again whether there is
room now, but not before the whole batch is finished: one fsync of a file covers its needed and its
younger pages. A younger page whose log isn't safe yet stays out, because the batch would have to
flush the log for it.

**Changed pages that nobody uses (#924).** An eviction writes changed pages only if it doesn't find
enough clean ones. It nearly always does, so changed pages that nobody used any more stayed in the
pool, and clean pages in use went instead. A table that fitted in the pool could be read from the disk
in every scan. Now an eviction that has found enough looks at the changed pages that it has passed, at
most 64 (`write_passed`):

- The first time, it notes in the page's metadata how many pages the pool has evicted so far
  (`FrameMeta::passed_at`).
- If half as many pages as the pool has frames were evicted since then, the page is written in the
  background, and a later eviction takes it. Nobody waits for that.
- The note is cleared when the page is changed, when the list moves it because it was used, and when
  the clock's hand finds it used. A hit that moves nothing writes nothing, so a page in the old part of
  the list can be written although somebody reads it. That costs one write. A young page that the hand
  skips because of a scan of whole rows (#915) isn't passed.

There is at most one such batch for each pool, and it is a task as every other batch: a shutdown waits for
it, and so does a shrink that needs its frames. If it fails, its pages stay changed and are tried again, until no data file can be
written any more.

With vmcache, a pool of 450 frames full of other pages, and a table of 403 leaves, 8 scans read these
pages again after the first one (24 runs each, `scan_pages = counted`):

| | second scan, median | scans 3 to 8, median | largest |
|---|---:|---:|---:|
| before | 402 | 2,412 | 2,412 |
| now | 400 | 39 | 162 |

So the second scan gains nothing, because the old pages go only after half the pool was evicted. After
the third one, the table is there. With `own` it is the same: in 16 runs, scans 2 to 8 together read
354 to 659 pages again, and up to 2,814 before.

The simple form, which writes all changed pages that an eviction passes, was rejected. Many of them are
only between two changes, and on the list an eviction often passes just a few, each time with a
doublewrite and syncs of its own. These are the pages written, batches and pages read of YCSB A, compared
with the engine before (200,000 rows, 400,000 operations, 8 threads, a pool of 64 MB, the files in
memory, medians of 3 to 5 runs):

| Which pages are written | LRU: written | batches | vmcache: written | batches | read |
|---|---:|---:|---:|---:|---:|
| all that are passed | +10 to +22 % | 6 to 7 x | +15 to +19 % | 1.2 x | -4 % |
| only 8 or more at once | +32 % | 4.0 x | +14 % | 1.2 x | -4 % |
| only 16 or more at once | +7 % | 2.4 x | +15 % | 1.2 x | -4 % |
| only 32 or more at once | +2 % | 1.4 x | +14 % | 1.2 x | -4 % |
| passed before, 1/8 of the pool evicted since | +2 % | 1.0 x | +13 % | 1.7 x | -5 % |
| **passed before, 1/2 of the pool evicted since** | -1 to +1 % | 1.0 x | -2 to -1 % | 4.5 to 4.7 x | -7 % |
| the same, only 16 or more at once | 0 % | 1.1 x | 0 % | 2.5 x | -6 % |

With the list, the pages written differ by up to a half from run to run in the first three rows, and by
less than 10 % in the last three. The pages read with the list are the same everywhere, within 1 %.

With vmcache, the chosen form has more and smaller batches. This is what they cost on a real disk
(one NVMe disk, `O_DIRECT`, a sync at every commit, YCSB A for 14 s with 8 threads, 200,000 rows and a
pool of 16 MB). The numbers for each 1,000 operations are medians of 4 runs:

| vmcache | operations/s in the fast runs | pages written | batches | pages read |
|---|---:|---:|---:|---:|
| before | 6,299, 6,314, 6,335 | 183 | 2.9 | 350 |
| **chosen** | 6,158, 6,204, 6,223 | 163 | 10.8 | 328 |
| the same, only 16 or more at once | 6,250, 6,255, 6,260 | 165 | 7.5 | 330 |

So 3.8 times as many batches cost less than 2 % of the throughput, and 11 % fewer pages are written. The
99th percentile is the same, 1.0 ms for a read and about 4 ms for an update. A minimum of 16 pages would
get back about half of the 2 %, and isn't worth a rule of its own.

One of the four runs of each row was much slower (3,045 to 3,645 operations/s) and is left out of the
speeds. Such runs came with every version and both pools. The 99th percentile of an update was over 70 ms
in them, with nearly the same pages for each operation. We didn't look for the reason. With
the hash pool, it hit all four runs before the change and one after it, so their speeds can't be
compared. The pages (170 and 172 written) and the batches (3.6 and 3.6) are the same. 12,000 random
inserts ran at 900 to 5,700 a second with either version. They show no difference in pages or batches,
and don't tell anything about the speed.

1.0.6 does this with `buf_flush_free_margin`: after each read, it writes changed pages from the end of the
list if too few of the last 517 can be replaced.

### 3.7 Replacement policy

Chosen per implementation (D10):

| | `HashPool` | `VmPool` |
|---|---|---|
| Policy | 1.0.6 midpoint LRU (`buf0lru.c`): young/old sublists from 512 blocks on, `lru_old_blocks_pct` (default 37), `lru_block_access_recency`, "too old" make-young check | Clock with marking, all in the state word ([VMC] section 3.4), plus an "old" flag per resident page |
| Hit cost | none unless "too old" → LRU mutex | a `MARKED` page is cleared by its next access CAS; an old page's flag is checked |
| Scan resistance | reads insert at the midpoint | reads enter "old"; an old page gets no second chance from the clock until made young |
| Iteration | LRU list from tail | descriptor table (dense) |

Midpoint LRU needs list links per frame, which fit `HashPool`. In `VmPool` they would add a list
mutex to every "too old" hit, which is the cost vmcache avoids. These are the defaults: a policy is
an `Evictor` and works in either pool (10.2).

**`HashPool` (exact port).** `Lru` keeps 1.0.6's single list with the `LRU_old` pointer and the
per-block `old` flag. Below `BUF_LRU_OLD_MIN_LEN` (512) blocks there is no old sublist and every
block enters at the head; at 512 `buf_LRU_old_init` makes the tail `old_ratio/1024` of the list
old, and `buf_LRU_old_adjust_len` keeps it within `BUF_LRU_OLD_TOLERANCE` (20) of that length,
leaving at least `BUF_LRU_NON_OLD_MIN_LEN` (5) young blocks. Pages read from disk (misses and
read-ahead) are added after `LRU_old`; created pages and pages made young are added at the head
and record the pool's freed-page clock. A hit runs `buf_page_set_accessed_make_young`: if no
page has been evicted yet nothing moves; with `lru_block_access_recency = t > 0` an old page is
made young only when accessed `t` ms or more after its first access (otherwise
`pages_not_made_young` counts it); with `t = 0` (and for young pages) a page moves to the head
when more than `n * (1024 - old_ratio) / 4096` evictions happened since it was last put there
(a page read at the midpoint has clock 0, so with `t = 0` a first access after warm-up makes it
young, as in 1.0.6). Otherwise the first access records `access_time`. `lru_old_blocks_pct`
maps to the ratio with `buf_LRU_old_ratio_update` (clamped to 51..1024 of 1024; `ib_cfg_get`
reports the rounded-back percentage) and resizes the old sublist at once
(`BufPool::set_lru_old_blocks_pct`).

**`VmPool` (analogue).** A clock has no list to split, so the old sublist becomes a flag
(`F_OLD`) and a counter. Once 512 pages are resident, a page read from disk enters old while old
pages are under `old_ratio/1024` of the resident pages (1.0.6 would instead turn the head of the
old sublist young; here the new page enters young). Accesses follow the same make-young rule as
`HashPool` (with the clock's eviction count as the freed-page clock), clearing `F_OLD`. The
clock hand treats an `UNLOCKED` old page as a candidate at once (it marks and collects it),
where a young page only gets marked: old pages are evicted before pages that were used again,
which is the property the midpoint gives. Not ported for `VmPool`: the exact sublist length and
order (the hand's order replaces LRU order).

### 3.7a Read-ahead

Linear read-ahead as 1.0.6 `buf_read_ahead_linear` (`src/buf/pool/rea.rs`), in both pools: on
the first access to a page (its `access_time` was 0) that is the first or last page of an
aligned area of `BUF_READ_AHEAD_AREA = min(64, 2^ceil(log2(frames / 32)))` pages, if at most
`64 - srv_read_ahead_threshold` (8) pages of the area were not accessed or accessed out of order
(descending from the area's first page, ascending to its last), and the page's FIL
predecessor/successor continues the order, the area holding that successor (predecessor) is
prefetched (entering the LRU at the midpoint, `F_OLD` in `VmPool`). No read-ahead past the end
of the space, of insert buffer bitmap pages or the trx sys header, or while more than half the
pool's frames are being read. 1.0.6 has no random read-ahead (removed from the plugin before
1.0.6) and no `ib_cfg` knob for read-ahead; with the extension `read_ahead`
(`BufPoolConfig::read_ahead`), `off` switches it off, and `linear` and `tree` contain it.
Differences: the reads are background tasks (1.0.6 uses simulated AIO), so the
`srv_startup_is_before_trx_rollback_phase` and `ibuf_inside` deadlock guards are not needed.

**`read_ahead = tree`** (the default, not in 1.0.6) is for scans, because the linear way needs the
leaves of an index to lie in the file in the order of their keys. `src/row/row0rea.rs`
decides when and how much, and `src/btr/btr0rea.rs` finds the leaves.

- A cursor that moves to a third leaf in one direction is a scan. If that leaf isn't in the pool, a
  task searches for the last key in the level above the leaves, and collects the page numbers of
  the leaves that follow. It holds S latches on that level only, and none while it reads leaves.
- The scan never uses the list, and doesn't wait for the task. So the list may be out of date, or
  wrong after a drop, and an error of the task is only logged. The task checks the id of the index
  in each page that it goes through. If the scan reaches a leaf that is being read, it waits for
  that read like everybody else.
- The first task reads 8 leaves. When the scan has passed half of a window, the next task begins
  where the last one ended, but never behind the scan. Its window is twice as large, up to 1/16 of
  the pool and at most 256 leaves. A scan has one task at a time. If a task finds all its leaves in
  the pool, the scan waits until it misses a leaf, and begins with 8 again.
- A task can stop early, because it finds no room or fails. The next one comes as soon as the scan
  has passed what was read, but at the earliest four leaves after the last one, so that a full pool
  doesn't cost a task for each leaf.
- The task calls `BufferPool::read_ahead`, which makes room under the rules of `start_reads` (3.3).
  One more limit is for all scans together: pages that were read ahead and not used yet don't
  evict others once they are a quarter of the pool. It protects the pool from linear read-ahead in
  the same way, so it is in force there, too. 1.0.6 has no such limit.
- The creation of an index reads the table with it, too (`build_index`). Purge and lookups from
  secondary indexes don't read ahead in this way.
- The linear way stays on beside it, for every access to a page. At first `tree` replaced it. But
  then those who go through the leaves in order without a scan had no read-ahead at all. In MB/s
  from the disk, with a table of 200 MB and a pool of 100 MB (medians of three rounds):

| | `off` | `linear` | `tree` alone | `tree` with `linear` |
|---|---:|---:|---:|---:|
| Searches by rising key | 68 | 159 | 68 | 156 |
| Whole rows by an index in the order of the table | 61 | 126 | 57 | 129 |
| Whole rows by an index with regular jumps | 31 | 32 | 29 | 28 |
| Scan forwards, leaves in order | 99 | 439 | 598 | 607 |
| Scan forwards, leaves in random order | 45 | 44 | 507 | 484 |
| Scan backwards, leaves in order | 63 | 266 | 453 | 456 |

  "Regular jumps" means that the next entry of the index is always 18,233, 113,189 or 131,422 rows
  away in the table. Such a scan comes back to the same leaves much sooner than one in random order.

  A rule that keeps the linear way out of scans isn't needed: when a scan comes to the edge of an
  area, its tasks have asked for nearly all pages of the next one. Linear asks for up to an area
  behind the end of a scan. A pool of 20 MB gave the same picture; there a scan forwards got 565
  instead of 595, which is hardly more than the runs differ.
- A scan of a secondary index that returns whole rows reads no leaves of that index ahead. It
  needs one search in the table for each entry, so hundreds for each leaf of the index, and these
  push out what was read ahead: 438 of 575 leaves in the measurement with regular jumps (#884). At
  best it would save one read in fifty there.
- Instead, `RowsAhead` reads the leaves of the table ahead for these searches. A task gets a copy of
  the leaf of the index that the scan is on. For each of the next entries without a delete mark, it
  searches in the table down to the level above the leaves, and collects the page numbers. It holds
  one page at a time, and none while it waits for a read.
  - The first task comes after four lookups in leaves of the table that nobody had used before the
    scan began. The scan sees that by the time of the first access, which it reads while it holds
    the leaf. So a scan of a table that is in use in the pool has no task.
  - The first one is for 8 entries, and each one after it for up to twice as many, up to the limit
    for scans. A scan has one task at a time. The next one begins when half of the entries are used.
    At the end of the leaf, a task reads the next leaf of the index and goes on there. So the scan
    finds that one in the pool, too, and doesn't wait at the border.
  - If the leaves for 64 entries in a row are all in the pool, the scan goes on without tasks. It
    waits for eight misses then, and for twice as many each time, up to 64. When a task has found
    something to read, it is four again. One small batch without a read says little: with
    regular jumps, a pool of half the table has the leaves for most entries.
  - A new search or another direction begins from the start, and if the cursor is closed, a task that
    is searching stops. A search with `Exact` or `ExactPrefix` starts no task itself.
  - In MB/s, with a table of 200 MB (medians of three rounds on a quiet machine). Step 1 is `tree`
    without `RowsAhead`, but also without read-ahead of the index's leaves:

| | `off` | `linear` | step 1 | `tree` |
|---|---:|---:|---:|---:|
| Index with regular jumps, pool of 100 MB | 31.4 | 31.5 | 31.0 | 85.1 |
| Index with regular jumps, pool of 20 MB | 20.9 | 21.0 | 20.9 | 57.4 |
| Index in the order of the table, pool of 100 MB | 61.1 | 129.9 | 126.7 | 129.6 |
| Regular jumps, entries of 700 bytes, pool of 100 MB | 18.7 | 18.7 | 18.8 | 25.3 |
| Index in random order, pool of 100 MB | 11.7 | not measured | not measured | 64.1 |
| Index in random order, pool of 20 MB | 8.2 | not measured | not measured | 48.6 |
| Table in the pool | 135.2 | not measured | not measured | 131.4 |

  The last three rows are from a later round, with the rule for whole rows in 3.7b. Without that rule
  `tree` had 61.0, 46.7 and 133.0 MB/s. The random order was measured in three rounds, but `off` in two,
  and the table in the pool in ten.
  With the table in the pool, `tree` costs 2.8 % (median of ten pairs of runs). `callgrind` counts about 14,300
  instructions for a row, and 90 of them are for `RowsAhead`, most of them to read the time of the first access.

  A limit of 64 rows for a task was tried and not kept. The limit for scans is 256 in this pool of 64 MB. In
  random order each row has a leaf of its own, so a task can begin 256 reads at once, and others wait longer for
  theirs. The index has random order, and the lookups are those of the measurements in 3.7b (`HashPool`,
  `O_DIRECT`, one NVMe disk, medians of five rounds in which the two limits took turns):

| Scans | | 256 | 64 | Change |
|---|---|---:|---:|---:|
| 1, alone | MB/s | 64.5 | 57.3 | -11 % |
| 8, alone | MB/s | 110.6 | 112.0 | +1 % |
| 32, alone | MB/s | 84.3 | 87.6 | +3 % |
| 1, beside lookups | MB/s | 63.3 | 54.0 | -15 % |
| | lookups/s | 8,394 | 10,181 | +21 % |
| 8, beside lookups | MB/s | 104.5 | 106.1 | +1 % |
| | lookups/s | 3,395 | 3,455 | +1 % |

  One scan needs the many reads to keep the disk busy, and loses 11 to 15 % without them. The lookups gain only
  beside a single scan. Beside eight, where they are slowest, they gain nothing, probably because the
  scans together still begin as many reads.

`read_ahead_pages` counts the pages that were read ahead in either way, and `read_ahead_evicted`
those of them that were evicted before anybody used them.

### 3.7b Pages of a scan (`scan_pages`)

This is not in 1.0.6 (#888). The setting `scan_pages` (`BufPoolConfig::scan_pages`) is for the whole
pool and needs `read_ahead = tree`. The code and all constants are in `src/buf/pool/scan.rs`. It has
three values:

- `off`: as without all this.
- `own`, the default: a scan has a budget, and every page that it gives back leaves the pool.
- `counted`: the same, but the pool counts how often pages are used, and a page that is used more
  often than others stays.

**The problem.** The midpoint (3.7) protects the young pages from a scan, but the scan still takes
the old part of the pool from everybody else, although it never comes back to a leaf that it has
passed.

**The idea.** A scan that reads from the disk has a budget of some pages. Once the budget is used
up, the scan gives back its own oldest page for each new one, and the evictor isn't asked. "Own"
says no more than that: the page is in the page table and on the evictor's list, everybody can use
it, and nothing is different for latches, checksums and the log. While the budget isn't used up,
the scan gets its frames like everybody else.

**Who has a budget.** A cursor that `ScanAhead` has recognised as a scan, and `build_index`. The
budget is only for the leaves that the scan itself goes through in order, of the table or of an
index, because it never comes back to those.

- Pages of the table that a scan of a secondary index looks up for whole rows stay common, and so
  do those that are read ahead for the lookups. Such a scan comes back to the same page of the
  table for many rows, so its oldest page is often one that it is about to need. The leaves of the
  index in such a scan can go without a budget, because there are few of them. There is another rule for
  these scans (see "Whole rows by an index").
- Purge has none. It follows the undo log and searches for each row.
- Short scans and searches have none.

A scan asks for a budget when it asks for read-ahead. It gets none

- while the pool has more free frames than the flusher keeps free plus one round of eviction,
  because then the scan takes nothing from anybody,
- if the leaves of the index fit in the pool, whose current size counts,
- if so many scans have one that 16 pages for each would be more than a quarter of the pool, or 256
  scans have one.

Then it works as without the setting, and asks again with its next request.

A table that fits must not have a budget, because it would be worse off. Today it is in the pool
after one scan. With a budget and the counts, a table of 400 leaves in a pool of 800 pages that was
full of other pages needed four to seven scans until no page was read any more. A simulation of
larger pools showed the same: 20 scans of a table of half the pool read 8 to 13 times as much. The
price of this limit is that a table which is a little smaller than the pool pushes the others out,
as today.

The first task of the read-ahead reads the number of leaves from the inode of their segment
(`btr_n_leaves`), once it has started its reads, so a scan can have its budget from the second
request on. The size of the file wouldn't do: it was twice that of the index in a test, because the
file had free extents. The task releases the root before it latches the page of the inode.

**The size.** The scans that have a budget share an eighth of the pool in equal parts. But none has
more than twice the largest window of the read-ahead, so at most 512 pages, and none has less than 16
pages, even if all together then have more than the eighth. The limit is computed anew each time a
scan needs room, from the number of scans and the size of the pool. So a scan gives back some pages
when others come, and has more again when they have ended. Its read-ahead reads at most half of the
limit at once.

At first an eighth was enough for one scan with the largest budget in pools up to 64 MB, and the
others had none. A simulation showed that this doesn't work: beside four scans, searches found 69 %
of their pages in the pool, and 87 % when all scans had a part. A single scan without a budget pushes
the others' pages out.

Once there are more scans than budgets, that happens again. With 16 pages it is after 64 scans in a
pool of 64 MB. A smaller limit would carry more scans, but 8 pages would leave a window of 4 leaves,
less than the first request of a scan. With 32 pages, 64 scans were nearly as bad as without budgets.

**Data.** `ScanPages` is the budget: a queue of the own pages, the oldest first. The pages have the
flag `F_OWN`, and an array beside the descriptors has the number of the owner for each of them. No
number is used twice. An entry of the queue counts only if the flag, the number and the page id are
right. So nobody has to look for the scan when a page is evicted, its tablespace is dropped, or
the pool shrinks: the entry is just wrong from then on.

**Giving back** is in one place for all pools and evictors (`give_back`). The scan does it before it
reads ahead (`start_reads`), for all pages of a request at once, and after it had to read a leaf
itself. It goes through the queue from the oldest page.

- A page that somebody holds or waits for is skipped and stays in the queue, and so does the leaf
  that the scan is on. A page that was read ahead and not used yet is skipped, too, because
  the scan will need it. If nothing is left, the read-ahead stops early. Only if the scan had to read
  a leaf itself and has too many pages, such a page goes when there is no other.
- A changed page leaves the budget and becomes common, so a scan never writes.
- With `counted`, a page that is used more than the one that the evictor would take next leaves the
  budget, too. It stays where it is on the evictor's list, and that is in the old part.
- The others are evicted with `PoolBackend::evict`, which looks at latches, pins and changes again
  under the latch. Until then the frame can have got another page, and then that one goes, as if the
  evictor had chosen it.

**The counts** (only with `counted`). To compare two pages, the pool estimates how often each page
was used lately, also while it isn't in the pool. It is a count-min sketch with four counters of 4
bits for each page, all in one cache line. There are 8 counters for each frame, which is **4 bytes
for each 16 KB**, and with the array of the owners 12 bytes. `own` needs only the array, and `off`
nothing. After 10 counts for each frame, all are halved. The counters are changed with relaxed
atomics, and a count that is lost because two tasks change the same word doesn't matter. A page is
counted

- once for each visit of a scan with a budget, when the scan leaves it, also if the scan had to read
  it,
- once if somebody else has to read it,
- once while it belongs to a scan if somebody else uses it, however often,
- when it is made young (`MidpointLru`), or when the hand of the clock finds that it was used since
  the last turn (`Clock`).

The last rule is there because a page that is always in the pool is never missed, so without it a busy
page would have a low count. In a simulation it gained little, 0.4 to 0.7 points in the hit rate of
searches beside a large scan. It costs nothing on a normal hit,
because it counts only when the evictor changes something anyway. How often that is depends on the
settings: the front quarter of the young pages isn't moved, so a busy page in a pool that evicts
little is counted rarely.

**The comparison.** `Evictor::next_victims` says which pages would go next. It is asked once for a
whole batch and changes nothing: it doesn't move the hand of the clock, and it looks at 1024 pages
at most. The page of the scan stays only if its count is higher. **In a tie it goes**, and so it does
if no page to compare with was found.

**The cost of a hit.** `Pool::touch` tests `F_OWN` in the flags that `try_latch` has just read. Only
if it is set, it looks whether the owner itself is on the page: each scan writes down the leaf that
it is on, and the one before, which it latches again when it goes backwards. If it is somebody else,
one bit in the array of the owners is set, once while the page belongs to the scan. An own page isn't
moved on the evictor's list.

**Common pages that a scan meets** aren't made young by it. Otherwise the pages of the last scan,
which should go next, would become young when the next scan of the same table comes by. This is
looked at only when a page is about to be made young.

**The end.** A scan gives its budget back when it comes to the end of the index, turns round, makes
a new search, is reset, or is dropped, also by a panic. The end of its transaction, also a rollback
after a deadlock, takes the budget from it, because in C a cursor can stay open after that. A cursor
that pauses in a running transaction keeps its budget. `Drop` of `ScanPages` gives it back, once a
task that still reads ahead for the scan has ended. The pages that are left become common and go to
the end of the evictor's list (`Evictor::make_last`), except those that others have used.

**Linear read-ahead** (3.7a) doesn't begin at a page that a scan with a budget is on, because its
pages would be common.

**Whole rows by an index** (#915). A scan of a secondary index that looks up its rows in the table
comes back to each leaf of the table for many rows. With read-ahead (3.7a) it does so quickly enough
to make all these leaves young, and they push out the pages of the others. So if the table has more
leaves than the pool has frames, and `scan_pages` isn't `off`, such a lookup doesn't make a leaf
young:

- The lookup asks for its pages with `GetMode::ForRows`. The inner pages of the table are used as
  always.
- With `MidpointLru`, an old leaf moves to the head of the old part (`Evictor::to_middle`), so it stays
  as long as one that has just been read. A young one stays where it is. A move needs the mutex of the
  list, so a leaf that was read or moved a short time ago isn't moved either: only once as many pages as half
  of the old part have been evicted since then. `lru_clock` holds that time with a mark, because it has to count as
  0 when others use the page. In a pool of 64 MB, 18 of 1,000 lookups move a leaf with one scan, and about
  230 with 16 scans. Without this condition it was 620 and 900.
- `Clock` has no list, so the leaf gets `F_OLD` when it is used for the first time. That alone isn't
  enough: the hand goes round quickly beside such a scan, and it finds most pages of the others
  unused since its last turn. So as long as such scans are running and there are enough old pages,
  the hand takes young pages only if a whole turn has found too few old ones.
- If nobody else uses the pool, the scan can have all of it. The pool counts how often others make a
  page young or use one for the first time, and the clock also counts the young pages that the hand
  finds in use. After evictions of a quarter of the pool, it looks whether there was at least one
  such use for 64 evictions. If not, the lookups of the scan are like all others until the next
  look. The period has to be longer than the front quarter of the young part, because uses there
  aren't noticed.
- `RowsAhead` knows the number of leaves of the table from its first task, so the rule begins with
  the second one.

In a simulation with 4,096 pages (`cargo bench --bench eviction -- rows`), a scan looks up 30 rows
for each search of the others. It reads ahead, and the index has a random order. This is the share
of the searches that find their page in the pool, in %, and in parentheses what the scan reads, in %
of what it reads without a rule:

| Table, times the pool | like searches | only the second use makes young | to the middle | budget of 1/8 |
|---|---:|---:|---:|---:|
| 1.1 | 11.9 (100) | 15.5 (118) | **73.9** (371) | 84.4 (478) |
| 2 | 7.5 (100) | 16.7 (109) | **75.9** (152) | 85.2 (172) |
| 4 | 6.0 (100) | 25.0 (105) | **75.3** (118) | 84.6 (125) |
| 10 | 5.3 (100) | 39.6 (103) | **77.2** (106) | 85.3 (109) |

With the test whether others use the pool, "to the middle" has the same numbers here. Alone, the
scan reads as much as without a rule then (up to 5 % more), and without that test 5.5 times as much
for a table of 1.1 times the pool. Tables that fit don't change. The real pools, without read-ahead,
agree: with a table of twice the pool, 73 to 74 % of the searches find their page with `MidpointLru`
instead of 8 %, and 79 % with `Clock` instead of 9 %.

A budget for the leaves of the table protects the others a little better, but the scan has to read
more. With an index with regular jumps it read 7 times as much for a table of twice the pool, where
the rule costs nothing.

These limits are known:

- A scan of a table that is only a little larger than the pool loses the most, because it could have
  kept nearly all of the table in the pool. With 1.1 times the pool it reads 3.7 times as much
  beside searches, and with twice the pool 1.5 times. A higher limit for the size of the table would
  take the protection from the others there. If the scan is alone it loses nothing.
- With regular jumps and a table of 10 times the pool, the scan reads 7 times as much, because the
  leaves that it comes back to would just have fitted in the pool.
- With `Clock` and regular jumps, the scan reads twice as much for a table of twice the pool, where
  `MidpointLru` reads no more than before.
- Others that need a page only once for 1,000 rows of the scan count as nobody, and find few of
  their pages.
- A pool with less than 512 pages has no old part (3.7), so the rule has no effect with
  `MidpointLru`.

In the engine, with a pool of 64 MB and a table of 8 times the pool (`benches/scan_pages.rs`,
medians of three runs):

| Lookups beside | Lookups/s | Fast lookups | Scan, MB/s |
|---|---:|---:|---:|
| nothing | 16,160 | 85 % | |
| a scan of the table | 9,244 | 82 % | 596 |
| whole rows by an index, `read_ahead = off` | 10,164 | 72 % | 3.4 |
| the same with `tree`, without this rule | 1,957 | 5 % | 54.6 |
| the same with `tree` and this rule | 5,845 | 68 % | 52.9 |

A lookup is fast if it took less than 35 µs, so its page was in the pool. Nearly as many are fast
with the rule as without read-ahead. That there are still fewer lookups in a second is because the
scan keeps the disk busy: it is 16 times as fast.

**Measurements** (`benches/scan_pages.rs`, release build, `HashPool`, `O_DIRECT`, one NVMe disk).
One thread looks up rows of a table of twice the pool, 80 % of them in a fifth of the table. The
scans go through a table of eight times the pool, or of 1.1 times. Medians of five runs:

| Pool | Scans | | `off` | `own` | `counted` |
|---|---|---|---:|---:|---:|
| 64 MB | 1 | lookups/s | 2,844 | **13,250** | 11,440 |
| | | all scans, MB/s | 567 | 570 | 563 |
| 64 MB | 4 | lookups/s | 1,519 | **4,889** | 3,555 |
| | | all scans, MB/s | 1,200 | 1,120 | 1,104 |
| 64 MB | 16 | lookups/s | 817 | **3,870** | 2,741 |
| | | all scans, MB/s | 883 | 1,205 | 1,156 |
| 64 MB | 1, of 1.1 times the pool | lookups/s | 2,836 | **11,760** | 10,340 |
| | | all scans, MB/s | 553 | 565 | 567 |
| 1 GB | 1 | lookups/s | 2,897 | **15,170** | 13,320 |
| | | all scans, MB/s | 572 | 569 | 561 |
| 1 GB | 16 | lookups/s | 397 | **2,544** | 2,082 |
| | | all scans, MB/s | 1,251 | 1,252 | 1,240 |

- With `own`, at least 81 to 85 % of the lookups found their page in the pool. With `off`, up to 13 %
  were as fast as with the page in the pool.
- A scan alone isn't slower: 0.9 ± 0.3 % faster with `own` in 20 pairs of runs with 64 MB, and 1.2 ±
  0.4 % faster in 10 pairs with 1 GB. A table that fits in the pool was scanned at the same speed (0.5
  ± 0.5 %).
- Lookups with everything in memory are as fast with `own` as with `off` (0.05 ± 0.5 % slower in 20
  pairs of a second round).
- Beside four scans with 64 MB, the scans lose about 11 % with `own` (median of 20 pairs of the second
  round, 1 to 31 %). The lookups got 3.4 times as many rows there. With `off` the runs differ a lot
  (1,131 to 1,609 MB/s), and the reason isn't known.

**Why not `counted`?** It needs more memory and was worse than `own` for the lookups in all of these
cases. It is better only for repeated scans of a table that is a little larger than the pool: with
1.1 times the pool it read 36 % less from the disk than `off` with 64 MB, and 24 % less with 1 GB.
But the scans were only 3 to 4 % faster, because they are limited by the CPU here.

### 3.8 Tablespaces

`fil` owns files. The pool only learns about sizes and drops:

- `space_added` / `space_extended`: a no-op in `HashPool`. In `VmPool` they reserve address space
  (5.2).
- `drop_space` corresponds to `buf_LRU_invalidate_tablespace`. For every resident page of the space
  it X-latches the page, waiting if necessary (callers guarantee no new users). It removes the page
  from the flush list **without writing it**, then frees the frame or VM memory and evicts with a
  version bump. A task without a handle (read-ahead, the merge of the insert buffer) can bring in one
  more page meanwhile, if it asked just before whether the space is being deleted. So `VmPool` and
  `ArrayPool` ask again once the page has its descriptor, and `drop_space` looks again until it
  finds no page. Before returning, it waits for in-flight I/O on the space. `VmPool` then recycles
  the segments (5.7).

### 3.9 Memory limits

`buffer_pool_size` (bytes, with a minimum of 5 MiB per API.md) is the cap on resident 16 KiB pages
for both implementations. Overheads are counted separately in stats.

- `HashPool`: frames are allocated once at startup.
- `VmPool`: an atomic `resident` count and a hard cap. A miss that would exceed the cap first evicts
  a batch inline. [VMC] evicts inline as well; our background flusher usually keeps headroom so that
  this does not happen.
- **Exhaustion** works the same way in both implementations. If every frame is latched (tasks
  holding guards across awaits can cause this), nothing can be evicted. `ensure_free` waits on a
  `Notify` for up to `alloc_wait` (config, default 10 s). The flusher signals it after each batch,
  and guard drops signal it only while `free_waiters > 0`. It then returns `DbErr::OutOfMemory` and
  counts `buffer_pool_waited_for_free`. The caller's mtr is rolled back (dropped), so its latches
  are released. This replaces the 1.0.6 "buffer pool too small" diagnostics.

### 3.10 Stats

`AtomicU64` counters for each group of threads (`PerThread`), summed on read, map 1:1 onto the
`buffer_pool_*`, `double_write_*` and `*_req_*` status variables of API.md section 9, plus
implementation stats (madvise calls, VM reservation, overhead bytes).

### 3.11 Changing the size

`BufferPool::resize` makes a pool larger or smaller while it is used (#371). `VmPool` can do it. The
other pools, and pools from outside unless they implement it, return `NotSupported`.

**The contract.**

1. **All or nothing.** `Ok(())` means that `stats().pages_total` is `n_pages`, and after a shrink,
   that the memory of the removed frames was returned to the system. After any error the pool has
   its old size. The same holds if the caller drops the future.
2. **`NotSupported` belongs to the kind of pool,** not to the argument or the moment. Both
   `resize_limits` and `resize` return it at once, for every size, also the current one, and before
   any other check. If `resize_limits` returns a range, `resize` never returns `NotSupported`.
3. **The other checks come in this order,** before anything changes: `ShuttingDown`, `InProgress`,
   `OutOfRange`. The current size is then `Ok(())` at once. `Busy` and `Write` can end a shrink that
   has begun.
4. **Nobody else notices** more than a smaller pool: guards stay valid, no page moves, no committed
   change is lost, and `get` waits for a free frame at most as it does when the pool is full.
   `pages_total` changes once, at the end.
5. **The caller holds no page** while it waits for a shrink. Otherwise it can get `Busy`.

**The states of a descriptor.** The descriptor table has room for `BufPoolConfig::max_frames`
descriptors (by default `n_frames`). A descriptor costs about 100 bytes, and more with `MidpointLru`.
Its frame costs memory only while it holds a page. A descriptor is in one of these states
(`src/buf/pool/resize.rs`):

| State | Where it is | Counts in `pages_total` |
|---|---|---|
| in use | it holds a page, or compressed images as a buddy chunk | yes |
| free | on the free list | yes |
| taken | a shrink that is running has it | yes |
| out of use | on a list of its own, where nobody looks for a free one | no |

All changes between the last three happen under the mutex of the free list (L2), which also protects
the size. Nothing changes on the path of a hit.

**Growing** moves descriptors from "out of use" to "free", wakes the tasks that wait for a frame, and
is done.

**Shrinking** by `k` pages takes `k` descriptors and puts them out of use in one step at the end:

1. It takes the free descriptors that no task is waiting for.
2. It evicts pages like everybody else, at most `flush_batch` in one round. It writes dirty ones only
   if a round finds no clean one. Any page will do, so none has to move. `VmPool` releases the memory of a page when it is
   evicted, so the memory is back before the descriptor becomes free.
3. While the shrink runs, a descriptor that becomes free goes in turns to the shrink and to the tasks
   that want one. If the tasks always came first, a busy pool would never shrink. If the shrink always
   came first, the tasks would wait until it ends.
4. If nothing can be evicted, it waits like a task that needs a frame. It returns `Busy` once
   `alloc_wait` has passed without a new lowest number of missing descriptors.

A task that has found no frame for `alloc_wait` takes one back from the shrink before it gives up. So a
shrink that can't succeed in the end causes no `OutOfMemory` that the old size would have avoided. A
shrink whose future is not polled keeps what it has taken. It delays others by `alloc_wait` at most.

Whatever ends a shrink early gives the taken descriptors back and wakes the tasks that wait: an error, a
dropped future, or a shutdown. The shutdown sets its flag, and cancels the shrink under the mutex under
which a new one would look at the flag. Each eviction round runs in a task of its own, which a shutdown
waits for like for a read or a write. So nothing is written after the shutdown, even if nobody polls the
shrink any more.

**Compressed pages.** A buddy chunk (10.3) is a descriptor without a page, so it can't be evicted. It
becomes free when the last page with an image in it has left the pool. A shrink therefore may have to
evict more pages than it removes frames. A free descriptor keeps its last image for reuse; a shrink drops
it when it takes the descriptor.

**Limits.** The largest size is `max_frames`. The smallest is `min_frames`, or `n_frames` if the pool has
started smaller, as in tests. `min_frames` is 64 by default and can't be less: a mini-transaction needs
all of its pages in the pool at once. It waits for them one after the other without latches, and those that
it has waited for stay pinned meanwhile. In the tests of the API no
mini-transaction of a running engine had more than 12 pages latched. Another one can run inside a read, to
merge the insert buffer. So 64 pages are enough for a few tasks at the same time. Only the creation of a
database holds more pages at once (173), and that is over before anybody can resize the pool. With many
tasks a pool of 64 pages can be too small. They then get `OutOfMemory`, as in a pool that began with this
size.

**Too few pages for many tasks (#738).** Nobody waits with a page latched, except a merge of the insert buffer,
which keeps the page that was just read. What counts are pins: an operation keeps up to 16 pages that it
has waited for in the pool (`MAX_KEPT`), also while it waits for the next one, and pinned pages can't be
evicted. If it waits for a frame itself and nothing can be evicted, it gives up its pins first. But while it
waits for a page that is being read, it keeps them. That read can merge entries of the insert buffer, and
then it needs frames for other pages. If all frames are pinned, latched or being read, it gets none.

This ends after `alloc_wait`, 10 s: the merge fails with `OutOfMemory`, the page leaves the pool, and the
operation that has started the read gives up its pins and tries again. So the caller sees a pause of 10 s,
or several in a row, and the log says "insert buffer merge failed". An operation gets `OutOfMemory` only if
it has no pins to give up, or has given them up 100 times already.

The smallest pool that a user can set has 5 MiB, 320 pages. There it takes at least about 19 operations by
arithmetic (320 / 17), all with 16 pins and a page that is being read at the same moment. This follows from
the code and wasn't measured.

The numbers below are older than the steps of `synchronous-core.md`. At that time, mini-transactions kept
their latches while they waited, and one that had changed a page waited for a free frame as long as it took.
It was measured in the simulation (`HashPool`), where each task split pages of its own table in step with the
others:

| Tasks | Transactions that failed | Waits of more than 10 s after a change |
|---|---|---|
| 40, 80 | none | none |
| 120 | 27 of 3600 | none |
| 160 | 137 of 2560 | 6 |
| 200 | 274 of 3200 | 11 |

All of these runs ended. So `OutOfMemory` comes long before a hang, and the limit is only documented:
128 KiB, 8 pages, for each task that changes data at the same time. That is a rule of thumb and no proof.
With 12 pages it would be a cautious one.

A few frames kept back for one mini-transaction at a time that has already changed something would not be
enough, and were not built:

- The permission to take them has to travel through `get` and `create` of all pools, to nested
  mini-transactions, and to the task that merges during a read. Otherwise its holder waits for a merge
  that waits for the reserve. The count of free frames, the shrink and the buddy chunks have to know of it.
- It still guarantees nothing. When the holder commits, others can latch the pages that it has brought in
  before the reserve is full again, and so use it up step by step.
- A limit on the writers through the room in the log doesn't help either: readers, and the merges that
  they start, reserve no room.

**What is computed from the size.** `PoolCore::len` is the length of the table, `PoolBase::size` the
current size.

| What | Which of the two |
|---|---|
| `pages_total`, `pages_data` | size, read together with the free list |
| read-ahead area and its limit of pending reads (3.7a) | size |
| low watermark of the free list | size, unless `free_low_watermark` is set |
| share of dirty pages at which the flusher writes | size |
| pages evicted in one batch (`VmPool`) | size |
| the front quarter of the young pages, which an access doesn't move | size |
| share of old pages (`Clock`) | the descriptors in use |
| arrays of the LRU list, the hand of the clock | table: any descriptor can hold a page |
| the insert buffer | size; whoever calls `resize` has to tell `Ibuf` |
| parking lot | neither: it depends on the number of CPUs |

A clock over a table that is much larger than the pool skips the descriptors without a page. That costs a
few loads for each, on the path of a miss only.

**Other systems.** The memory goes back through `VmOps::release` (5.6). `MADV_FREE_REUSABLE` gives it back
lazily. If the system refuses, for example because the memory is locked with `mlockall`, `VmOps` only logs
a warning, and the resize still succeeds.

---

## 4. `HashPool`

### 4.1 Layout

```
frames:  [Frame; N]   one 16 KiB-aligned allocation, from 2 MiB on in huge pages (MADV_HUGEPAGE)
words:   [PageWord; N] CachePadded? no: packed, 8 B each (false sharing measured in 7.3)
meta:    DescTable[N]  (3.4) + fix: AtomicU32 + lru links
hash:    [CachePadded<RwLock<HashMap<PageId, BlockId>>>; S]   S = 2^k ≥ 4×ncpu
hints:   [AtomicU32; 2^k ≥ 2N]                                  where a page probably is (4.2)
lists:   Mutex<Lists { free: Vec<BlockId>, lru: Lru }>         (index-based Lru from WIP)
```

`BlockId = u32` indexes all three arrays. Guards hold `&words[b]`, `frames[b]` and `DescId(b)`.

### 4.2 Lookup

```
get(id, mode):
  1. shard = hash[h(id) & (S-1)].read()
     b = shard.get(id)?           // miss -> 4.5
     meta[b].fix += 1             // pin: blocks eviction while we may wait
     drop(shard)
  2. latch(words[b], mode).await  // async, may park (3.2)
  3. meta[b].fix -= 1             // latch now protects residency
  4. if meta[b].page_id != id || words[b] was EVICTED: release, retry (defensive)
  5. if lru.too_old(b): lists.lock().make_young(b)   // rare
```

The pin is held only while waiting, so guards carry no pin. Eviction requires `fix == 0`, checked
under the shard write lock (4.4), and an X CAS. `VmPool` pins a page only after a miss, until the
task that asked for it has latched it, and checks the pin with X held.

**The hint.** A task that only *tries* the latch first looks at `hints[g(id)]`. If the frame `b`
there has `meta[b].page_id == id`, it goes on with step 2 without the shard lock and without a pin,
and then step 4 is no longer only defensive:

- The frames, words and descriptors live as long as the pool, so an old hint leads to another page,
  never to freed memory.
- With the latch held, nobody can evict the page or give the frame to another one: both need X, and
  `page_id` is written only under X or while the word is `EVICTED`. So the comparison after the latch
  decides, and a wrong frame is released again. A task that waits for a latch always pins.
- A hint is written only when a page comes into the pool, and not while the entry leads to another
  page of the same place. That page keeps it, and the later one is found by the hash. Eviction and
  dropping a tablespace don't touch the hints.

A right hint is found without writing to memory that the threads share.

### 4.3 Lock order (single, documented, debug-checked)

```
 L0  page latches (PageWord)   — B-tree order: top-down, left-to-right;
                                  fsp header before inode/xdes; may span .await
 L1  log mutex                  — (mtr commit only)
 L2  Lists mutex (free + LRU)
 L3  page-hash shard RwLock     — at most one shard at a time
 L4  FlushList mutex
 L5  ParkingLot bucket mutex    — leaf
```

Rules:

- **L-ORD.** Locks are acquired in increasing level order only.
- **L-TRY.** When a thread holds any lock from L1 to L5, it may only *try* a page latch (CAS, no
  parking).
- **L-IO.** No lock from L1 to L5 is held across `.await`, I/O or allocation of a frame. These are
  `parking_lot` mutexes held for a few hundred nanoseconds.
- **L-HIT.** The lookup path holds only L3 (read) and never takes L2 while holding L3. `make_young`
  runs after L3 is released.

The current inversion (`block` → `inner` → `lru` vs `lru` → `block`) cannot happen, because
structural paths never block on a page latch (L-TRY).

### 4.4 Eviction

The flusher or `ensure_free` scans the LRU tail under L2 and collects up to 64 candidates with `fix
== 0` and an unlocked word. It then releases L2.

- **Clean candidates:** try X, take the L3 write lock, re-check `fix == 0`, remove the page from the
  hash, set `EVICTED` (v+1), release L3, and push the frame to the free list under L2.
- **Dirty candidates:** go through the 3.5 batch first, then the same steps.

### 4.5 Miss

1. Pop a free frame under L2. If none is free, run `ensure_free(1).await` with no locks held.
2. Set `meta.page_id = id`, then CAS the word EVICTED→X.
3. Take the L3 write lock. If `id` is now present, another task won the race: release L3, return the
   frame to the free list (word back to EVICTED), and wait on the winner's frame. Otherwise insert
   `id → b`.
4. Release L3, spawn `ReadIn` (3.3), and insert `b` into the LRU at the midpoint under L2.

---

> **Added later:** `ArrayPool` (`src/buf/pool/array.rs`, `PoolImpl::Array`), a third backend that
> finds frames through an array per tablespace. It is described in its module documentation and in
> the book (`book/reference/architecture/buf-design.md`).

## 5. `VmPool` (vmcache)

### 5.1 Why

On a hit, the page address is `base + page_no·16 KiB`. The state word's address is known up front,
so the two loads run in parallel with no hash probe ([VMC] section 3.6, "State access"). [VMC] Table
2 measures this: a full optimistic read costs 10 instructions and 236 ns at 128 GB versus 219 ns for
a raw read (line 2.3 vs 1), while even an unsynchronized hash table costs 336 ns (line 3). An
uncontended exclusive fix and unfix costs 238 ns. Hits are the common case for an embedded engine,
and the B-tree root and inner nodes are always hits.

### 5.2 Address space: arenas, segments, tablespaces

The paper maps one dense PID space ([VMC] section 3.1, "Setting up virtual memory"). InnoDB has
`(space_id, page_no)` with many small `.ibd` files that grow at runtime, plus a multi-file system
tablespace. Options considered:

| Option | Translation | Growth | VMA count | Address use |
|---|---|---|---|---|
| A. One `MAP_NORESERVE` region per space, sized to a configured max | 1 load + arithmetic | up to max only (2^32 pages = 64 TiB/space cannot be reserved per space) | 1/space (hits `vm.max_map_count` = 65 530 with many tables) | max × spaces |
| B. Fixed 1 GiB chunks, per-space chunk table | page_no >> 16 → chunk table → base (2 dependent loads) | unbounded | 1/chunk unless sub-allocated | ≤ size + 1 GiB/space |
| **C. Doubling segments from shared arenas** | `seg = ilog2(page_no/B + 1)` → `space.seg_base[seg]` (1 load, arithmetic) | unbounded, ≤ 2× actual | **few** (arenas, not segments) | ≤ 2 × size |

**Choice: C.** A space owns segments `0..k`. Segment `s` covers pages `[B·(2^s − 1), B·(2^(s+1) −
1))`, where `B` = 64 pages = one extent = 1 MiB, so a small `.ibd` costs 1 MiB of address space.
Segment base addresses come from a power-of-two **buddy allocator over a few huge arenas**. An arena
is a single `mmap(MAP_ANONYMOUS|MAP_PRIVATE|MAP_NORESERVE)` region of `vm_arena_size` (default 1
TiB). Arenas are added on demand up to `vm_address_reserve` (default **16 TiB**, configurable; resolved
Q6). `madvise` on sub-ranges does not split
VMAs, so the VMA count stays at a handful.

```
space_dir: two-level radix  space_id → &SpaceRegion   (lock-free reads, 2^16 × 2^16)
SpaceRegion { seg_base: [AtomicPtr<Frame>; 32], seg_state: [AtomicPtr<PageWord>; 32],
              seg_desc: [AtomicPtr<AtomicU32>; 32], size_pages: AtomicU32 }

addr(space, p):  r = space_dir[space]            // hot, cached
                 s = 63 - lzcnt(p / B + 1);  off = p - B·(2^s - 1)
                 frame = r.seg_base[s] + off;  word = r.seg_state[s] + off
```

- **Growth.** `space_extended` allocates any missing segments before `fil` extends the file.
  Segments are never moved, so pointers held by optimistic readers stay valid.
- **System tablespace.** It is one logical page space, `ibdata1 ++ ibdata2 ++ …`. The file split
  exists only inside `fil` (page_no → node, offset) at I/O time, so it does not affect the mapping.
- **Hot path.** Upper layers may cache an `Arc<SpaceRegion>` (`SpaceRef`) in `dict_index`, which
  skips the directory load. That is an optimization, not a requirement.
- **Limits.** Reservation fails when user VA is exhausted (Linux has 2^47 = 128 TiB, or 2^56 with
  5-level paging; [VMC] section 3.6, "Address space"), under `RLIMIT_AS`, or under
  `vm.overcommit_memory=2`, where `MAP_NORESERVE` is ignored. At startup the pool probes by
  reserving the first arena. If that fails, `auto` falls back to `HashPool` and `vmcache` returns an
  error. At runtime, if no arena can be added, `space_added`/`space_extended` return
  `DbErr::OutOfFileSpace`.

### 5.3 State arrays

There is one `PageWord` per page in each segment, in a parallel arena range (8 B per 16 KiB, 0.05%).
The arrays are lazily faulted and zero means `EVICTED` (3.1), so they need no initialization. This
is the analogue of the paper's state array ([VMC] section 3.2, "Buffer pool state"). It differs in
being per segment rather than one dense array, so state for address space that is never used is
never touched.

### 5.4 Descriptor table (residency set)

[VMC] section 3.4 keeps an open-addressing hash table of resident PIDs so that clock can iterate
over cached pages only. We also need per-resident metadata: `oldest`/`newest_modification`,
`modify_clock` and flush-list links (3.4). We therefore use one **dense descriptor table** sized to
the pool capacity, with a free list:

- `seg_desc[s][off]: AtomicU32` maps a page to its descriptor index. It is written under X at load
  time and is valid while the page is not `EVICTED`. The cost is 4 B per page, also lazily faulted.
- Load: pop a free descriptor, write `meta.page_id`, and set `seg_desc[…] = d`. Evict: clear both
  and push `d` back.
- **Clock iterates over the descriptor table** (dense, sized to DRAM rather than storage), which
  gives the same robustness argument as the paper's hash table. The hit path never touches it.
  Guards load `seg_desc` lazily, only when the mtr marks the page dirty.

### 5.5 Clock and batch eviction

The clock hand sweeps the descriptor table, CASing `UNLOCKED → MARKED`. Any access, including an
optimistic read, clears `MARKED` ([VMC] section 3.4, "Clock implementation"). Eviction follows [VMC]
section 3.4, "Batch eviction", with five steps, each mapped to ours:

1. Collect up to 64 `MARKED` candidates. Try S on the dirty ones; S is released after the copy
   (D19).
2. Write the dirty pages with the 3.5 pipeline: WAL force, then copy and stamp, then dblwr block,
   then home writes.
3. Try X on every candidate. A failure, or `newest != copied_newest` on a written page, means the
   page was accessed or re-dirtied, so it is skipped. The paper's S→X upgrade is not needed,
   because S is not held across the write.
4. Release the memory of the X-locked pages through `VmOps::release(batch)` in one call.
5. Free their descriptors, set `EVICTED` (v+1), decrement `resident`, and wake waiters.

A sweep ends with enough clean candidates or with a full batch of dirty ones, whichever comes first. If
it went on until it had enough clean ones, each sweep would go over the whole table when hardly any page
is clean. That happened in every shrink under load, which uses up the clean pages (#750): most of its
time went into these sweeps, and so did that of the operations that waited for a frame.

### 5.6 `VmOps`: per-OS memory behaviour

```rust,ignore
pub trait VmOps: Send + Sync + 'static {
    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError>;   // MAP_NORESERVE arena
    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]);         // drop physical pages
    unsafe fn prepare_reuse(&self, _r: NonNull<u8>, _len: usize) {}    // e.g. MADV_FREE_REUSE
    fn vm_page_size(&self) -> usize;
    fn zeroes_on_release(&self) -> bool;     // can create() skip memset?
}
```

| Impl | `release` | Notes |
|---|---|---|
| `LinuxMadvise` (default) | `madvise(MADV_DONTNEED)` per range; `process_madvise` vector when probed available | Immediately zero-fills. Arena gets `MADV_NOHUGEPAGE` (THP would fault 2 MiB per 16 KiB miss and split on release). Scalability limit: TLB shootdowns and the page allocator, about 1.5 M ops/s at 128 threads ([VMC] section 4.1, Figures 3–4). |
| `DarwinFreeReusable` (alternative, not default) | `madvise(MADV_FREE_REUSABLE)`; `prepare_reuse` = `MADV_FREE_REUSE` | Lazy reclaim. Contents may survive, which is harmless because a miss always overwrites the whole page. Leaves the footprint accounting. |
| `DarwinRemap` (**default on macOS**, resolved Q5) | `mmap(addr, len, …, MAP_FIXED|MAP_ANON|MAP_PRIVATE)` | Eager and always zeroed, so memory is really returned and behaviour matches Linux `MADV_DONTNEED`. Costs a VM map operation per call. macOS is tested in CI but not officially supported. |
| `Exmap` (future, Linux) | `EXMAP_FREE` batched, per-thread interfaces | [VMC] section 4. A kernel module, so it must be opt-in. Freed PTEs are read-protected ([VMC] section 4.2), so an optimistic reader would fault instead of reading the zero page. **Resolved Q8:** exmap is allowed only with optimistic reads disabled; the pool refuses to start with both. |
| `HeapMock` (tests/Miri) | `ptr::write_bytes(0)` | Lets Miri run `VmPool` logic. |

**VM page size.** Release works at VM-page granularity. On Apple Silicon and 16 KiB-page Linux/arm64
kernels the VM page equals the InnoDB page, a 1:1 fit. On 4 KiB kernels, one InnoDB page is four VM
pages, which is still fine ([VMC] section 3.5, Figure 2). On 64 KiB-page kernels, such as some arm64
distributions, one VM page would hold four InnoDB pages and per-page release becomes impossible, so
`auto` selects `HashPool` and `vmcache` refuses to start. The startup check is `PAGE_SIZE %
vm_page_size == 0`.

### 5.7 Dropping a tablespace

`drop_space` (3.8) evicts every resident page. The space's segments then go back to the buddy
allocator.

- Data ranges are released with `VmOps::release`.
- State arrays are **not** released or zeroed. Their words stay `EVICTED`, with versions that only
  increase. When the address range is reused, the new space's pages start from those versions, so an
  optimistic reader still holding a stale pointer cannot hit an ABA match on version 0.
- No epoch-based reclamation is needed, matching [VMC] section 3.3 ("Memory reclamation and
  optimistic reads").
- Arenas are unmapped only at pool drop, after all tasks have quiesced.

### 5.8 Memory overhead

Per touched 16 KiB of address space: page-table entries ([VMC] section 3.6 measures ~8 B per 4 KiB
VM page), 8 B of `PageWord`, 4 B of `seg_desc`; per resident page ~64 B of `FrameMeta`. For 1 TiB of
data: ~2 GiB page tables at 4 KiB VM pages (~0.5 GiB at 16 KiB) plus ~0.75 GiB state. Reported in
stats.

---

## 6. Rust soundness

### 6.1 Invariants (normative; each `unsafe` block cites one)

- **U1 (reference lifetime).** `&Frame` and `&[u8]` into a frame exist only inside a guard borrow
  (`&'g PageReadGuard` / `&'g PageWriteGuard`). No API returns a reference that outlives its guard.
- **U2 (shared access).** S guards give `&Frame`. While any S holder exists, no X holder exists, so
  no writer exists. With this, U1 means `&Frame` aliases only reads.
- **U3 (exclusive access).** Only `PageWriteGuard::as_mut` produces `&mut [u8]`. It requires `&mut`
  on the X guard, which is unique because X is unique. That borrow is normally reached through
  `MtrPage`. Writes are plain stores until optimistic reads are enabled (U6).
- **U4 (residency).** A frame's memory is released or reused only by a party holding X on its word
  with no I/O in flight. The word is set to `EVICTED` (with version+1) in the same step, before any
  other task can CAS it.
- **U5 (I/O).** Raw I/O into or out of a frame happens only while the issuer holds X (reads) or S
  (writes, which go from a staging copy, so they need only S for the copy). The memory outlives the
  I/O because the issuing task holds an `Arc`.
- **U6 (optimistic).** Optimistic readers never create references. They read through `*const
  AtomicU64`/`AtomicU8` with `Relaxed` loads. Once a page kind is read optimistically, its writers
  use relaxed atomic stores (`MtrPage` in OLC mode), including bulk copies done as `AtomicU64`
  chunks. This conflicts with `AsMut<[u8]>`: a plain `&mut [u8]` write that races an atomic
  optimistic load is still UB. So for OLC page kinds, `PageWriteGuard::as_mut` is replaced by the
  `WriteBytes` path (2.4). This is accepted (resolved Q11); the details are finalized in P8.
- **U7 (words).** `PageWord`s are never freed while the pool lives. In `VmPool` their memory is zero
  (= `EVICTED`) or a valid word. `VmOps::release` is never applied to state arrays.

**`Send`/`Sync`.** `HashPool`, `VmPool` and `BufPool` are `Sync` because all shared mutable state is
atomic, mutex-protected, or frame memory governed by U1–U6. The raw pointers inside them (arena
bases, the frame array) are why the types need an explicit `unsafe impl`, and each impl comment
points to U1–U7. Guards: see 2.3.

### 6.2 Optimistic reads (P8)

```rust,ignore
pub struct OptimisticRead<'p> { word: &'p PageWord, frame: *const Frame, v: u64 }
impl OptimisticRead<'_> {
    pub fn load_u32_be(&self, off: usize) -> u32;   // bounds-checked offset, relaxed atomic loads
    pub fn copy_to(&self, off: usize, dst: &mut [u8]);
    pub fn validate(&self) -> Result<(), Restart>;  // fence(Acquire); word.load(Relaxed) same v, not X/EVICTED
}
// usage: loop { let r = pool.read_optimistic(id)?; let child = r.load_u32_be(..); r.validate()?; ... }
```

This follows the seqlock rules (Boehm, *Can Seqlocks Get Along with Programming Language Memory
Models?*, MSPC 2012):

- **Reader:** `word.load(Acquire)` returns v, which must not be X or `EVICTED`. The reader then does
  relaxed data loads, `fence(Acquire)`, and `word.load(Relaxed)`, which must equal v up to the lock
  field: S counts may differ and `MARKED` is tolerated.
- **Writer:** X CAS (`Acquire`), then `fence(Release)`, then data stores (relaxed atomics), then X
  release CAS (`Release`, version+1).
- **Values read before validation are untrusted.** They are used only for bounds-checked offsets
  into the same page, or to choose the next page id. No pointer is formed from them and no
  allocation is sized by them.
- **Reading released memory is fine.** A `VmPool` page released during the read becomes zero (Linux)
  or holds stale bytes (Darwin), and validation fails because eviction bumps the version. A
  `HashPool` frame is always mapped. This is the paper's argument against needing epoch-based
  reclamation ([VMC] section 3.3).
- **Fallback.** After N restarts the reader takes S ([VMC] section 3.3, "fall back to pessimistic").

**Cost of U6:** relaxed atomic stores compile to plain stores on x86 and arm64, but they block
memcpy vectorization. A 16 KiB reorganization copy becomes about 2048 `u64` stores, so 7.3
benchmarks `page_reorganize`. If `AtomicPerByte` (RFC 3301) stabilizes, it replaces the helpers.

### 6.3 Verification

- **Miri** covers the latch and parking-lot unit tests, the guard deref paths on a heap-backed
  `HashPool` (8 frames), `VmPool` over `HeapMock` `VmOps`, and the `OptimisticRead` helpers racing
  an atomic-store writer. Miri flags any mixed atomic/non-atomic race, which is exactly the class of
  bug U6 rules out.
- **loom** model-checks `PageWord` together with the `ParkingLot` for small configurations (2–3
  tasks, 1–2 words). The properties checked are: no lost wakeup, no double X, waiter-bit clear only
  when the queue is empty, and cancellation handoff. A `loom` build swaps `std::sync` for
  `loom::sync` behind `cfg(loom)`.
- **`#![deny(unsafe_op_in_unsafe_fn)]`** is on in `src/buf`, and every `unsafe` block has a `//
  SAFETY: U<n>` comment.

---

## 7. Testing and benchmarks

### 7.1 Conformance suite (both implementations, same tests)

`src/buf/tests/conformance.rs` defines the tests generically over `P: BufferPool`. A macro
instantiates them for `HashPool`, for `VmPool` (`cfg(unix)`), and for `VmPool<HeapMock>` (all
platforms). The I/O backend is a `MockIo` that counts operations and can inject delays, errors and
torn writes, and the WAL is a `MockWal`.

| Area | Cases |
|---|---|
| Access | hit, miss, `IfInPool` hit/miss, `try_get` on S-held/X-held, `peek`, `create` on absent and resident page (header bytes per ON_DISK.md section 2) |
| Single load | N concurrent `get` on one absent page → `MockIo.reads == 1` |
| Errors | I/O error, checksum mismatch (all 3 `PageCorruption` variants), deleted space → `Err`, never panic, pool still usable |
| Dirty/flush | modify via mtr → flush list order by `oldest`; `oldest_modification()`; `flush_list_up_to`; WAL assertion (`MockWal.flushed ≥ newest` at every write); stamped bytes = `buf_flush_init_for_writing` golden |
| Doublewrite | batch writes land at space 0 pages 64..127/128..191 then home; torn home write + `restore` recovers page |
| Eviction | pool of 8–128 pages, working set 10×; no evict of latched pages; dirty pages written before release |
| Spaces | `drop_space` with dirty and latched pages (waits), I/O in flight; `space_extended`; reuse of dropped range (5.7) |
| Stats | counters match operations performed |
| Quiescence | after every test: `pool.debug_check_quiescent()` = all words UNLOCKED/MARKED/EVICTED, no W bits, no waiters, fix counts 0, `in_flight == 0` |

### 7.2 Differential, concurrency, cancellation, crash

- **Differential** (`proptest`): one random op sequence (get S/X, write via mtr, create, flush,
  evict pressure, drop/extend space) is run against `HashPool`, `VmPool` and a model
  (`HashMap<PageId, Box<[u8; 16384]>>`). Compared after every op: page contents and results.
  Compared after `flush_all`: the data files, byte for byte, across the two implementations. These
  tests plug into the C-oracle harness from PR #176: pages flushed by either implementation must
  pass 1.0.6 `buf_page_is_corrupted` and be readable by the oracle.
- **Concurrency:** `#[tokio::test(flavor = "multi_thread", worker_threads = 8)]` stress runs with
  S/X mixes on hot pages and latch coupling in B-tree order. A watchdog timeout turns a deadlock
  into a test failure that dumps the parking-lot state.
- **Cancellation:** every `get`/`create`/`flush` is wrapped in a random `select!` against
  `yield_now`/`timeout(0)`, then the test asserts quiescence, including drops while parked, while
  the miss is in flight, and right after a notify.
- **Crash/reopen:** a fault-injecting `IoBackend` drops all writes after the k-th, or tears one
  write at 4 KiB. The test reopens, runs `DoubleWrite::restore` (and redo once L3 exists), and
  compares against the model. Runs both implementations.
- **Miri / loom:** run in CI, as in 6.3.

### 7.3 Benchmarks (`benches/buf_*.rs`, criterion; reproduce [VMC] section 5.4 Table 2 shape)

| Bench | Variants | Reports |
|---|---|---|
| `hit_latency` | baseline raw array read; `VmPool` optimistic; `VmPool` S fix+unfix; `VmPool` X; `HashPool` S; `BufPool` enum vs direct | ns/op and instructions (perf counters on Linux) at working sets 32 KiB-equivalent and ≥16 GiB |
| `hot_root_scaling` | 1..N threads S-latching one page; optimistic | ops/s; shows shared-counter bounce vs OLC |
| `miss_throughput` | tmpfs and NVMe, `spawn_blocking` pread; later io_uring | pages/s vs concurrency |
| `evict_throughput` | `MADV_DONTNEED` vs `process_madvise` vs Darwin variants vs `HashPool` | pages/s vs threads ([VMC] Figure 3 shape) |
| `flush_throughput` | dblwr on/off, batch 16/64 | pages/s, fsyncs/page |
| `page_reorganize` | plain memcpy vs atomic-chunk copy (U6) | ns/page |
| `btree_lookup` (after L5) | in-memory and 10× out-of-memory, both pools | ops/s ([VMC] Figures 6–7 shape) |

### 7.4 Gate for `buf_pool_impl = auto` → `vmcache` on Linux

`VmPool` becomes the `auto` choice on Linux when all of the following hold:

1. The full conformance, differential, cancellation and crash suites have been green on Linux and
   macOS CI for 4 consecutive weeks, and the C-oracle round-trip passes.
2. `hit_latency` (S fix+unfix, ≥16 GiB working set) is at least 25% lower than `HashPool`, **and**
   in-memory `btree_lookup` at ≥16 threads has at least 1.3× the throughput.
3. Out-of-memory `btree_lookup` and `evict_throughput` are no worse than `HashPool` by more than
   10%, using plain `madvise` with no exmap ([VMC] section 5.3 shows this is the weak spot).
4. RSS stays at or below `buffer_pool_size` + 5% + the reported overhead under a steady eviction
   workload.
5. Fallback works: with `overcommit_memory=2`, `RLIMIT_AS`, or a 64 KiB VM page size, `auto`
   silently picks `HashPool` and logs why.

---

## 8. Phased implementation plan

Each phase is one PR, occasionally two. Every PR keeps `cargo test`, clippy and `cargo test -p book` green.

**CI note.** `rust.yml` triggers only on PRs into `main`. Before stacking PRs, widen the trigger,
for example `pull_request: branches: [main, "stack/**"]`. Otherwise each PR must be rebased onto
main before review.

| Phase | Content | Acceptance criteria |
|---|---|---|
| **P1 `Page<B>` views** (first, D17) | `Page<B>`, `IndexPage`, `FspHeader`/`Xdes`/`Inode`, `FlstBase`/`FlstNode`, `Record` (2.4); migrate page, rem, fut, fsp, btr, lock and trx off `Page { ptr }`. This runs against the **current** pool through one temporary bridge, `BufBlock::bytes_mut(&mut self) -> &mut [u8]` in `src/buf`, so the remaining `unsafe` sits there. Interim crate-private raw setters (unlogged) stand in for logged writes until P4 (resolved Q14). Add the `legacy_block_on` `disallowed_methods` entry. | `Page { ptr }` deleted; zero `unsafe` in page/rem/fut/fsp; golden-byte tests (ON_DISK.md sections 2–5) pass on `Vec<u8>` views and on C-oracle files; all existing tests pass. |
| **P2 Shared core** | `PageWord`, `ParkingLot`, `LatchFuture`, `RawGuard`/`PoolRef`/`PageReadGuard`/`PageWriteGuard` (AsRef/AsMut), `FrameMeta`/`DescTable`, `BufferPool` trait, `LatchMode`/`GetMode`, `BufPoolConfig`, `Spawner`. No callers. | loom model passes (no lost wakeup, cancellation handoff); Miri clean; every transition in 3.1 unit-tested; a `compile_fail` doctest proves that writing through `Page<PageReadGuard>` is rejected. |
| **P3 `HashPool` read path** | Frame array, sharded page hash, `ReadIn` over `Fil::read_raw` (#177), `get`/`get_owned`/`try_get`/`create`/`peek`/`prefetch`, clean eviction, index-based `Lru` from the WIP. Conformance suite (access, single-load, errors, eviction-clean, quiescence, cancellation). | Suite green on Linux and macOS; no `unwrap()` on lock results; `deny(unsafe_op_in_unsafe_fn)`. |
| **P4 Dirty + flush + dblwr + `MtrPage`** | `note_modification`, flush list, `WalFlush` + interim `LsnSource`/`NoRedo` (3.4), staging copy and stamping, `DoubleWrite` write/`restore` at pages 64..191 (used only if the trx-sys magic is present; creation follows fsp L4), flusher task, `flush_list_up_to`/`ensure_free`/`flush_all`, `Mtr<'p>` memo owning guards, `MtrPage` (2.5). | WAL assertion holds in every test; dblwr bytes match ON_DISK.md section 7; torn-write test recovers; C oracle reads Rust-flushed pages; ON_DISK.md section 10 rows 2 and 5 closed. |
| **P5 Switch callers, delete old pool** | Callers move from the P1 bridge to guards through the mtr; NO_LATCH → S (D7); interim raw setters → `MtrPage`. Delete `BufBlock`, `Request`, old `BufFlush`/`BufRea`/`DoubleWriteBuffer` and the bridge, along with buf's `legacy_block_on` uses. | No `Arc<RwLock<BufBlock>>`, no bridge; raw setters reachable only from the allowed modules (2.5); all tests pass; Miri on page/btr unit tests clean. |
| **P6 Spaces, stats, policy** | `space_added`/`space_extended`/`drop_space`, status counters (API.md section 9), `max_dirty_pages_pct`, log-margin flushing, shutdown modes. | Spaces and stats rows of the conformance suite; `ib_status_get_i64` buffer-pool names return live values. |
| **P7 `VmPool`** | `VmOps` (Linux, Darwin ×2, HeapMock), arenas + buddy, segments, space directory, state arrays, descriptor table, clock, batch eviction; `buf_pool_impl = hash \| vmcache \| auto` (auto = hash until 7.4). | Same conformance suite green for `VmPool` and `HeapMock`; differential hash-vs-vmcache-vs-model green; benches from 7.3 in CI as non-gating reports; fallback probes tested. |
| **P8 Optimistic reads** | `OptimisticRead`, copy-out views (2.4), atomic-store `MtrPage` mode for OLC page kinds, B-tree OLC descent replacing S on non-leaf levels. | Miri race tests; `hot_root_scaling` shows ≥3× over S at 16 threads; `page_reorganize` regression ≤ 15%. |
| **P9 Fast paths** | io_uring `IoBackend` (vectored reads into frames), `process_madvise` batching, optional exmap, decide `auto`. | Gate in 7.4. |

---

## 9. Resolved decisions

The user approved the design and answered the open questions as follows. Each answer is
normative and is reflected in the body text above.

| # | Question | Decision | Rationale |
|---|---|---|---|
| Q1 | Does any 1.0.6 `RW_NO_LATCH` use need a pure pin with no latch, or can all of them become S and later optimistic? | **S latch now (P5), optimistic reads later (P8); no pin-only mode.** | An unlatched `&[u8]` cannot be sound, and `VmPool` has no pin without a latch. |
| Q2 | Enum dispatch (`BufPool`) with one compiled engine, or a generic `Engine<P>` compiled twice? | **Enum dispatch now**; measure against the 2% gate (2.1) later. | No generics leak above `buf`, and switching later is mechanical. |
| Q3 | Writer preference for page latches, as InnoDB `rw_lock` does (new S waits while X waits)? | **Yes, writer priority** via the `XW` bit; recursive S is forbidden (D18, 3.2). | Prevents X starvation on hot pages (root splits) and matches InnoDB behaviour. |
| Q4 | May the flusher release the S latch right after the staging copy? | **Yes** (D19, 3.5). | Writers are blocked for one memcpy instead of an I/O. Re-dirtying is detected, and the on-disk format is unaffected. |
| Q5 | Is `VmPool` supported on macOS, and which Darwin release method is the default? | **Tested, not officially supported; release via `mmap MAP_FIXED` remap.** | Remap is eager and zeroing like Linux, so behaviour stays predictable on dev machines. Production is Linux. |
| Q6 | Default `vm_address_reserve`, and what happens when it is exceeded? | **16 TiB, configurable; exceeding it gives `DB_OUT_OF_FILE_SPACE`.** | Far below the 128 TiB user VA. The error is explicit, with no silent implementation switch at runtime. |
| Q7 | Is doublewrite with two batches in flight (one per area half) enough? | **Yes, sufficient.** | It matches the fixed 2×64-page area. A batch that the log asks for can have both halves if they are free (3.5); `doublewrite=false` remains available as in 1.0.6. |
| Q8 | exmap read-protects freed pages, which breaks optimistic readers. Support exmap only without optimistic reads, or add a fault handler? | **exmap only without optimistic reads**; the two together are rejected at startup. | A SIGSEGV handler is fragile and platform-specific. exmap is opt-in anyway (P9). |
| Q9 | Are compressed pages and the adaptive hash index out of scope for both pools? | Compressed pages: **supported** since the compressed-table port (section 10.3). AHI: **out of scope**; there is no such index. (1.0.6 turns it off with `adaptive_hash_index=true`: it takes the setting the wrong way round, see `docs/compat/API.md`.) | Uncompressed compatibility came first (ON_DISK.md section 2); the AHI is not needed for the format. |
| Q10 | Can any `ib_*` handle hold a page latch across API calls? | **Never.** | 1.0.6 commits the mtr per call; this lets borrowed `'p` guards (D3) cover all hot paths. |
| Q11 | Is the cost of atomic-store writes for optimistically read page kinds (U6) acceptable? | **Accepted; finalized in P8** (`ReadBytes`/`WriteBytes`, bench-gated). | It is the only sound way to mix optimistic readers with writers under the Rust memory model. |
| Q12 | `'static` guards only via `get_owned` (one `Arc` refcount per access), with borrowed `'p` guards on the hot path? | **Accepted.** | `Page<PageReadGuard>` can still own its guard, and the hot path avoids a shared refcount cache line. |
| Q13 | Slot-based `mtr.page_mut(slot)` rather than `mtr.page_mut(&mut guard)`? | **Accepted, with `mtr.adopt(guard)`.** | A dirty page can never be unlatched without an LSN. |
| Q14 | May unlogged raw setters stay in use until the logged-write PR? | **Accepted**: crate-private and marked `// INTERIM(P4)`, denied after P5. Removed in P5 stage 3. | Redo does not exist yet, and P1 must not block on `MtrPage`. |

---

## 10. Implementation status and notes

| Phase | Status | Where |
|---|---|---|
| P2 shared core | merged (#190) | `src/buf/pool/{word,park,guard,core,meta,api,runtime,sync}.rs` |
| P3 `HashPool` + P4 flush/doublewrite subset | merged (#192) | `src/buf/pool/{hash,lru,flush,dblwr,wal,dispatch}.rs` |
| P4 mtr owning guards | merged (#205) | `src/mtr/mtr0pool.rs` (`PoolMtr`, `MtrPage`, `MtrLogSink`) |
| Log/recovery integration (`Preflush`, `PageStore`, one doublewrite) | merged | `src/buf/pool/{preflush,store,dblwr}.rs` |
| P7 `VmOps` + address space | merged (#214) | `src/buf/pool/{vm_ops,vm_space}.rs` |
| P7 `VmPool`, `BufPool::Vm`, `PoolImpl` | merged (#216) | `src/buf/pool/vm.rs`, `tests/vm_tests.rs` |
| P7 benchmarks | this section | `benches/buf_pool.rs` |
| P5 step 1: old pool and old `Mtr` deleted, `PoolMtr` renamed `Mtr`, redo self-check, index latches | merged (#218) | `src/mtr/mtr0mtr.rs` (`Mtr`, `MtrPage`, `MtrEnv`, `IndexLatches`), `src/page/page0types.rs` (`PageWrite`) |
| P5 step 2: async `FilePages`/`FspIo`/`BtrIo` (Mtr implements all three), `fut`/`fsp` logged | merged | `src/fut/fut0fut.rs`, `src/fsp/{fsp0io,fsp0fsp,fsp0sys}.rs`, `src/btr/btr0io.rs` |
| P5 stage 3: trx, row, dict on the pool (`PageEnv`) | merged (#220, #223) | `src/mtr/mtr0env.rs`, `src/trx`, `src/row`, `src/dict` |
| P5 stage 4: end-to-end crash tests, concurrency test | merged (#226) | `src/tests/{test0crash,test0pool}.rs`, `src/row/row0pool_tests.rs` |
| P5 stage 4: engine crash tests, C-oracle round trips through crashes | merged | `harness/tests/{engine_crash,c_oracle_roundtrip}.rs` |

Deviations from the text above, all compatible with the on-disk format:

- **Flush list** is an ordered set of `(oldest_modification, desc)` under the L4 mutex instead
  of the intrusive list of 3.4. It is sorted by construction, so it stays correct while the
  interim `LsnSource` hands out LSNs without a log mutex (mtr commits are not serialized yet).
  `note_modification` and write completion both run under L4, which is what makes the
  re-dirty check of D19 race-free. An mtr notes all pages it has changed under one lock
  (`note_modifications`).
- **`note_modification` takes `&mut PageWriteGuard`**: it writes `FIL_PAGE_LSN` into the frame
  and clears the guard's dirty flag. A debug assertion fires when an X guard that was written
  through `as_mut` is dropped without an LSN.
- **WAL force happens after the staging copy** (and after the S latch is released), using the
  copied `newest_modification` values, so no latch is held across the `flush_up_to` await.
- **The reservation of doublewrite blocks** is held until the batch's home writes are fsynced, not only
  across the doublewrite write; otherwise a second batch could overwrite the copy of a page whose
  home write is still in flight. Block locations come from the trx-sys header
  (`DoubleWrite::from_trx_sys`, magic required) or are given explicitly (`PoolDeps::doublewrite`);
  creating the area still waits for fsp (L4 of the roadmap).
- **`create`** zeroes the frame before writing the FIL fields, also for a resident page. 1.0.6
  leaves stale bytes of the frame's previous page in place; the fields it does write are the same.
- **WAL hook**: `WalFlush` has two implementations: the interim `NoRedo` over `LsnSource` (the
  default in `PoolDeps::new`), and `RedoWal`, which wraps the redo log's `Log::flush_up_to` /
  `flushed_to_disk_lsn` (src/log, #188). Switching is a `PoolDeps::wal` change.
- **Miri** runs on demand (`.github/workflows/miri.yml`, `workflow_dispatch`) on a Linux target
  (tokio's `kqueue` is unsupported on macOS under Miri); the state-word, parking-lot and guard
  tests pass.
- **`Mtr`** (called `PoolMtr` until P5, when the legacy `Mtr`, `mtr0log.rs`, the old pool
  `buf0*.rs` and `legacy_block_on` were deleted) notes `(start, end)` on its
  modified pages inside the log append (`Log::append_with`), and `Mtr::start` runs
  `Log::free_check` with the pool as `Preflush`, so margins and checkpoints use the pool's real
  oldest modification.
- **Doublewrite** has one implementation, `buf::pool::dblwr`: the pool's `DoubleWrite` (block
  locks, `write_block`) and recovery's `DblwrArea` (`write_pages`,
  `trx_sys_doublewrite_init_or_restore_pages`) share the restore loop; the header layout is read
  through `trx::trx0sys::DoublewriteHeader`.
- **Redo self-check** (P5): with `mtr0mtr::set_redo_verify` (on in debug builds) every page an mtr
  modifies is copied at its first write; at commit the record group is parsed back and applied
  to the copy with the recovery code, and the result must equal the frame. It catches unlogged
  writes and encoder/apply mismatches in every test that modifies pages. `MtrPage::raw_mut`
  exempts a page (redo apply, tests).
- **`MtrPage` and `PageWrite`** (P5): views (`FspHeader`, `Xdes`, `Inode`, `FlstBase`, ...) write
  through the `PageWrite` trait; `MtrPage` logs every write (`MLOG_1BYTE`..`MLOG_8BYTES`,
  `MLOG_WRITE_STRING`), `Unlogged` is for page init, redo apply and tests. `MtrPage::logged`
  / `logged_with` carry compound records. `Mtr::commit` takes `&mut self` (commit + restart).
- **Index latches** (P5, #890): `MtrEnv::index_latches` holds one latch per index (keyed by the
  root page); `Mtr::lock_index` keeps its guard in the memo until commit. The latch is a `PageWord`
  with a parking lot of its own (`src/mtr/mtr0latch.rs`), so it has the rules of 3.2. If nobody
  wants it exclusively, taking and releasing it changes one word and locks no mutex. The descriptor
  of the index remembers the latch, and the mini-transaction borrows it. No latch is freed before
  the engine, also not that of a dropped tree. Whoever takes it gives way to other tasks now and
  then (`consume_budget`), as with Tokio's locks, which the page latches don't do. Without that, a
  task that scans in the pool all the time never left its thread, and a writer that it had woken
  waited there for ever. Why one word matters is described in
  [A search without waiting](search-without-waiting.md#one-shared-line-less-can-make-the-next-one-worse).
- **Async page-source traits** (P5 step 2): `FilePages` (latch, read, logged write, commit),
  `FspIo` (create, size, extend, reservations) and `BtrIo` (index latch, modify clock, lock
  system) return `impl Future + Send`; `Mtr` implements all three. `NO_LATCH` accesses take S.
  `MtrLogSink::append_group` takes a boxed `NoteFn` so the commit future is provably `Send`
  through the generic traits (rust-lang/rust#100013); the recursive fsp and B-tree paths
  (`xdes_get_descriptor_with_space_hdr`, `btr_cur_pessimistic_insert/delete`,
  `btr_cur_compress_if_useful`) return `BoxFuture`.
- **Re-created pages and the self-check**: `buf_page_create` resets the list pointers and
  `FIL_PAGE_TYPE` without redo (1.0.6 too; recovery does not redo it), so a page freed and
  re-created in the same mtr after logged changes is exempt from the self-check.
- **trx, row and dict on the pool** (P5 stage 3): the undo, rollback-segment, trx-sys,
  doublewrite-header, purge, rollback and dictionary-header code is async and writes through
  `MtrPage` / `PageWrite` with the records 1.0.6 writes: `MLOG_UNDO_INIT`,
  `MLOG_UNDO_HDR_CREATE` / `_REUSE` / `_DISCARD`, `MLOG_UNDO_INSERT`, `MLOG_UNDO_ERASE_END` (as
  compound records through `PageLog::compound`, whose physical operation is the `log0apply`
  function recovery runs) and `MLOG_1BYTE`..`MLOG_8BYTES` / `MLOG_WRITE_STRING` for field
  writes. No page in these layers is exempt from the redo self-check (`raw_mut` / `into_raw`
  are used only by redo apply and tests). `SyncPages`, `fut0fut::ready`, the `Pages` enum and
  the raw `Page` setters are gone; `Page::as_bytes_mut` is left for page creation only.
- **`PageEnv`** (`mtr::mtr0env`): the source of mini-transactions the transaction system
  (`TrxSys::io`), the row layer (`RowEnv::io`), `FspDictHeader` and `BtrBtreeOps` share:
  `PageEnv::Pool(Arc<PoolStack>)` (one `BufPool` from `BufPool::new`, the `LogSink`, the
  `MtrEnv`) or `PageEnv::Mem` (an in-memory `MemBtr` behind a tokio mutex, for tests and
  image building). `PageEnv::mtr()` starts an mtr that reserves room in the log with
  its first latch (`log::log0room`, 1.0.6's `log_free_check`);
  `PageEnv::read()` reserves none, for an mtr that only reads (debug builds check that). A
  search in a secondary index that isn't unique reserves room while it waits for a page,
  because reading a leaf can merge entries of the insert buffer, which writes log. Each operation commits its own mtr; no lock is held
  across an `.await` other than tokio mutexes (the per-transaction undo-log mutex, the
  rollback-segment mutexes, the dict-header flush lock), in the order trx undo → rseg → page
  latches → `TrxInner` → trx-sys state. The row layer writes undo while it holds B-tree page
  latches: the two are separate mtrs, never one lock.
- **Tests on the pool**: `tests::test0pool::PoolFixture` builds data files, a `Fil`, the real
  redo log (also the pool's WAL hook through `RedoWal`), a `BufPool` through `BufPool::new`
  (`PoolImpl::Hash` or `PoolImpl::VmCache`) and an `MtrEnv`. `row::row0pool_tests` runs a
  transactional workload (inserts, updates with BLOBs, deletes; commits and rollbacks; purge)
  and the dictionary header / tree operations on both pools with the self-check on, validated
  with `btr_validate_index`, `fsp_validate` and a model.
- **Recovery over the pool**: `store::PoolPageStore` is a `PageStore` that reads through the pool
  and writes through to the files (for a pool without dirty pages, as during recovery);
  `store::FilStore` is the uncached one. Startup ordering is unchanged. A page whose checksum
  fails in the pool (a torn write) is read raw from the file instead, so the doublewrite restore
  and the redo apply see it as 1.0.6's recovery does (`buf_page_io_complete` skips the checksum
  check while `recv_recovery_on`).
- **End-to-end crash tests** (P5 stage 4): `tests::test0crash::CrashIo` is an `IoBackend` that
  counts writes and, at a seeded point, "crashes": the write in progress keeps a random prefix of
  whole 512-byte sectors (a torn page), and every later write, `set_len` and fsync goes to a
  volatile overlay that reads still see but that is dropped with the backend. Fil and the redo
  log both run on it. `row::row0pool_tests::crash_recovery_on_the_{hash,vm}_pool` create a
  database (512 frames), reopen it with 32 frames and a 2 x 1 MiB log (so eviction, preflush
  and checkpoints all happen), and run a transactional workload (inserts, updates to and from
  BLOBs, deletes, rollbacks, purge, with a model) until one of three crashes:
  - **Lost**: everything after a random operation is lost (log flushed, some pages written,
    then the crash; no torn write);
  - **Torn**: the crash hits a random data-file write: a doublewrite block or a home page is
    torn;
  - **Checkpoint**: the crash hits a write of the flush-and-checkpoint sequence.

  Each kind runs with seeds 1..=6 on both pools. Recovery is the real startup path: the
  `recv_recovery_from_checkpoint_start` / `finish` driver over `PoolPageStore` (doublewrite
  restore first), then `TrxSys::open`, `rollback_or_clean_recovered` and purge. The test checks
  that no page fails its checksum, that an open transaction was recovered and rolled back,
  `btr_validate_index` and `fsp_validate`, that the rows and secondary keys are exactly the
  committed ones (a commit in flight at the crash may be either way), that a new transaction
  works, and that a clean shutdown and reopen needs no recovery. An off-line sweep of 96 runs
  (seeds 1..=12, torn budgets of 60 and 150 writes) passed on both pools before the seeds were
  fixed.
- **Concurrency test**: `row0pool_tests::concurrent_transactions_on_the_{hash,vm}_pool` run on a
  multi-thread runtime: a forced deadlock (one victim, rolled back whole), a forced lock wait
  timeout (statement rolled back), then 6 tasks x 30 transactions updating overlapping rows in
  random order. Every wait is under `tokio::time::timeout`; at the end purge runs, the trees and
  `fsp` validate, and every row has the value of its last committed writer.
- **Engine crash tests** (`harness/tests/engine_crash.rs`, both pools): a child process runs the
  engine through `innodb::api` (3 DML tasks on a COMPACT and a REDUNDANT table with `BLOB`s and a
  secondary index, a 5 MiB pool so that the insert buffer is used; a DDL task creating tables in
  `.ibd` files and in the system tablespace, adding indexes (DROP TABLE is off: a recovered
  half-done drop is not yet dropped as `trx_rollback_active` does); periodic full
  checkpoints) and is killed with `SIGKILL` after a random delay. The test rebuilds from the
  child's report what must be on disk (each task's commits, and possibly its commit in flight),
  restarts the engine, and checks the rows (also during the rollback of the recovered
  transactions), every index with `btr_validate_index`, every tablespace with `fsp_validate`.
- **C-oracle round trips** (`harness/tests/c_oracle_roundtrip.rs`, both pools): databases pass
  between the C engine and ours both ways, each side stopping cleanly and uncleanly (with open
  transactions); see the book's differential testing chapter. The doublewrite restore over
  `PoolPageStore` reads the area with `PageStore::read_page_raw` (raw file reads, as 1.0.6's
  `fil_io`), so the area's copies of other pages never enter the pool.
- **Bugs found by these tests** (each fixed; the crash tests fail without the fix, and bug 2 also has `row0purge_tests::purge_of_a_replaced_blob_is_idempotent_*`):
  1. Commit did not force the log (`flush_log_at_trx_commit = 1`): `Trx::commit` now flushes the
     redo log up to the commit LSN after releasing the locks.
  2. Purge freed the BLOB pages of an updated row without updating the BLOB reference in the
     undo record, so a purge repeated after a crash freed them twice (fsp corruption). It now
     frees one page per mtr and logs the new reference (`MLOG_4BYTES`), as
     `btr_free_externally_stored_field` does on the undo page in 1.0.6.
  3. `PoolPageStore` failed on a torn page (see above), so the doublewrite restore never ran over
     the pool.
  4. Rolling back a recovered transaction whose update crashed between the clustered record
     update and the BLOB writes (1.0.6 commits the record with zero BLOB references first)
     failed: `row_build_index_entry` now uses the local prefix of an unwritten BLOB column (as
     InnoDB 5.5 does; 1.0.6 asserts), and the rollback passes `RB_RECOVERY` to the B-tree for a
     recovered transaction, which makes `btr_free_externally_stored_field` skip the zero
     reference.
- **Deferred**: `get_with_hint`, vectored read-ahead, the `ib_status`
  wiring of `BufPoolStats` (P6).

### 10.1 `VmPool` (P7) notes and deviations

- **Selection.** `BufPoolConfig::pool_impl` is `Hash | VmCache | Auto` (default `Auto`, which is
  `Hash` until the 7.4 gates pass). `BufPool::new` with `VmCache` **falls back to `HashPool`
  with a logged warning** when `VmPool` cannot start (VM page larger than 16 KiB, reservation
  refused, exmap, bad VM config). This differs from 5.2, where an explicit `vmcache` request was
  meant to fail; `VmPool::new` itself still returns the error for callers that want it.
- **Arena layout.** Each arena is one reservation holding three parallel arrays indexed by slot:
  frames, `PageWord`s and descriptor indices. A segment is a buddy block of slots, so one
  allocator serves data and state. The state and descriptor arrays are never released (U7).
  Arenas default to 1 TiB, which limits a single tablespace segment to one arena: a space can grow
  to 2 TiB (segments 0..=20) with the default; larger spaces need a larger `vm.space.arena_bytes`.
  Exhaustion gives `DB_OUT_OF_FILE_SPACE`, and a failed growth is rolled back.
- **Space directory.** A two-level radix of `AtomicPtr`s (2^16 x 2^16). Regions, one per space
  id ever used, are freed only when the pool is dropped, so lookups need no reclamation. A miss or
  `create` on a page beyond the current segments grows the space on demand, but only for a space
  `fil` knows; others return `TablespaceDeleted` without reserving anything.
- **Descriptors.** The shared `PoolCore` gained an *External* layout: descriptor `b` is bound to
  the resident page's word and frame under X, and unbound at eviction. `PoolCore::try_lock`
  re-checks the binding after the CAS, so the shared flush path (which starts from descriptor
  ids) never latches one page and reads another. Guards now store their word pointer
  (`RawGuard::new_at`), so the hit path never touches the descriptor table except to read the
  descriptor index after latching. `HashPool` is unchanged (Dense layout).
- **No residency hash.** [VMC]'s resident-PID hash table is replaced by the dense descriptor
  table, as planned in 5.4; the clock hand sweeps it.
- **Eviction batch** = `max(want, min(64, n/8))` descriptors per round. Clean candidates must
  still be `MARKED` when tried X; dirty ones written in the round accept `UNLOCKED` (the
  flusher's try-S clears the mark). Clean candidates are kept X-latched across the dirty write
  (only tries are made while they are held, L-TRY).
- **`drop_space`** waits for each resident page's X latch, removes it from the flush list without
  writing, releases its memory, evicts it (v+1), then returns the space's segments to the buddy
  allocator after one `VmOps::release` of the whole data range.
- **Not done in P7:** `process_madvise` batching, exmap (stub only), and
  loom models specific to `VmPool`. The new concurrency is in the descriptor-binding check, and
  it is covered by the multi-thread conformance, cancellation and differential tests rather than
  loom. Miri runs the address-space tests over `HeapMock`; mmap-backed tests are
  `cfg(not(miri))`.
- **Dispatch.** `BufPool::get` returns a poll-forwarding enum future instead of an
  `async move { match .. }` block. This cut the enum overhead on a cache-resident hit from about
  +18% to about +5% (table below).

### 10.3 Compressed pages (phase B of the compressed-table port)

A page of a compressed space (`FSP_SPACE_FLAGS` with a nonzero `ZSSIZE`, see
[ON_DISK.md](../compat/ON_DISK.md) section 9) is resident as an uncompressed 16 KiB frame **and**
a `PageZipDes` holding its `zip_size`-byte compressed image. Both pools share the machinery in
`PoolCore` (`src/buf/pool/core.rs`), `buf0zip.rs` and the flush path.

- **Per-descriptor state.** `PoolCore::zips[b]` is `Option<ZipSlot>`: the `PageZipDes` and the
  buddy block that accounts for its bytes. It is set when the descriptor is claimed for a page of a
  compressed space (miss, `create`, prefetch) and cleared when the page leaves (eviction,
  `drop_space`, failed read). It is accessed under the page latch, like the frame (rules U1-U3):
  S for `zip()`, X for `page_and_zip_mut()`.
- **Read** (`buf_zip_read_complete`): `zip_size` bytes at `page_no * zip_size` go into the image.
  With checksums on, the image is corrupt if its stored checksum is neither
  `BUF_NO_CHECKSUM_MAGIC` nor `page_zip_calc_checksum` (no LSN check, `buf_page_is_corrupted`).
  An `INDEX` page is then decompressed into the frame (`page_zip_decompress`, `src/page/page0zip*.rs`); the other
  page types are copied to the frame (`buf_zip_decompress`), whose rest is zeroed.
- **Create**: the image is zeroed, as is the frame.
- **Flush** (`buf_flush_init_for_writing`, zip branch): the staging copy is the frame's first
  `zip_size` bytes for `ALLOCATED`/`INODE`/`IBUF_BITMAP`/`FSP_HDR`/`XDES` pages, else the image
  (`INDEX`, `ZBLOB`, `ZBLOB2`). The copy gets the newest LSN, a zero flush LSN and the
  compressed-page checksum (or `BUF_NO_CHECKSUM_MAGIC`), and `zip_size` bytes are written.
- **Doublewrite**: a compressed page takes a whole 16 KiB slot, holding its image followed by
  zeros (`buf_flush_post_to_doublewrite_buf`). The restore pass (`DblwrArea::restore_pages`)
  checks a compressed space's home page and slot with the compressed-page rule and writes back
  `zip_size` bytes. `PageStore::zip_size` tells it which spaces are compressed.
- **Buddy allocator** (`src/buf/pool/buddy.rs`, `buf0buddy`): binary buddies of 1 KiB to 16 KiB
  carved from 16 KiB chunks. **Chunks are free frames** taken out of circulation, as 1.0.6 takes
  `buf_block_t`s from the free list (`buf_buddy_alloc_from_lru`). `HashPool` takes a free frame
  (or evicts for one); `VmPool` takes a free descriptor. A chunk whose blocks are all free goes
  back to the free list at once. `BufPoolStats::zip_chunks` counts the chunks in use, and
  `pages_free + pages_data + zip_chunks` is at most the pool size. The allocator does accounting
  only: the image bytes live in the `PageZipDes` heap buffer, because `PageZipDes::data` is a
  `Box<[u8]>` owned by the codec (`src/page/page0zip.rs`). The memory charged against the pool is right; the
  bytes are not inside the frame arena.
- **Mtr**: `Mtr::zip(slot)`, `MtrPage::zip()`, `split_zip()`, `logged_zip()` and `redo_zip()`
  give phase C the image beside the frame (`BtrIo::page_zip` for the B-tree). `PageState` snapshots the compressed image with the
  frame (`snapshot_zip`), and the redo self-check (`verify_redo_group`) replays every record with
  `recv_apply_log_rec_body_page` on both images: the frame must match, and for a compressed
  `INDEX` page the compressed page too (all bytes but the FIL fields the flush maintains, plus
  `m_end` and `n_blobs`).

**Deviations from 1.0.6.**

- **No compressed-only residency.** 1.0.6 can keep only the compressed image of a page
  (`BUF_BLOCK_ZIP_PAGE`/`ZIP_DIRTY`) and evict the frame alone. Here the frame and the image are
  resident together and leave together.
- **No `unzip_LRU`.** It only chooses between evicting a frame or the whole page, which does not
  apply without compressed-only residency.
- **No `buf_buddy_relocate`.** Blocks are never moved to merge buddies; a chunk is returned when
  all its blocks are free.
- **Image bytes outside the arena** (above).
- **Recovery** of a page of a compressed space (`recv_recover_zip_page`,
  `src/log/log0recovery.rs`): the `zip_size`-byte image is checked
  (`buf_page_is_corrupted_zip`; an all-zero page was never written and is initialized by the log),
  decompressed (`buf_zip_decompress`), every record is applied to the frame and the compressed
  page (`recv_recover_page_zip`, `recv_apply_log_rec_body_page`: record inserts and deletes go
  through `page_cur_insert_rec_zip`/`page_cur_delete_rec` with the `page_zip`, the `MLOG_ZIP_*`
  records through `page_zip_apply_log_rec_body`, byte writes are mirrored to the image, and the
  LSN is stamped in both), and the image to write (`zip_image_for_write`,
  `buf_flush_init_for_writing_zip`) replaces the page. `harness/tests/c_oracle_zip_redo.rs`
  replays the C library's log onto its compressed pages and gets its pages back byte for byte.
  `PoolPageStore` reads a compressed page from the file (its image) and refreshes a resident copy
  on write.

### 10.2 Exchangeable backends and policies

- **One pool.** `Pool<B>` (`backend.rs`) implements `BufferPool` once, over a `PoolBackend` (how
  pages are found, where frames live) with an `Evictor` (`evict.rs`: `MidpointLru`, `Clock`).
  `HashPool` and `VmPool` are aliases. Sections 4 and 5 describe the backends. The free list is
  in the shared `PoolBase`, so the `Lists` mutex of 4.1 and 4.3 is now two L2 mutexes, for the
  free list and for the LRU list, never held together.
- **Lookup** is synchronous and returns the page's word, frame and descriptor (with a pin for
  the hash table). The shared code latches and checks that the frame still holds the page. A hit
  on a free latch needs no state machine; waiting and reading go through one boxed future, which
  keeps the future of a hit small.
- **Eviction round**: victims from the policy, evict the clean ones, and only if they are too few
  write the dirty ones and evict them. `VmPool` therefore no longer keeps clean candidates
  latched across the write (10.1).
- **Selection**: `BufPoolConfig::eviction` (`Auto | Lru | Clock`), and `PoolImpl::Custom` for a
  pool from outside, held as `BufPool::Custom` behind a pointer. The built-in pairings are enum
  variants of their own and keep direct calls.
- **Cost** of a resident S hit against the code before (Threadripper 3970X, Linux, ns, through
  `BufPool`): hash 217 to 202 (2 pages) and 366 to 320 (256 MiB); vmcache 133 to 137 and 241 to
  260.
- **LRU victim search** stops at `want` clean pages or at a full batch of dirty ones, whichever comes
  first, as the clock does (5.5). It used to go on for both, which in a clean pool meant walking the
  whole list for every eviction, and later until it had the clean pages, which meant the same in a
  pool full of dirty ones, with the list's mutex held. 1.0.6 limits its search by the distance from
  the tail (100 pages and a tenth of the pool at first). It rarely goes that far, because after each
  read it writes dirty pages from the tail if too few of the last 517 can be replaced
  (`buf_flush_free_margin`). Here the operation that finds a full batch of them writes it.
- **After a failed write**, the search of both policies goes on past any number of dirty pages to a
  clean one, so that pages can still be read. An operation gets the error only if no page is clean. Once
  the engine writes nothing more until its restart (`Fil::has_failed`), nobody tries to write first.

### 10.4 Benchmark results (P7)

`cargo bench --bench buf_pool`. Machine: Apple M5 Max (18 cores), 64 GiB RAM, macOS (Darwin
27.3), 16 KiB VM pages, rustc 1.89.0, criterion 0.7, release profile. The figures are the median
of two consecutive full runs whose medians agreed within 3%. The machine was shared with other
builds (load ~3.5), and the scheduler sometimes ran a whole benchmark on efficiency cores, about
2x slower; runs affected that way were discarded. Linux numbers, perf counters and the >= 16 GiB
working set of 7.3 are still to be collected.

**`hit_latency`** (one `get` + guard drop of a resident page, random order, current-thread
Tokio runtime; ns per op):

| Working set | raw array read | `HashPool` S | `VmPool` S | `HashPool` X | `VmPool` X | `HashPool` `try_get` S | `VmPool` `try_get` S |
|---|---|---|---|---|---|---|---|
| 2 pages (32 KiB) | 0.67 | 39.0 | **17.9** | 39.3 | **17.9** | 21.0 | **9.1** |
| 16 Ki pages (256 MiB) | 2.7 | 80.5 | **56.4** | 80.8 | **60.2** | 37.3 | **21.6** |

`VmPool` S fix+unfix is 54% lower than `HashPool` with a cache-resident working set and 30% lower
at 256 MiB, which is the shape of [VMC] Table 2: no hash probe, and the word's address is known
up front.

**Enum dispatch (design 2.1 / Q2, 2% gate)**, S hit through `BufPool` vs a direct call:

| Working set | `BufPool::Hash` vs `HashPool` | `BufPool::Vm` vs `VmPool` |
|---|---|---|
| 2 pages | 42.5 vs 39.0 ns (+9%) | 18.8 vs 17.9 ns (+5%) |
| 16 Ki pages | 81.6 vs 80.5 ns (+1.4%) | 57.1 vs 56.4 ns (+1.1%) |

With the poll-forwarding future, the gate is met once page accesses miss the cache. It is
**not** met for a cache-resident working set, where the whole operation costs about 18 ns and
the extra ~1 ns is the dispatch branch plus the larger future. Per 2.1, the decision between a
leaner enum and option B (generic engine) is left to P5/P8, when real B-tree descents can be
measured. This is recorded as open.

**`miss_evict`** (sequential scan of 8 Ki pages, 128 MiB in the OS page cache, through a
1 Ki-frame pool; every access is a miss plus an eviction; pages/s):

| Tasks | `HashPool` | `VmPool` |
|---|---|---|
| 1 | 66 K/s | 70 K/s |
| 4 | 178-211 K/s (noisy) | 189 K/s |

Both pools are bound by the `spawn_blocking` read path here. `VmPool` is no worse than
`HashPool` (gate 7.4(3) asks for within 10%).

**`vm_release`** (refault + release of one 64-page, 1 MiB batch):

| `VmOps` | per batch | per page |
|---|---|---|
| `mmap(MAP_FIXED)` remap (macOS default) | 36 us | 0.57 us |
| `MADV_FREE_REUSABLE` + `MADV_FREE_REUSE` | 29 us | 0.46 us |
| `HeapMock` (memset) | 4.5 us | 0.07 us |

These include refaulting 64 pages. On macOS the lazy `MADV_FREE_REUSABLE` is about 20% cheaper
than the eager remap, which stays the default because it really returns memory (resolved Q5).

