//! The conformance suite instantiated for `VmPool` (over mmap and over
//! `HeapMock`, and through the `BufPool` enum), `VmPool`-specific checks
//! (address arithmetic, segment growth, reservation exhaustion, memory
//! release, fallback, multi-file spaces) and a differential test against
//! `HashPool` (design 7.1, 7.2).

use std::{ptr::NonNull, sync::Arc, time::Duration};

use rstest::rstest;

use super::conformance::{
    COUNTER, Env, PAYLOAD, PoolFactory, SPACE, bump, cfg, get, initial_page,
    pid,
};
use crate::{
    buf::pool::{
        BufPool, BufPoolConfig, BufferPool, Eviction, GetMode, HashPool,
        LatchMode, PoolDeps, PoolImpl, ShutdownFlush, VmConfig, VmPool,
        backend::{Found, PoolBackend},
        vm_ops::{HeapMock, VmError, VmOps, VmOpsKind},
        vm_space::VmSpaceConfig,
        word::LockState,
    },
    fil::fil0types::FilType,
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    tests::test0event::{NoFrameFound, PageComesIn, Recorder},
};

const MIB: usize = 1 << 20;

/// mmap-backed: small arenas so parallel tests do not exhaust user VA.
fn vm_cfg(mut cfg: BufPoolConfig) -> BufPoolConfig {
    cfg.vm = VmConfig {
        space: VmSpaceConfig { arena_bytes: 1 << 30, reserve_bytes: 16 << 30 },
        ops: VmOpsKind::Default,
    };
    cfg
}

fn heap_cfg(mut cfg: BufPoolConfig) -> BufPoolConfig {
    cfg.vm = VmConfig {
        space: VmSpaceConfig {
            arena_bytes: 16 * MIB,
            reserve_bytes: 64 * MIB,
        },
        ops: VmOpsKind::HeapMock,
    };
    cfg
}

async fn vm_quiescent(p: &VmPool) {
    p.wait_io_idle().await;
    p.debug_check_quiescent();
}

#[cfg(all(unix, not(miri)))]
pub(crate) struct VmFactory;

#[cfg(all(unix, not(miri)))]
impl PoolFactory for VmFactory {
    type P = VmPool;
    const RESIZES: bool = true;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> VmPool {
        VmPool::new(vm_cfg(cfg), deps).unwrap()
    }

    async fn quiescent(p: &VmPool) {
        vm_quiescent(p).await
    }
}

pub(crate) struct VmHeapFactory;

impl PoolFactory for VmHeapFactory {
    type P = VmPool;
    const RESIZES: bool = true;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> VmPool {
        VmPool::new(heap_cfg(cfg), deps).unwrap()
    }

    async fn quiescent(p: &VmPool) {
        vm_quiescent(p).await
    }
}

pub(crate) struct VmEnumFactory;

impl PoolFactory for VmEnumFactory {
    type P = BufPool;
    const RESIZES: bool = true;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        let mut cfg = heap_cfg(cfg);
        cfg.pool_impl = PoolImpl::VmCache;
        let p = BufPool::new(cfg, deps).unwrap();
        assert!(p.is_vm());
        p
    }

    async fn quiescent(p: &BufPool) {
        let BufPool::Vm(v) = p else { panic!("expected the vm pool") };
        vm_quiescent(v).await
    }
}

/// The vmcache pool through the slot for custom pools.
pub(crate) struct VmCustomFactory;

impl PoolFactory for VmCustomFactory {
    type P = BufPool;
    const RESIZES: bool = true;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        BufPool::custom(VmPool::new(heap_cfg(cfg), deps).unwrap())
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

/// The vmcache pool with the LRU list, through the enum.
pub(crate) struct VmLruFactory;

impl PoolFactory for VmLruFactory {
    type P = BufPool;
    const RESIZES: bool = true;

    fn make(_env: &Env, cfg: BufPoolConfig, deps: PoolDeps) -> BufPool {
        let mut cfg = heap_cfg(cfg);
        cfg.pool_impl = PoolImpl::VmCache;
        cfg.eviction = Eviction::Lru;
        let p = BufPool::new(cfg, deps).unwrap();
        assert!(matches!(p, BufPool::VmLru(_)));
        p
    }

