//! `VmOps`: how `VmPool` reserves address space and gives physical memory
//! back to the OS (design 5.6, D12).
//!
//! | Impl | `release` | Notes |
//! |---|---|---|
//! | [`LinuxMadvise`] (Linux default) | `madvise(MADV_DONTNEED)` | eager, zero-fills; arenas get `MADV_NOHUGEPAGE` |
//! | [`DarwinRemap`] (default on other Unixes, incl. macOS) | `mmap(MAP_FIXED)` over the range | eager, zero-fills |
//! | [`DarwinFreeReusable`] (macOS, opt-in) | `madvise(MADV_FREE_REUSABLE)` | lazy; contents may survive |
//! | [`HeapMock`] (tests, Miri, non-Unix) | `write_bytes(0)` | heap memory, never returned |
//! | [`ExmapStub`] (future) | - | always refuses to reserve |
//!
//! Release works at VM-page granularity: a VM page larger than
//! `UNIV_PAGE_SIZE` makes per-page release impossible, and the pool falls
//! back to `HashPool` ([`check_page_size`]).

use std::{fmt, ptr::NonNull, sync::Arc};

use crate::innodb::innodb0types::UNIV_PAGE_SIZE;

/// Why the VM pool cannot run here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmError {
    /// The address-space reservation failed (`errno`), e.g. under
    /// `RLIMIT_AS` or `vm.overcommit_memory=2`.
    Reserve {
        /// Bytes requested.
        bytes: usize,
        /// OS error number (0 if not an OS error).
        errno: i32,
    },
    /// The VM page is larger than (or does not divide) an InnoDB page.
    PageSize {
        /// The OS VM page size.
        vm_page: usize,
    },
    /// The release method is not available on this platform/build.
    Unsupported(&'static str),
    /// Invalid VM configuration.
    Config(&'static str),
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmError::Reserve { bytes, errno } => write!(
                f,
                "reserving {bytes} bytes of address space failed (errno {errno})"
            ),
            VmError::PageSize { vm_page } => write!(
                f,
                "VM page size {vm_page} is incompatible with {UNIV_PAGE_SIZE}-byte pages"
            ),
            VmError::Unsupported(s) => write!(f, "unsupported: {s}"),
            VmError::Config(s) => write!(f, "invalid VM configuration: {s}"),
        }
    }
}

impl std::error::Error for VmError {}

/// Per-OS virtual-memory operations.
///
/// # Safety contract of the `unsafe` methods
///
/// Ranges passed to [`VmOps::release`] / [`VmOps::prepare_reuse`] /
/// [`VmOps::unreserve`] lie inside one reservation returned by
/// [`VmOps::reserve`] of the same object, and no reference to their bytes
/// exists (the caller holds X on every page in them, with no I/O in
/// flight: U4).
pub trait VmOps: Send + Sync + fmt::Debug + 'static {
    /// A short name for logs and stats.
    fn name(&self) -> &'static str;

    /// Reserve `bytes` (a multiple of `UNIV_PAGE_SIZE`) of zero-filled,
    /// read/write address space aligned to `UNIV_PAGE_SIZE`, without
    /// committing memory.
    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError>;

    /// Give a reservation back (pool drop).
    ///
    /// # Safety
    /// `base`/`bytes` are exactly a previous `reserve` result of `self`, and
    /// nothing references the memory any more.
    unsafe fn unreserve(&self, base: NonNull<u8>, bytes: usize);

    /// Drop the physical pages of `ranges` (each `UNIV_PAGE_SIZE`-aligned).
    /// Returns the number of system calls made.
    ///
    /// # Safety
    /// See the trait docs.
    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize;

    /// Called before a released range is written again (e.g.
    /// `MADV_FREE_REUSE` on Darwin).
    ///
    /// # Safety
    /// See the trait docs.
    unsafe fn prepare_reuse(&self, _base: NonNull<u8>, _len: usize) {}

    /// The OS VM page size used for release.
    fn vm_page_size(&self) -> usize;

    /// True if released memory reads back as zeroes.
    fn zeroes_on_release(&self) -> bool;

    /// False for release methods that read-protect freed memory (exmap):
    /// those cannot be combined with optimistic reads (resolved Q8).
    fn supports_optimistic_reads(&self) -> bool {
        true
    }
}

