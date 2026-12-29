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
//! (`ibuf_update_free_bits_*`, `ibuf_set_free_bits_*`). The bits must never
//! exceed the free space of a page. So the mini-transaction that changes the
//! page sets them too, and latches the bitmap page before its first change.
//!
//! The functions leave a bitmap page alone unless its `FIL_PAGE_TYPE` is
//! `FIL_PAGE_IBUF_BITMAP`; in a tablespace 1.0.6 created that is always
//! the case, but the synthetic spaces of some tests have no bitmap pages.

use zerocopy::FromBytes;

use crate::{
    btr::{
        btr0btr::frame,
        btr0io::{BtrIo, PageLatch},
    },
    fil::fil0types::{FilHeader, FilPageType},
    fsp::fsp0types::{FSP_IBUF_BITMAP_OFFSET, fsp_page_size},
    ibuf::ibuf0types::{
        IBUF_BITMAP, IBUF_BITMAP_FREE, IBUF_BITS_PER_PAGE,
        IBUF_PAGE_SIZE_PER_FREE_SPACE,
    },
    innodb::innodb0types::{DbErr, PageId, PageNo, UNIV_PAGE_SIZE},
    mtr::mtr0stop::Stop,
    page::{
        page0page::{
            page_dir_calc_reserved_space, page_get_data_size,
            page_get_free_space_of_empty,
            page_get_max_insert_size_after_reorganize, page_get_n_recs,
            page_has_prefixes, page_is_leaf, page_is_unfinished,
        },
        page0types::PageWrite,
        page0zip::{PageZipDes, page_zip_max_ins_size},
    },
};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};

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
pub fn ibuf_index_page_calc_free_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<u8, DbErr> {
    let (p, z) = io.page_zip(page)?;
    Ok(ibuf_index_page_calc_free_low(p, z))
}

/// Reads bits `bit` of `page` from its bitmap page, which this X-latches in
/// `io`. `None` if there is no bitmap page.
pub fn ibuf_bitmap_get_bits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
) -> Result<Option<u8>, Stop> {
    ibuf_try_latch_bitmap_page(io, page)?;
    Ok(ibuf_bitmap_get_bits_held(io, page, bit)?)
}

/// X-latches the bitmap page of `page` for [`ibuf_bitmap_get_bits_held`] and
/// [`ibuf_bitmap_set_bits_held`], if that takes no waiting. A step does this
/// before its first change, and latches no other page afterwards.
pub(crate) fn ibuf_try_latch_bitmap_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), Stop> {
    let zip_size = io.space_zip_size(page.space_id)?;
    io.try_latch(ibuf_bitmap_page_id(zip_size, page), PageLatch::X)
}

/// [`ibuf_bitmap_get_bits`] on a bitmap page that `io` has latched.
pub(crate) fn ibuf_bitmap_get_bits_held<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
) -> Result<Option<u8>, DbErr> {
    let zip_size = io.space_zip_size(page.space_id)?;
    let b = io.held(ibuf_bitmap_page_id(zip_size, page))?;
    Ok(is_bitmap_page(b)
        .then(|| ibuf_bitmap_page_get_bits(b, zip_size, page.page_no, bit)))
}

/// [`ibuf_bitmap_set_bits`] on a bitmap page that `io` has latched.
pub(crate) fn ibuf_bitmap_set_bits_held<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
    val: u8,
) -> Result<bool, DbErr> {
    let zip_size = io.space_zip_size(page.space_id)?;
    let bm = ibuf_bitmap_page_id(zip_size, page);
    if !is_bitmap_page(io.held(bm)?) {
        return Ok(false);
    }
    let mut p = io.held_mut(bm)?;
    ibuf_bitmap_page_set_bits(&mut p, zip_size, page.page_no, bit, val);
    Ok(true)
}

/// Sets bits `bit` of `page` on its bitmap page, which this X-latches in `io`.
/// Returns `false` if there is no bitmap page.
pub fn ibuf_bitmap_set_bits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    bit: usize,
    val: u8,
) -> Result<bool, Stop> {
    ibuf_try_latch_bitmap_page(io, page)?;
    Ok(ibuf_bitmap_set_bits_held(io, page, bit, val)?)
}

