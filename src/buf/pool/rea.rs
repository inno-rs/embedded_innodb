//! Linear read-ahead (`buf_read_ahead_linear`, ref: buf/buf0rea.c),
//! shared by both pools.
//!
//! 1.0.6 has only linear read-ahead (random read-ahead was removed from
//! the InnoDB plugin before 1.0.6, and there is no `ib_cfg` knob for it or
//! for `srv_read_ahead_threshold`). On the first access to a page that
//! borders a read-ahead area (`BUF_READ_AHEAD_AREA` pages, aligned), if
//! almost every page of the area was accessed, in ascending order when the
//! page is the area's last one or descending when it is the first, the
//! area the page's FIL successor (or predecessor) lies in is read in the
//! background, entering the LRU list at the midpoint.

use crate::{
    fil::fil0types::{FIL_PAGE_NEXT, FIL_PAGE_PREV},
    fsp::fsp0types::FSP_IBUF_BITMAP_OFFSET,
    innodb::innodb0types::{PageId, PageNo, UNIV_PAGE_SIZE},
};

/// `srv_read_ahead_threshold` (fixed in 1.0.6's embedded build).
pub const READ_AHEAD_THRESHOLD: usize = 56;
/// `BUF_READ_AHEAD_PEND_LIMIT`: no read-ahead while more than
/// `pool size / this` reads are pending.
pub const BUF_READ_AHEAD_PEND_LIMIT: usize = 2;
/// The trx sys header page (`trx_sys_hdr_page`).
const TRX_SYS_PAGE_NO: PageNo = 5;

/// `BUF_READ_AHEAD_AREA` for a pool of `n_frames` frames:
/// `min(64, ut_2_power_up(n_frames / 32))`.
pub fn read_ahead_area(n_frames: usize) -> u32 {
    (n_frames / 32).max(1).next_power_of_two().min(64) as u32
}

/// `ibuf_bitmap_page`: page `page_no` of a space with compressed page
/// size `zip_size` (0: not compressed) is an insert buffer bitmap page.
pub fn ibuf_bitmap_page(zip_size: usize, page_no: PageNo) -> bool {
    let size = if zip_size == 0 { UNIV_PAGE_SIZE } else { zip_size } as u32;
    page_no & (size - 1) == FSP_IBUF_BITMAP_OFFSET
}

/// What the pool tells read-ahead about itself.
pub(crate) trait ReadAheadPool {
    /// Frames in the pool (`buf_pool->curr_size`).
    fn n_frames(&self) -> usize;
    /// Reads in flight (`buf_pool->n_pend_reads`).
    fn pending_reads(&self) -> usize;
    /// The size in pages of `space` (0 if unknown) and its compressed
    /// page size.
    fn space_size(&self, space: u32) -> Option<(u32, usize)>;
    /// The first access time of a resident page (0: resident and never
    /// accessed); `None` if it is not resident (or being read).
    fn access_time(&self, id: PageId) -> Option<u32>;
}