/// Check that `ops` can release single InnoDB pages (design 5.6).
pub fn check_page_size(ops: &dyn VmOps) -> Result<(), VmError> {
    let vm_page = ops.vm_page_size();
    if vm_page == 0
        || vm_page > UNIV_PAGE_SIZE
        || !UNIV_PAGE_SIZE.is_multiple_of(vm_page)
    {
        return Err(VmError::PageSize { vm_page });
    }
    Ok(())
}

/// Sort `ranges` and merge adjacent ones, so one batch costs as few system
/// calls as possible.
pub fn coalesce(ranges: &mut Vec<(NonNull<u8>, usize)>) {
    ranges.sort_by_key(|r| r.0.as_ptr() as usize);
    let mut out: Vec<(NonNull<u8>, usize)> = Vec::with_capacity(ranges.len());
    for &(p, len) in ranges.iter() {
        if let Some(last) = out.last_mut()
            && last.0.as_ptr() as usize + last.1 == p.as_ptr() as usize
        {
            last.1 += len;
            continue;
        }
        out.push((p, len));
    }
    *ranges = out;
}

/// Which [`VmOps`] implementation a pool uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VmOpsKind {
    /// The platform default: [`LinuxMadvise`] on Linux, [`DarwinRemap`] on
    /// other Unixes, [`HeapMock`] under Miri. Unsupported elsewhere.
    #[default]
    Default,
    /// `madvise(MADV_DONTNEED)` (Linux only).
    LinuxMadvise,
    /// `mmap(MAP_FIXED)` remap (any Unix).
    DarwinRemap,
    /// `madvise(MADV_FREE_REUSABLE)` (macOS only).
    DarwinFreeReusable,
    /// Heap memory, zeroed on release (tests).
    HeapMock,
    /// The exmap kernel module (not implemented: always refuses).
    Exmap,
}

impl VmOpsKind {
    /// Build the implementation, or explain why it is not available here.
    pub fn build(self) -> Result<Arc<dyn VmOps>, VmError> {
        match self {
            VmOpsKind::Default => default_ops(),
            VmOpsKind::HeapMock => Ok(Arc::new(HeapMock)),
            VmOpsKind::Exmap => Ok(Arc::new(ExmapStub)),
            #[cfg(all(target_os = "linux", not(miri)))]
            VmOpsKind::LinuxMadvise => Ok(Arc::new(LinuxMadvise)),
            #[cfg(not(all(target_os = "linux", not(miri))))]
            VmOpsKind::LinuxMadvise => Err(VmError::Unsupported(
                "MADV_DONTNEED release is Linux-only",
            )),
            #[cfg(all(unix, not(miri)))]
            VmOpsKind::DarwinRemap => Ok(Arc::new(DarwinRemap)),
            #[cfg(not(all(unix, not(miri))))]
            VmOpsKind::DarwinRemap => {
                Err(VmError::Unsupported("mmap remap needs a Unix host"))
            }
            #[cfg(all(target_os = "macos", not(miri)))]
            VmOpsKind::DarwinFreeReusable => Ok(Arc::new(DarwinFreeReusable)),
            #[cfg(not(all(target_os = "macos", not(miri))))]
            VmOpsKind::DarwinFreeReusable => {
                Err(VmError::Unsupported("MADV_FREE_REUSABLE is macOS-only"))
            }
        }
    }
}