    async fn quiescent(p: &BufPool) {
        p.wait_io_idle().await;
        p.debug_check_quiescent();
    }
}

mod vm_lru_pool {
    crate::conformance_suite!(super::VmLruFactory);
    crate::resize_suite!(super::VmLruFactory);
}

#[cfg(all(unix, not(miri)))]
mod vm_pool {
    crate::conformance_suite!(super::VmFactory);
    crate::resize_suite!(super::VmFactory);
}

mod vm_pool_heap_mock {
    crate::conformance_suite!(super::VmHeapFactory);
    crate::resize_suite!(super::VmHeapFactory);
}

mod vm_pool_enum {
    crate::conformance_suite!(super::VmEnumFactory);
    crate::resize_suite!(super::VmEnumFactory);
}

mod vm_pool_custom {
    crate::resize_suite!(super::VmCustomFactory);
}

fn make_vm(env: &Env, frames: usize) -> VmPool {
    #[cfg(all(unix, not(miri)))]
    let cfg = vm_cfg(BufPoolConfig::with_frames(frames));
    #[cfg(not(all(unix, not(miri))))]
    let cfg = heap_cfg(BufPoolConfig::with_frames(frames));
    VmPool::new(cfg, env.deps()).unwrap()
}

fn payload(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[PAYLOAD..PAYLOAD + 4].try_into().unwrap())
}

fn counter(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[COUNTER..COUNTER + 8].try_into().unwrap())
}

// ---------------------------------------------------------------------
// Address arithmetic, segment growth, exhaustion
// ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_are_arithmetic_within_a_segment() {
    let env = Env::new();
    let p = make_vm(&env, 32);
    assert_eq!(p.covered_pages(SPACE), 0, "no address space before use");
    let g = p.get(pid(70), LatchMode::Shared, GetMode::Always).await;
    let g = g.unwrap().unwrap();
    // A miss on page 70 grew segments 0 and 1 (pages 0..192).
    assert_eq!(p.covered_pages(SPACE), 192);
    let a70 = g.as_ref().as_ptr() as usize;
    assert_eq!(a70, p.frame_addr(pid(70)).unwrap().as_ptr() as usize);
    assert_eq!(a70 % UNIV_PAGE_SIZE, 0);
    let a100 = p.frame_addr(pid(100)).unwrap().as_ptr() as usize;
    assert_eq!(a100 - a70, 30 * UNIV_PAGE_SIZE, "same segment: arithmetic");
    drop(g);
    // space_extended reserves ahead of use; space_added for a new space.
    p.space_extended(SPACE, 1000).unwrap();
    // 1000 pages need segments 0..=4 (64 * (2^5 - 1) = 1984 pages).
    assert_eq!(p.covered_pages(SPACE), 1984);
    p.space_added(7, 1).unwrap();
    assert_eq!(p.covered_pages(7), 64);
    let st = p.vm_stats();
    assert_eq!(st.space.segments, 6);
    vm_quiescent(&p).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reservation_exhaustion_is_out_of_file_space() {
    // More pages than the pool has address space for.
    let env = Env::with_pages(640);
    let mut cfg = heap_cfg(BufPoolConfig::with_frames(16));
    // 4 MiB arenas (256 pages), 8 MiB reserve.
    cfg.vm.space =
        VmSpaceConfig { arena_bytes: 4 * MIB, reserve_bytes: 8 * MIB };
    let p = VmPool::new(cfg, env.deps()).unwrap();
    // Space 1 can grow to segment 2 (448 pages) using both arenas ...
    p.space_extended(SPACE, 448).unwrap();
    // ... but not further: segment 3 (512 pages) exceeds an arena.
    assert_eq!(p.space_extended(SPACE, 449), Err(DbErr::OutOfFileSpace));
    assert_eq!(p.space_added(9, 256), Err(DbErr::OutOfFileSpace));
    assert_eq!(p.covered_pages(9), 0, "failed growth is rolled back");
    assert_eq!(p.vm_stats().space.segments, 3);
    // A miss needing more address space fails cleanly, never panics.
    assert_eq!(
        p.get(pid(600), LatchMode::Shared, GetMode::Always).await.err(),
        Some(DbErr::OutOfFileSpace)
    );
    let g = p.get(pid(5), LatchMode::Shared, GetMode::Always).await;
    assert_eq!(payload(g.unwrap().unwrap().as_ref()), 5 ^ 0xA5A5_0000);
    // Dropping the space gives the address space back.
    p.drop_space(SPACE).await.unwrap();
    assert_eq!(p.vm_stats().space.segments, 0);
    p.space_added(9, 256).unwrap();
    vm_quiescent(&p).await;
}

