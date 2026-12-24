//! Compressed B-tree pages (`page/page0zip.c`, `include/page0zip.h`,
//! `include/page0zip.ic`, `include/page0types.h` of Embedded InnoDB
//! 1.0.6): the compressed page descriptor, compressed page sizes, the
//! compressed page checksum and the codec.
//!
//! A table created with `ROW_FORMAT=COMPRESSED` (`IB_TBL_COMPRESSED`)
//! stores its pages in `zip_size` bytes (1, 2, 4, 8 or 16 KiB) on disk.
//! In the buffer pool such a page has two images: the uncompressed
//! `UNIV_PAGE_SIZE` frame that the page, record and B-tree layers read,
//! and the compressed image described by [`PageZipDes`], which every
//! modification keeps in step and which is what is written to disk.
//!
//! # Format (`include/page0zip.ic`)
//!
//! The page header (`PAGE_DATA` bytes) is stored uncompressed, followed
//! by a zlib stream holding the index information
//! (`page_zip_fields_encode`, flushed with `Z_FULL_FLUSH`) and the
//! records without their `REC_N_NEW_EXTRA_BYTES` and without the
//! infimum and supremum, then the modification log (`m_start..m_end`,
//! terminated by a 0 byte), zero-filled space, the BLOB pointers (leaf
//! pages of clustered indexes), the uncompressed columns (`DB_TRX_ID`
//! and `DB_ROLL_PTR`, or the child page number of node pointers) indexed
//! by heap number, and the dense page directory, stored backwards.
//!
//! # zlib and byte identity
//!
//! The codec calls zlib (through `libz-sys`, the same crate and version
//! the C oracle links, see `page0zip_zlib.rs`) with exactly the
//! parameters, input windows, output limits and flush points of 1.0.6.
//! Compressed images are therefore byte-identical to the ones the C
//! library writes **when both are linked against the same zlib** (this
//! build: the system `libz` of macOS, zlib 1.2.12, see
//! [`zlib_version`]). Another zlib version may produce different but
//! mutually decompressible streams; the format does not depend on it.
//!
//! # Functions
//!
//! Positions are page offsets, as in 1.0.6 where they are pointers into
//! the page frame: `rec` is the origin of a record on the uncompressed
//! page `page` (`UNIV_PAGE_SIZE` bytes), and the descriptor's `data`
//! holds the compressed image. Where 1.0.6 takes an `mtr_t*` to write a
//! redo record, these take `Option<&mut dyn PageRedo>` and log the same
//! record type with the same body bytes (`MLOG_ZIP_*`); the caller adds
//! the space id and page number.
//!
//! Not here: `page_zip_reorganize` (it needs the page layer: see
//! [`page_zip_reorganize`](crate::page::page0page::page_zip_reorganize)),
//! and the compression statistics `page_zip_stat`.

pub use super::{
    page0zip_compress::{
        page_zip_compress, page_zip_compress_write_log, page_zip_copy_recs,
    },
    page0zip_decompress::{
        page_zip_decompress, page_zip_decompress_low, page_zip_validate,
        page_zip_validate_low,
    },
    page0zip_write::{
        page_zip_apply_compress, page_zip_apply_log_rec_body,
        page_zip_apply_write_blob_ptr, page_zip_apply_write_header,
        page_zip_apply_write_node_ptr, page_zip_clear_rec,
        page_zip_dir_add_slot, page_zip_dir_delete, page_zip_dir_insert,
        page_zip_parse_compress, page_zip_parse_write_blob_ptr,
        page_zip_parse_write_header, page_zip_parse_write_node_ptr,
        page_zip_rec_set_deleted, page_zip_rec_set_owned,
        page_zip_write_blob_ptr, page_zip_write_node_ptr, page_zip_write_rec,
        page_zip_write_trx_id_and_roll_ptr,
    },
    page0zip_zlib::{compress_bound, zlib_version},
};
use crate::{
    data::data0types::{
        DATA_CLIENT_TYPE_MASK, DATA_ROLL_PTR_LEN, DATA_SYS, DATA_TRX_ID,
        DATA_TRX_ID_LEN,
    },
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_LSN, FIL_PAGE_OFFSET,
        FIL_PAGE_TYPE,
    },
    innodb::innodb0types::{UNIV_PAGE_SIZE, UNIV_PAGE_SIZE_SHIFT},
    log::log0recv::MlogBody,
    mtr::mtr0types::MlogType,
    page::{
        page0page::{
            PAGE_DATA, PAGE_HEAP_NO_USER_LOW, PAGE_NEW_SUPREMUM_END,
            page_dir_get_n_heap, page_get_free_space_of_empty_low,
            page_get_n_recs, page_is_leaf,
        },
        page0types::PageRedo,
    },
    rem::{
        rem0rec::{
            BTR_EXTERN_FIELD_REF_SIZE, REC_MAX_DATA_SIZE,
            REC_N_NEW_EXTRA_BYTES, REC_NODE_PTR_SIZE,
        },
        rem0types::IndexDef,
    },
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