fn default_ops() -> Result<Arc<dyn VmOps>, VmError> {
    #[cfg(miri)]
    return Ok(Arc::new(HeapMock));
    #[cfg(all(target_os = "linux", not(miri)))]
    return Ok(Arc::new(LinuxMadvise));
    #[cfg(all(unix, not(target_os = "linux"), not(miri)))]
    return Ok(Arc::new(DarwinRemap));
    #[cfg(all(not(unix), not(miri)))]
    return Err(VmError::Unsupported("no VM release method on this OS"));
}

// ---------------------------------------------------------------------
// Unix mmap helpers
// ---------------------------------------------------------------------

#[cfg(all(unix, not(miri)))]
mod mmap {
    use std::ptr::NonNull;

    use super::VmError;
    use crate::innodb::innodb0types::UNIV_PAGE_SIZE;

    pub(super) fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    pub(super) fn os_page_size() -> usize {
        // SAFETY: sysconf has no preconditions.
        let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if v <= 0 { 4096 } else { v as usize }
    }

    /// `MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE`, read/write. The
    /// mapping is over-sized by one InnoDB page and trimmed so the result
    /// is `UNIV_PAGE_SIZE`-aligned and exactly `bytes` long.
    pub(super) fn reserve(bytes: usize) -> Result<NonNull<u8>, VmError> {
        let err = |errno| VmError::Reserve { bytes, errno };
        let total = bytes.checked_add(UNIV_PAGE_SIZE).ok_or(err(0))?;
        // SAFETY: an anonymous mapping at a kernel-chosen address touches no
        // existing memory.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(err(errno()));
        }
        let start = p as usize;
        let aligned = start.next_multiple_of(UNIV_PAGE_SIZE);
        let head = aligned - start;
        let tail = total - head - bytes;
        // SAFETY: both trimmed pieces lie inside the mapping just created
        // and are OS-page aligned (head and tail are multiples of the OS
        // page size because start, UNIV_PAGE_SIZE and bytes are).
        unsafe {
            if head > 0 {
                libc::munmap(p, head);
            }
            if tail > 0 {
                libc::munmap((aligned + bytes) as *mut libc::c_void, tail);
            }
        }
        Ok(NonNull::new(aligned as *mut u8).expect("mmap returned null"))
    }

    /// # Safety
    /// `base`/`bytes` is a mapping created by [`reserve`] that nothing
    /// references.
    pub(super) unsafe fn unreserve(base: NonNull<u8>, bytes: usize) {
        // SAFETY: caller contract.
        unsafe { libc::munmap(base.as_ptr().cast(), bytes) };
    }

    /// Replace the range with a fresh anonymous mapping.
    ///
    /// # Safety
    /// The range lies inside a reservation and nothing references it.
    pub(super) unsafe fn remap(p: NonNull<u8>, len: usize) {
        // SAFETY: MAP_FIXED over memory we own (caller contract); the new
        // mapping has the same protection and flags as the reservation.
        let r = unsafe {
            libc::mmap(
                p.as_ptr().cast(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE
                    | libc::MAP_ANON
                    | libc::MAP_NORESERVE
                    | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        assert!(
            r != libc::MAP_FAILED,
            "mmap(MAP_FIXED) release failed: errno {}",
            errno()
        );
    }

    /// # Safety
    /// The range lies inside a reservation and nothing references it.
    pub(super) unsafe fn madvise(p: NonNull<u8>, len: usize, advice: i32) {
        // SAFETY: caller contract; madvise never invalidates the mapping.
        let r = unsafe { libc::madvise(p.as_ptr().cast(), len, advice) };
        if r != 0 {
            tracing::warn!(advice, errno = errno(), "madvise failed");
        }
    }
}

/// Linux: `madvise(MADV_DONTNEED)`; the reservation gets
/// `MADV_NOHUGEPAGE` (THP would fault 2 MiB per 16 KiB miss).
#[cfg(all(target_os = "linux", not(miri)))]
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxMadvise;

#[cfg(all(target_os = "linux", not(miri)))]
impl VmOps for LinuxMadvise {
    fn name(&self) -> &'static str {
        "linux-madvise"
    }

    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError> {
        let p = mmap::reserve(bytes)?;
        // SAFETY: the fresh reservation; nothing references it yet.
        unsafe { mmap::madvise(p, bytes, libc::MADV_NOHUGEPAGE) };
        Ok(p)
    }

    unsafe fn unreserve(&self, base: NonNull<u8>, bytes: usize) {
        // SAFETY: forwarded contract.
        unsafe { mmap::unreserve(base, bytes) }
    }

    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize {
        for &(p, len) in ranges {
            // SAFETY: U4, forwarded contract.
            unsafe { mmap::madvise(p, len, libc::MADV_DONTNEED) };
        }
        ranges.len()
    }

    fn vm_page_size(&self) -> usize {
        mmap::os_page_size()
    }

    fn zeroes_on_release(&self) -> bool {
        true
    }
}

/// Remap with `mmap(MAP_FIXED | MAP_ANON | MAP_PRIVATE)`: eager and
/// zeroing, like Linux `MADV_DONTNEED` (the macOS default, resolved Q5).
/// Works on any Unix.
#[cfg(all(unix, not(miri)))]
#[derive(Debug, Default, Clone, Copy)]
pub struct DarwinRemap;

#[cfg(all(unix, not(miri)))]
impl VmOps for DarwinRemap {
    fn name(&self) -> &'static str {
        "mmap-remap"
    }

    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError> {
        mmap::reserve(bytes)
    }

    unsafe fn unreserve(&self, base: NonNull<u8>, bytes: usize) {
        // SAFETY: forwarded contract.
        unsafe { mmap::unreserve(base, bytes) }
    }

    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize {
        for &(p, len) in ranges {
            // SAFETY: U4, forwarded contract.
            unsafe { mmap::remap(p, len) };
        }
        ranges.len()
    }

    fn vm_page_size(&self) -> usize {
        mmap::os_page_size()
    }

    fn zeroes_on_release(&self) -> bool {
        true
    }
}