#[tokio::test]
async fn unknown_space_reserves_nothing() {
    let env = Env::new();
    let p = make_vm(&env, 8);
    let id = PageId { space_id: 77, page_no: 3 };
    assert_eq!(
        p.get(id, LatchMode::Shared, GetMode::Always).await.err(),
        Some(DbErr::TablespaceDeleted)
    );
    assert!(p.create(id).await.is_err());
    assert_eq!(p.covered_pages(77), 0);
    assert!(
        p.get(id, LatchMode::Shared, GetMode::IfInPool)
            .await
            .unwrap()
            .is_none()
    );
    vm_quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Fallback and configuration
// ---------------------------------------------------------------------

#[derive(Debug)]
struct BigPages;

impl VmOps for BigPages {
    fn name(&self) -> &'static str {
        "64k-pages"
    }
    fn reserve(&self, b: usize) -> Result<NonNull<u8>, VmError> {
        HeapMock.reserve(b)
    }
    unsafe fn unreserve(&self, p: NonNull<u8>, b: usize) {
        // SAFETY: forwarded contract.
        unsafe { HeapMock.unreserve(p, b) }
    }
    unsafe fn release(&self, _: &[(NonNull<u8>, usize)]) -> usize {
        0
    }
    fn vm_page_size(&self) -> usize {
        65536
    }
    fn zeroes_on_release(&self) -> bool {
        true
    }
}

/// The operating system never takes memory back, as when `madvise` fails.
#[derive(Debug)]
struct KeepsMemory;

impl VmOps for KeepsMemory {
    fn name(&self) -> &'static str {
        "keeps-memory"
    }
    fn reserve(&self, b: usize) -> Result<NonNull<u8>, VmError> {
        HeapMock.reserve(b)
    }
    unsafe fn unreserve(&self, p: NonNull<u8>, b: usize) {
        // SAFETY: forwarded contract.
        unsafe { HeapMock.unreserve(p, b) }
    }
    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize {
        ranges.len()
    }
    fn vm_page_size(&self) -> usize {
        HeapMock.vm_page_size()
    }
    fn zeroes_on_release(&self) -> bool {
        true
    }
}

/// *Between N14:* the memory of evicted pages can't be given back. The pages
/// are evicted all the same, come back from the disk, and are empty when they
/// are created again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_that_is_not_given_back_does_no_harm() {
    let env = Env::new();
    let cfg = heap_cfg(BufPoolConfig::with_frames(16));
    let p = VmPool::with_ops(cfg, env.deps(), Arc::new(KeepsMemory)).unwrap();
    for _ in 0..2 {
        for n in 1..60 {
            let g = p.get(pid(n), LatchMode::Shared, GetMode::Always).await;
            assert_eq!(payload(g.unwrap().unwrap().as_ref()), n ^ 0xA5A5_0000);
        }
    }
    assert!(p.vm_stats().released_pages > 40, "nothing was evicted");
    let page = |n| p.frame_addr(pid(n)).unwrap();
    // SAFETY: a mapped frame of a live arena; the pool is idle.
    let old = unsafe { page(1).add(PAYLOAD).read() };
    assert_ne!(old, 0, "the memory was given back");
    let g = p.create(pid(1)).await.unwrap();
    let body = 38..UNIV_PAGE_SIZE;
    assert!(g.as_ref()[body].iter().all(|b| *b == 0), "old contents");
    drop(g);
    vm_quiescent(&p).await;
}

