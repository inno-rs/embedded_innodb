//! Insert buffer bitmap pages (`ibuf/ibuf0ibuf.c`): 4 bits per page of
//! each group of `UNIV_PAGE_SIZE` pages, on the bitmap page at offset
//! `FSP_IBUF_BITMAP_OFFSET` of the group.
//!
//! The bits of page `n` start at bit `(n % UNIV_PAGE_SIZE) * 4` of the
//! bitmap (`IBUF_BITMAP` = `PAGE_DATA`), bit 0 being the least
//! significant bit of a byte:
//!
//! * `IBUF_BITMAP_FREE` (2 bits): the free space of a secondary index
//!   leaf in units of `UNIV_PAGE_SIZE / 32` bytes (0..3, where 3 means
//!   at least 4 units). The bit at `IBUF_BITMAP_FREE` is the *high* bit
//!   of the value and the next bit the low one (`ut_bit_get_nth`).
//! * `IBUF_BITMAP_BUFFERED`: the insert buffer holds entries for the page.
//! * `IBUF_BITMAP_IBUF`: the page belongs to the ibuf tree or its free
//!   list (space 0 only).
//!
//! Every write is `mlog_write_ulint(.., MLOG_1BYTE)` of the whole byte.
//!
//! The free bits of secondary index leaves are maintained by the B-tree
//! (`ibuf_update_free_bits_*`, `ibuf_reset_free_bits`). The bits must
//! never exceed the free space of a page: they are decreased or reset in
//! a mini-transaction committed before the one that changes the page
//! ([`BtrIo::ibuf_set_free_bits_separately`]), or set exactly in the same
//! mini-transaction.
//!
//! The functions leave a bitmap page alone unless its `FIL_PAGE_TYPE` is
//! `FIL_PAGE_IBUF_BITMAP`; in a tablespace 1.0.6 created that is always
//! the case, but the synthetic spaces of some tests have no bitmap pages.

use zerocopy::FromBytes;

use crate::{
    btr::{btr0btr::frame, btr0io::BtrIo},
    fil::fil0types::{FilHeader, FilPageType},
    fsp::fsp0types::{FSP_IBUF_BITMAP_OFFSET, fsp_page_size},
    fut::fut0fut::FilePages,
    ibuf::ibuf0types::{
        IBUF_BITMAP, IBUF_BITMAP_BUFFERED, IBUF_BITMAP_FREE,
        IBUF_BITS_PER_PAGE, IBUF_PAGE_SIZE_PER_FREE_SPACE,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, UNIV_PAGE_SIZE},
    page::{
        page0page::{
            page_get_max_insert_size_after_reorganize, page_has_prefixes,
            page_is_leaf, page_is_unfinished,
        },
        page0types::PageWrite,
        page0zip::{PageZipDes, page_zip_max_ins_size},
    },
};

/// `ibuf_bitmap_page_no_calc`: the bitmap page describing `page_no` in a
/// space whose compressed page size is `zip_size` (0: uncompressed; a
/// bitmap page describes `zip_size` pages of a compressed space).
pub fn ibuf_bitmap_page_no_calc(zip_size: usize, page_no: PageNo) -> PageNo {
    FSP_IBUF_BITMAP_OFFSET + (page_no & !(fsp_page_size(zip_size) as u32 - 1))
}

/// The bitmap page describing `page`.
pub fn ibuf_bitmap_page_id(zip_size: usize, page: PageId) -> PageId {
    PageId {
        space_id: page.space_id,
        page_no: ibuf_bitmap_page_no_calc(zip_size, page.page_no),
    }
}

/// `(byte offset in the page, bit in the byte)` of bit `bit` of `page_no`.
pub fn ibuf_bitmap_bit_pos(
    zip_size: usize,
    page_no: PageNo,
    bit: usize,
) -> (usize, usize) {
    debug_assert!(bit < IBUF_BITS_PER_PAGE);
    let bit_offset = (page_no as usize & (fsp_page_size(zip_size) - 1))
        * IBUF_BITS_PER_PAGE
        + bit;
    (IBUF_BITMAP + bit_offset / 8, bit_offset % 8)
}

/// Whether `b` is an ibuf bitmap page.
pub fn is_bitmap_page(b: &[u8]) -> bool {
    FilHeader::ref_from_prefix(b).is_ok_and(|(h, _)| {
        h.page_type.get() == FilPageType::IbufBitmap as u16
    })
}