/// `PAGE_ZIP_START`: start offset of the area that is compressed.
pub const PAGE_ZIP_START: usize = PAGE_NEW_SUPREMUM_END;
/// `PAGE_ZIP_DIR_SLOT_SIZE`: size of a dense directory entry.
pub const PAGE_ZIP_DIR_SLOT_SIZE: usize = 2;
/// `PAGE_ZIP_DIR_SLOT_MASK`: mask of the record offset in an entry.
pub const PAGE_ZIP_DIR_SLOT_MASK: usize = 0x3fff;
/// `PAGE_ZIP_DIR_SLOT_OWNED`: the record owns a sparse directory slot.
pub const PAGE_ZIP_DIR_SLOT_OWNED: usize = 0x4000;
/// `PAGE_ZIP_DIR_SLOT_DEL`: the record is delete-marked.
pub const PAGE_ZIP_DIR_SLOT_DEL: usize = 0x8000;

/// `infimum_extra`: the extra bytes of the infimum record
/// (info_bits=0, n_owned=1, heap_no=0, status=2); the next pointer
/// follows.
pub(crate) const INFIMUM_EXTRA: [u8; 3] = [0x01, 0x00, 0x02];
/// `infimum_data`.
pub(crate) const INFIMUM_DATA: [u8; 8] = *b"infimum\0";
/// `supremum_extra_data`: heap_no=1, status=3, next=0, "supremum"
/// (after the n_owned byte).
pub(crate) const SUPREMUM_EXTRA_DATA: [u8; 12] =
    [0x00, 0x0b, 0x00, 0x00, b's', b'u', b'p', b'r', b'e', b'm', b'u', b'm'];

/// `DATA_TRX_ID_LEN + DATA_ROLL_PTR_LEN`.
pub(crate) const TRX_ROLL_LEN: usize = DATA_TRX_ID_LEN + DATA_ROLL_PTR_LEN;

#[inline]
pub(crate) fn rd2(b: &[u8], off: usize) -> usize {
    u16::from_be_bytes([b[off], b[off + 1]]) as usize
}

#[inline]
pub(crate) fn wr2(b: &mut [u8], off: usize, v: usize) {
    b[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes());
}

/// `dict_index_get_sys_col_pos(index, DATA_TRX_ID)` for a clustered
/// index: the `DATA_SYS` field of type `DATA_TRX_ID`. Indexes built from
/// a redo record's index description (`mlog_parse_index`) mark the
/// system fields without the type, and 1.0.6 always places `DB_TRX_ID`
/// right after the unique fields, so that is the fallback.
pub(crate) fn trx_id_col(index: &IndexDef) -> usize {
    index
        .fields
        .iter()
        .position(|f| {
            f.mtype as usize == DATA_SYS
                && f.prtype as usize & DATA_CLIENT_TYPE_MASK == DATA_TRX_ID
        })
        .unwrap_or(index.n_uniq)
}

/// `page_zip_empty_size`: the guaranteed free space on an empty
/// compressed page of `zip_size` bytes for an index of `n_fields`
/// fields.
pub fn page_zip_empty_size(n_fields: usize, zip_size: usize) -> usize {
    let size = zip_size as isize
        // the page header and the longest uncompressed data of a record
        - (PAGE_DATA
            + PAGE_ZIP_DIR_SLOT_SIZE
            + TRX_ROLL_LEN
            + 1 // encoded heap_no==2 in page_zip_write_rec()
            + 1 // end of modification log
            - REC_N_NEW_EXTRA_BYTES) as isize
        // page_zip_fields_encode()
        - compress_bound(2 * (n_fields + 1)) as isize;
    size.max(0) as usize
}