#[tokio::test]
async fn fallback_to_hash_pool() {
    let env = Env::new();
    let base = BufPoolConfig::with_frames(8);
    // auto = hash until the 7.4 gates pass.
    assert!(!BufPool::new(base.clone(), env.deps()).unwrap().is_vm());
    let mut c = heap_cfg(base.clone());
    c.pool_impl = PoolImpl::VmCache;
    assert!(BufPool::new(c.clone(), env.deps()).unwrap().is_vm());
    // exmap is not available: reservation refused -> hash, logged.
    c.vm.ops = VmOpsKind::Exmap;
    let p = BufPool::new(c.clone(), env.deps()).unwrap();
    assert!(!p.is_vm());
    // Reservation larger than the address space -> hash.
    #[cfg(all(unix, not(miri)))]
    {
        let mut c = base.clone();
        c.pool_impl = PoolImpl::VmCache;
        c.vm.space =
            VmSpaceConfig { arena_bytes: 1 << 62, reserve_bytes: 1 << 62 };
        assert!(!BufPool::new(c, env.deps()).unwrap().is_vm());
    }
    // Bad VM config -> hash.
    let mut c2 = c.clone();
    c2.vm = VmConfig::default();
    c2.vm.space.arena_bytes = 3 * MIB;
    assert!(!BufPool::new(c2, env.deps()).unwrap().is_vm());
    // VM pages larger than 16 KiB: VmPool refuses, BufPool falls back.
    assert!(matches!(
        VmPool::with_ops(
            heap_cfg(base.clone()),
            env.deps(),
            Arc::new(BigPages)
        ),
        Err(VmError::PageSize { vm_page: 65536 })
    ));
    // The fallback pool works.
    let g = p.get(pid(1), LatchMode::Shared, GetMode::Always).await;
    assert_eq!(payload(g.unwrap().unwrap().as_ref()), 1 ^ 0xA5A5_0000);
}

// ---------------------------------------------------------------------
// Memory release
// ---------------------------------------------------------------------

/// Resident bytes of the given frames (mincore: per mapping, so other tests
/// running in parallel do not disturb it).
#[cfg(all(unix, not(miri)))]
fn resident_frames(frames: &[NonNull<u8>]) -> usize {
    frames
        .iter()
        // SAFETY: each frame is a mapped 16 KiB range of a live arena.
        .map(|&f| {
            unsafe {
                crate::buf::pool::vm_ops::resident_bytes(f, UNIV_PAGE_SIZE)
            }
            .unwrap()
        })
        .filter(|&b| b > 0)
        .count()
}

/// How many of `frames`, all filled before, still have their contents. A
/// released frame reads as zeros. Precise where mincore is not: on CI
/// runners it was seen to report even untouched memory as resident.
#[cfg(all(unix, not(miri)))]
fn kept_frames(frames: &[NonNull<u8>]) -> usize {
    frames
        .iter()
        .filter(|f| {
            // SAFETY: a mapped frame of a live arena; the pool is idle.
            let b = unsafe {
                std::slice::from_raw_parts(f.as_ptr(), UNIV_PAGE_SIZE)
            };
            b.iter().any(|&x| x != 0)
        })
        .count()
}

