# buf: the buffer pool and page guards

The buffer pool is the most important layer to get right: every page access in
the engine goes through it, and the classic InnoDB bug classes — leaked latches,
unbalanced fix counts, pages flushed before their redo — all originate at its
interface.

## Current state

Files: `buf0buf.rs` (pool, page hash, get/create/free), `buf0types.rs` (`BufPage`,
`BufBlock`, `BufChunk`, `Request`), `buf0lru.rs` (free and LRU lists with midpoint
insertion and old-ratio maintenance), `buf0flu.rs` (flush list, batches,
neighbour flushing), `buf0dblwr.rs` (doublewrite buffer), `buf0rea.rs` (page reads).

The page access interface is:

```rust,ignore
pub struct Request<'a> {
    pub rw_latch: ReadWriteLatch,   // SLatch | XLatch | NoLatch
    pub page_id: PageId,
    pub mode: usize,                // BUF_GET_ALWAYS | BUF_GET_IF_IN_POOL | BUF_GET_NO_LATCH
    pub mtr: &'a mut Mtr,
}

impl BufPool {
    pub fn get(&self, request: Request) -> Option<Arc<RwLock<BufBlock>>>;
}
```

`BufBlock` bundles the control data (`BufPage`), a raw `frame: *mut u8`, and a
separate `parking_lot::RwLock<()>` used as the *page latch*. Observations that
drive the rewrite:

- **Two locks, one meaning unclear.** The block is wrapped in a
  `std::sync::RwLock` *and* has a frame latch. Callers lock the outer `RwLock` to
  reach metadata, but page contents are reached through
  `BufBlock::get_page_frame(&self)`, which builds a `&mut [u8; PAGE]` from `&self` —
  aliasing that the borrow checker cannot see.
- **Latches are acquired but never released.** `get` calls
  `frame_s_latch()`/`frame_x_latch()` via `raw().lock_shared()/lock_exclusive()`
  and pushes `MemoSlot::PageFix(page_id, mode)` to the mtr, but
  `Mtr::memo_slot_release` and `Mtr::commit` are TODO stubs, so nothing ever
  unlocks the frame latch.
- **The buffer fix is not taken.** `get` calls the `buf_page_io_fix_count()`
  getter where an increment was intended; `fix_dec` exists but nothing pairs it.
- **The miss path is broken.** On a page-hash miss the block returned by
  `init_for_read` is read from disk, but the function continues with the original
  (empty) hash lookup result and panics on it.
- **Flush stamps a scratch page.** `BufFlush::write_block_low` forces the log up to
  the page's newest LSN (good: WAL), but then calls `init_for_writing` on a fresh
  `RawPage` instead of the block's frame, and `init_for_writing` writes the LSN and
  checksum little-endian using CRC32 — neither matches 1.0.6.
- Shared components are wired as `Arc<Mutex<...>>` (`BufLRU`, `BufFlush`, `BufRea`,
  `Fil`), with `unsafe impl Send/Sync for BufPool`.

The LRU list logic (midpoint insertion, old sublist ratio, "too old" checks) and
the doublewrite batching are worth keeping; the access path and ownership model
are rewritten.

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
