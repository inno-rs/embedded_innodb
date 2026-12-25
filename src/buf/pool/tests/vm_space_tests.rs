//! `VmOps` and the `VmPool` address space (design 5.2, 5.6).

use std::{ptr::NonNull, sync::Arc};

use crate::{
    buf::pool::{
        vm_ops::{
            ExmapStub, HeapMock, VmError, VmOps, VmOpsKind, check_page_size,
            coalesce,
        },
        vm_space::{
            AddressSpace, Buddy, MAX_SEGS, SEG_BASE_PAGES, VmSpaceConfig,
            pages_covered, seg_of, seg_pages, segs_for,
        },
        word::LockState,
    },
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
};

const MIB: usize = 1 << 20;

fn small(arena_mib: usize, reserve_mib: usize) -> VmSpaceConfig {
    VmSpaceConfig {
        arena_bytes: arena_mib * MIB,
        reserve_bytes: reserve_mib * MIB,
    }
}

fn pid(space: u32, page_no: u32) -> PageId {
    PageId { space_id: space, page_no }
}

#[test]
fn segment_arithmetic() {
    assert_eq!(seg_of(0), (0, 0));
    assert_eq!(seg_of(63), (0, 63));
    assert_eq!(seg_of(64), (1, 0));
    assert_eq!(seg_of(191), (1, 127));
    assert_eq!(seg_of(192), (2, 0));
    assert_eq!(seg_of(u32::MAX).0, 26);
    for s in 0..27 {
        // Segment s starts where segments 0..s end, and has 64 << s pages.
        let first = pages_covered(s);
        assert_eq!(seg_pages(s), SEG_BASE_PAGES << s);
        assert_eq!(pages_covered(s + 1), first + seg_pages(s));
        if first <= u64::from(u32::MAX) {
            assert_eq!(seg_of(first as u32), (s, 0));
            let last = (first + seg_pages(s) - 1).min(u64::from(u32::MAX));
            assert_eq!(seg_of(last as u32), (s, last - first));
        }
    }
    assert!(segs_for(u64::from(u32::MAX) + 1) <= MAX_SEGS);
    assert_eq!(segs_for(0), 0);
    assert_eq!(segs_for(1), 1);
    assert_eq!(segs_for(64), 1);
    assert_eq!(segs_for(65), 2);
    assert_eq!(segs_for(192), 2);
    assert_eq!(segs_for(193), 3);
    // Every page maps to a distinct (segment, offset) inside its segment.
    for p in 0..5000u32 {
        let (s, off) = seg_of(p);
        assert!(off < seg_pages(s));
        assert_eq!(pages_covered(s) + off, u64::from(p));
    }
}

#[test]
fn buddy_split_merge() {
    let mut b = Buddy::new(4); // 16 units
    let a = b.alloc(0).unwrap();
    let c = b.alloc(1).unwrap();
    let d = b.alloc(2).unwrap();
    let e = b.alloc(3).unwrap();
    let mut got = vec![(a, 1), (c, 2), (d, 4), (e, 8)];
    got.sort();
    // Disjoint, aligned, in range.
    let mut end = 0;
    for &(off, len) in &got {
        assert_eq!(off % len, 0);
        assert!(off >= end);
        end = off + len;
    }
    assert!(end <= 16);
    assert_eq!(b.alloc(4), None);
    b.free(a, 0);
    b.free(c, 1);
    b.free(d, 2);
    b.free(e, 3);
    assert!(b.is_empty());
    assert_eq!(b.alloc(4), Some(0));
    assert_eq!(b.alloc(0), None);
    assert_eq!(b.alloc(5), None);
}

#[test]
fn page_size_check_and_coalesce() {
    #[derive(Debug)]
    struct BigPages;
    impl VmOps for BigPages {
        fn name(&self) -> &'static str {
            "64k"
        }
        fn reserve(&self, _: usize) -> Result<NonNull<u8>, VmError> {
            unreachable!()
        }
        unsafe fn unreserve(&self, _: NonNull<u8>, _: usize) {}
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
    assert_eq!(
        check_page_size(&BigPages),
        Err(VmError::PageSize { vm_page: 65536 })
    );
    assert!(check_page_size(&HeapMock).is_ok());
    assert!(matches!(
        AddressSpace::new(Arc::new(BigPages), small(1, 1)),
        Err(VmError::PageSize { .. })
    ));
    let base = 0x10_0000usize;
    let r = |off: usize, len: usize| {
        (
            NonNull::new(std::ptr::without_provenance_mut::<u8>(base + off))
                .unwrap(),
            len,
        )
    };
    let mut v =
        vec![r(32768, 16384), r(0, 16384), r(16384, 16384), r(65536, 16384)];
    coalesce(&mut v);
    assert_eq!(v, vec![r(0, 49152), r(65536, 16384)]);
}