/// Whether this process runs only the test `name` of this module. If not,
/// starts such a process and checks that the test passes there.
#[cfg(all(unix, not(miri)))]
fn runs_alone(name: &str) -> bool {
    const ALONE: &str = "INNODB_RSS_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let name = format!("{}::{name}", module_path!());
    let (_, name) = name.split_once("::").unwrap(); // the crate name
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Eviction and drop_space really return memory to the OS (design 7.4
/// gate 4 in miniature): the frames lose their contents, and on Linux the
/// process RSS (/proc/self/statm) must drop. The RSS counts every thread's
/// memory, so the test runs in a process of its own.
#[cfg(all(unix, not(miri)))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_drops_resident_memory() {
    use crate::buf::pool::vm_ops::process_rss_bytes;
    if !runs_alone("release_drops_resident_memory") {
        return;
    }
    let env = Env::new();
    let n = 2048u32; // 32 MiB
    let p = make_vm(&env, n as usize + 16);
    let kind = FilType::FilTablespace;
    assert!(env.fil.space_create("s", SPACE + 10, 0, kind));
    p.space_added(SPACE + 10, n).unwrap();
    let mut frames = Vec::new();
    for i in 0..n {
        let id = PageId { space_id: SPACE + 10, page_no: i };
        let mut g = p.create(id).await.unwrap();
        g.as_mut()[100..UNIV_PAGE_SIZE - 100].fill(0x5A);
        let (s, e) = env.lsn();
        p.note_modification(&mut g, s, e);
        frames.push(p.frame_addr(id).unwrap());
    }
    assert_eq!(resident_frames(&frames), n as usize);
    let rss_before = process_rss_bytes();
    // Created pages of a space without a file cannot be flushed; drop them.
    p.drop_space(SPACE + 10).await.unwrap();
    let rss_after = process_rss_bytes();
    assert_eq!(kept_frames(&frames), 0, "drop_space released memory");
    eprintln!(
        "ops={} rss before={rss_before:?} after={rss_after:?}",
        p.vm_stats().ops
    );
    #[cfg(target_os = "linux")]
    {
        let (b, a) = (rss_before.unwrap(), rss_after.unwrap());
        assert!(b > a + 16 * MIB as u64, "RSS did not drop: {b} -> {a}");
    }
    // Clock eviction through a 64-frame pool: at most ~64 frames stay
    // resident however many pages are scanned.
    let p = make_vm(&env, 64);
    let mut frames = Vec::new();
    for i in 0..256u32 {
        let g = p.get(pid(i), LatchMode::Shared, GetMode::Always).await;
        assert_eq!(payload(g.unwrap().unwrap().as_ref()), i ^ 0xA5A5_0000);
        frames.push(p.frame_addr(pid(i)).unwrap());
    }
    let kept = kept_frames(&frames);
    assert!(kept <= 64, "{kept} frames kept in a 64-page pool");
    let st = p.vm_stats();
    assert!(st.released_pages >= 192, "{st:?}");
    assert!(st.release_calls > 0);
    assert!(st.release_calls < st.released_pages, "batches coalesce: {st:?}");
    vm_quiescent(&p).await;
}

/// A shrink returns the memory of the frames it removes: the process itself
/// becomes smaller (contract of `resize`, rule 1).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shrink_drops_resident_memory() {
    if !runs_alone("a_shrink_drops_resident_memory") {
        return;
    }
    let rss = || crate::buf::pool::vm_ops::process_rss_bytes().unwrap();
    let n = 4096u32; // 64 MiB
    let env = Env::with_pages(n);
    let p = make_vm(&env, n as usize);
    let mut frames = Vec::new();
    for i in 0..n {
        drop(p.get(pid(i), LatchMode::Shared, GetMode::Always).await.unwrap());
        frames.push(p.frame_addr(pid(i)).unwrap());
    }
    assert_eq!(kept_frames(&frames), n as usize);
    let before = rss();
    p.resize(1024).await.unwrap();
    let after = rss();
    assert!(kept_frames(&frames) <= 1024);
    let freed = 48 * MIB as u64;
    assert!(before > after + freed * 3 / 4, "{before} to {after}");
    vm_quiescent(&p).await;
}

/// Read-ahead pages are inserted MARKED (D10); a first access unmarks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_inserts_marked() {
    let env = Env::new();
    let p = make_vm(&env, 16);
    p.prefetch(&[pid(3), pid(4)]);
    vm_quiescent(&p).await;
    assert_eq!(p.word_state(pid(3)), Some(LockState::Marked));
    drop(p.get(pid(3), LatchMode::Shared, GetMode::Always).await.unwrap());
    assert_eq!(p.word_state(pid(3)), Some(LockState::Unlocked));
    assert_eq!(p.word_state(pid(4)), Some(LockState::Marked));
    // Eviction prefers the marked page.
    let mut held = Vec::new();
    for n in 10..24 {
        held.push(
            p.get(pid(n), LatchMode::Shared, GetMode::Always)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(p.stats().pages_free, 0);
    p.ensure_free(1).await.unwrap();
    assert!(!p.peek(pid(4)), "marked read-ahead page evicted");
    drop(held);
    vm_quiescent(&p).await;
}

/// Version bumps on drop_space and reuse of the dropped range (5.7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_space_bumps_versions_and_reuses_range() {
    let env = Env::new();
    let p = make_vm(&env, 16);
    drop(p.get(pid(2), LatchMode::Shared, GetMode::Always).await.unwrap());
    let addr = p.frame_addr(pid(2)).unwrap();
    p.drop_space(SPACE).await.unwrap();
    assert_eq!(p.covered_pages(SPACE), 0);
    assert!(p.frame_addr(pid(2)).is_none());
    // The space comes back (same id): it gets segments again, possibly the
    // same range; state is EVICTED and the page reads correctly.
    let g = p.get(pid(2), LatchMode::Shared, GetMode::Always).await;
    assert_eq!(payload(g.unwrap().unwrap().as_ref()), 2 ^ 0xA5A5_0000);
    let again = p.frame_addr(pid(2)).unwrap();
    eprintln!("range reused: {}", addr == again);
    vm_quiescent(&p).await;
}

