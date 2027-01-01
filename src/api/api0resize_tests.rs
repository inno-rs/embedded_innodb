//! The size of the buffer pool: the settings, and the call that changes it.

use std::{
    future::Future,
    pin::{Pin, pin},
    task::{Context, Waker},
    time::Duration,
};

use super::*;
use crate::{
    buf::pool::{BufferPool, GetMode, LatchMode, PoolImpl},
    innodb::innodb0types::{DbErr as InnerErr, PageId},
};
use scripted::SCRIPTED;

const MB: u64 = 1 << 20;
const PAGE: u64 = 16 << 10;

/// The sizes in pages for which the resize of [`SCRIPTED`] doesn't just work.
const WAITS: usize = 401;
const IN_PROGRESS: usize = 402;
const BUSY: usize = 403;
const FULL_DISK: usize = 404;
/// The smallest and the largest size of [`SCRIPTED`].
const MIN: usize = 320;
const MAX: usize = 1000;

mod scripted {
    use std::{
        future::{Future, pending},
        ops::RangeInclusive,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::{BUSY, FULL_DISK, IN_PROGRESS, MAX, MIN, WAITS};
    use crate::{
        buf::pool::{
            BufPool, BufPoolConfig, BufPoolStats, BufferPool, FlushReport,
            FreeFrames, GetMode, HashPool, KeptPage, LatchMode, NewPage,
            PageGuard, PoolBuilder, PoolImpl, ReadsStarted, ResizeError,
            ScanPages, ShutdownFlush,
            core::ReadHook,
            guard::{PageReadGuard, PageWriteGuard},
        },
        fil::fil0fil::Fil,
        innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId},
        mtr::mtr0stop::Stop,
    };

    /// A pool that says it has another size. The size decides how a resize ends.
    #[derive(Debug)]
    struct Scripted {
        pool: HashPool,
        size: AtomicUsize,
    }

    pub(super) const SCRIPTED: PoolImpl = PoolImpl::Custom(PoolBuilder {
        name: "scripted",
        build: |cfg: BufPoolConfig, deps| {
            let size = AtomicUsize::new(cfg.n_frames);
            let pool = HashPool::new(cfg, deps)?;
            Ok(BufPool::custom(Scripted { pool, size }))
        },
    });

    /// Methods that the pool inside does.
    macro_rules! inside {
        (
            $p:lifetime
            async { $( fn $a:ident($($x:ident: $xt:ty),*) -> $r:ty; )* }
            sync { $( fn $s:ident($($y:ident: $yt:ty),*) -> $t:ty; )* }
        ) => {
            $( fn $a<$p>(&$p self, $($x: $xt),*)
                -> impl Future<Output = $r> + Send + $p {
                self.pool.$a($($x),*)
            } )*
            $( fn $s(&self, $($y: $yt),*) -> $t { self.pool.$s($($y),*) } )*
        };
    }