#[test]
fn bad_configs_and_unsupported_ops() {
    let ops: Arc<dyn VmOps> = Arc::new(HeapMock);
    for c in [
        small(3, 8),
        VmSpaceConfig { arena_bytes: 1 << 19, reserve_bytes: 1 << 20 },
        small(4, 2),
    ] {
        assert!(
            matches!(
                AddressSpace::new(ops.clone(), c),
                Err(VmError::Config(_))
            ),
            "{c:?}"
        );
    }
    assert!(matches!(
        AddressSpace::new(Arc::new(ExmapStub), small(1, 1)),
        Err(VmError::Unsupported(_))
    ));
    assert!(!ExmapStub.supports_optimistic_reads());
    assert!(VmOpsKind::Exmap.build().is_ok());
    assert!(VmOpsKind::HeapMock.build().is_ok());
    #[cfg(all(unix, not(miri)))]
    assert!(VmOpsKind::Default.build().is_ok());
    #[cfg(target_os = "macos")]
    assert!(VmOpsKind::LinuxMadvise.build().is_err());
    #[cfg(target_os = "linux")]
    assert!(VmOpsKind::DarwinFreeReusable.build().is_err());
}

fn check_space(ops: Arc<dyn VmOps>) {
    // 4 MiB arenas (256 slots), 8 MiB reserve: two arenas.
    let a = AddressSpace::new(ops, small(4, 8)).unwrap();
    assert_eq!(a.stats().arenas, 1, "first arena reserved as the probe");
    assert!(a.locate(pid(1, 0)).is_none());
    a.ensure(1, 100).unwrap(); // segments 0 and 1
    assert_eq!(a.covered_pages(1), 192);
    assert!(a.locate(pid(1, 191)).is_some());
    assert!(a.locate(pid(1, 192)).is_none());
    // Distinct pages get distinct, 16 KiB-aligned frames and distinct words.
    let mut frames = std::collections::HashSet::new();
    let mut words = std::collections::HashSet::new();
    for p in 0..192 {
        let at = a.locate(pid(1, p)).unwrap();
        assert_eq!(at.frame.as_ptr() as usize % UNIV_PAGE_SIZE, 0);
        assert!(frames.insert(at.frame.as_ptr() as usize));
        assert!(words.insert(at.word as *const _ as usize));
        assert_eq!(at.word.load().state(), LockState::Evicted);
    }
    // Pages inside one segment are contiguous: arithmetic translation.
    let f0 = a.locate(pid(1, 64)).unwrap().frame.as_ptr() as usize;
    let f1 = a.locate(pid(1, 100)).unwrap().frame.as_ptr() as usize;
    assert_eq!(f1 - f0, 36 * UNIV_PAGE_SIZE);
    // Frames are writable and keep their bytes.
    let at = a.locate(pid(1, 5)).unwrap();
    // SAFETY: test-only exclusive use of a fresh frame.
    unsafe { at.frame.as_ptr().write_bytes(0xAB, UNIV_PAGE_SIZE) };
    // SAFETY: as above.
    assert_eq!(unsafe { *at.frame.as_ptr().add(100) }, 0xAB);
    // Another space; growth into a second arena.
    a.ensure(2, 1).unwrap();
    a.ensure(1, 448).unwrap(); // segment 2 = 256 pages: a whole arena
    assert_eq!(a.stats().arenas, 2);
    // Reservation exhausted -> DB_OUT_OF_FILE_SPACE, space unchanged.
    assert_eq!(a.ensure(3, 200), Err(DbErr::OutOfFileSpace));
    // A segment larger than an arena can never be placed.
    assert_eq!(a.ensure(1, 960), Err(DbErr::OutOfFileSpace));
    assert_eq!(a.covered_pages(1), 448);
    // Drop and recycle: the state words keep their versions (5.7).
    let w1 = a.locate(pid(1, 0)).unwrap().word;
    assert!(w1.claim());
    w1.evict();
    let w = a.locate(pid(2, 0)).unwrap().word;
    assert!(w.claim());
    w.evict();
    let v = w.load().version();
    assert_eq!(v, 1);
    // SAFETY: nothing resident in spaces 1 and 2.
    assert_eq!(unsafe { a.release_space(2) }, 1);
    assert!(a.locate(pid(2, 0)).is_none());
    // SAFETY: as above.
    assert_eq!(unsafe { a.release_space(1) }, 3);
    assert!(a.all_free());
    assert_eq!(a.stats().segments, 0);
    a.ensure(4, 1).unwrap();
    let w4 = a.locate(pid(4, 0)).unwrap().word;
    assert!(w4.load().is_evicted());
    // Buddy allocation is lowest-first, so space 4 reuses space 1's first
    // segment, whose words were never reset.
    assert!(std::ptr::eq(w4, w1), "lowest-first reuse");
    assert_eq!(w4.load().version(), 1, "version survives recycling");
}