/// `ibuf_bitmap_page_get_bits`: the bits `bit` of `page_no` on the
/// bitmap page `b` (2 bits for `IBUF_BITMAP_FREE`, else 1).
pub fn ibuf_bitmap_page_get_bits(
    b: &[u8],
    zip_size: usize,
    page_no: PageNo,
    bit: usize,
) -> u8 {
    let (byte, nth) = ibuf_bitmap_bit_pos(zip_size, page_no, bit);
    let map_byte = b[byte];
    let mut value = (map_byte >> nth) & 1;
    if bit == IBUF_BITMAP_FREE {
        debug_assert!(nth + 1 < 8);
        value = value * 2 + ((map_byte >> (nth + 1)) & 1);
    }
    value
}

/// The pages that the bitmap page `b`, which is page `bitmap`, marks as
/// `IBUF_BITMAP_BUFFERED`.
pub fn ibuf_bitmap_page_buffered(
    b: &[u8],
    zip_size: usize,
    bitmap: PageNo,
) -> Vec<PageNo> {
    let first = bitmap - FSP_IBUF_BITMAP_OFFSET;
    let n = fsp_page_size(zip_size);
    let bits = &b[IBUF_BITMAP..IBUF_BITMAP + n * IBUF_BITS_PER_PAGE / 8];
    let mut pages = Vec::new();
    for (i, part) in bits.chunks(32).enumerate() {
        // Most are 0, also those of the free space.
        if part.iter().fold(0, |all, byte| all | byte) == 0 {
            continue;
        }
        let from = first + (i * 32 * 8 / IBUF_BITS_PER_PAGE) as u32;
        pages.extend((from..from + 64).filter(|&page_no| {
            let bit = IBUF_BITMAP_BUFFERED;
            ibuf_bitmap_page_get_bits(b, zip_size, page_no, bit) == 1
        }));
    }
    pages
}

/// The bitmap byte holding the bits of `page_no` after setting bits `bit`
/// to `val`, and its offset.
pub fn ibuf_bitmap_set_bits_byte(
    b: &[u8],
    zip_size: usize,
    page_no: PageNo,
    bit: usize,
    val: u8,
) -> (usize, u8) {
    let (byte, nth) = ibuf_bitmap_bit_pos(zip_size, page_no, bit);
    let mut map_byte = b[byte];
    let set = |m: u8, n: usize, v: u8| (m & !(1 << n)) | ((v & 1) << n);
    if bit == IBUF_BITMAP_FREE {
        debug_assert!(val <= 3);
        map_byte = set(map_byte, nth, val / 2);
        map_byte = set(map_byte, nth + 1, val % 2);
    } else {
        debug_assert!(val <= 1);
        map_byte = set(map_byte, nth, val);
    }
    (byte, map_byte)
}

/// `ibuf_bitmap_page_set_bits`: sets bits `bit` of `page_no` on the
/// bitmap page `p` (`MLOG_1BYTE`).
pub fn ibuf_bitmap_page_set_bits(
    p: &mut impl PageWrite,
    zip_size: usize,
    page_no: PageNo,
    bit: usize,
    val: u8,
) {
    let (off, v) =
        ibuf_bitmap_set_bits_byte(p.as_ref(), zip_size, page_no, bit, val);
    p.write_u8(off, v);
}

/// `ibuf_index_page_calc_free_bits`: the free bits for a page whose
/// maximum insert size after a reorganization is `max_ins_size`, in a
/// space whose compressed page size is `zip_size` (0: uncompressed; the
/// unit is then `zip_size / 32` bytes).
pub fn ibuf_index_page_calc_free_bits_low(
    zip_size: usize,
    max_ins_size: usize,
) -> u8 {
    let page_size = if zip_size != 0 { zip_size } else { UNIV_PAGE_SIZE };
    let n = max_ins_size / (page_size / IBUF_PAGE_SIZE_PER_FREE_SPACE);
    match n {
        3 => 2,
        n if n > 3 => 3,
        n => n as u8,
    }
}

/// [`ibuf_index_page_calc_free_bits_low`] of an uncompressed page.
pub fn ibuf_index_page_calc_free_bits(max_ins_size: usize) -> u8 {
    ibuf_index_page_calc_free_bits_low(0, max_ins_size)
}