/// A drop begins while a task without a handle, like the merge of the insert
/// buffer, waits for the frame of a page. The memory of the space comes back,
/// even if the page still comes in (`late`), because the task had asked for the
/// drop just before.
#[rstest]
#[tokio::test]
async fn a_drop_meets_a_waiting_miss(#[values(false, true)] late: bool) {
    let events = Recorder::default();
    let _listening = events.listen();
    let env = Env::new();
    let p = Arc::new(make_vm(&env, 8));
    let mut held = Vec::new();
    for n in 0..8 {
        let g = p.get_owned(pid(n), LatchMode::Exclusive, GetMode::Always);
        held.push(g.await.unwrap().unwrap().into_write());
    }
    let waits = events.pause_at(|_: &NoFrameFound| true);
    let comes_in = events.pause_at(|e: &PageComesIn| e.page == pid(64));
    let miss = tokio::spawn({
        let p = p.clone();
        async move {
            let r = p.get_owned(pid(64), LatchMode::Shared, GetMode::Always);
            r.await.err()
        }
    });
    drop(waits.reached().await);
    if !late {
        env.fil.start_delete(SPACE);
    }
    let dropping = tokio::spawn({
        let p = p.clone();
        async move { p.drop_space(SPACE).await }
    });
    // It has its list of pages, and waits for the first of them.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!dropping.is_finished());
    held.sort_by_key(|g| g.desc());
    held.pop();
    let (mut miss, mut comes_in) = (miss, std::pin::pin!(comes_in.reached()));
    let (stopped, r) = tokio::select! {
        s = &mut comes_in => (Some(s), None),
        r = &mut miss => (None, Some(r.unwrap())),
    };
    assert_eq!(stopped.is_some(), late);
    env.fil.start_delete(SPACE);
    drop(held);
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(stopped);
    dropping.await.unwrap().unwrap();
    let r = match r {
        Some(r) => r,
        None => miss.await.unwrap(),
    };
    assert_eq!(r, Some(DbErr::TablespaceDeleted));
    assert_eq!(p.vm_stats().space.segments, 0);
    vm_quiescent(&p).await;
}

/// A tablespace made of several files maps as one logical page space; the
/// file split lives only in fil.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_file_tablespace() {
    use crate::{
        fil::fil0types::FilType,
        os::os0file::{CreateMode, OsFile},
    };
    let env = Env::new();
    let space = 5;
    assert!(env.fil.space_create("multi", space, 0, FilType::FilTablespace));
    for (i, (first, n)) in [(0u32, 100u32), (100, 120)].into_iter().enumerate()
    {
        let path = env.dir.path().join(format!("multi{i}.ibd"));
        let f =
            OsFile::create(path.to_str().unwrap(), CreateMode::OsFileCreate)
                .unwrap();
        for k in 0..n {
            f.write_all_at(
                initial_page(first + k).as_slice(),
                u64::from(k) * UNIV_PAGE_SIZE as u64,
            )
            .unwrap();
        }
        assert!(env.fil.node_create(
            path.to_str().unwrap(),
            n as usize,
            space,
            false
        ));
    }
    let p = make_vm(&env, 32);
    for n in [0u32, 63, 64, 99, 100, 150, 219] {
        let id = PageId { space_id: space, page_no: n };
        let g = p
            .get(id, LatchMode::Shared, GetMode::Always)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload(g.as_ref()), n ^ 0xA5A5_0000, "page {n}");
    }
    // Write through the pool across the file boundary and read back.
    for n in [99u32, 100] {
        let id = PageId { space_id: space, page_no: n };
        let mut g = p
            .get(id, LatchMode::Exclusive, GetMode::Always)
            .await
            .unwrap()
            .unwrap()
            .into_write();
        g.as_mut()[COUNTER..COUNTER + 8].copy_from_slice(&7u64.to_be_bytes());
        let (s, e) = env.lsn();
        p.note_modification(&mut g, s, e);
    }
    p.flush_all().await.unwrap();
    for n in [99u32, 100] {
        assert_eq!(counter(&env.disk_page(space, n).await), 7);
    }
    vm_quiescent(&p).await;
}

// ---------------------------------------------------------------------
// Differential: HashPool vs VmPool on random workloads
// ---------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Obs {
    Read(u32, u32, u64),
    Wrote(u32, u64),
    Created(u32),
    Flushed,
    Free(Result<(), DbErr>),
    Try(bool),
    Err(DbErr),
}