/// `page_zip_rec_needs_ext`: whether a record of `rec_size` bytes
/// (header included) is too big to be stored locally, on a compressed
/// page of `zip_size` bytes (0 for an uncompressed page).
pub fn page_zip_rec_needs_ext(
    rec_size: usize,
    comp: bool,
    n_fields: usize,
    zip_size: usize,
) -> bool {
    if rec_size >= REC_MAX_DATA_SIZE {
        return true;
    }
    if zip_size != 0 {
        debug_assert!(comp);
        // One dense directory entry per record but no record header;
        // one byte for the encoded heap number.
        return rec_size - (REC_N_NEW_EXTRA_BYTES - 2)
            >= page_zip_empty_size(n_fields, zip_size).wrapping_sub(1)
            || rec_size >= page_get_free_space_of_empty_low(true) / 2;
    }
    rec_size >= page_get_free_space_of_empty_low(comp) / 2
}

/// `page_zip_simple_validate`: the descriptor is plausible.
pub fn page_zip_simple_validate(page_zip: &PageZipDes) -> bool {
    let size = page_zip.size();
    (page_zip.ssize as usize) < PAGE_ZIP_NUM_SSIZE
        && page_zip.data.len() == size
        && size > PAGE_DATA + PAGE_ZIP_DIR_SLOT_SIZE
        && page_zip.m_start <= page_zip.m_end
        && (page_zip.m_end as usize) < size
        && (page_zip.n_blobs as usize) < size / BTR_EXTERN_FIELD_REF_SIZE
}

/// The size of the uncompressed portion of a user record (dense
/// directory entry plus `DB_TRX_ID`/`DB_ROLL_PTR` or node pointer), the
/// `entry_size` output of `page_zip_get_trailer_len`.
pub fn page_zip_entry_size(page_zip: &PageZipDes, is_clust: bool) -> usize {
    if !page_is_leaf(&page_zip.data) {
        PAGE_ZIP_DIR_SLOT_SIZE + REC_NODE_PTR_SIZE
    } else if is_clust {
        PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN
    } else {
        PAGE_ZIP_DIR_SLOT_SIZE
    }
}

/// `page_zip_get_trailer_len`: the length of the page trailer (dense
/// directory, uncompressed columns and BLOB pointers), not including the
/// terminating zero byte of the modification log.
pub fn page_zip_get_trailer_len(
    page_zip: &PageZipDes,
    is_clust: bool,
) -> usize {
    (page_dir_get_n_heap(&page_zip.data).wrapping_sub(2))
        .wrapping_mul(page_zip_entry_size(page_zip, is_clust))
        + page_zip.n_blobs as usize * BTR_EXTERN_FIELD_REF_SIZE
}

/// `page_zip_max_ins_size`: the size of the largest record that can be
/// inserted without recompressing the page (zero or negative: none).
pub fn page_zip_max_ins_size(page_zip: &PageZipDes, is_clust: bool) -> isize {
    let trailer_len = page_zip_get_trailer_len(page_zip, is_clust)
        + page_zip_entry_size(page_zip, is_clust);
    page_zip.size() as isize
        - trailer_len as isize
        - page_zip.m_end as isize
        - (REC_N_NEW_EXTRA_BYTES - 2) as isize
}

/// `page_zip_available`: whether the modification log has room for a
/// record of `length` bytes (header included); `create` if the record is
/// added to the heap.
pub fn page_zip_available(
    page_zip: &PageZipDes,
    is_clust: bool,
    length: usize,
    create: bool,
) -> bool {
    debug_assert!(length > REC_N_NEW_EXTRA_BYTES);
    let mut trailer_len = page_zip_get_trailer_len(page_zip, is_clust);
    // The fixed extra bytes are not stored; at most 2 bytes identify
    // the record.
    let length = length - (REC_N_NEW_EXTRA_BYTES - 2);
    if create {
        trailer_len += page_zip_entry_size(page_zip, is_clust);
    }
    length + trailer_len + (page_zip.m_end as usize) < page_zip.size()
}