/// macOS: `madvise(MADV_FREE_REUSABLE)`, with `MADV_FREE_REUSE` before the
/// range is used again. Lazy: contents may survive, which is harmless
/// because a miss overwrites the whole page and `create` zeroes it.
#[cfg(all(target_os = "macos", not(miri)))]
#[derive(Debug, Default, Clone, Copy)]
pub struct DarwinFreeReusable;

#[cfg(all(target_os = "macos", not(miri)))]
impl VmOps for DarwinFreeReusable {
    fn name(&self) -> &'static str {
        "darwin-free-reusable"
    }

    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError> {
        mmap::reserve(bytes)
    }

    unsafe fn unreserve(&self, base: NonNull<u8>, bytes: usize) {
        // SAFETY: forwarded contract.
        unsafe { mmap::unreserve(base, bytes) }
    }

    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize {
        for &(p, len) in ranges {
            // SAFETY: U4, forwarded contract.
            unsafe { mmap::madvise(p, len, libc::MADV_FREE_REUSABLE) };
        }
        ranges.len()
    }

    unsafe fn prepare_reuse(&self, base: NonNull<u8>, len: usize) {
        // SAFETY: forwarded contract.
        unsafe { mmap::madvise(base, len, libc::MADV_FREE_REUSE) };
    }

    fn vm_page_size(&self) -> usize {
        mmap::os_page_size()
    }

    fn zeroes_on_release(&self) -> bool {
        false
    }
}

/// Heap-backed "address space" for tests, Miri and hosts without `mmap`:
/// `reserve` is a zeroed allocation (keep arenas small), `release` zeroes.
/// Memory is never returned to the OS before `unreserve`.
#[derive(Debug, Default, Clone, Copy)]
pub struct HeapMock;

impl HeapMock {
    fn layout(bytes: usize) -> Option<std::alloc::Layout> {
        std::alloc::Layout::from_size_align(bytes.max(1), UNIV_PAGE_SIZE).ok()
    }
}