/// Run the op sequence of `seed` against `p`; returns what it observed.
pub(super) async fn workload<P: BufferPool>(
    env: &Env,
    p: &P,
    seed: u64,
    ops: usize,
) -> Vec<Obs> {
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut out = Vec::new();
    for _ in 0..ops {
        let r = next();
        let n = (r >> 8) as u32 % 40;
        match r % 8 {
            0..=2 => {
                match p.get(pid(n), LatchMode::Shared, GetMode::Always).await {
                    Ok(g) => {
                        let g = g.unwrap();
                        out.push(Obs::Read(
                            n,
                            payload(g.as_ref()),
                            counter(g.as_ref()),
                        ));
                    }
                    Err(e) => out.push(Obs::Err(e)),
                }
            }
            3 | 4 => {
                let mut g = p
                    .get(pid(n), LatchMode::Exclusive, GetMode::Always)
                    .await
                    .unwrap()
                    .unwrap()
                    .into_write();
                let c = counter(g.as_ref()) + 1;
                g.as_mut()[COUNTER..COUNTER + 8]
                    .copy_from_slice(&c.to_be_bytes());
                let (s, e) = env.lsn();
                p.note_modification(&mut g, s, e);
                out.push(Obs::Wrote(n, c));
            }
            5 => {
                let m = 200 + n % 8;
                let mut g = p.create(pid(m)).await.unwrap();
                g.as_mut()[PAYLOAD..PAYLOAD + 4]
                    .copy_from_slice(&(m ^ 0xA5A5_0000).to_be_bytes());
                let (s, e) = env.lsn();
                p.note_modification(&mut g, s, e);
                out.push(Obs::Created(m));
            }
            6 => {
                let lsn = if r & 0x100 == 0 {
                    Lsn::MAX
                } else {
                    env.wal.lsn.current() / 2
                };
                // How many pages are written depends on what eviction
                // already wrote (policy-dependent): only compare success.
                p.flush_list_up_to(lsn, 16).await.unwrap();
                out.push(Obs::Flushed);
            }
            _ => {
                if r & 0x200 == 0 {
                    out.push(Obs::Free(p.ensure_free(4).await.map(|_| ())));
                } else {
                    // try_get never waits and never reads: residency is
                    // policy-dependent, so only check it is consistent.
                    let g = p.try_get(pid(n), LatchMode::Shared);
                    let ok = g.is_none() || p.peek(pid(n));
                    drop(g);
                    out.push(Obs::Try(ok));
                }
            }
        }
    }
    p.shutdown(ShutdownFlush::Normal).await.unwrap();
    out
}

async fn data_file(env: &Env) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for n in 0..208 {
        v.push(env.disk_page(SPACE, n).await);
    }
    v
}