/// `ibuf_index_page_calc_free_from_bits`: the free space the bits
/// promise on a page of a space of `zip_size` (0: uncompressed).
pub fn ibuf_index_page_calc_free_from_bits_low(
    zip_size: usize,
    bits: u8,
) -> usize {
    debug_assert!(bits < 4);
    let bits = bits as usize;
    if zip_size != 0 {
        if bits == 3 {
            return 4 * zip_size / IBUF_PAGE_SIZE_PER_FREE_SPACE;
        }
        return bits * zip_size / IBUF_PAGE_SIZE_PER_FREE_SPACE;
    }
    if bits == 3 {
        return 4 * UNIV_PAGE_SIZE / IBUF_PAGE_SIZE_PER_FREE_SPACE;
    }
    bits * (UNIV_PAGE_SIZE / IBUF_PAGE_SIZE_PER_FREE_SPACE)
}

/// [`ibuf_index_page_calc_free_from_bits_low`] of an uncompressed page.
pub fn ibuf_index_page_calc_free_from_bits(bits: u8) -> usize {
    ibuf_index_page_calc_free_from_bits_low(0, bits)
}

/// `ibuf_index_page_calc_free_zip`: the free bits of the compressed
/// index page `p` / `page_zip`: the smaller of the free space after a
/// reorganization and the room in the modification log
/// (`page_zip_max_ins_size`).
pub fn ibuf_index_page_calc_free_zip(p: &[u8], page_zip: &PageZipDes) -> u8 {
    let mut max_ins_size = page_get_max_insert_size_after_reorganize(p, 1);
    let zip_max_ins = page_zip_max_ins_size(page_zip, false);
    if zip_max_ins < 0 {
        return 0;
    }
    max_ins_size = max_ins_size.min(zip_max_ins as usize);
    ibuf_index_page_calc_free_bits_low(page_zip.data.len(), max_ins_size)
}

/// `ibuf_index_page_calc_free`: the free bits of the index page `p` (with
/// its compressed image, for a page of a compressed space). They are 0 if the
/// next page has no node pointer yet: a row that belongs there would be
/// buffered for this page, and no search would find it.
pub fn ibuf_index_page_calc_free_low(
    p: &[u8],
    page_zip: Option<&PageZipDes>,
) -> u8 {
    if page_has_prefixes(p) && page_is_unfinished(p) {
        return 0;
    }
    match page_zip {
        Some(z) => ibuf_index_page_calc_free_zip(p, z),
        None => ibuf_index_page_calc_free_bits(
            page_get_max_insert_size_after_reorganize(p, 1),
        ),
    }
}

/// [`ibuf_index_page_calc_free_low`] of an uncompressed page.
pub fn ibuf_index_page_calc_free(p: &[u8]) -> u8 {
    ibuf_index_page_calc_free_low(p, None)
}

/// [`ibuf_index_page_calc_free_low`] of `page`, latched by `io`.
pub async fn ibuf_index_page_calc_free_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<u8, DbErr> {
    let (p, z) = io.page_zip(page).await?;
    Ok(ibuf_index_page_calc_free_low(p, z))
}

/// Reads bits `bit` of `page` from its bitmap page, X-latched in `io`.
/// `None` if there is no bitmap page.
pub async fn ibuf_bitmap_get_bits<IO: FilePages + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
) -> Result<Option<u8>, DbErr> {
    let zip_size = io.space_zip_size(page.space_id)?;
    let bm = ibuf_bitmap_page_id(zip_size, page);
    let b = io.page(bm.space_id, bm.page_no).await?;
    if !is_bitmap_page(b) {
        return Ok(None);
    }
    Ok(Some(ibuf_bitmap_page_get_bits(b, zip_size, page.page_no, bit)))
}

/// Sets bits `bit` of `page` on its bitmap page, X-latched in `io`.
/// Returns `false` if there is no bitmap page.
pub async fn ibuf_bitmap_set_bits<IO: FilePages + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
    val: u8,
) -> Result<bool, DbErr> {
    let zip_size = io.space_zip_size(page.space_id)?;
    let bm = ibuf_bitmap_page_id(zip_size, page);
    if !is_bitmap_page(io.page(bm.space_id, bm.page_no).await?) {
        return Ok(false);
    }
    let mut p = io.page_mut(bm.space_id, bm.page_no).await?;
    ibuf_bitmap_page_set_bits(&mut p, zip_size, page.page_no, bit, val);
    Ok(true)
}

// ---------------------------------------------------------------------------
// Free bits of secondary index leaves, as the B-tree maintains them.