#[test]
fn address_space_heap_mock() {
    check_space(Arc::new(HeapMock));
}

#[cfg(all(unix, not(miri)))]
#[test]
fn address_space_default_ops() {
    check_space(VmOpsKind::Default.build().unwrap());
}

#[cfg(all(target_os = "macos", not(miri)))]
#[test]
fn address_space_free_reusable() {
    check_space(VmOpsKind::DarwinFreeReusable.build().unwrap());
}

/// A huge reservation costs no memory (MAP_NORESERVE); release drops the
/// physical pages (checked with mincore, which is per-mapping and so not
/// disturbed by other tests running in parallel).
#[cfg(all(unix, not(miri)))]
#[test]
fn reserve_is_lazy_and_release_drops_pages() {
    use crate::buf::pool::vm_ops::resident_bytes;
    let ops = VmOpsKind::Default.build().unwrap();
    // 16 TiB default reservation: one 1 TiB arena is probed at start.
    let a = AddressSpace::new(ops.clone(), VmSpaceConfig::default()).unwrap();
    assert_eq!(a.stats().arenas, 1);
    a.ensure(1, 1024).unwrap();
    let first = a.locate(pid(1, 0)).unwrap().frame;
    let len = 64 * UNIV_PAGE_SIZE;
    // SAFETY: segment 0 of space 1 is 64 mapped pages, unused elsewhere.
    let before = unsafe { resident_bytes(first, len) }.unwrap();
    assert_eq!(before, 0, "reservation must not commit memory");
    for p in 0..64 {
        let f = a.locate(pid(1, p)).unwrap().frame;
        // SAFETY: test-only exclusive use.
        unsafe { f.as_ptr().write_bytes(1, UNIV_PAGE_SIZE) };
    }
    // SAFETY: as above.
    assert_eq!(unsafe { resident_bytes(first, len) }.unwrap(), len);
    // SAFETY: nothing references the frames.
    unsafe { ops.release(&[(first, len)]) };
    // SAFETY: as above.
    let after = unsafe { resident_bytes(first, len) }.unwrap();
    assert_eq!(after, 0, "release must drop the pages ({})", ops.name());
    // Zero-fill after release.
    // SAFETY: mapped, unreferenced.
    assert_eq!(unsafe { *first.as_ptr().add(77) }, 0);
}

/// Four tasks extend a tablespace, and others look for its pages. Nobody
/// sees a page at two addresses, and no segment is lost (trees E5).
#[test]
fn tasks_extend_one_tablespace() {
    let a = AddressSpace::new(Arc::new(HeapMock), small(4, 8)).unwrap();
    for _ in 0..500 {
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    start.wait();
                    for n in [1, 65, 193] {
                        a.ensure(1, n).unwrap();
                        assert!(a.covered_pages(1) >= n);
                    }
                });
            }
            for _ in 0..2 {
                s.spawn(|| {
                    start.wait();
                    let mut seen = [None; 3];
                    while seen.contains(&None) {
                        for (page_no, seen) in
                            [0, 64, 192].iter().zip(&mut seen)
                        {
                            let at = a.locate(pid(1, *page_no));
                            let at = at.map(|at| at.frame.as_ptr() as usize);
                            assert!(seen.is_none() || *seen == at);
                            *seen = at;
                        }
                    }
                });
            }
        });
        assert_eq!(a.stats().segments, 3);
        // SAFETY: nothing is resident.
        assert_eq!(unsafe { a.release_space(1) }, 3);
        assert!(a.all_free());
    }
}
