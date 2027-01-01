# buf: the buffer pool and page guards

The buffer pool is the most important layer to get right: every page access in
the engine goes through it, and the classic InnoDB bug classes — leaked latches,
unbalanced pin counts, pages flushed before their redo — all originate at its
interface.

The chapters [The buffer pool](../buffer-pool.html) and [Finding a page](../translation.html)
explain the ideas. This page is about how the rest of the engine uses the pool, and
[the three pools](buf-design.md) is about what is inside of it.

## One pool, several implementations

The engine has one buffer pool, `buf::pool::BufPool`. It is an enum over the
implementations (`HashPool`, `VmPool`, `ArrayPool`, or one from outside) that implements the
`BufferPool` trait.

`BufPool::new(cfg, deps)` builds the pool that the configuration selects
(`pool_impl = Hash | VmCache | Array | Auto | Custom`, `eviction = Lru | Clock | Auto`).

## The guards

Whoever gets a page gets a guard, `PageReadGuard` or `PageWriteGuard`
(`src/buf/pool/guard.rs`). The guard holds the latch, which also keeps the page in the pool,
and gives it back when it is dropped, also after an error. A `PageReadGuard` has no
way to write, so a write under a shared latch doesn't compile. Guards can be held across an
`.await` and can move to another thread.

`GetMode` says what happens if the page isn't in the pool: `Always` reads it, and `IfInPool`
returns nothing.

## The way to a page

Pages are reached only through the mini-transaction ([mtr](mtr-log.md)):
`Mtr::get_s` / `get_x` / `create` keep the page guards in the mtr memo, and
`Mtr::page_mut(slot)` returns an `MtrPage` whose writes are redo-logged. At
commit the mtr appends its record group to the log, notes the modification
LSNs on the pages (dirty tracking, flush list) and releases the guards. The
flusher enforces the WAL rule (`RedoWal`). The first latch of an mtr reserves
room in the log (`Log::room`), with the pool as `Preflush`.

Everything above the pool reaches it
through a `PageEnv` (`mtr::mtr0env`): `PageEnv::Pool` bundles the `BufPool`,
the log sink and the `MtrEnv` (a `PoolStack`), and each operation of the
transaction system, the row layer and the dictionary opens its own
mini-transaction on it (`PageEnv::mtr()`, which reserves room in the log with its first
latch, or `PageEnv::read()` if it only reads, which reserves none).
`PageEnv::Mem` is the in-memory page source tests use.

## Writing pages back

The flusher writes up to 64 pages at the same time, or up to 128 if the log needs room. If some of them can't be written,
they stay in the pool as changed, and their copies in the doublewrite buffer stay too,
until these pages are durable. After such an error nothing is
written before the next start, except if the disk was full (see [os and fil](os-fil.md)).
A page that fails its checksum gives `DB_CORRUPTION` to whoever asks for it. A page into
which the insert buffer was only half merged, and which then couldn't be written, gives an
I/O error.

## Tests

`tests::test0pool`
builds a pool-backed environment with real files and redo log for either
implementation; the row and dictionary workloads in `row::row0pool_tests`
run on both. The same module has the end-to-end crash tests (a 32-frame pool,
so eviction and preflush run, crashed by the fault-injecting `CrashIo`
backend with lost or torn writes and recovered through `PoolPageStore`) and
a multi-thread concurrency test with deadlocks and lock wait timeouts; see
[Testing](../contributing/testing.md).