/// `page_zip_dir_size`: the size of the dense page directory, deleted
/// records (the free list) included.
pub fn page_zip_dir_size(page_zip: &PageZipDes) -> usize {
    PAGE_ZIP_DIR_SLOT_SIZE
        * page_dir_get_n_heap(&page_zip.data)
            .saturating_sub(PAGE_HEAP_NO_USER_LOW)
}

/// `page_zip_dir_user_size`: the size of the dense page directory of
/// the existing records (the free list excluded).
pub fn page_zip_dir_user_size(page_zip: &PageZipDes) -> usize {
    PAGE_ZIP_DIR_SLOT_SIZE * page_get_n_recs(&page_zip.data)
}

/// `page_zip_dir_find_low`: the entry for the record at page offset
/// `offset` among the entries `data[start..end]`, as an offset in
/// `data`.
pub(crate) fn page_zip_dir_find_low(
    data: &[u8],
    start: usize,
    end: usize,
    offset: usize,
) -> Option<usize> {
    (start..end)
        .step_by(PAGE_ZIP_DIR_SLOT_SIZE)
        .find(|&s| rd2(data, s) & PAGE_ZIP_DIR_SLOT_MASK == offset)
}

/// `page_zip_dir_find`: the dense directory entry of the existing record
/// at page offset `offset`, as an offset in `page_zip.data`.
pub fn page_zip_dir_find(
    page_zip: &PageZipDes,
    offset: usize,
) -> Option<usize> {
    let end = page_zip.size();
    let start = end.checked_sub(page_zip_dir_user_size(page_zip))?;
    page_zip_dir_find_low(&page_zip.data, start, end, offset)
}

/// `page_zip_dir_find_free`: the dense directory entry of the deleted
/// record (on the free list) at page offset `offset`.
pub fn page_zip_dir_find_free(
    page_zip: &PageZipDes,
    offset: usize,
) -> Option<usize> {
    let end = page_zip.size();
    let start = end.checked_sub(page_zip_dir_size(page_zip))?;
    let user = end.checked_sub(page_zip_dir_user_size(page_zip))?;
    page_zip_dir_find_low(&page_zip.data, start, user.max(start), offset)
}

/// `page_zip_dir_get`: dense directory entry `slot` (0 = first user
/// record): the record offset, possibly ORed with
/// [`PAGE_ZIP_DIR_SLOT_DEL`] or [`PAGE_ZIP_DIR_SLOT_OWNED`].
pub fn page_zip_dir_get(page_zip: &PageZipDes, slot: usize) -> usize {
    rd2(&page_zip.data, page_zip.size() - PAGE_ZIP_DIR_SLOT_SIZE * (slot + 1))
}

/// `page_zip_write_header`: copies `page[pos..pos + length]` (already
/// written on the uncompressed page, `pos + length < PAGE_DATA`) to the
/// compressed page, logged as `MLOG_ZIP_WRITE_HEADER` if `redo` is given.
pub fn page_zip_write_header(
    page_zip: &mut PageZipDes,
    page: &[u8],
    pos: usize,
    length: usize,
    redo: Option<&mut dyn PageRedo>,
) {
    debug_assert!(pos < PAGE_DATA);
    page_zip.data[pos..pos + length].copy_from_slice(&page[pos..pos + length]);
    if let Some(r) = redo {
        page_zip_write_header_log(page, pos, length, r);
    }
}

/// `page_zip_write_header_log`: the `MLOG_ZIP_WRITE_HEADER` record of
/// writing `page[pos..pos + length]` of the page header.
pub fn page_zip_write_header_log(
    page: &[u8],
    pos: usize,
    length: usize,
    redo: &mut dyn PageRedo,
) {
    debug_assert!(pos + length < PAGE_DATA);
    if !redo.enabled() {
        return;
    }
    redo.log(
        MlogType::MLogZipWriteHeader,
        MlogBody::ZipWriteHeader {
            offset: pos as u8,
            data: page[pos..pos + length].to_vec(),
        },
    );
}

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