/// `ibuf_set_free_bits_low`: sets the free bits of the leaf `page` in
/// this mini-transaction (nothing for a non-leaf page).
pub async fn ibuf_set_free_bits_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    val: u8,
) -> Result<(), DbErr> {
    if !page_is_leaf(frame(io, page).await?) {
        return Ok(());
    }
    ibuf_bitmap_set_bits(io, page, IBUF_BITMAP_FREE, val).await?;
    Ok(())
}

/// `ibuf_reset_free_bits`: sets the free bits of the leaf `page`
/// (latched by `io`) to 0 in a separate mini-transaction.
pub async fn ibuf_reset_free_bits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), DbErr> {
    if !page_is_leaf(frame(io, page).await?) {
        return Ok(());
    }
    io.ibuf_set_free_bits_separately(page, 0).await
}

/// `ibuf_update_free_bits_if_full`: lowers the free bits of the leaf
/// `page` (latched by `io`) in a separate mini-transaction if it became
/// fuller. `max_ins_size` is the maximum insert size after
/// reorganization before the operation. With `increase`, an upper limit of
/// the space the operation uses, the page needn't have changed yet.
pub async fn ibuf_update_free_bits_if_full<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    max_ins_size: usize,
    increase: Option<usize>,
) -> Result<(), DbErr> {
    let before = ibuf_index_page_calc_free_bits(max_ins_size);
    let after = match increase {
        Some(inc) => {
            ibuf_index_page_calc_free_bits(max_ins_size.saturating_sub(inc))
        }
        None => ibuf_index_page_calc_free(frame(io, page).await?),
    };
    let p = frame(io, page).await?;
    if page_has_prefixes(p) && page_is_unfinished(p) {
        // The bits are 0 already.
        return Ok(());
    }
    // after == 0: 1.0.6 makes the page young in the LRU list
    // (buf_page_make_young); the pools have no such operation.
    if before > after {
        // ibuf_set_free_bits checks that the page is a leaf.
        if page_is_leaf(frame(io, page).await?) {
            io.ibuf_set_free_bits_separately(page, after).await?;
        }
    }
    Ok(())
}

/// `ibuf_update_free_bits_low`: sets the free bits of the leaf `page` to
/// its free space in this mini-transaction, if they changed from the
/// value for `max_ins_size` (the maximum insert size before the
/// operation).
pub async fn ibuf_update_free_bits_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    max_ins_size: usize,
) -> Result<(), DbErr> {
    let before = ibuf_index_page_calc_free_bits(max_ins_size);
    let after = ibuf_index_page_calc_free(frame(io, page).await?);
    if before != after {
        ibuf_set_free_bits_low(io, page, after).await?;
    }
    Ok(())
}

/// Serializes latching two bitmap pages (`ibuf_bitmap_mutex`).
static IBUF_BITMAP_MUTEX: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// `ibuf_update_free_bits_for_two_pages_low`: sets the free bits of the
/// two leaves to their free space in this mini-transaction. When the
/// two pages have different bitmap pages, the bitmap mutex keeps two
/// tasks from latching them in opposite orders.
pub async fn ibuf_update_free_bits_for_two_pages_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page1: PageId,
    page2: PageId,
) -> Result<(), DbErr> {
    let zip1 = io.space_zip_size(page1.space_id)?;
    let zip2 = io.space_zip_size(page2.space_id)?;
    let _g = if ibuf_bitmap_page_id(zip1, page1)
        != ibuf_bitmap_page_id(zip2, page2)
    {
        Some(IBUF_BITMAP_MUTEX.lock().await)
    } else {
        None
    };
    let state = ibuf_index_page_calc_free_page(io, page1).await?;
    ibuf_set_free_bits_low(io, page1, state).await?;
    let state = ibuf_index_page_calc_free_page(io, page2).await?;
    ibuf_set_free_bits_low(io, page2, state).await?;
    Ok(())
}

/// `ibuf_update_free_bits_zip`: sets the free bits of the compressed
/// leaf `page` (X-latched by `io`) to its present free space, in this
/// mini-transaction.
pub async fn ibuf_update_free_bits_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), DbErr> {
    let after = {
        let (p, z) = io.page_zip(page).await?;
        let z = z.ok_or(DbErr::Corruption)?;
        if !page_is_leaf(p) {
            return Err(DbErr::Corruption);
        }
        ibuf_index_page_calc_free_zip(p, z)
    };
    // after == 0: 1.0.6 makes the page young in the LRU list.
    ibuf_bitmap_set_bits(io, page, IBUF_BITMAP_FREE, after).await?;
    Ok(())
}