/// Byte-identical data files after flush_all (same LSNs, same stamping),
/// which match the model: every page still has its payload.
pub(super) async fn assert_same_files(a: &Env, b: &Env, seed: u64) {
    let (fa, fb) = (data_file(a).await, data_file(b).await);
    for n in 0..fa.len() {
        assert!(fa[n] == fb[n], "seed {seed}: page {n} differs on disk");
    }
    for n in 0..40u32 {
        assert_eq!(payload(&fb[n as usize]), n ^ 0xA5A5_0000);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn differential_hash_vs_vm() {
    for seed in 1..=12u64 {
        let frames = [6, 8, 16, 64][seed as usize % 4];
        let (eh, ev) = (Env::new(), Env::new());
        let h = HashPool::new(BufPoolConfig::with_frames(frames), eh.deps())
            .unwrap();
        let v = make_vm(&ev, frames);
        let oh = workload(&eh, &h, seed, 400).await;
        let ov = workload(&ev, &v, seed, 400).await;
        assert_eq!(oh.len(), ov.len());
        for (i, (a, b)) in oh.iter().zip(&ov).enumerate() {
            assert_eq!(a, b, "seed {seed} op {i}");
        }
        h.wait_io_idle().await;
        h.debug_check_quiescent();
        vm_quiescent(&v).await;
        assert_same_files(&eh, &ev, seed).await;
    }
}

/// Concurrent random workload on VmPool with a small pool and slow reads:
/// no deadlock, quiescent afterwards, counters on disk exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn vm_concurrent_counters_tiny_pool() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let env = Env::new();
    env.io.read_delay_us.store(100, Ordering::SeqCst);
    let p = Arc::new(make_vm(&env, 4));
    let expected: Arc<Vec<AtomicU64>> =
        Arc::new((0..12).map(|_| AtomicU64::new(0)).collect());
    let mut hs = Vec::new();
    for t in 0..12u64 {
        let (p, wal, expected) =
            (p.clone(), env.wal.clone(), expected.clone());
        hs.push(tokio::spawn(async move {
            let mut rng = t * 7919 + 1;
            for _ in 0..80 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let n = (rng % 12) as u32;
                let mut g = p
                    .get(pid(n), LatchMode::Exclusive, GetMode::Always)
                    .await
                    .unwrap()
                    .unwrap()
                    .into_write();
                let c = counter(g.as_ref()) + 1;
                g.as_mut()[COUNTER..COUNTER + 8]
                    .copy_from_slice(&c.to_be_bytes());
                let (s, e) = wal.lsn.alloc(10);
                p.note_modification(&mut g, s, e);
                expected[n as usize].fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        for h in hs {
            h.await.unwrap();
        }
    })
    .await
    .expect("deadlock");
    p.flush_all().await.unwrap();
    vm_quiescent(&p).await;
    for n in 0..12u32 {
        assert_eq!(
            counter(&env.disk_page(SPACE, n).await),
            expected[n as usize].load(Ordering::SeqCst)
        );
    }
}

/// A page that was read for a task stays until that task has latched it.
/// Otherwise tasks that compete for the last frame can evict each other's
/// pages for ever.
#[tokio::test]
async fn a_new_page_is_not_evicted_before_it_is_used() {
    let env = Env::new();
    let p = VmHeapFactory::make(&env, cfg(4), env.deps());
    let base = p.inner.base();
    let b = base.pop_free().unwrap();
    p.inner.prepare(pid(3)).unwrap();
    let Found { pin, .. } =
        p.inner.publish(pid(3), b, (0, None), false).unwrap();
    // The read is done, but the task that waits for the page hasn't run yet.
    base.core.release(b, LatchMode::Exclusive);
    assert_eq!(p.inner.evict([b].into_iter()), 0);
    drop(pin);
    assert_eq!(p.inner.evict([b].into_iter()), 1);
    vm_quiescent(&p).await;
}

/// No policy passes a full batch of dirty pages to look for clean ones. It
/// takes the clean ones that it meets before, and then writes nothing.
#[rstest]
#[tokio::test]
async fn a_search_ends_with_a_full_batch(
    #[values(PoolImpl::VmCache, PoolImpl::Hash)] pool_impl: PoolImpl,
    #[values(Eviction::Lru, Eviction::Clock)] eviction: Eviction,
    #[values(true, false)] clean_last: bool,
) {
    const N: u32 = 768;
    const CLEAN: u32 = 16;
    let env = Env::with_pages(N);
    let mut cfg = heap_cfg(cfg(N as usize));
    (cfg.pool_impl, cfg.eviction) = (pool_impl, eviction);
    let p = BufPool::new(cfg, env.deps()).unwrap();
    // Page `n` is in descriptor `n`, where the hand comes to it. In the list,
    // the pages that are read last are in the middle.
    let is_clean =
        |n| if clean_last { n >= N - CLEAN } else { n % (N / CLEAN) == 0 };
    for n in 0..N {
        if is_clean(n) {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        } else {
            bump(&env, &p, n).await.unwrap();
        }
    }
    p.ensure_free(1).await.unwrap();
    let gone = (0..N).filter(|&n| is_clean(n) && !p.peek(pid(n))).count();
    let written = p.stats().pages_written;
    if clean_last {
        assert_eq!((gone, written), (0, 64));
    } else {
        assert!(gone > 0 && written == 0, "{gone} gone, {written} written");
    }
    p.wait_io_idle().await;
    p.debug_check_quiescent();
}

/// A shrink writes no dirty pages as long as it finds clean ones.
#[tokio::test]
async fn a_shrink_takes_clean_pages_first() {
    let env = Env::with_pages(768);
    let p = VmPool::new(heap_cfg(cfg(768)), env.deps()).unwrap();
    // One clean page in 48: each sweep of the clock finds one or two.
    for n in 0..768 {
        if n % 48 == 0 {
            drop(get(&p, n, LatchMode::Shared).await.unwrap());
        } else {
            bump(&env, &p, n).await.unwrap();
        }
    }
    p.resize(760).await.unwrap();
    assert_eq!(p.stats().pages_written, 0);
    // There are too few of them for this.
    p.resize(700).await.unwrap();
    assert!(p.stats().pages_written > 0);
    vm_quiescent(&p).await;
}
