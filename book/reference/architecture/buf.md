# buf: the buffer pool and page guards

The buffer pool is the most important layer to get right: every page access in
the engine goes through it, and the classic InnoDB bug classes — leaked latches,
unbalanced fix counts, pages flushed before their redo — all originate at its
interface.

## Current state

The old pool (`buf0buf.rs`, `buf0types.rs`, `buf0lru.rs`, `buf0flu.rs`,
`buf0dblwr.rs`, `buf0rea.rs`: `BufBlock`, `Request`, `Arc<RwLock<BufBlock>>`)
was deleted in P5, together with the legacy mini-transaction and
`legacy_block_on`. The engine has one buffer pool, `buf::pool::BufPool`, an
enum over the implementations (`HashPool`, `VmPool`, `ArrayPool`, or one from outside)
that implements the `BufferPool` trait. How a pool is put together, and how
to add one, is in [Buffer pool redesign](buf-design.md#a-pool-is-put-together-from-parts). Its design is in
[Buffer pool redesign](buf-design.md) and `docs/design/buffer-pool.md`.

Pages are reached only through the mini-transaction ([mtr](mtr-log.md)):
`Mtr::get_s` / `get_x` / `create` keep the page guards in the mtr memo, and
`Mtr::page_mut(slot)` returns an `MtrPage` whose writes are redo-logged. At
commit the mtr appends its record group to the log, notes the modification
LSNs on the pages (dirty tracking, flush list) and releases the guards. The
flusher enforces the WAL rule (`RedoWal`), and `Mtr::start` reserves
room in the log (`Log::room`) with the pool as `Preflush`.

The flusher writes up to 64 pages at the same time. If some of them can't be written,
they stay in the pool as changed, and their copies in the doublewrite buffer stay too,
until these pages are durable. After such an error nothing is
written before the next start, except if the disk was full (see [os and fil](os-fil.md)).
A page that fails its checksum gives `DB_CORRUPTION` to whoever asks for it. A page into
which the insert buffer was only half merged, and which then couldn't be written, gives an
I/O error.

`BufPool::new(cfg, deps)` builds the pool the configuration selects
(`pool_impl = Hash | VmCache | Array | Auto | Custom`, `eviction = Lru | Clock | Auto`). Everything above the pool reaches it
through a `PageEnv` (`mtr::mtr0env`): `PageEnv::Pool` bundles the `BufPool`,
the log sink and the `MtrEnv` (a `PoolStack`), and each operation of the
transaction system, the row layer and the dictionary opens its own
mini-transaction on it (`PageEnv::mtr()`, which reserves room in the log with its first
latch, or `PageEnv::read()` if it only reads, which reserves none).
`PageEnv::Mem` is the in-memory page source tests use. `tests::test0pool`
builds a pool-backed environment with real files and redo log for either
implementation; the row and dictionary workloads in `row::row0pool_tests`
run on both. The same module has the end-to-end crash tests (a 32-frame pool,
so eviction and preflush run, crashed by the fault-injecting `CrashIo`
backend with lost or torn writes and recovered through `PoolPageStore`) and
a multi-thread concurrency test with deadlocks and lock wait timeouts; see
[Testing](../contributing/testing.md).

The rest of this page is the original target design; the guards it
describes are `buf::pool::{PageReadGuard, PageWriteGuard}`.

## Target design: RAII page guards

The rewrite makes the *type system* enforce the fix/latch protocol.

### Guard types

```rust,ignore
/// A buffer-fixed page with no latch. Keeps the block from being evicted.
pub struct PageFix<'p> { pool: &'p BufPool, block: BlockId }

/// Fixed + S-latched. Derefs to an immutable page frame.
pub struct PageReadGuard<'p> { fix: PageFix<'p>, /* latch token */ }

/// Fixed + X-latched. Derefs to an immutable frame; mutation goes through the mtr.
pub struct PageWriteGuard<'p> { fix: PageFix<'p>, dirty: bool, /* latch token */ }

impl Drop for PageFix<'_>        { fn drop(&mut self) { /* unfix */ } }
impl Drop for PageReadGuard<'_>  { fn drop(&mut self) { /* s-unlatch, then unfix */ } }
impl Drop for PageWriteGuard<'_> { fn drop(&mut self) { /* debug_assert!(!dirty || committed); x-unlatch; unfix */ } }
```

Properties:

1. **Release on drop, always.** A guard owns exactly one fix and at most one
   latch. Early returns, `?` and panics all release correctly. There is no public
   `latch()`/`unlatch()`/`fix()`/`unfix()` API to misuse.
2. **Frame borrows are tied to the guard.** `PageReadGuard::frame(&self) ->
   &[u8; PAGE]`. A `Record<'g>` or `Page<'g>` view borrows from the guard, so it
   cannot outlive the latch.
3. **No unlogged writes.** `PageWriteGuard` does *not* hand out `&mut [u8]`
   directly to general code. Mutation goes through an mtr-aware writer (see
   [mtr](mtr-log.md)) that writes via `mach` and appends the matching redo record,
   and that sets `dirty = true`.
4. **Dirty marking via the guard.** The `dirty` flag is what the mtr inspects at
   commit time to stamp LSNs and insert the block into the flush list. Code never
   calls "add to flush list" itself.
5. **Latch order is checked.** In debug builds each guard registers its latch level
   (e.g. tree root before leaf, left before right, `fsp` header before inode
   page) in a thread-local stack, and acquiring out of order panics.

### Acquiring guards

```rust,ignore
impl BufPool {
    pub fn fix(&self, id: PageId, mode: GetMode) -> Result<Option<PageFix<'_>>, DbErr>;
    pub fn get_s(&self, id: PageId, mode: GetMode) -> Result<Option<PageReadGuard<'_>>, DbErr>;
    pub fn get_x(&self, id: PageId, mode: GetMode) -> Result<Option<PageWriteGuard<'_>>, DbErr>;
    /// Allocate a frame for a page that is being created (no disk read).
    pub fn create(&self, id: PageId) -> Result<PageWriteGuard<'_>, DbErr>;
}
```

`GetMode` replaces the integer constants: `Always`, `IfInPool`, `PeekIfInPool`,
`NoLatch`. A miss allocates a block, io-fixes it for read, inserts it into the
page hash, drops the pool mutex, reads from `fil`, verifies the checksum, clears
the io-fix and wakes waiters, then latches as requested.

In practice most code does not call these directly: it calls
`mtr.get_s(&pool, id)` / `mtr.get_x(&pool, id)`, which acquire the guard and store
it in the mtr's memo so it is released at commit — InnoDB's "latches are held
until mtr commit" rule.

### Internals

- Frames live in large, page-aligned chunks allocated once; a `BlockId` indexes
  into them. The control block is a struct of atomics plus a per-block latch
  (`parking_lot::RawRwLock`), so the page hash and lists hold indices, not
  `Arc<RwLock<..>>`.
- A pool mutex protects the page hash and the free/LRU lists; a separate flush
  list mutex protects the flush list and is taken by mtr commit while the page is
  still X-latched, keeping the list ordered by `oldest_modification`.
- The fix count is atomic and must be zero for eviction or relocation.
- The flusher takes an S-latch (or an io-fix) on a page, checks
  `newest_modification <= log.flushed_to_disk_lsn()` — forcing the log if not —
  stamps the LSN and both checksums **big-endian into the real frame copy** being
  written, goes through the doublewrite buffer, and finally clears
  `oldest_modification` and removes the block from the flush list.

### Why not just `Arc<RwLock<Page>>`?

Because InnoDB needs (a) latches that outlive a lexical scope — held in the mtr
memo across function calls — (b) *fix without latch*, (c) latch release in an
order different from acquisition at savepoints (B+tree latch coupling), and (d)
the ability to evict a block whose `Arc` might still be referenced. Guards backed
by raw latches and explicit fix counts give all four while keeping release
automatic.

> The redesign that supersedes this target is described in
> [Buffer pool redesign: hash table and vmcache](buf-design.md).
