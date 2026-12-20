//! Compressed B-tree pages (`page/page0zip.c`, `include/page0zip.h`,
//! `include/page0types.h` of Embedded InnoDB 1.0.6): the compressed page
//! descriptor, compressed page sizes and the compressed page checksum.
//!
//! A table created with `ROW_FORMAT=COMPRESSED` (`IB_TBL_COMPRESSED`)
//! stores its pages in `zip_size` bytes (1, 2, 4, 8 or 16 KiB) on disk.
//! In the buffer pool such a page has two images: the uncompressed
//! `UNIV_PAGE_SIZE` frame that the page, record and B-tree layers read,
//! and the compressed image described by [`PageZipDes`], which every
//! modification keeps in step and which is what is written to disk.

use crate::{
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_LSN, FIL_PAGE_OFFSET,
        FIL_PAGE_TYPE,
    },
    innodb::innodb0types::{UNIV_PAGE_SIZE, UNIV_PAGE_SIZE_SHIFT},
};

/// `PAGE_ZIP_SSIZE_BITS`: bits of the compressed page size code.
pub const PAGE_ZIP_SSIZE_BITS: u32 = 3;
/// `PAGE_ZIP_MIN_SIZE_SHIFT`: log2 of the smallest compressed page size.
pub const PAGE_ZIP_MIN_SIZE_SHIFT: usize = 10;
/// `PAGE_ZIP_MIN_SIZE`: the smallest compressed page size (1 KiB).
pub const PAGE_ZIP_MIN_SIZE: usize = 1 << PAGE_ZIP_MIN_SIZE_SHIFT;
/// `PAGE_ZIP_NUM_SSIZE`: number of compressed page size codes (0 means
/// "not compressed", 1..=5 are 1..=16 KiB).
pub const PAGE_ZIP_NUM_SSIZE: usize =
    UNIV_PAGE_SIZE_SHIFT - PAGE_ZIP_MIN_SIZE_SHIFT + 2;

/// The size in bytes of compressed page size code `ssize`
/// (`PAGE_ZIP_MIN_SIZE << (ssize - 1)`); 0 for `ssize == 0`.
pub const fn page_zip_ssize_to_size(ssize: u8) -> usize {
    if ssize == 0 { 0 } else { (PAGE_ZIP_MIN_SIZE >> 1) << ssize }
}

/// The compressed page size code of `zip_size` bytes, or `None` if
/// `zip_size` is not a valid compressed page size (0 gives `Some(0)`).
pub const fn page_zip_size_to_ssize(zip_size: usize) -> Option<u8> {
    if zip_size == 0 {
        return Some(0);
    }
    let mut ssize = 1u8;
    while (ssize as usize) < PAGE_ZIP_NUM_SSIZE {
        if page_zip_ssize_to_size(ssize) == zip_size {
            return Some(ssize);
        }
        ssize += 1;
    }
    None
}

/// `page_zip_des_t`: a compressed page image and the in-memory state of
/// its modification log.
///
/// `data` holds exactly `page_zip_get_size` bytes. The other fields are
/// not stored on the page: `page_zip_decompress` derives them from
/// `data` (1.0.6 keeps `m_start` only in debug builds).
#[derive(Clone, PartialEq, Eq)]
pub struct PageZipDes {
    /// The compressed page.
    pub data: Box<[u8]>,
    /// Start offset of the modification log.
    pub m_start: u16,
    /// End offset of the modification log.
    pub m_end: u16,
    /// Whether the modification log is not empty.
    pub m_nonempty: bool,
    /// Externally stored columns on the page (at most 744 on 16 KiB).
    pub n_blobs: u16,
    /// Compressed page size code (see [`page_zip_ssize_to_size`]).
    pub ssize: u8,
}

impl std::fmt::Debug for PageZipDes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageZipDes")
            .field("size", &self.data.len())
            .field("m_start", &self.m_start)
            .field("m_end", &self.m_end)
            .field("m_nonempty", &self.m_nonempty)
            .field("n_blobs", &self.n_blobs)
            .field("ssize", &self.ssize)
            .finish()
    }
}