impl VmOps for HeapMock {
    fn name(&self) -> &'static str {
        "heap-mock"
    }

    fn reserve(&self, bytes: usize) -> Result<NonNull<u8>, VmError> {
        let err = VmError::Reserve { bytes, errno: 0 };
        let layout = Self::layout(bytes).ok_or(err.clone())?;
        // SAFETY: non-zero size.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        NonNull::new(p).ok_or(err)
    }

    unsafe fn unreserve(&self, base: NonNull<u8>, bytes: usize) {
        let layout = Self::layout(bytes).expect("layout of a reservation");
        // SAFETY: allocated by `reserve` with this layout (caller contract).
        unsafe { std::alloc::dealloc(base.as_ptr(), layout) }
    }

    unsafe fn release(&self, ranges: &[(NonNull<u8>, usize)]) -> usize {
        for &(p, len) in ranges {
            // SAFETY: inside a reservation, unreferenced (U4).
            unsafe { std::ptr::write_bytes(p.as_ptr(), 0, len) };
        }
        0
    }

    fn vm_page_size(&self) -> usize {
        4096
    }

    fn zeroes_on_release(&self) -> bool {
        true
    }
}

/// Placeholder for the exmap kernel module ([VMC] section 4; P9). Always
/// refuses to reserve, so a pool configured with it falls back.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExmapStub;

impl VmOps for ExmapStub {
    fn name(&self) -> &'static str {
        "exmap"
    }

    fn reserve(&self, _bytes: usize) -> Result<NonNull<u8>, VmError> {
        Err(VmError::Unsupported("exmap is not implemented (P9)"))
    }

    unsafe fn unreserve(&self, _base: NonNull<u8>, _bytes: usize) {}

    unsafe fn release(&self, _ranges: &[(NonNull<u8>, usize)]) -> usize {
        0
    }

    fn vm_page_size(&self) -> usize {
        4096
    }

    fn zeroes_on_release(&self) -> bool {
        true
    }

    fn supports_optimistic_reads(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------
// Residency measurement (tests, benchmarks, stats)
// ---------------------------------------------------------------------

/// Number of bytes of `[base, base + len)` that are resident in physical
/// memory, via `mincore`. `None` where not available.
///
/// # Safety
/// The range must lie inside one mapping of this process.
pub unsafe fn resident_bytes(base: NonNull<u8>, len: usize) -> Option<usize> {
    #[cfg(all(unix, not(miri)))]
    {
        let page = mmap::os_page_size();
        let start = base.as_ptr() as usize / page * page;
        let end = (base.as_ptr() as usize + len).next_multiple_of(page);
        let n = (end - start) / page;
        let mut vec = vec![0u8; n];
        // SAFETY: caller contract (mapped range); `vec` holds one byte per
        // page.
        let r = unsafe {
            libc::mincore(
                start as *mut libc::c_void,
                end - start,
                vec.as_mut_ptr().cast(),
            )
        };
        if r != 0 {
            return None;
        }
        Some(vec.iter().filter(|&&b| b & 1 != 0).count() * page)
    }
    #[cfg(not(all(unix, not(miri))))]
    {
        let _ = (base, len);
        None
    }
}

/// Resident set size of this process in bytes (Linux `/proc/self/statm`,
/// macOS `proc_pidinfo`). `None` elsewhere.
pub fn process_rss_bytes() -> Option<u64> {
    #[cfg(all(target_os = "linux", not(miri)))]
    {
        let s = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * mmap::os_page_size() as u64)
    }
    #[cfg(all(target_os = "macos", not(miri)))]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
        // SAFETY: `info` is a writable buffer of `size` bytes.
        let r = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if r != size {
            return None;
        }
        // SAFETY: fully written by proc_pidinfo (r == size).
        Some(unsafe { info.assume_init() }.pti_resident_size)
    }
    #[cfg(not(any(
        all(target_os = "linux", not(miri)),
        all(target_os = "macos", not(miri))
    )))]
    None
}