    impl BufferPool for Scripted {
        inside! {
            'p
            async {
                fn get(id: PageId, latch: LatchMode, mode: GetMode)
                    -> Result<Option<PageGuard<'p>>, DbErr>;
                fn get_owned(id: PageId, latch: LatchMode, mode: GetMode)
                    -> Result<Option<PageGuard<'static>>, DbErr>;
                fn create(id: PageId) -> Result<PageWriteGuard<'p>, DbErr>;
                fn keep(id: PageId, latch: LatchMode, may_wait: bool)
                    -> Result<KeptPage<'p>, DbErr>;
                fn flush_list_up_to(lsn: Lsn, max_pages: usize)
                    -> Result<FlushReport, DbErr>;
                fn preflush(lsn: Lsn, sync: bool) -> Result<bool, DbErr>;
                fn reserve(n: usize, may_wait: bool) -> Result<FreeFrames<'p>, DbErr>;
                fn ensure_free(n: usize) -> Result<usize, DbErr>;
                fn flush_all() -> Result<(), DbErr>;
                fn drop_space(space: SpaceId) -> Result<(), DbErr>;
                fn read_ahead(ids: Vec<PageId>, scan: Option<&'p ScanPages>)
                    -> ReadsStarted;
                fn wait_io_idle() -> ();
                fn shutdown(mode: ShutdownFlush) -> Result<(), DbErr>;
            }
            sync {
                fn try_new(id: PageId, frames: &mut FreeFrames<'_>)
                    -> Result<NewPage<'_>, Stop>;
                fn try_read(id: PageId, has_waited: bool)
                    -> Result<PageReadGuard<'_>, Stop>;
                fn spin_for(
                    id: PageId, latch: LatchMode, has_waited: bool,
                    end: std::time::Instant
                ) -> bool;
                fn used(g: &PageReadGuard<'_>, for_rows: bool) -> ();
                fn try_get(id: PageId, latch: LatchMode)
                    -> Result<PageGuard<'_>, Stop>;
                fn peek(id: PageId) -> bool;
                fn prefetch(ids: &[PageId]) -> ();
                fn read_ahead_limit() -> usize;
                fn has_budgets() -> bool;
                fn is_large(n_leaves: usize) -> bool;
                fn begin_scan(n_leaves: usize) -> Option<ScanPages>;
                fn now_ms() -> u32;
                fn set_read_hook(hook: Option<Arc<dyn ReadHook>>) -> ();
                fn note_modifications(
                    pages: &mut dyn Iterator<Item = &mut PageWriteGuard<'_>>,
                    start: Lsn, end: Lsn
                ) -> ();
                fn modify_clock_inc(g: &PageWriteGuard<'_>) -> ();
                fn oldest_modification() -> Option<Lsn>;
                fn fil() -> &Arc<Fil>;
                fn space_added(space: SpaceId, pages: u32)
                    -> Result<(), DbErr>;
                fn space_extended(space: SpaceId, pages: u32)
                    -> Result<(), DbErr>;
                fn space_zip_size(space: SpaceId) -> Option<usize>;
                fn set_lru_old_blocks_pct(old_pct: usize) -> usize;
                fn set_lru_block_access_recency(ms: u32) -> ();
                fn set_max_dirty_pages_pct(pct: usize) -> ();
                fn debug_check_quiescent() -> ();
            }
        }

        fn stats(&self) -> BufPoolStats {
            let pages_total = self.size.load(Ordering::SeqCst);
            BufPoolStats { pages_total, ..self.pool.stats() }
        }

        fn resize_limits(&self) -> Result<RangeInclusive<usize>, ResizeError> {
            Ok(MIN..=MAX)
        }

        async fn resize(&self, n_pages: usize) -> Result<(), ResizeError> {
            match n_pages {
                WAITS => pending().await,
                IN_PROGRESS => Err(ResizeError::InProgress),
                BUSY => Err(ResizeError::Busy { missing: 7 }),
                FULL_DISK => Err(ResizeError::Write(DbErr::OutOfFileSpace)),
                MIN..=MAX => {
                    self.size.store(n_pages, Ordering::SeqCst);
                    Ok(())
                }
                _ => Err(ResizeError::OutOfRange { min: MIN, max: MAX }),
            }
        }
    }
}

fn config_in(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c
}

async fn start(dir: &std::path::Path, pool: PoolImpl) -> Engine {
    let c = config_in(dir);
    Engine::startup_with_pool(c, None, Some(pool)).await.unwrap()
}

/// `buffer_pool_size`, the pages of the pool, and the two limits of the
/// insert buffer that come from them.
fn sizes(e: &Engine) -> (CfgValue, i64, (usize, usize)) {
    (
        e.cfg_get("buffer_pool_size").unwrap(),
        e.status_get_i64("buffer_pool_current_size").unwrap(),
        e.srv().unwrap().ibuf.pool_limits(),
    )
}

#[test]
fn settings() {
    let mut c = Config::new();
    let max = |c: &Config| c.get("buffer_pool_size_max").unwrap();
    // Not set, it follows the size.
    assert_eq!(max(&c), CfgValue::Ulint(8 * MB));
    c.set_int("buffer_pool_size", 6 * MB).unwrap();
    assert_eq!(max(&c), CfgValue::Ulint(6 * MB));
    let r = c.set_int("buffer_pool_size_max", 5 * MB - 1);
    assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    for kind in ["auto", "hash", "vmcache", "vm", "array"] {
        c.set_text("buffer_pool_impl", kind).unwrap();
    }
    for wrong in ["", "Hash", "clock"] {
        let r = c.set_text("buffer_pool_impl", wrong);
        assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    }
    for name in ["buffer_pool_size_max", "buffer_pool_impl"] {
        assert!(!Config::get_all().contains(&name));
    }
    // After the start it is fixed.
    c.mark_started();
    c.set_resized(5 * MB);
    assert_eq!(max(&c), CfgValue::Ulint(6 * MB));
    let r = c.set_int("buffer_pool_size_max", 9 * MB);
    assert_eq!(r.unwrap_err(), DbErr::Readonly);
    let r = c.set_text("buffer_pool_impl", "hash");
    assert_eq!(r.unwrap_err(), DbErr::Readonly);
}

/// The start refuses a maximum below the size before it touches a file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_maximum_below_the_size_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    c.set_int("buffer_pool_size_max", 8 * MB - 1).unwrap();
    let e = Engine::startup(c.clone(), None).await.err().unwrap();
    assert_eq!(e, DbErr::InvalidInput);
    assert_eq!(
        e.context().unwrap(),
        "buffer_pool_size_max (8388607) is smaller than buffer_pool_size \
         (8388608)"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    c.set_int("buffer_pool_size_max", 8 * MB).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The variable chooses the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kind_of_pool() {
    if std::env::var("INNODB_POOL_IMPL").is_ok() {
        // It is stronger than the setting.
        return;
    }
    let kinds = [("hash", "Hash"), ("vmcache", "Vm"), ("array", "Array")];
    for (kind, want) in kinds {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config_in(dir.path());
        c.set_text("buffer_pool_impl", kind).unwrap();
        let e = Engine::startup(c, None).await.unwrap();
        let pool = format!("{:?}", e.srv().unwrap().stack.pool);
        assert!(pool.starts_with(want), "{kind}: {pool}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// A resize changes what is computed from the size, and nothing else does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resize_changes_the_size() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), SCRIPTED).await;
    assert_eq!(sizes(&e), (CfgValue::Ulint(8 * MB), 512, (256, 512)));
    let limits = e.buffer_pool_limits().unwrap();
    assert_eq!(limits, 5 * MB..=MAX as u64 * PAGE);

    // A part of a page doesn't count, but it stays in the variable, as at
    // the start.
    let bytes = 600 * PAGE + PAGE - 1;
    e.resize_buffer_pool(bytes).await.unwrap();
    let resized = (CfgValue::Ulint(bytes), 600, (300, 600));
    assert_eq!(sizes(&e), resized);
    let r = e.cfg_set("buffer_pool_size", CfgValue::Ulint(8 * MB));
    assert_eq!(r.unwrap_err(), DbErr::Readonly);

    let range = ResizeError::OutOfRange { min: MIN, max: MAX };
    for (pages, code, why) in [
        (IN_PROGRESS, DbErr::Fail, ResizeError::InProgress),
        (BUSY, DbErr::LockWaitTimeout, ResizeError::Busy { missing: 7 }),
        (
            FULL_DISK,
            DbErr::OutOfFileSpace,
            ResizeError::Write(InnerErr::OutOfFileSpace),
        ),
        (MIN - 1, DbErr::InvalidInput, range.clone()),
        (MAX + 1, DbErr::InvalidInput, range),
    ] {
        let r = e.resize_buffer_pool(pages as u64 * PAGE).await;
        let r = r.unwrap_err();
        assert_eq!((r.code(), r.resize_error()), (code, Some(&why)));
        assert_eq!(sizes(&e), resized, "{why:?}");
    }
    // The smallest size is that of the variable.
    e.resize_buffer_pool(5 * MB).await.unwrap();
    assert_eq!(sizes(&e), (CfgValue::Ulint(5 * MB), 320, (160, 320)));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A shutdown doesn't wait for a resize, whether somebody polls it or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_ends_a_resize() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), SCRIPTED).await;
    let waits = WAITS as u64 * PAGE;
    let before = sizes(&e);
    let poll = |f: Pin<&mut dyn Future<Output = Result<()>>>| {
        f.poll(&mut Context::from_waker(Waker::noop())).is_pending()
    };
    // One that is dropped changes nothing.
    {
        let mut dropped = pin!(e.resize_buffer_pool(waits));
        assert!(poll(dropped.as_mut()));
    }
    assert_eq!(sizes(&e), before);

    let mut kept = pin!(e.resize_buffer_pool(waits));
    assert!(poll(kept.as_mut()));
    let other = e.clone();
    let task =
        tokio::spawn(async move { other.resize_buffer_pool(waits).await });
    let shutdown = e.clone().shutdown(ShutdownMode::Normal);
    let limit = Duration::from_secs(60);
    tokio::time::timeout(limit, shutdown).await.unwrap().unwrap();

    let later = e.resize_buffer_pool(6 * MB).await;
    let kept = tokio::time::timeout(limit, kept).await.unwrap();
    let task = tokio::time::timeout(limit, task).await.unwrap();
    for r in [kept, task.unwrap(), later] {
        let r = r.unwrap_err();
        assert_eq!(r, DbErr::Interrupted);
        assert_eq!(r.resize_error(), Some(&ResizeError::ShuttingDown));
    }
    assert_eq!(e.buffer_pool_limits().unwrap_err(), DbErr::Interrupted);
}

/// A pool with a fixed size says so before and after the shutdown. An engine
/// that isn't started has no pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_supported() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), PoolImpl::Hash).await;
    let after = e.clone();
    for (e, shut_down) in [(e, false), (after, true)] {
        // The current size, too.
        for bytes in [0, 8 * MB, u64::MAX] {
            let r = e.resize_buffer_pool(bytes).await.unwrap_err();
            assert_eq!(r, DbErr::Unsupported);
            assert_eq!(r.resize_error(), Some(&ResizeError::NotSupported));
        }
        let r = e.buffer_pool_limits().unwrap_err();
        assert_eq!(r, DbErr::Unsupported);
        if !shut_down {
            e.shutdown(ShutdownMode::Normal).await.unwrap();
        }
    }
    let e = Engine::detached(Config::new());
    let resize = e.resize_buffer_pool(8 * MB).await.unwrap_err();
    for r in [resize, e.buffer_pool_limits().unwrap_err()] {
        assert_eq!((r.code(), r.resize_error()), (DbErr::Error, None));
    }
}

// ---------------------------------------------------------------------
// The pool that can really be resized
// ---------------------------------------------------------------------

/// An engine with the vmcache pool of 8 MiB, which can have 32 MiB.
async fn start_vm(dir: &std::path::Path) -> Engine {
    let mut c = config_in(dir);
    c.set_text("data_file_path", "ibdata1:32M:autoextend").unwrap();
    c.set_int("buffer_pool_size_max", 32 * MB + PAGE - 1).unwrap();
    let pool = Some(PoolImpl::VmCache);
    Engine::startup_with_pool(c, None, pool).await.unwrap()
}

/// Inserts the rows `ids`, two or three to a page.
async fn insert(e: &Engine, ids: std::ops::Range<u32>) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    for id in ids {
        let mut row = c.clust_read_tuple_create();
        row.write_u32(0, id).unwrap();
        row.col_set_value(1, Some(&[id as u8; 6000])).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// The table has the rows `0..n`, unchanged.
async fn check(e: &Engine, n: u32) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut row = c.clust_read_tuple_create();
    for id in 0..n {
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.read_u32(0).unwrap(), Some(id));
        assert_eq!(row.col_get_value(1).unwrap(), Some(&[id as u8; 6000][..]));
        assert_eq!(c.next().await.is_ok(), id + 1 < n);
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// Rows survive a growing and a shrinking pool, also the changed ones that
/// have to be written for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_vmcache_pool_grows_and_shrinks() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_vm(dir.path()).await;
    assert_eq!(e.buffer_pool_limits().unwrap(), 5 * MB..=32 * MB);
    e.database_create("db").await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 6000).unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();

    let data_pages = || e.status_get_i64("buffer_pool_data_pages").unwrap();
    e.resize_buffer_pool(32 * MB).await.unwrap();
    assert_eq!(sizes(&e), (CfgValue::Ulint(32 * MB), 2048, (1024, 2048)));
    insert(&e, 0..2000).await;
    assert!(data_pages() > 512, "it has no more pages than before");
    e.resize_buffer_pool(5 * MB).await.unwrap();
    assert_eq!(sizes(&e), (CfgValue::Ulint(5 * MB), 320, (160, 320)));
    assert!(data_pages() <= 320);
    check(&e, 2000).await;
    insert(&e, 2000..2100).await;

    for bytes in [5 * MB - 1, 33 * MB] {
        let r = e.resize_buffer_pool(bytes).await.unwrap_err();
        let range = ResizeError::OutOfRange { min: 320, max: 2048 };
        assert_eq!(r.resize_error(), Some(&range));
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_vm(dir.path()).await;
    check(&e, 2100).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Pages in use keep a shrink from ending: a dropped one, one that gives up,
/// and one that a shutdown ends. Meanwhile there can't be another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shrink_of_the_vmcache_pool_waits() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_vm(dir.path()).await;
    let srv = e.srv().unwrap().clone();
    // Pages that nobody else needs. Of the 512, 192 would have to go.
    let mut held = Vec::new();
    for page_no in 1000..1400 {
        let id = PageId { space_id: 0, page_no };
        let page = srv.stack.pool.get(id, LatchMode::Shared, GetMode::Always);
        held.push(page.await.unwrap());
    }
    let before = sizes(&e);
    {
        let mut first = pin!(e.resize_buffer_pool(5 * MB));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        // This comes before the check of the size.
        for bytes in [0, 5 * MB, 8 * MB, 16 * MB, u64::MAX] {
            let r = e.resize_buffer_pool(bytes).await.unwrap_err();
            assert_eq!(r.resize_error(), Some(&ResizeError::InProgress));
        }
        assert_eq!(sizes(&e), before);
    }
    assert_eq!(sizes(&e), before);
    let r = e.resize_buffer_pool(5 * MB).await.unwrap_err();
    assert_eq!(r, DbErr::LockWaitTimeout);
    assert_eq!(r.resize_error(), Some(&ResizeError::Busy { missing: 80 }));
    assert_eq!(sizes(&e), before);

    let other = e.clone();
    let shrink =
        tokio::spawn(async move { other.resize_buffer_pool(5 * MB).await });
    let in_progress = Some(&ResizeError::InProgress);
    while e.resize_buffer_pool(0).await.unwrap_err().resize_error()
        != in_progress
    {
        tokio::task::yield_now().await;
    }
    // The shrink would give up by itself after 10 seconds.
    let limit = Duration::from_secs(8);
    let shutdown = e.shutdown(ShutdownMode::Normal);
    tokio::time::timeout(limit, shutdown).await.unwrap().unwrap();
    let r = shrink.await.unwrap().unwrap_err();
    assert_eq!(r.resize_error(), Some(&ResizeError::ShuttingDown));
    assert_eq!(srv.stack.pool.stats().pages_total, 512);
    drop(held);
}