impl PageZipDes {
    /// A zero-filled descriptor of `zip_size` bytes (`page_zip_des_init`
    /// plus `page_zip_set_size`). Panics if `zip_size` is not a valid
    /// compressed page size.
    pub fn new(zip_size: usize) -> Self {
        let ssize = page_zip_size_to_ssize(zip_size)
            .filter(|&s| s != 0)
            .unwrap_or_else(|| panic!("bad compressed page size {zip_size}"));
        PageZipDes {
            data: vec![0u8; zip_size].into_boxed_slice(),
            m_start: 0,
            m_end: 0,
            m_nonempty: false,
            n_blobs: 0,
            ssize,
        }
    }

    /// `page_zip_get_size`.
    pub fn size(&self) -> usize {
        page_zip_ssize_to_size(self.ssize)
    }

    /// `page_zip_des_init` without freeing `data`: forgets the state of
    /// the modification log.
    pub fn reset_log(&mut self) {
        self.m_start = 0;
        self.m_end = 0;
        self.m_nonempty = false;
        self.n_blobs = 0;
    }
}

/// `adler32` of zlib, in pure Rust (the checksum needs no zlib).
pub fn adler32(mut adler: u32, buf: &[u8]) -> u32 {
    const BASE: u32 = 65521;
    // Largest n with 255 n (n + 1) / 2 + (n + 1) (BASE - 1) < 2^32.
    const NMAX: usize = 5552;
    let mut a = adler & 0xffff;
    let mut b = adler >> 16;
    for chunk in buf.chunks(NMAX) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= BASE;
        b %= BASE;
    }
    adler = (b << 16) | a;
    adler
}

/// `page_zip_calc_checksum`: the checksum of a compressed page (or of
/// any page of a compressed tablespace), the adler32 of the page without
/// `FIL_PAGE_SPACE_OR_CHKSUM`, `FIL_PAGE_LSN` and
/// `FIL_PAGE_FILE_FLUSH_LSN`.
pub fn page_zip_calc_checksum(data: &[u8]) -> u32 {
    debug_assert!(data.len() > FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID);
    // 1.0.6 seeds with 0, not with zlib's initial value 1.
    let mut a = adler32(0, &data[FIL_PAGE_OFFSET..FIL_PAGE_LSN]);
    a = adler32(a, &data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]);
    adler32(a, &data[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..])
}

const _: () = assert!(page_zip_ssize_to_size(5) == UNIV_PAGE_SIZE);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(PAGE_ZIP_NUM_SSIZE, 6);
        let sizes: Vec<_> = (0..6).map(page_zip_ssize_to_size).collect();
        assert_eq!(sizes, [0, 1024, 2048, 4096, 8192, 16384]);
        for (s, &z) in sizes.iter().enumerate() {
            assert_eq!(page_zip_size_to_ssize(z), Some(s as u8));
        }
        assert_eq!(page_zip_size_to_ssize(3072), None);
        assert_eq!(page_zip_size_to_ssize(32768), None);
        let z = PageZipDes::new(4096);
        assert_eq!((z.size(), z.ssize, z.data.len()), (4096, 3, 4096));
    }

    #[test]
    fn adler32_known_values() {
        assert_eq!(adler32(1, b""), 1);
        assert_eq!(adler32(1, b"Wikipedia"), 0x11e6_0398);
        // Long input crosses the NMAX reduction boundary.
        let v: Vec<u8> = (0..100_000u32).map(|i| (i * 7 + 3) as u8).collect();
        let (mut a, mut b) = (1u64, 0u64);
        for &x in &v {
            a = (a + u64::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        assert_eq!(adler32(1, &v), ((b << 16) | a) as u32);
        // Chaining equals one pass; seeding with 0 is plain arithmetic.
        assert_eq!(adler32(adler32(1, &v[..777]), &v[777..]), adler32(1, &v));
        assert_eq!(adler32(0, &[1, 2]), (4 << 16) | 3);
    }

    #[test]
    fn checksum_skips_lsn_and_checksum_fields() {
        let mut p = vec![0u8; 1024];
        for (i, x) in p.iter_mut().enumerate() {
            *x = i as u8;
        }
        let c = page_zip_calc_checksum(&p);
        p[0..4].fill(0xff);
        p[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0xee);
        p[26..34].fill(0xdd);
        assert_eq!(page_zip_calc_checksum(&p), c);
        p[FIL_PAGE_TYPE] ^= 1;
        assert_ne!(page_zip_calc_checksum(&p), c);
    }
}