/// `buf_read_ahead_linear` for an access to page `id` whose frame is
/// `frame` (latched by the caller). Returns the pages to read (the
/// caller's `prefetch` skips resident ones).
pub(crate) fn linear_read_ahead_pages(
    pool: &dyn ReadAheadPool,
    id: PageId,
    frame: &[u8],
) -> Vec<PageId> {
    let area = read_ahead_area(pool.n_frames());
    let offset = id.page_no;
    let low = offset / area * area;
    let high = low + area;
    if offset != low && offset != high - 1 {
        return Vec::new();
    }
    let Some((size, zip_size)) = pool.space_size(id.space_id) else {
        return Vec::new();
    };
    if ibuf_bitmap_page(zip_size, offset)
        || (id.space_id == 0 && offset == TRX_SYS_PAGE_NO)
        || high > size
        || pool.pending_reads() > pool.n_frames() / BUF_READ_AHEAD_PEND_LIMIT
    {
        return Vec::new();
    }
    // Almost every page of the area accessed, in the right order.
    let desc = offset == low;
    let threshold = (64 - READ_AHEAD_THRESHOLD).min(area as usize);
    let mut fail = 0;
    let mut pred: Option<u32> = None;
    for p in low..high {
        match pool.access_time(PageId { space_id: id.space_id, page_no: p }) {
            None | Some(0) => fail += 1,
            Some(t) => {
                if let Some(pt) = pred {
                    let ord = t.cmp(&pt);
                    let right = if desc {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    };
                    if ord != std::cmp::Ordering::Equal && ord != right {
                        fail += 1;
                    }
                }
                pred = Some(t);
            }
        }
        if fail > threshold {
            return Vec::new();
        }
    }
    // The natural predecessor and successor of the page (B-tree leaf
    // neighbours); nonsense values only make the read useless.
    let be =
        |o: usize| u32::from_be_bytes(frame[o..o + 4].try_into().unwrap());
    let (prev, next) = (be(FIL_PAGE_PREV), be(FIL_PAGE_NEXT));
    let new_offset = if offset == low && next == offset + 1 {
        prev
    } else if offset == high - 1 && prev == offset.wrapping_sub(1) {
        next
    } else {
        return Vec::new();
    };
    // In 64 bits, as 1.0.6's ulint: FIL_NULL then lies past the space.
    let low = u64::from(new_offset) / u64::from(area) * u64::from(area);
    let high = low + u64::from(area);
    if (u64::from(new_offset) != low && u64::from(new_offset) != high - 1)
        || high > u64::from(size)
    {
        return Vec::new();
    }
    let (low, high) = (low as u32, high as u32);
    (low..high)
        .filter(|&p| !ibuf_bitmap_page(zip_size, p))
        .map(|p| PageId { space_id: id.space_id, page_no: p })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    struct Fake {
        frames: usize,
        size: u32,
        times: HashMap<u32, u32>,
    }

    impl ReadAheadPool for Fake {
        fn n_frames(&self) -> usize {
            self.frames
        }
        fn pending_reads(&self) -> usize {
            0
        }
        fn space_size(&self, _: u32) -> Option<(u32, usize)> {
            Some((self.size, 0))
        }
        fn access_time(&self, id: PageId) -> Option<u32> {
            self.times.get(&id.page_no).copied()
        }
    }

    fn frame(prev: u32, next: u32) -> Vec<u8> {
        let mut f = vec![0u8; UNIV_PAGE_SIZE];
        f[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
            .copy_from_slice(&prev.to_be_bytes());
        f[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
            .copy_from_slice(&next.to_be_bytes());
        f
    }

    fn pid(p: u32) -> PageId {
        PageId { space_id: 1, page_no: p }
    }

    #[test]
    fn area_size() {
        assert_eq!(read_ahead_area(512), 16);
        assert_eq!(read_ahead_area(320), 16);
        assert_eq!(read_ahead_area(8192), 64);
        assert_eq!(read_ahead_area(10), 1);
    }

    #[test]
    fn ascending_scan_reads_the_next_area() {
        // 1024 frames: areas of 32 pages.
        let mut f = Fake { frames: 1024, size: 1000, times: HashMap::new() };
        for p in 64..96 {
            f.times.insert(p, 1000 + p);
        }
        let got = linear_read_ahead_pages(&f, pid(95), &frame(94, 96));
        assert_eq!(got, (96..128).map(pid).collect::<Vec<_>>());
        // Not a border page; wrong neighbour; area past the end.
        assert!(
            linear_read_ahead_pages(&f, pid(90), &frame(89, 91)).is_empty()
        );
        assert!(
            linear_read_ahead_pages(&f, pid(95), &frame(7, 96)).is_empty()
        );
        f.size = 100;
        assert!(
            linear_read_ahead_pages(&f, pid(95), &frame(94, 96)).is_empty()
        );
    }

    #[test]
    fn last_leaf_has_no_successor() {
        let mut f = Fake { frames: 1024, size: 1000, times: HashMap::new() };
        for p in 64..96 {
            f.times.insert(p, 1000 + p);
        }
        let got = linear_read_ahead_pages(&f, pid(95), &frame(94, u32::MAX));
        assert!(got.is_empty());
    }

    #[test]
    fn too_many_misses_or_out_of_order_accesses_stop_it() {
        let mut f = Fake { frames: 1024, size: 1000, times: HashMap::new() };
        // 9 of 32 never accessed: more than 64 - 56 = 8 failures.
        for p in 73..96 {
            f.times.insert(p, 1000 + p);
        }
        assert!(
            linear_read_ahead_pages(&f, pid(95), &frame(94, 96)).is_empty()
        );
        // Exactly 8 missing: still reads ahead.
        f.times.insert(72, 1072);
        assert!(
            !linear_read_ahead_pages(&f, pid(95), &frame(94, 96)).is_empty()
        );
        // Descending accesses do not trigger an ascending read-ahead.
        for p in 64..96 {
            f.times.insert(p, 5000 - p);
        }
        assert!(
            linear_read_ahead_pages(&f, pid(95), &frame(94, 96)).is_empty()
        );
        // ... but a descending one from the area's first page.
        let got = linear_read_ahead_pages(&f, pid(64), &frame(63, 65));
        assert_eq!(got, (32..64).map(pid).collect::<Vec<_>>());
    }

    #[test]
    fn bitmap_pages_are_never_read_ahead() {
        assert!(ibuf_bitmap_page(0, 1));
        assert!(ibuf_bitmap_page(0, 16385));
        assert!(!ibuf_bitmap_page(0, 2));
        assert!(ibuf_bitmap_page(8192, 8193));
        let mut f = Fake { frames: 2048, size: 20000, times: HashMap::new() };
        for p in 16320..16384 {
            f.times.insert(p, p);
        }
        let got =
            linear_read_ahead_pages(&f, pid(16383), &frame(16382, 16384));
        assert_eq!(got.len(), 63);
        assert!(!got.contains(&pid(16385)));
    }
}