// ---------------------------------------------------------------------------
// Free bits of secondary index leaves, as the B-tree maintains them.

/// `ibuf_set_free_bits_low`: sets the free bits of the leaf `page` in
/// this mini-transaction (nothing for a non-leaf page).
pub fn ibuf_set_free_bits_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    val: u8,
) -> Result<(), Stop> {
    if !page_is_leaf(frame(io, page)?) {
        return Ok(());
    }
    ibuf_bitmap_set_bits(io, page, IBUF_BITMAP_FREE, val)?;
    Ok(())
}

/// Whether the free bits of the uncompressed leaf `p` fall if it gets
/// `increase` bytes. `max_ins_size` is its maximum insert size after
/// reorganization.
pub(crate) fn ibuf_free_bits_fall(
    p: &[u8],
    max_ins_size: usize,
    increase: usize,
) -> bool {
    #[cfg(test)]
    if is_planted(Plant::FreeBitsNotLowered) {
        return false;
    }
    let before = ibuf_index_page_calc_free_bits(max_ins_size);
    let after = max_ins_size.saturating_sub(increase);
    // Those of an unfinished page are 0 already.
    before > ibuf_index_page_calc_free_bits(after)
        && !(page_has_prefixes(p) && page_is_unfinished(p))
}

/// Whether the free bits of the uncompressed leaf `p` change if a record of
/// `rec_size` bytes is deleted (`ibuf_update_free_bits_low`, before the
/// change).
/// If this said no by mistake, the bits would stay too low, which is allowed.
pub fn ibuf_delete_changes_free_bits(p: &[u8], rec_size: usize) -> bool {
    let before = ibuf_index_page_calc_free_bits(
        page_get_max_insert_size_after_reorganize(p, 1),
    );
    if page_has_prefixes(p) && page_is_unfinished(p) {
        return before != 0;
    }
    let occupied = page_get_data_size(p) - rec_size
        + page_dir_calc_reserved_space(p, page_get_n_recs(p));
    let after = page_get_free_space_of_empty(p).saturating_sub(occupied);
    before != ibuf_index_page_calc_free_bits(after)
}

/// Sets the free bits of the leaf `page` to its free space, in this
/// mini-transaction, which holds the bitmap page
/// ([`ibuf_try_latch_bitmap_page`]).
pub fn ibuf_set_free_bits_held<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), DbErr> {
    let free = ibuf_index_page_calc_free_page(io, page)?;
    ibuf_bitmap_set_bits_held(io, page, IBUF_BITMAP_FREE, free)?;
    Ok(())
}

/// `ibuf_update_free_bits_for_two_pages_low`: sets the free bits of the
/// two leaves to their free space in this mini-transaction. If they have
/// different bitmap pages, the lower one is latched first. 1.0.6 has a mutex
/// for this (`ibuf_bitmap_mutex`).
pub fn ibuf_update_free_bits_for_two_pages_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page1: PageId,
    page2: PageId,
) -> Result<(), Stop> {
    // A leaf with a higher number never has a lower bitmap page.
    debug_assert_eq!(page1.space_id, page2.space_id);
    let mut pages = [page1, page2];
    pages.sort_by_key(|p| p.page_no);
    for page in pages {
        let state = ibuf_index_page_calc_free_page(io, page)?;
        ibuf_set_free_bits_low(io, page, state)?;
    }
    Ok(())
}

/// `ibuf_update_free_bits_zip`: sets the free bits of the compressed
/// leaf `page` (X-latched by `io`) to its present free space, in this
/// mini-transaction.
pub fn ibuf_update_free_bits_zip<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), Stop> {
    let after = {
        let (p, z) = io.page_zip(page)?;
        let z = z.ok_or(DbErr::Corruption)?;
        if !page_is_leaf(p) {
            return Err(DbErr::Corruption.into());
        }
        ibuf_index_page_calc_free_zip(p, z)
    };
    // after == 0: 1.0.6 makes the page young in the LRU list.
    ibuf_bitmap_set_bits(io, page, IBUF_BITMAP_FREE, after)?;
    Ok(())
}
