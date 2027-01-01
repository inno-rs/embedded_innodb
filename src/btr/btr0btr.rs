//! The B-tree (`btr/btr0btr.c`): creating and freeing trees, page
//! allocation, node pointers, page splits and root raises, page
//! reorganization, and validation.
//!
//! Every function takes the [`BtrIo`] the tree lives in and the index
//! descriptor. Pages are latched in the io's mini-transaction memo the
//! way 1.0.6 latches them; modifications check (in debug builds) that
//! the page is X-latched. Lock-table maintenance goes to
//! [`BtrIo::lock_sys`] at the points 1.0.6 calls the `lock_update_*` and
//! `lock_move_*` hooks.
//!
//! Every modification goes through the mini-transaction's logged page
//! access ([`frame_mut`] returns an [`MtrPage`]) and writes the records
//! 1.0.6 writes: `MLOG_(COMP_)PAGE_CREATE`, `REC_INSERT`,
//! `LIST_END_COPY_CREATED`, `LIST_{END,START}_DELETE`,
//! `PAGE_REORGANIZE`, `REC_MIN_MARK` and `MLOG_nBYTES` for the header
//! fields and the FIL links.
//!
//! On a page of a compressed tablespace (`ROW_FORMAT=COMPRESSED`) the
//! functions take the zip branches of 1.0.6: pages are created with
//! `page_create_zip`, header fields and FIL links go to both images
//! (`MLOG_ZIP_WRITE_HEADER`), node pointers through
//! `page_zip_write_node_ptr`, record lists are copied and then compressed
//! (or reorganized and compressed, or copied byte for byte with
//! `page_zip_copy_recs` when they do not fit), and a reorganization that
//! does not compress leaves the page as it was.

use std::{borrow::Cow, fmt::Write as _};

use super::btr0order::{Beside, NewPage};
use crate::fsp::{
    fsp0ahead::{Ahead, PageCopies, ahead},
    fsp0fsp::fsp_lock_space,
    fsp0io::FspIo,
};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    btr::btr0cur::{
        btr_cur_delete_on_level, btr_cur_insert_on_level, btr_cur_search_level,
    },
    ibuf::ibuf0bitmap::{
        ibuf_bitmap_page_id, ibuf_bitmap_set_bits_held,
        ibuf_set_free_bits_held, ibuf_set_free_bits_low,
    },
    ibuf::ibuf0types::IBUF_BITMAP_FREE,
    mtr::mtr0stop::Stop,
    ut::ut0latch::{Latch, note},
};
use crate::{
    btr::{
        btr0blink::btr_page_high_key,
        btr0cur::{BtrCur, btr_cur_compress_if_useful},
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    data::data0types::{
        DATA_NOT_NULL, DATA_SYS_CHILD, DFieldBuilder, DTuple, DType,
    },
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_NEXT, FIL_PAGE_PREV,
        FILL_NULL, FilHeader, FilPageType,
    },
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, InodeRef, fseg_alloc_free_page_of, fseg_create,
            fseg_free_page_of, fseg_free_step, fseg_free_step_not_header,
            fseg_free_step_not_last, fseg_id, fseg_n_reserved_pages,
        },
        fsp0types::{Direction, SegHeader},
    },
    fut::fut0fut::waiting,
    fut::fut0lst::{
        FilAddr, flst_add_first, flst_get_first, flst_get_next_addr,
        flst_remove,
    },
    ibuf::ibuf0bitmap::ibuf_update_free_bits_for_two_pages_low,
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    lock::lock0types::PageRef,
    log::{
        log0apply::{btr_page_reorganize_block, mlog_index_desc},
        log0recv::MlogBody,
    },
    mtr::{mtr0mtr::MtrPage, mtr0types::MlogType},
    page::{
        page0cur::{
            PAGE_CUR_L, PAGE_CUR_LE, page_cur_search, page_cur_tuple_insert,
        },
        page0key::{
            cmp_whole_recs, page_left_out, page_rec_cmp, page_rec_get_child,
            page_rec_get_offsets, page_rec_to_owned, page_rec_whole,
        },
        page0page::*,
        page0types::{PageRedo, PageWrite},
        page0zip::{
            PageZipDes, page_zip_copy_recs, page_zip_empty_size,
            page_zip_validate, page_zip_write_header, page_zip_write_node_ptr,
        },
    },
    rem::{
        rem0key::shorten_separator,
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_STATUS_NODE_PTR, RecOffsets,
            rec_convert_dtuple_to_owned, rec_copy_prefix_to_dtuple,
            rec_get_info_bits, rec_get_n_fields_old, rec_get_nth_field,
            rec_get_offsets, rec_get_status, rec_print, rec_set_info_bits,
        },
        rem0types::{
            DICT_CLUSTERED, DICT_IBUF, DICT_UNIVERSAL, IndexDef, TreeSegs,
            dtype_get_fixed_size_low,
        },
    },
};
use std::collections::{BTreeSet, HashSet};

/// Decodes the 4-byte child page number of a node pointer: big-endian
/// (`btr_node_ptr_get_child_page_no` uses `mach_read_from_4`).
pub fn node_ptr_decode_page_no(bytes: [u8; 4]) -> PageNo {
    u32::from_be_bytes(bytes)
}

/// Encodes the 4-byte child page number of a node pointer; see
/// [`node_ptr_decode_page_no`].
pub fn node_ptr_encode_page_no(page_no: PageNo) -> [u8; 4] {
    page_no.to_be_bytes()
}

// ---------------------------------------------------------------------------
// Frame access.

/// The frame of `page`, which the mini-transaction must have latched.
pub(crate) fn frame<IO: BtrIo + ?Sized>(
    io: &IO,
    page: PageId,
) -> Result<&[u8], DbErr> {
    io.page_zip(page).map(|(p, _)| p)
}

/// Logged write access to `page`; the mini-transaction must hold an
/// X-latch on it.
pub(crate) fn frame_mut<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<MtrPage<'_>, DbErr> {
    io.held_mut(page)
}

/// The lock system's view of a page.
pub(crate) fn page_ref<IO: BtrIo + ?Sized>(
    io: &IO,
    page: PageId,
) -> Result<PageRef, DbErr> {
    Ok(PageRef::new(page, page_dir_get_n_heap(frame(io, page)?)))
}

/// `btr_page_get_prev`.
pub fn btr_page_get_prev(p: &[u8]) -> PageNo {
    FilHeader::of(p).prev.get()
}

/// `btr_page_get_next`.
pub fn btr_page_get_next(p: &[u8]) -> PageNo {
    FilHeader::of(p).next.get()
}

/// Writes `bytes` at `off` (before `PAGE_DATA`) of the page: `MLOG_nBYTES`
/// on an uncompressed page; on a compressed page also to the compressed
/// image, logged as `MLOG_ZIP_WRITE_HEADER` (`page_zip_write_header`).
fn btr_page_write_header(p: &mut MtrPage<'_>, off: usize, bytes: &[u8]) {
    debug_assert!(off + bytes.len() < PAGE_DATA);
    if p.zip().is_some() {
        p.redo_zip(|f, z, r| {
            f[off..off + bytes.len()].copy_from_slice(bytes);
            let z = z.expect("compressed page");
            page_zip_write_header(z, f, off, bytes.len(), Some(r));
        });
        return;
    }
    match bytes.len() {
        2 => p.write_u16(off, u16::from_be_bytes([bytes[0], bytes[1]])),
        4 => p.write_u32(
            off,
            u32::from_be_bytes(bytes.try_into().expect("4 bytes")),
        ),
        8 => p.write_u64(
            off,
            u64::from_be_bytes(bytes.try_into().expect("8 bytes")),
        ),
        _ => p.write_bytes(off, bytes),
    }
}

/// `btr_page_set_prev` (`MLOG_4BYTES`, or `MLOG_ZIP_WRITE_HEADER` on a
/// compressed page).
pub fn btr_page_set_prev(p: &mut MtrPage<'_>, prev: PageNo) {
    btr_page_write_header(p, FIL_PAGE_PREV, &prev.to_be_bytes());
}

/// `btr_page_set_next` (`MLOG_4BYTES`, or `MLOG_ZIP_WRITE_HEADER` on a
/// compressed page).
pub fn btr_page_set_next(p: &mut MtrPage<'_>, next: PageNo) {
    btr_page_write_header(p, FIL_PAGE_NEXT, &next.to_be_bytes());
}

/// `btr_page_set_level` (`MLOG_2BYTES`, or `MLOG_ZIP_WRITE_HEADER` on a
/// compressed page).
pub fn btr_page_set_level(p: &mut MtrPage<'_>, level: usize) {
    btr_page_write_header(
        p,
        PAGE_HEADER + PAGE_LEVEL,
        &(level as u16).to_be_bytes(),
    );
}

/// `btr_page_set_index_id` (`MLOG_8BYTES`, or `MLOG_ZIP_WRITE_HEADER` on
/// a compressed page).
pub fn btr_page_set_index_id(p: &mut MtrPage<'_>, id: u64) {
    btr_page_write_header(p, PAGE_HEADER + PAGE_INDEX_ID, &id.to_be_bytes());
}

/// The compressed image of `page` (latched by this mini-transaction), if
/// it is a page of a compressed tablespace.
pub(crate) fn page_zip_of<IO: BtrIo + ?Sized>(
    io: &IO,
    page: PageId,
) -> Result<Option<PageZipDes>, DbErr> {
    Ok(io.page_zip(page)?.1.cloned())
}

pub(super) fn seg_leaf(root: PageNo) -> FsegHeaderRef {
    FsegHeaderRef { page_no: root, off: PAGE_HEADER + PAGE_BTR_SEG_LEAF }
}

fn seg_top(root: PageNo) -> FsegHeaderRef {
    FsegHeaderRef { page_no: root, off: PAGE_HEADER + PAGE_BTR_SEG_TOP }
}

/// `btr_root_fseg_validate`.
fn btr_root_fseg_validate(
    seg: &SegHeader,
    space: SpaceId,
) -> Result<(), DbErr> {
    if seg.space.get() != space
        || !(FIL_PAGE_DATA..=UNIV_PAGE_SIZE - FIL_PAGE_DATA_END)
            .contains(&usize::from(seg.offset.get()))
    {
        return Err(DbErr::Corruption);
    }
    Ok(())
}

/// `btr_root_block_get`: X-latches the root and checks its segment
/// headers.
pub async fn btr_root_block_get<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<PageId, DbErr> {
    let root = index.root_page_id();
    io.latch_page(root, PageLatch::X).await?;
    let p = frame(io, root)?;
    if page_is_comp(p) != index.comp {
        return Err(DbErr::Corruption);
    }
    if !index.is_ibuf() {
        let h = &IndexPage::of(p).page;
        btr_root_fseg_validate(&h.seg_leaf, index.space)?;
        btr_root_fseg_validate(&h.seg_top, index.space)?;
    }
    Ok(root)
}

/// The segments of the tree of `index`, from its root page `p`. `None` if a
/// segment header is damaged.
fn btr_root_segs(p: &[u8], index: &IndexDef) -> Option<TreeSegs> {
    let h = &IndexPage::of(p).page;
    btr_root_fseg_validate(&h.seg_leaf, index.space).ok()?;
    btr_root_fseg_validate(&h.seg_top, index.space).ok()?;
    let inode = |h: &SegHeader| InodeRef {
        page_no: h.page_no.get(),
        off: usize::from(h.offset.get()),
    };
    Some(TreeSegs { leaf: inode(&h.seg_leaf), top: inode(&h.seg_top) })
}

/// Keeps the segments of the tree with `index`, if they aren't known yet.
/// `p` is its root, which the caller has latched anyway.
pub(crate) fn btr_root_note_segs(p: &[u8], index: &IndexDef) {
    if index.segs.get().is_none()
        && !index.is_ibuf()
        && let Some(segs) = btr_root_segs(p, index)
    {
        index.segs.set(segs);
    }
}

// ---------------------------------------------------------------------------
// Node pointers.

/// `btr_node_ptr_get_child_page_no`.
pub fn btr_node_ptr_get_child_page_no(
    b: &[u8],
    rec: usize,
    offsets: &RecOffsets,
) -> Result<PageNo, DbErr> {
    let f = rec_get_nth_field(b, rec, offsets, offsets.n_fields() - 1)
        .ok_or(DbErr::Corruption)?;
    child_page_no(f.try_into().map_err(|_| DbErr::Corruption)?)
}

/// [`btr_node_ptr_get_child_page_no`] for the node pointer `rec` of the page
/// `p`, if nobody else needs its offsets.
pub fn btr_page_get_child_page_no(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<PageNo, DbErr> {
    if let Some(child) = page_rec_get_child(p, rec, index)? {
        return child_page_no(child);
    }
    let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
    btr_node_ptr_get_child_page_no(p, rec, &offsets)
}

/// The page number in a node pointer.
fn child_page_no(bytes: [u8; 4]) -> Result<PageNo, DbErr> {
    let page_no = node_ptr_decode_page_no(bytes);
    if page_no == 0 {
        // A node pointer never points to page 0 (the FSP header page).
        return Err(DbErr::Corruption);
    }
    Ok(page_no)
}

/// `btr_node_ptr_set_child_page_no`: `MLOG_4BYTES`, or on a compressed
/// page `page_zip_write_node_ptr` (`MLOG_ZIP_WRITE_NODE_PTR`).
pub fn btr_node_ptr_set_child_page_no(
    b: &mut MtrPage<'_>,
    rec: usize,
    offsets: &RecOffsets,
    page_no: PageNo,
) {
    let (start, len) = offsets.nth(offsets.n_fields() - 1);
    debug_assert_eq!(len, Some(4));
    if b.zip().is_some() {
        let size = offsets.data_size();
        b.redo_zip(|f, z, r| {
            let z = z.expect("compressed page");
            page_zip_write_node_ptr(z, f, rec, size, page_no, Some(r));
        });
        return;
    }
    b.write_u32(rec + start, page_no);
}

/// `dict_index_build_node_ptr`: the node pointer to the page whose first
/// record is `rec` (at `level`) and whose number is `page_no`.
pub fn dict_index_build_node_ptr(
    index: &IndexDef,
    b: &[u8],
    rec: usize,
    page_no: PageNo,
    level: usize,
) -> Result<DTuple, DbErr> {
    let n_unique = if index.type_ & DICT_UNIVERSAL != 0 {
        if index.comp {
            return Err(DbErr::Corruption);
        }
        let n = rec_get_n_fields_old(b, rec);
        if level > 0 { n.checked_sub(1).ok_or(DbErr::Corruption)? } else { n }
    } else {
        index.n_unique_in_tree()
    };
    let prefix = rec_copy_prefix_to_dtuple(b, rec, index, n_unique)?;
    Ok(node_ptr_with_key(&prefix, page_no))
}

/// The node pointer to `page_no` with `key`, a tuple of all key fields.
pub(crate) fn node_ptr_with_key(prefix: &DTuple, page_no: PageNo) -> DTuple {
    let n_unique = prefix.fields.len();
    let mut tuple = DTuple::new(n_unique + 1);
    tuple.n_fields_cmp = n_unique;
    tuple.fields[..n_unique].clone_from_slice(&prefix.fields[..n_unique]);
    tuple.fields[n_unique] = DFieldBuilder::default()
        .data(node_ptr_encode_page_no(page_no).to_vec())
        .len(4)
        .dtype(DType {
            m_type: DATA_SYS_CHILD as u16,
            pr_type: DATA_NOT_NULL,
            len: 4,
            mb_min_len: 0,
            mb_max_len: 0,
        })
        .build()
        .expect("all fields set");
    tuple.info_bits = prefix.info_bits | REC_STATUS_NODE_PTR as usize;
    tuple
}

/// Where the key fields end in `key`, the bytes of a whole key of a normalised
/// index. If the index doesn't know its encodings, only one field can have no
/// fixed length.
pub(crate) fn key_field_ends(
    index: &IndexDef,
    key: &[u8],
) -> Result<Vec<usize>, DbErr> {
    let n = index.n_unique_in_tree();
    let mut ends = Vec::with_capacity(n);
    let mut at = 0;
    for (i, f) in index.fields[..n].iter().enumerate() {
        let rest = &key[at..];
        let len = match f.key {
            Some(col) => col.encoded_len(rest),
            None if f.fixed_len > 0 => Some(f.fixed_len.into()),
            None => (i + 1 == n).then_some(rest.len()),
        };
        at += len.filter(|len| *len <= rest.len()).ok_or(DbErr::Corruption)?;
        ends.push(at);
    }
    if at != key.len() {
        return Err(DbErr::Corruption);
    }
    Ok(ends)
}

/// The key fields of a limit of a truncated page, to search with it or to
/// build a node pointer.
pub(crate) fn key_to_tuple(
    index: &IndexDef,
    key: &[u8],
) -> Result<DTuple, DbErr> {
    let ends = key_field_ends(index, key)?;
    let mut tuple = DTuple::new(ends.len());
    let mut at = 0;
    for (i, end) in ends.into_iter().enumerate() {
        tuple.fields[i] = DFieldBuilder::default()
            .data(key[at..end].to_vec())
            .len(end - at)
            .dtype(index.fields[i].dtype())
            .build()
            .expect("all fields set");
        at = end;
    }
    Ok(tuple)
}

/// [`dict_index_build_node_ptr`] for the record `rec` of the page `p`.
#[inline]
pub(crate) fn page_build_node_ptr(
    index: &IndexDef,
    p: &[u8],
    rec: usize,
    page_no: PageNo,
    level: usize,
) -> Result<DTuple, DbErr> {
    if page_left_out(p).is_empty() {
        return dict_index_build_node_ptr(index, p, rec, page_no, level);
    }
    let offsets =
        page_rec_get_offsets(p, rec, index, index.n_unique_in_tree())?;
    let (buf, origin, _) = page_rec_to_owned(p, rec, offsets)?;
    dict_index_build_node_ptr(index, &buf, origin, page_no, level)
}

/// The node pointer to the upper half of the page `p` of `level` after a split
/// at `split_rec`, without the page number. `None`: `tuple` begins that half.
pub(super) fn btr_node_ptr_of_upper_half(
    p: &[u8],
    split_rec: Option<usize>,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
    level: usize,
) -> Result<DTuple, DbErr> {
    match split_rec {
        Some(rec) => page_build_node_ptr(index, p, rec, 0, level),
        None => {
            let (buf, rec) = rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
            dict_index_build_node_ptr(index, &buf, rec, 0, level)
        }
    }
}

/// `btr_page_get_father_node_ptr`: positions `cursor` (on a user record
/// of a page) on the node pointer to its page, X-latching the father
/// page. The tree must be X-latched.
pub fn btr_page_get_father_node_ptr<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    cursor: &mut BtrCur,
) -> Result<RecOffsets, Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let page_no = cursor.page.page_no;
    let (tuple, level) = {
        let p = frame(io, cursor.page)?;
        let level = page_get_level(p);
        if !page_rec_is_user_rec(cursor.rec) {
            return Err(DbErr::Corruption.into());
        }
        (page_build_node_ptr(index, p, cursor.rec, 0, level)?, level)
    };
    btr_cur_search_level(
        io,
        index,
        level + 1,
        &tuple,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        cursor,
    )?;
    let p = frame(io, cursor.page)?;
    let node_ptr = cursor.rec;
    if !page_rec_is_user_rec(node_ptr) {
        return Err(DbErr::Corruption.into());
    }
    let offsets = page_rec_get_offsets(p, node_ptr, index, usize::MAX)?;
    let child = btr_node_ptr_get_child_page_no(p, node_ptr, &offsets)?;
    if child != page_no {
        tracing::error!(
            "corruption of an index tree: index {} father ptr page no {child}, child page no {page_no}",
            index.id
        );
        return Err(DbErr::Corruption.into());
    }
    Ok(offsets)
}

/// `btr_page_get_father_block`: a cursor on the node pointer to `page`.
/// An empty leaf (there are some in the prefix format) has no record to
/// search with. Its node pointer is the last one below its high key.
pub fn btr_page_get_father_block<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(BtrCur, RecOffsets), Stop> {
    let p = frame(io, page)?;
    if page_has_prefixes(p) && page_get_n_recs(p) == 0 {
        return btr_empty_page_get_father(io, index, page);
    }
    let rec = page_rec_get_next(p, page_get_infimum_rec(p))?;
    let mut cursor = BtrCur::new(page, rec);
    let offsets = btr_page_get_father_node_ptr(io, index, &mut cursor)?;
    Ok((cursor, offsets))
}

/// [`btr_page_get_father_block`] for a page without records.
fn btr_empty_page_get_father<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(BtrCur, RecOffsets), Stop> {
    let mut cursor = BtrCur::for_index(index);
    let p = frame(io, page)?;
    let level = page_get_level(p) + 1;
    if page_get_high_key(p).is_some() {
        let tuple = node_ptr_with_key(&btr_page_high_key(p, index)?, 0);
        btr_cur_search_level(
            io,
            index,
            level,
            &tuple,
            PAGE_CUR_L,
            BTR_CONT_MODIFY_TREE,
            &mut cursor,
        )?;
    } else {
        // The last page of its level is below the last one above it.
        let root = index.root_page_id();
        io.try_latch(root, PageLatch::X)?;
        let at = page_get_level(frame(io, root)?);
        cursor.page = btr_last_page_below(
            io,
            index,
            root.page_no,
            at,
            level,
            &mut Vec::new(),
        )?;
        io.try_latch(cursor.page, PageLatch::X)?;
        let p = frame(io, cursor.page)?;
        cursor.rec = page_rec_get_prev(p, page_get_supremum_rec(p))?;
    }
    let p = frame(io, cursor.page)?;
    if !page_rec_is_user_rec(cursor.rec) {
        return Err(DbErr::Corruption.into());
    }
    let offsets = page_rec_get_offsets(p, cursor.rec, index, usize::MAX)?;
    if btr_node_ptr_get_child_page_no(p, cursor.rec, &offsets)? != page.page_no
    {
        return Err(DbErr::Corruption.into());
    }
    Ok((cursor, offsets))
}

/// The child of the node pointer before `rec` on the non-leaf page `p`, or
/// `None` if `rec` is the first one.
pub(crate) fn btr_child_before(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<Option<PageNo>, DbErr> {
    let before = page_rec_get_prev(p, rec)?;
    if page_rec_is_infimum(before) {
        return Ok(None);
    }
    let offsets = page_rec_get_offsets(p, before, index, usize::MAX)?;
    btr_node_ptr_get_child_page_no(p, before, &offsets).map(Some)
}

/// The last page on `level` below the page `page_no`, which is on level
/// `at`. X-latches the pages above it, and adds them to `way`. The tree must
/// be X-latched.
pub(crate) fn btr_last_page_below<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    mut page_no: PageNo,
    at: usize,
    level: usize,
    way: &mut Vec<PageId>,
) -> Result<PageId, Stop> {
    for at in (level + 1..=at).rev() {
        let page = PageId { space_id: index.space, page_no };
        way.push(page);
        io.try_latch(page, PageLatch::X)?;
        let p = frame(io, page)?;
        if page_get_level(p) != at {
            return Err(DbErr::Corruption.into());
        }
        page_no = btr_child_before(p, page_get_supremum_rec(p), index)?
            .ok_or(DbErr::Corruption)?;
    }
    Ok(PageId { space_id: index.space, page_no })
}

/// The page before `page` on its level, found through the node pointers.
/// Of the link to it, only `FIL_NULL` is used: a split of the new format
/// (docs/design/blink-split.md) leaves the link inexact. The tree must be
/// X-latched, and `page` must have its node pointer.
pub(crate) fn btr_page_before<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<Option<PageId>, Stop> {
    btr_page_before_on_way(io, index, page, &mut Vec::new())
}

/// [`btr_page_before`]. The pages that it reads for that are added to `way`.
pub(crate) fn btr_page_before_on_way<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    way: &mut Vec<PageId>,
) -> Result<Option<PageId>, Stop> {
    let p = frame(io, page)?;
    if btr_page_get_prev(p) == FILL_NULL {
        return Ok(None);
    }
    let level = page_get_level(p);
    let (mut below, mut at) = (page, level);
    loop {
        let (father, _) = btr_page_get_father_block(io, index, below)?;
        way.push(father.page);
        let p = frame(io, father.page)?;
        if let Some(child) = btr_child_before(p, father.rec, index)? {
            return btr_last_page_below(io, index, child, at, level, way)
                .map(Some);
        }
        (below, at) = (father.page, at + 1);
    }
}

// ---------------------------------------------------------------------------
// Creating, allocating and freeing.

/// `btr_page_create`: formats `page` as an empty index page of `index`
/// at `level` (not used for the root or for reorganization).
pub fn btr_page_create<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    level: usize,
) -> Result<(), DbErr> {
    btr_page_create_low(&mut frame_mut(io, page)?, index, level)?;
    io.modify_clock_inc(page);
    Ok(())
}

/// An empty page in the format of `index`. The only place that chooses it:
/// the other functions see it on the page.
fn btr_page_create_in_format(
    p: &mut [u8],
    index: &IndexDef,
    r: &mut dyn PageRedo,
) -> Result<(), DbErr> {
    if index.has_truncated_pages() {
        page_create_truncated_logged(p, r)
    } else if index.has_prefix_pages() {
        page_create_prefix_logged(p, r)
    } else {
        page_create_logged(p, index.comp, r)
    }
}

/// The page part of `btr_page_create` (and of `btr_create`): an empty
/// index page at `level` with the index id of `index`, created with
/// `page_create_zip` on a compressed page.
fn btr_page_create_low(
    p: &mut MtrPage<'_>,
    index: &IndexDef,
    level: usize,
) -> Result<(), DbErr> {
    p.redo_zip(|p, z, r| match z {
        Some(z) => {
            page_create_zip(p, z, index, level, r)?;
            page_set_index_id_zip(p, Some(z), index.id, r);
            Ok::<_, DbErr>(())
        }
        None => {
            btr_page_create_in_format(p, index, r)?;
            page_set_level_logged(p, level, r);
            page_set_index_id_logged(p, index.id, r);
            Ok(())
        }
    })
}

/// `btr_page_alloc`: allocates a page for `level` from the tree's leaf
/// or non-leaf segment and X-latches it. The caller has reserved free
/// extents. Returns `None` if the space is full.
///
/// The segments are known from the search that led here (`IndexDef::segs`),
/// so the root isn't latched, as 1.0.6 does. If they aren't, because there
/// was no search, the root is read.
pub fn btr_page_alloc<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    hint: PageNo,
    direction: Direction,
    level: usize,
) -> Result<Option<PageId>, Stop> {
    if index.is_ibuf() {
        return btr_page_alloc_for_ibuf(io, index).map(Some);
    }
    let before = io.savepoint();
    let inode = btr_segment_of(io, index, level)?;
    let page_no =
        fseg_alloc_free_page_of(io, index.space, inode, hint, direction)?;
    if page_no == FILL_NULL {
        return Ok(None);
    }
    let page = PageId { space_id: index.space, page_no };
    io.try_latch(page, PageLatch::X)?;
    debug_assert_eq!(io.savepoint(), before, "not in the dry run");
    Ok(Some(page))
}

/// The segment for the pages on `level`. Only the first search has to read
/// it from the root: whoever holds other pages must not wait for that.
pub(crate) fn btr_segment_of<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
) -> Result<InodeRef, Stop> {
    let root = index.root_page_id();
    if index.segs.get().is_none() {
        io.try_latch(root, PageLatch::X)?;
        btr_root_note_segs(frame(io, root)?, index);
    }
    let segs = index.segs.get().ok_or(DbErr::Corruption)?;
    if cfg!(debug_assertions) && io.page_latch(root).is_some() {
        let on_root = btr_root_segs(frame(io, root)?, index);
        assert_eq!(on_root, Some(segs), "index {}: old segments", index.id);
    }
    Ok(if level == 0 { segs.leaf } else { segs.top })
}

/// The free list of the insert buffer tree, on its root.
fn ibuf_free_list(index: &IndexDef) -> FilAddr {
    FilAddr::new(index.page, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST)
}

/// `btr_page_alloc_for_ibuf`: takes the first page of the insert buffer
/// free list (which the insert buffer keeps long enough) and X-latches
/// it.
fn btr_page_alloc_for_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<PageId, Stop> {
    io.try_latch(index.root_page_id(), PageLatch::X)?;
    let base = ibuf_free_list(index);
    let node = flst_get_first(io, index.space, base)?;
    if node.is_null() {
        return Err(DbErr::Corruption.into());
    }
    let page = PageId { space_id: index.space, page_no: node.page_no };
    io.try_latch(page, PageLatch::X)?;
    flst_remove(
        io,
        index.space,
        base,
        FilAddr::new(node.page_no, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST_NODE),
    )?;
    Ok(page)
}

/// `btr_page_free_for_ibuf`: puts `page` (X-latched) first in the insert
/// buffer free list.
fn btr_page_free_for_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), Stop> {
    io.try_latch(index.root_page_id(), PageLatch::X)?;
    flst_add_first(
        io,
        index.space,
        ibuf_free_list(index),
        FilAddr::new(page.page_no, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST_NODE),
    )
}

/// Latches the root of the insert buffer's tree and the first pages of the
/// free list that begins there, so that `n` of them can be taken, or one
/// added: that also changes the page after them.
pub(crate) fn btr_latch_ibuf_free_pages<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    n: usize,
) -> Result<(), Stop> {
    io.try_latch(index.root_page_id(), PageLatch::X)?;
    let mut node = flst_get_first(io, index.space, ibuf_free_list(index))?;
    for _ in 0..=n {
        if node.is_null() {
            break;
        }
        let page = PageId { space_id: index.space, page_no: node.page_no };
        io.try_latch(page, PageLatch::X)?;
        node = flst_get_next_addr(io, index.space, node)?;
    }
    Ok(())
}

/// Latches what the tablespace of `index` needs to take back the page `freed`
/// of the tree, or to give the tree new ones in one of `orders`. It comes
/// after the pages of the tree and before the first change. Returns the pages
/// that can be created, which are latched, too. In a dry run there is nothing to
/// do, because the change itself latches them.
/// `before` does first in each dry run what comes before all this in the
/// mini-transaction and can change the same tablespace: an undo record.
pub(super) fn btr_latch_space<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    freed: Option<PageId>,
    orders: &[Vec<NewPage>],
    before: &mut dyn FnMut(&mut Ahead<'_>) -> Result<(), Stop>,
) -> Result<HashSet<PageId>, Stop> {
    let mut new = HashSet::new();
    if io.beneath().is_none() {
        return Ok(new);
    }
    if index.is_ibuf() {
        let n = orders.iter().map(Vec::len).max().unwrap_or(0);
        btr_latch_ibuf_free_pages(io, index, n)?;
        return Ok(new);
    }
    fsp_lock_space(io, index.space)?;
    let segs = [btr_segment_of(io, index, 0)?, btr_segment_of(io, index, 1)?];
    if let Some(page) = freed {
        let level = page_get_level(frame(io, page)?);
        let mut ahead = Ahead::new(io.beneath().ok_or(DbErr::Error)?);
        before(&mut ahead)?;
        let inode = segs[usize::from(level > 0)];
        fseg_free_page_of(&mut ahead, index.space, inode, page.page_no)?;
        ahead.finish()?;
    }
    for order in orders {
        let mut ahead = Ahead::new(io.beneath().ok_or(DbErr::Error)?);
        before(&mut ahead)?;
        take_ahead(&mut ahead, index, segs, order)?;
        new.extend(created_in(&ahead, index));
        ahead.finish()?;
    }
    Ok(new)
}

/// Runs `change` of the tree on copies of `pages`, which are X-latched, and of
/// all others that it needs. That latches the others, too, and those that it
/// creates, which are returned. The tree is X-latched. `before` is as for
/// [`btr_latch_space`].
pub(super) fn btr_run_ahead<IO: BtrIo + ?Sized, T>(
    io: &mut IO,
    index: &IndexDef,
    pages: impl IntoIterator<Item = PageId>,
    before: impl FnOnce(&mut Ahead<'_>) -> Result<T, Stop>,
    change: impl FnOnce(&mut Ahead<'_>, T) -> Result<(), Stop>,
) -> Result<HashSet<PageId>, Stop> {
    let mut ahead = Ahead::new(io.beneath().ok_or(DbErr::Error)?);
    let r = before(&mut ahead)?;
    ahead.begin_tree(pages)?;
    change(&mut ahead, r)?;
    let new = created_in(&ahead, index).collect();
    ahead.finish()?;
    Ok(new)
}

/// Runs `change` of the tree on copies, when the plan has latched `pages` and
/// everything else for it. Returns the pages as the change should leave them.
/// It panics if the plan has missed a page.
pub(super) fn btr_expect<IO: BtrIo + ?Sized>(
    io: &mut IO,
    pages: impl IntoIterator<Item = PageId>,
    change: impl FnOnce(&mut Ahead<'_>) -> Result<(), Stop>,
) -> PageCopies {
    let latched = io.savepoint();
    let mut ahead = Ahead::new(io.beneath().expect("a real change"));
    ahead.begin_tree(pages).expect("pages of the plan");
    let pages = change(&mut ahead).and_then(|()| ahead.finish_with_pages());
    let pages = pages.unwrap_or_else(|e| panic!("not in the plan: {e:?}"));
    assert_eq!(io.savepoint(), latched, "a latch is not in the plan");
    pages
}

/// Compares the pages after a change with those of [`btr_expect`].
pub(super) fn btr_check_expected<IO: BtrIo + ?Sized>(
    io: &mut IO,
    expected: PageCopies,
) -> Result<(), DbErr> {
    for (page, copy) in expected {
        let p = io.held(page)?;
        let at = p.iter().zip(&copy).position(|(a, b)| a != b);
        assert_eq!(at, None, "{page} is not as on the copy");
    }
    Ok(())
}

/// The pages that a dry run has created in the tablespace of `index`.
fn created_in(
    ahead: &Ahead<'_>,
    index: &IndexDef,
) -> impl Iterator<Item = PageId> {
    let created = ahead.created().iter().copied();
    created.filter(|page| page.space_id == index.space)
}

/// Takes the pages of `order` in a dry run.
fn take_ahead(
    io: &mut Ahead<'_>,
    index: &IndexDef,
    [leaf, top]: [InodeRef; 2],
    order: &[NewPage],
) -> Result<(), Stop> {
    let space_id = index.space;
    let mut taken: Vec<PageNo> = Vec::new();
    for page in order {
        let beside = match page.beside {
            Beside::Nothing => None,
            Beside::Old(page_no) => Some(page_no),
            Beside::New(i) => Some(taken[i]),
        };
        let hint = beside.map_or(0, |no| btr_hint(no, page.direction));
        let inode = if page.is_leaf { leaf } else { top };
        let page_no = fseg_alloc_free_page_of(
            io,
            space_id,
            inode,
            hint,
            page.direction,
        )?;
        if page_no == FILL_NULL {
            break;
        }
        taken.push(page_no);
    }
    Ok(())
}

/// Where the new page for a split of `page_no` should be.
fn btr_hint(page_no: PageNo, direction: Direction) -> PageNo {
    match direction {
        Direction::FspDown => page_no.wrapping_sub(1),
        _ => page_no + 1,
    }
}

/// Latches the bitmap pages of `pages`, in the order of their numbers. No page
/// is latched after them.
pub(crate) fn btr_latch_bitmaps<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    pages: impl IntoIterator<Item = PageId>,
) -> Result<(), Stop> {
    let zip_size = io.space_zip_size(index.space)?;
    let bitmap = |page| ibuf_bitmap_page_id(zip_size, page);
    let bitmaps = pages.into_iter().map(bitmap);
    let bitmaps: BTreeSet<_> = bitmaps.map(|bm| bm.page_no).collect();
    for page_no in bitmaps {
        let bitmap = PageId { space_id: index.space, page_no };
        io.try_latch(bitmap, PageLatch::X)?;
    }
    Ok(())
}

/// `btr_page_free_low`: returns `page` (X-latched) at `level` to its
/// segment.
pub fn btr_page_free_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    level: usize,
) -> Result<(), Stop> {
    io.modify_clock_inc(page);
    if index.is_ibuf() {
        return btr_page_free_for_ibuf(io, index, page);
    }
    let inode = btr_segment_of(io, index, level)?;
    fseg_free_page_of(io, index.space, inode, page.page_no)?;
    // Whoever uses the page after this finds no rows that are still right.
    #[cfg(all(test, innodb_shuttle))]
    if index.has_prefix_pages() {
        use crate::page::page0types::PageWrite;
        let zeros = [0; crate::innodb::innodb0types::UNIV_PAGE_SIZE];
        let zeros = &zeros[PAGE_HEADER..];
        frame_mut(io, page)?.write_bytes(PAGE_HEADER, zeros);
    }
    Ok(())
}

/// `btr_page_free`.
pub fn btr_page_free<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), Stop> {
    let level = page_get_level(frame(io, page)?);
    btr_page_free_low(io, index, page, level)
}

/// `btr_create`: creates the two file segments of a new tree in `space`
/// and its empty root page. Returns the root page number, or `None` if
/// the space is full. Insert buffer trees are created by
/// `fsp0sys::ibuf_tree_create`.
pub fn btr_create<IO: BtrIo + ?Sized>(
    io: &mut IO,
    type_: u32,
    space: SpaceId,
    index_id: u64,
    comp: bool,
) -> Result<Option<PageNo>, Stop> {
    if io.space_zip_size(space).unwrap_or(0) != 0 {
        // page_create_zip needs the index (its fields are compressed
        // into the page): use btr_create_index.
        tracing::error!(
            "btr_create: compressed space {space} needs the index"
        );
        return Err(DbErr::Error.into());
    }
    let mut index = IndexDef::dummy(comp);
    index.id = index_id;
    index.type_ = type_;
    btr_create_index(io, type_, space, &index)
}

/// `btr_create` of the tree of `index` (`index.id`, `index.comp`) in
/// `space`: the two file segments and the empty root page, created with
/// `page_create_zip` in a compressed tablespace. Returns the root page
/// number, or `None` if the space is full.
///
/// The caller doesn't latch another page after this, because a secondary index
/// has its bitmap page latched then.
pub fn btr_create_index<IO: BtrIo + ?Sized>(
    io: &mut IO,
    type_: u32,
    space: SpaceId,
    index: &IndexDef,
) -> Result<Option<PageNo>, Stop> {
    if type_ & DICT_IBUF != 0 {
        return Err(DbErr::Error.into());
    }
    if io.space_zip_size(space)? != 0 && !index.comp {
        return Err(DbErr::Corruption.into());
    }
    let is_clust = type_ & DICT_CLUSTERED != 0;
    let mut ahead = Ahead::new(io.beneath().ok_or(DbErr::Error)?);
    let root = create_segments(&mut ahead, space)?;
    ahead.finish()?;
    if let Some(page_no) = root
        && !is_clust
    {
        // `index` may be a dummy, which doesn't know its space.
        let page = PageId { space_id: space, page_no };
        let bitmap = ibuf_bitmap_page_id(io.space_zip_size(space)?, page);
        io.try_latch(bitmap, PageLatch::X)?;
    }
    let Some(page_no) = create_segments(io, space)? else {
        return Ok(None);
    };
    debug_assert_eq!(Some(page_no), root);
    let page = PageId { space_id: space, page_no };
    {
        let mut p = frame_mut(io, page)?;
        btr_page_create_low(&mut p, index, 0)?;
        btr_page_set_next(&mut p, FILL_NULL);
        btr_page_set_prev(&mut p, FILL_NULL);
    }
    io.modify_clock_inc(page);
    if !is_clust {
        ibuf_bitmap_set_bits_held(io, page, IBUF_BITMAP_FREE, 0)?;
    }
    Ok(Some(page_no))
}

/// The two segments of a new tree. The first one begins with the root, which
/// has both headers. Returns the root, or `None` if the space is full.
fn create_segments<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
) -> Result<Option<PageNo>, Stop> {
    let top = PAGE_HEADER + PAGE_BTR_SEG_TOP;
    let leaf = PAGE_HEADER + PAGE_BTR_SEG_LEAF;
    let was_half = io.has_half_change();
    let Some(root) = fseg_create(io, space, 0, top)? else {
        return Ok(None);
    };
    if fseg_create(io, space, root, leaf)?.is_none() {
        // Nobody could free the first segment later.
        while !fseg_free_step(io, space, seg_top(root))? {}
        io.whole_after(was_half);
        return Ok(None);
    }
    Ok(Some(root))
}

/// Whether the leaf segment of the tree with this root is still there. In
/// databases of 1.0.6 and older versions the root can name an inode that was
/// freed, and that another segment may have now. [`btr_create`] makes the two
/// segments one after the other, and no id is given twice.
fn has_leaf_segment<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<bool, Stop> {
    let top = fseg_id(io, space, seg_top(root))?;
    let leaf = fseg_id(io, space, seg_leaf(root))?;
    Ok(leaf.is_some() && leaf == top.map(|id| id + 1))
}

/// `btr_free_but_not_root`: a step of it, which is a mini-transaction. Returns
/// `true` when nothing is left but the root, and has changed nothing then.
///
/// 1.0.6 also frees the inode of the leaf segment here. But the root still
/// names it, and if this is called again after a crash or an error, it can be
/// the inode of a new segment, whose pages would be freed. So the last step of
/// the leaf segment is left to [`btr_free_root`].
pub fn btr_free_but_not_root_step<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<bool, Stop> {
    latch_root_to_free(io, space, root)?;
    if has_leaf_segment(io, space, root)?
        && !fseg_free_step_not_last(io, space, seg_leaf(root))?
    {
        return Ok(false);
    }
    fseg_free_step_not_header(io, space, seg_top(root))
}

/// All steps of [`btr_free_but_not_root_step`].
#[cfg(test)]
pub async fn btr_free_but_not_root<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), DbErr> {
    loop {
        let step = |io: &mut IO| btr_free_but_not_root_step(io, space, root);
        let is_done = waiting(io, step).await?;
        io.commit().await?;
        if is_done {
            return Ok(());
        }
    }
}

fn latch_root_to_free<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), Stop> {
    let root = PageId { space_id: space, page_no: root };
    io.try_latch(root, PageLatch::X)?;
    let h = &IndexPage::of(frame(io, root)?).page;
    btr_root_fseg_validate(&h.seg_leaf, space)?;
    btr_root_fseg_validate(&h.seg_top, space)?;
    Ok(())
}

/// `btr_free_root`: frees the root page and what is left of the leaf segment
/// (after [`btr_free_but_not_root_step`]).
pub fn btr_free_root<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), Stop> {
    latch_root_to_free(io, space, root)?;
    io.modify_clock_inc(PageId { space_id: space, page_no: root });
    ahead!(io, free_segments(io, space, root))
}

fn free_segments<IO: FspIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), Stop> {
    if has_leaf_segment(io, space, root)? {
        while !fseg_free_step(io, space, seg_leaf(root))? {}
    }
    while !fseg_free_step(io, space, seg_top(root))? {}
    Ok(())
}

/// `btr_get_size(BTR_N_LEAF_PAGES)` / `btr_get_size(BTR_TOTAL_SIZE)`:
/// pages used by the leaf segment / reserved by both segments.
pub async fn btr_get_size<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    leaf_pages: bool,
) -> Result<usize, DbErr> {
    let n = waiting(io, |io| {
        io.try_lock_index(index, false)?;
        io.try_page(index.space, index.page)?;
        let leaves =
            fseg_n_reserved_pages(io, index.space, seg_leaf(index.page))?;
        if leaf_pages {
            return Ok(leaves.1 as usize);
        }
        let top = fseg_n_reserved_pages(io, index.space, seg_top(index.page))?;
        Ok((top.0 + leaves.0) as usize)
    })
    .await?;
    io.commit().await?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// Reorganization.

/// `btr_page_reorganize_low`: rebuilds `page` with its records laid out
/// consecutively, freeing the garbage. Moves the record locks unless in
/// `recovery`. On a compressed page the rebuilt page is compressed; if
/// it does not fit, the page is left as it was and `false` returned (as
/// for a size mismatch). Logged as one `MLOG_(COMP_)PAGE_REORGANIZE`: the
/// rebuild itself runs with `MTR_LOG_NONE` in 1.0.6 (recovery redoes it
/// with the same code, [`btr_page_reorganize_block`]).
///
/// IMPORTANT: after a reorganization of a compressed leaf page of a
/// secondary index the caller must update the insert buffer free bits in
/// the same mini-transaction.
pub fn btr_page_reorganize_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    recovery: bool,
    page: PageId,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    let (data_size1, max_ins_size1) = {
        let p = frame(io, page)?;
        (
            page_get_data_size(p),
            page_get_max_insert_size_after_reorganize(p, 1),
        )
    };
    let ty = if index.comp {
        MlogType::MLogCompPageReorganize
    } else {
        MlogType::MLogPageReorganize
    };
    let body = MlogBody::PageReorganize { index: mlog_index_desc(index) };
    let was_half = io.has_half_change();
    // After an error the page is as it was, and nothing is logged: recovery
    // couldn't lay out the damaged page either.
    let reorg = frame_mut(io, page)?.try_redo_zip(ty, body, |p, z| {
        btr_page_reorganize_block(p, z, index)
    })?;
    io.modify_clock_inc(page);
    let Some(map) = reorg else {
        // A compressed page that does not compress: restored.
        return Ok(false);
    };
    if !recovery && let Some(sys) = io.lock_sys() {
        sys.move_reorganize_page(page_ref(io, page)?, &map);
    }
    let (data_size2, max_ins_size2) = {
        let p = frame(io, page)?;
        (
            page_get_data_size(p),
            page_get_max_insert_size_after_reorganize(p, 1),
        )
    };
    if data_size1 != data_size2 || max_ins_size1 != max_ins_size2 {
        tracing::error!(
            "page old data size {data_size1} new data size {data_size2}, \
             old max ins size {max_ins_size1} new max ins size {max_ins_size2}"
        );
        return Ok(false);
    }
    // The page has the same records, so the caller can still give up.
    io.whole_after(was_half);
    Ok(true)
}

/// `btr_page_reorganize`.
pub fn btr_page_reorganize<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    btr_page_reorganize_low(io, false, page, index)
}

/// `btr_page_empty`: recreates `page` as an empty page at `level`,
/// keeping the FIL header and the segment headers (`page_create_zip` on
/// a compressed page).
pub fn btr_page_empty<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    level: usize,
) -> Result<(), DbErr> {
    frame_mut(io, page)?.redo_zip(|p, z, r| match z {
        Some(z) => page_create_zip(p, z, index, level, r),
        None => {
            btr_page_create_in_format(p, index, r)?;
            page_set_level_logged(p, level, r);
            Ok(())
        }
    })?;
    io.modify_clock_inc(page);
    Ok(())
}

/// The record locks of records copied from `src` to `dst`
/// ([`CopiedRecs`]): a reorganization of the compressed `dst` first
/// (`lock_move_reorganize_page`, called by `page_zip_reorganize`), then
/// `lock_move_rec_list_end` (`end`) or `lock_move_rec_list_start`. A
/// reorganization also raises the modify clock of `dst`, as `page_create` does
/// in 1.0.6.
pub(crate) fn lock_move_copied<IO: BtrIo + ?Sized>(
    io: &mut IO,
    dst: PageId,
    src: PageId,
    copied: &CopiedRecs,
    end: bool,
) -> Result<(), DbErr> {
    if copied.reorganized.is_some() {
        // The records that were on `dst` before have moved, too.
        io.modify_clock_inc(dst);
    }
    if let Some(sys) = io.lock_sys() {
        let (dref, sref) = (page_ref(io, dst)?, page_ref(io, src)?);
        if let Some(map) = &copied.reorganized {
            sys.move_reorganize_page(dref, map);
        }
        if end {
            sys.move_rec_list_end(dref, sref, &copied.moved);
        } else {
            sys.move_rec_list_start(dref, sref, &copied.moved);
        }
    }
    Ok(())
}

/// The heap numbers `(h, h)` of the user records of `p` from `from` (the
/// infimum meaning the first user record) up to but excluding `to`: the
/// records whose locks `lock_move_rec_list_end` / `_start` move after
/// `page_zip_copy_recs` made the two pages identical.
fn identity_moved(
    p: &[u8],
    from: usize,
    to: usize,
) -> Result<MovedRecs, DbErr> {
    let mut rec = from;
    if page_rec_is_infimum(rec) {
        rec = page_rec_get_next(p, rec)?;
    }
    let mut out = Vec::new();
    while rec != to && !page_rec_is_supremum(rec) {
        let h = page_rec_get_heap_no(p, rec);
        out.push((h, h));
        rec = page_rec_get_next(p, rec)?;
        if out.len() > UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
    }
    Ok(out)
}

/// `page_zip_copy_recs` of `src` (with its image `src_zip`) to the
/// compressed page `dst`, logged as `MLOG_ZIP_PAGE_COMPRESS`.
fn btr_page_zip_copy_recs<IO: BtrIo + ?Sized>(
    io: &mut IO,
    dst: PageId,
    src: &[u8],
    src_zip: &PageZipDes,
    index: &IndexDef,
) -> Result<(), DbErr> {
    frame_mut(io, dst)?.redo_zip(|p, z, r| {
        let z = z.ok_or(DbErr::Corruption)?;
        page_zip_copy_recs(z, p, src_zip, src, index, r);
        Ok::<_, DbErr>(())
    })?;
    io.modify_clock_inc(dst);
    Ok(())
}

// ---------------------------------------------------------------------------
// The limits of a page (docs/design/page-format.md, and
// docs/design/prefix-compression.md for the truncated format).

/// The high key of the page before the one that `node_ptr` leads to, like
/// [`page_rec_build_high_key`].
pub(crate) fn btr_limit_of_node_ptr(
    index: &IndexDef,
    node_ptr: &DTuple,
) -> Result<(Vec<u8>, usize), DbErr> {
    if !index.has_truncated_pages() {
        return page_build_high_key(index, node_ptr);
    }
    let n = index.n_unique_in_tree();
    let fields: Vec<&[u8]> =
        node_ptr.fields[..n].iter().map(|f| &f.data[..]).collect();
    Ok((fields.concat(), 0))
}

/// The node pointer, without a page number yet, to a leaf that begins with the
/// record `above`, if the leaf before it ends with the record `below`. Its key
/// is as short as a key between the two can be ([`shorten_separator`]).
///
/// Only the split of a leaf may make a separator shorter. An inner page is
/// split at one of its node pointers, whose key also separates the leaves.
fn btr_build_separator(
    index: &IndexDef,
    below: (&[u8], usize),
    above: (&[u8], usize),
) -> Result<DTuple, DbErr> {
    let n = index.n_unique_in_tree();
    let mut node_ptr =
        dict_index_build_node_ptr(index, above.0, above.1, 0, 0)?;
    let offsets = rec_get_offsets(below.0, below.1, index, n)?;
    let below =
        (0..n).map_while(|i| rec_get_nth_field(below.0, below.1, &offsets, i));
    let mut key: Vec<Vec<u8>> = node_ptr.fields[..n]
        .iter_mut()
        .map(|f| std::mem::take(&mut f.data))
        .collect();
    #[cfg(test)]
    if is_planted(Plant::SeparatorIsLeftKey) {
        key = below.clone().map(<[u8]>::to_vec).collect();
    }
    shorten_separator(index.fields.iter().map(|f| f.key), below, &mut key);
    for (f, data) in node_ptr.fields.iter_mut().zip(key) {
        (f.len, f.data) = (data.len(), data);
    }
    Ok(node_ptr)
}

/// The high key of a page whose right neighbour begins with the record
/// `rec` of the page `p`, on `level`: its bytes and the size of its header.
pub(crate) fn page_rec_build_high_key(
    index: &IndexDef,
    p: &[u8],
    rec: usize,
    level: usize,
) -> Result<(Vec<u8>, usize), DbErr> {
    let node_ptr = page_build_node_ptr(index, p, rec, 0, level)?;
    btr_limit_of_node_ptr(index, &node_ptr)
}

/// Sets the high key and the flags of `page`, which has the prefix format,
/// and keeps the low key. See [`btr_set_limits`].
pub(crate) fn btr_set_high_key<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    key: Option<HighKey<'_>>,
    flags: u8,
) -> Result<bool, DbErr> {
    let low = page_get_low_key(frame(io, page)?);
    btr_set_limits(io, index, page, low, key, flags, (0, 0))
}

/// Sets both limits of `page` and the flag [`PAGE_UNFINISHED`]. The low key is
/// the high key of the left neighbour, which the caller sets in the same
/// mini-transaction. Only a truncated page stores it.
///
/// `coming` are the bytes and the number of records that the caller will still
/// put on the page, with their whole keys. If there is no room for them and
/// the low key, the page
/// only notes that it has a lower limit ([`LowKey::without_room`]).
///
/// Reorganises the page if there is no room. Returns `false`, with the old
/// limits still there, if there is none even then.
pub(crate) fn btr_set_limits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    mut low: LowKey,
    high: Option<HighKey<'_>>,
    flags: u8,
    coming: (usize, usize),
) -> Result<bool, DbErr> {
    let p = frame(io, page)?;
    let truncated = page_is_truncated(p);
    if truncated {
        let high = high.map_or(&[][..], |k| k.bytes);
        let size = page_get_whole_data_size(p) + coming.0;
        let n_recs = page_get_n_recs(p) + coming.1;
        // The bytes of a low key that was cut before may not be in the new
        // high key.
        if low.cut || !page_limits_fit(p, &low, high, size, n_recs) {
            low = low.without_room(high);
        }
    }
    let set = |p: &mut [u8], r: &mut dyn PageRedo| {
        if truncated {
            let high = high.map_or(&[][..], |k| k.bytes);
            let unfinished = flags & PAGE_UNFINISHED != 0;
            page_set_limits_logged(p, index, &low, high, unfinished, r)
        } else {
            let done = page_set_high_key_logged(p, high, flags, r);
            Ok(done.then(ReorgMap::new))
        }
    };
    let mut map = frame_mut(io, page)?.redo(set)?;
    if map.is_none() && btr_page_reorganize(io, page, index)? {
        map = frame_mut(io, page)?.redo(set)?;
    }
    let Some(map) = map else { return Ok(false) };
    // The records leave out more or less than before, so they have moved.
    if !map.is_empty() {
        io.modify_clock_inc(page);
        #[cfg(test)]
        if is_planted(Plant::LimitsLeaveLocks) {
            return Ok(true);
        }
        #[cfg(all(test, innodb_shuttle))]
        if crate::tests::test0shuttle::bug_is_planted(
            crate::row::row0shuttle_tests::LIMITS_LEAVE_LOCKS,
        ) {
            return Ok(true);
        }
        if let Some(sys) = io.lock_sys() {
            sys.move_reorganize_page(page_ref(io, page)?, &map);
        }
    }
    Ok(true)
}

/// The size, with whole keys, and the number of the records of `p` from `rec`
/// to before `end`, for [`btr_set_limits`].
pub(crate) fn btr_size_of_recs(
    p: &[u8],
    mut rec: usize,
    end: usize,
    index: &IndexDef,
) -> Result<(usize, usize), DbErr> {
    let (mut size, mut n) = (0, 0);
    while rec != end && !page_rec_is_supremum(rec) {
        let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)?;
        size += offsets.size() + offsets.left_out();
        n += 1;
        rec = page_rec_get_next(p, rec)?;
    }
    Ok((size, n))
}

/// The split record nearest to `split_rec` with which everything fits: on
/// each half its records, `tuple` if it belongs there, and the high key.
/// `None` means that the tuple is first on the upper half. Also returns the
/// node pointer to that half, without a page number yet. The tuple goes
/// after `ins_rec`. If a page is split because the tuple doesn't fit, and
/// records and high keys keep to their limits, there is such a record.
///
/// The lower half needs this most: with rising keys it would keep all its
/// records, and have no room for a high key.
///
/// The low keys of a truncated page don't count, because it can do without.
pub(crate) fn btr_page_fit_split_rec(
    p: &[u8],
    ins_rec: usize,
    split_rec: Option<usize>,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<(Option<usize>, DTuple), DbErr> {
    let level = page_get_level(p);
    let (tuple_buf, tuple_rec) =
        rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
    // On this page and on both halves, all records leave out these bytes.
    let tuple_size = tuple_buf.len() - page_get_n_left_out(p);
    // The records in order with the tuple (`None`), and the space for the
    // ones before each.
    let mut recs = Vec::with_capacity(page_get_n_recs(p) + 1);
    let mut below = 0;
    let mut rec = page_get_infimum_rec(p);
    loop {
        if rec == ins_rec {
            recs.push((None, below));
            below += tuple_size;
        }
        rec = page_rec_get_next(p, rec)?;
        if page_rec_is_supremum(rec) {
            break;
        }
        recs.push((Some(rec), below));
        below += page_rec_get_offsets(p, rec, index, usize::MAX)?.size();
    }
    let total = below;
    let high_key_len = page_get_high_key(p).map_or(0, |k| k.bytes.len());
    // Without the high key of `p`, which stays with the upper half.
    let upper_space = page_get_space_without_limits(p) - high_key_len;
    let fits = |i: usize| {
        let (rec, below) = recs[i];
        let upper =
            total - below + page_dir_calc_reserved_space(p, recs.len() - i);
        if upper > upper_space {
            return Ok(None);
        }
        // The key fields of a record or the tuple, with nothing left out.
        let record = |rec: Option<_>| {
            let Some(rec) = rec else {
                return Ok((Cow::Borrowed(&tuple_buf[..]), tuple_rec));
            };
            let n = index.n_unique_in_tree();
            let offsets = page_rec_get_offsets(p, rec, index, n)?;
            let (buf, rec, _) = page_rec_to_owned(p, rec, offsets)?;
            Ok::<_, DbErr>((Cow::Owned(buf), rec))
        };
        let (buf, rec) = record(rec)?;
        let is_leaf = level == 0;
        #[cfg(test)]
        let is_leaf = is_leaf || is_planted(Plant::InnerSeparatorCut);
        let node_ptr = if is_leaf {
            let (last, last_rec) = record(recs[i - 1].0)?;
            btr_build_separator(index, (&last, last_rec), (&buf, rec))?
        } else {
            dict_index_build_node_ptr(index, &buf, rec, 0, level)?
        };
        let key = btr_limit_of_node_ptr(index, &node_ptr)?;
        let lower = below + page_dir_calc_reserved_space(p, i) + key.0.len();
        let fits = lower <= upper_space + high_key_len;
        Ok::<_, DbErr>(fits.then_some(node_ptr))
    };
    let wanted = recs
        .iter()
        .position(|(rec, _)| *rec == split_rec)
        .ok_or(DbErr::Corruption)?
        .max(1);
    for distance in 0..recs.len() {
        for i in [wanted.saturating_sub(distance), wanted + distance] {
            if (1..recs.len()).contains(&i)
                && let Some(node_ptr) = fits(i)?
            {
                return Ok((recs[i].0, node_ptr));
            }
        }
    }
    Err(DbErr::TooBigRecord)
}

// ---------------------------------------------------------------------------
// Splits.

/// `btr_root_raise_and_insert`: [`btr_root_raise`], then splits the new
/// page and inserts `tuple`. The cursor must be on the root; it ends on the
/// predecessor of the inserted record.
pub fn btr_root_raise_and_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<usize, Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    btr_root_raise(io, cursor, index, tuple)?;
    btr_page_split_and_insert(io, cursor, index, tuple, n_ext, false)
}

/// Makes the tree one level higher by moving the root's records to a new
/// page, leaving a single node pointer to it in the root. The cursor must be
/// on the root; it ends where `tuple` belongs on the new page. On a
/// compressed page whose records do not compress on the new page they are
/// copied byte for byte (`page_zip_copy_recs`).
pub(crate) fn btr_root_raise<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
) -> Result<(), Stop> {
    let root = cursor.page;
    if root.page_no != index.page {
        return Err(DbErr::Corruption.into());
    }
    let (level, root_copy, root_zip) = {
        let (p, z) = io.page_zip(root)?;
        if !index.is_ibuf() {
            let h = &IndexPage::of(p).page;
            btr_root_fseg_validate(&h.seg_leaf, index.space)?;
            btr_root_fseg_validate(&h.seg_top, index.space)?;
        }
        (page_get_level(p), p.to_vec(), z.cloned())
    };
    debug_assert!(
        root_zip.as_ref().is_none_or(|z| page_zip_validate(z, &root_copy))
    );
    let new = btr_page_alloc(io, index, 0, Direction::FspNoDir, level)?
        .ok_or(DbErr::OutOfFileSpace)?;
    if page_has_prefixes(&root_copy) && page_get_high_key(&root_copy).is_some()
    {
        // The root is the only page of its level.
        return Err(DbErr::Corruption.into());
    }
    btr_page_create(io, new, index, level)?;
    let copied = {
        let mut np = frame_mut(io, new)?;
        if np.zip().is_some() != root_zip.is_some() {
            return Err(DbErr::Corruption.into());
        }
        btr_page_set_next(&mut np, FILL_NULL);
        btr_page_set_prev(&mut np, FILL_NULL);
        np.redo_zip(|p, z, r| {
            page_copy_rec_list_end(
                p,
                z,
                &root_copy,
                page_get_infimum_rec(&root_copy),
                index,
                r,
            )
        })?
    };
    let copied = match copied {
        Some(c) => c,
        None => {
            // Copy the page byte for byte.
            let root_zip = root_zip.as_ref().ok_or(DbErr::Corruption)?;
            btr_page_zip_copy_recs(io, new, &root_copy, root_zip, index)?;
            let moved = identity_moved(
                &root_copy,
                page_get_infimum_rec(&root_copy),
                page_get_supremum_rec(&root_copy),
            )?;
            CopiedRecs { ret: 0, moved, reorganized: None }
        }
    };
    lock_move_copied(io, new, root, &copied, true)?;
    if let Some(sys) = io.lock_sys() {
        let (nref, rref) = (page_ref(io, new)?, page_ref(io, root)?);
        sys.update_root_raise(nref, rref);
    }
    let node_ptr = {
        let np = frame(io, new)?;
        let rec = page_rec_get_next(np, page_get_infimum_rec(np))?;
        let mut t = page_build_node_ptr(index, np, rec, new.page_no, level)?;
        t.info_bits |= REC_INFO_MIN_REC_FLAG as usize;
        t
    };
    btr_page_empty(io, root, index, level + 1)?;
    {
        let mut rp = frame_mut(io, root)?;
        // FIL_PAGE_PREV must be FIL_NULL on a compressed page: the
        // REC_INFO_MIN_REC_FLAG of the first user record is set if and
        // only if btr_page_get_prev() == FIL_NULL.
        btr_page_set_next(&mut rp, FILL_NULL);
        btr_page_set_prev(&mut rp, FILL_NULL);
        rp.redo_zip(|p, z, r| {
            let mut inf = page_get_infimum_rec(p);
            page_cur_tuple_insert(p, z, &mut inf, index, &node_ptr, 0, r)
        })?
        .ok_or(DbErr::Corruption)?;
    }
    // Play safe and reset the free bits of the new page.
    if !index.is_clust() {
        ibuf_set_free_bits_low(io, new, 0)?;
    }
    let np = frame(io, new)?;
    cursor.page = new;
    cursor.rec = page_cur_search(np, index, tuple, PAGE_CUR_LE)?;
    Ok(())
}

/// `btr_page_get_split_rec_to_left`: if inserts converge to the left at
/// the cursor, the split record: `Some(None)` means the new tuple should
/// be first on the upper half.
pub fn btr_page_get_split_rec_to_left(
    p: &[u8],
    insert_point: usize,
) -> Result<Option<Option<usize>>, DbErr> {
    let next = page_rec_get_next(p, insert_point)?;
    if usize::from(IndexPage::of(p).page.last_insert.get()) != next {
        return Ok(None);
    }
    let infimum = page_get_infimum_rec(p);
    if infimum != insert_point
        && page_rec_get_next(p, infimum)? != insert_point
    {
        Ok(Some(Some(insert_point)))
    } else {
        Ok(Some(Some(next)))
    }
}

/// `btr_page_get_split_rec_to_right`: if inserts are sequential at the
/// cursor, the split record (`Some(None)`: split at the new record).
pub fn btr_page_get_split_rec_to_right(
    p: &[u8],
    insert_point: usize,
) -> Result<Option<Option<usize>>, DbErr> {
    if usize::from(IndexPage::of(p).page.last_insert.get()) != insert_point {
        return Ok(None);
    }
    let next = page_rec_get_next(p, insert_point)?;
    if page_rec_is_supremum(next) {
        return Ok(Some(None));
    }
    let next_next = page_rec_get_next(p, next)?;
    if page_rec_is_supremum(next_next) {
        return Ok(Some(None));
    }
    // Keep one record after the insert point on this page.
    Ok(Some(Some(next_next)))
}

/// Where the first split of `p` should be, for `tuple` after `ins_rec`: the
/// direction, and the split record (`None`: the tuple is first on the upper
/// half).
pub(crate) fn btr_page_get_split_rec(
    p: &[u8],
    ins_rec: usize,
    index: &IndexDef,
    tuple: &DTuple,
) -> Result<(Direction, Option<usize>), DbErr> {
    if let Some(s) = btr_page_get_split_rec_to_right(p, ins_rec)? {
        return Ok((Direction::FspUp, s));
    }
    if let Some(s) = btr_page_get_split_rec_to_left(p, ins_rec)? {
        return Ok((Direction::FspDown, s));
    }
    if page_get_n_recs(p) == 1 {
        let first = page_rec_get_next(p, page_get_infimum_rec(p))?;
        let offsets =
            page_rec_get_offsets(p, first, index, index.n_unique_in_tree())?;
        if page_rec_cmp(tuple, p, first, &offsets) >= 0 {
            return Ok((Direction::FspUp, None));
        }
    }
    Ok((Direction::FspUp, Some(page_get_middle_rec(p)?)))
}

/// `btr_page_get_sure_split_rec`: a split record such that the tuple will
/// certainly fit on its half (`None`: the tuple is first on the upper
/// half).
fn btr_page_get_sure_split_rec(
    p: &[u8],
    zip_size: usize,
    ins_rec: usize,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    let insert_size = rec_get_converted_size_for(index, tuple, n_ext)?;
    let mut free_space = page_get_free_space_of_empty(p);
    if zip_size != 0 {
        // Estimate the free space of an empty compressed page.
        free_space =
            free_space.min(page_zip_empty_size(index.n_fields(), zip_size));
    }
    let total_data = page_get_data_size(p) + insert_size;
    let total_n_recs = page_get_n_recs(p) + 1;
    let total_space =
        total_data + page_dir_calc_reserved_space(p, total_n_recs);
    let mut n = 0;
    let mut incl_data = 0;
    // `None` denotes the tuple.
    let mut rec: Option<usize> = Some(page_get_infimum_rec(p));
    loop {
        rec = match rec {
            Some(r) if r == ins_rec => None,
            None => Some(page_rec_get_next(p, ins_rec)?),
            Some(r) => Some(page_rec_get_next(p, r)?),
        };
        match rec {
            None => incl_data += insert_size,
            Some(r) => {
                if page_rec_is_supremum(r) {
                    return Err(DbErr::Corruption);
                }
                incl_data +=
                    page_rec_get_offsets(p, r, index, usize::MAX)?.size();
            }
        }
        n += 1;
        if incl_data + page_dir_calc_reserved_space(p, n) >= total_space / 2 {
            break;
        }
    }
    if incl_data + page_dir_calc_reserved_space(p, n) <= free_space {
        let next_rec = match rec {
            Some(r) if r == ins_rec => return Ok(None),
            None => page_rec_get_next(p, ins_rec)?,
            Some(r) => page_rec_get_next(p, r)?,
        };
        if !page_rec_is_supremum(next_rec) {
            rec = Some(next_rec);
        }
    }
    Ok(rec)
}

fn rec_get_converted_size_for(
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<usize, DbErr> {
    crate::rem::rem0rec::rec_get_converted_size(index, tuple, n_ext)
}

/// `btr_page_insert_fits`: whether the tuple fits on its half page when
/// the page is split at `split_rec` (`None`: the tuple goes first on the
/// upper half).
pub(super) fn btr_page_insert_fits(
    p: &[u8],
    cursor_rec: usize,
    split_rec: Option<usize>,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<bool, DbErr> {
    let insert_size = rec_get_converted_size_for(index, tuple, n_ext)?;
    let free_space = page_get_free_space_of_empty(p);
    let mut total_data = page_get_data_size(p) + insert_size;
    let mut total_n_recs = page_get_n_recs(p) + 1;
    let (mut rec, end_rec) = match split_rec {
        None => (
            page_rec_get_next(p, page_get_infimum_rec(p))?,
            page_rec_get_next(p, cursor_rec)?,
        ),
        Some(s) => {
            let offsets = page_rec_get_offsets(p, s, index, usize::MAX)?;
            if page_rec_cmp(tuple, p, s, &offsets) >= 0 {
                (page_rec_get_next(p, page_get_infimum_rec(p))?, s)
            } else {
                (s, page_get_supremum_rec(p))
            }
        }
    };
    if total_data + page_dir_calc_reserved_space(p, total_n_recs) <= free_space
    {
        return Ok(true);
    }
    while rec != end_rec {
        total_data -= page_rec_get_offsets(p, rec, index, usize::MAX)?.size();
        total_n_recs -= 1;
        if total_data + page_dir_calc_reserved_space(p, total_n_recs)
            <= free_space
        {
            return Ok(true);
        }
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(false)
}

/// `btr_insert_on_non_leaf_level`: inserts a node pointer on `level`.
pub fn btr_insert_on_non_leaf_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &mut DTuple,
) -> Result<(), Stop> {
    debug_assert!(level > 0);
    let mut cursor = BtrCur::for_index(index);
    btr_cur_search_level(
        io,
        index,
        level,
        tuple,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        &mut cursor,
    )?;
    btr_cur_insert_on_level(io, &mut cursor, index, tuple, 0)?;
    Ok(())
}

/// `btr_attach_half_pages`: links the new half page into the tree: the
/// node pointer to the upper half on the father level, and the sibling
/// links on this level. `node_ptr` is that node pointer, without the page
/// number.
fn btr_attach_half_pages<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    mut node_ptr: DTuple,
    new: PageId,
    direction: Direction,
) -> Result<(), Stop> {
    // In the prefix format the new page is the upper half, and nothing changes
    // before `page`. If a split was left unfinished, `page` may also lack the
    // node pointer that leads to the page before.
    let prefixes = page_has_prefixes(frame(io, page)?);
    debug_assert!(!prefixes || direction != Direction::FspDown);
    let before = match prefixes {
        true => None,
        false => btr_page_before(io, index, page)?,
    };
    let (lower, upper) = if direction == Direction::FspDown {
        // The new page becomes the lower half: point the father's node
        // pointer to it.
        let (cur, offsets) = btr_page_get_father_block(io, index, page)?;
        let mut fp = frame_mut(io, cur.page)?;
        btr_node_ptr_set_child_page_no(
            &mut fp,
            cur.rec,
            &offsets,
            new.page_no,
        );
        (new, page)
    } else {
        (page, new)
    };
    let level = page_get_level(frame(io, page)?);
    debug_assert_eq!(level, page_get_level(frame(io, new)?));
    let child = node_ptr.fields.last_mut().ok_or(DbErr::Corruption)?;
    child.data = node_ptr_encode_page_no(upper.page_no).to_vec();
    btr_insert_on_non_leaf_level(io, index, level + 1, &mut node_ptr)?;

    let next = btr_page_get_next(frame(io, page)?);
    let space = page.space_id;
    if let Some(pp) = before {
        io.try_latch(pp, PageLatch::X)?;
        let mut f = frame_mut(io, pp)?;
        debug_assert_eq!(btr_page_get_next(f.bytes()), page.page_no);
        btr_page_set_next(&mut f, lower.page_no);
    }
    if next != FILL_NULL {
        let np = PageId { space_id: space, page_no: next };
        io.try_latch(np, PageLatch::X)?;
        let mut f = frame_mut(io, np)?;
        btr_page_set_prev(&mut f, upper.page_no);
    }
    let mut lp = frame_mut(io, lower)?;
    if !prefixes {
        btr_page_set_prev(&mut lp, before.map_or(FILL_NULL, |p| p.page_no));
    }
    btr_page_set_next(&mut lp, upper.page_no);
    let mut up = frame_mut(io, upper)?;
    btr_page_set_prev(&mut up, lower.page_no);
    btr_page_set_next(&mut up, next);
    Ok(())
}

/// The heap number of the first user record of `page`.
pub(crate) fn first_user_heap_no<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<usize, DbErr> {
    let p = frame(io, page)?;
    let r = page_rec_get_next(p, page_get_infimum_rec(p))?;
    Ok(page_rec_get_heap_no(p, r))
}

/// `page_cur_tuple_insert` of `tuple` after `cursor.rec` (on its page,
/// which may be compressed), logged. Returns the inserted record. If a
/// compressed page was reorganized to make room, the cursor record moved
/// with it and the record locks were moved
/// (`lock_move_reorganize_page`).
pub(crate) fn btr_page_tuple_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    let page = cursor.page;
    let mut cur = cursor.rec;
    let was_half = io.has_half_change();
    let ins = frame_mut(io, page)?.insert_zip(|p, z, r| {
        page_cur_tuple_insert(p, z, &mut cur, index, tuple, n_ext, r)
    })?;
    cursor.rec = cur;
    let Some(ins) = ins else {
        // At most a compressed page was compressed again.
        io.whole_after(was_half);
        return Ok(None);
    };
    if let Some(map) = &ins.reorganized {
        io.modify_clock_inc(page);
        if let Some(sys) = io.lock_sys() {
            sys.move_reorganize_page(page_ref(io, page)?, map);
        }
    }
    Ok(Some(ins.rec))
}

/// `btr_page_split_and_insert`: splits the cursor page in two and
/// inserts `tuple`. The split point follows the 1.0.6 heuristics:
/// sequential inserts to the right (`PAGE_LAST_INSERT` is the insert
/// point) split at the insert point (`FSP_UP`), inserts converging to the
/// left split before it (`FSP_DOWN`), otherwise the page is split in the
/// middle. If the tuple still does not fit, a split that is sure to make
/// room is made on the half it belongs to (on a compressed page that was
/// split already, the tuple goes alone to the new upper half). Records
/// that do not compress on the new compressed page are copied byte for
/// byte (`page_zip_copy_recs`) and then deleted from both pages as
/// appropriate. The cursor ends on the predecessor of the inserted
/// record. The tree must be X-latched. With `root_stays`, the root is released
/// with the index before the records move: this split doesn't change it.
pub fn btr_page_split_and_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
    root_stays: bool,
) -> Result<usize, Stop> {
    let n_uniq = index.n_unique_in_tree();
    let mut n_iterations = 0;
    loop {
        debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        let page = cursor.page;
        debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
        let (p, page_zip) = {
            let (p, z) = io.page_zip(page)?;
            (p.to_vec(), z.cloned())
        };
        let zip_size = page_zip.as_ref().map_or(0, |z| z.data.len());
        if page_get_n_recs(&p) < 1 {
            return Err(DbErr::Corruption.into());
        }
        let page_no = page.page_no;
        let level = page_get_level(&p);

        // 1. The split record (None: the tuple is first on the upper half).
        let (mut direction, mut split_rec) = if n_iterations > 0 {
            let split_rec = btr_page_get_sure_split_rec(
                &p, zip_size, cursor.rec, index, tuple, n_ext,
            )?;
            (Direction::FspUp, split_rec)
        } else {
            btr_page_get_split_rec(&p, cursor.rec, index, tuple)?
        };
        let prefixes = page_has_prefixes(&p);
        if prefixes {
            // The new page is always the right one, as in btr0blink.rs.
            direction = Direction::FspUp;
        }
        let hint = btr_hint(page_no, direction);
        let mut node_ptr = None;
        if prefixes {
            let (rec, ptr) = btr_page_fit_split_rec(
                &p, cursor.rec, split_rec, index, tuple, n_ext,
            )?;
            split_rec = rec;
            node_ptr = Some(ptr);
        }

        // 2. Allocate the new page.
        let new = btr_page_alloc(io, index, hint, direction, level)?
            .ok_or(DbErr::OutOfFileSpace)?;
        btr_page_create(io, new, index, level)?;
        let new_zip = io.page_zip(new)?.1.is_some();
        if new_zip != page_zip.is_some() {
            return Err(DbErr::Corruption.into());
        }

        // 3. The first record on the upper half, and the first record of
        // the original page that ends up there (move_limit).
        let mut insert_left = false;
        if let Some(s) = split_rec {
            let offsets = page_rec_get_offsets(&p, s, index, n_uniq)?;
            insert_left = page_rec_cmp(tuple, &p, s, &offsets) < 0;
            if !insert_left && new_zip && n_iterations > 0 {
                // A compressed page has been split already: avoid
                // further splits by inserting the record to an empty
                // page.
                split_rec = None;
            }
        }
        let move_limit = match split_rec {
            Some(s) => s,
            None => page_rec_get_next(&p, cursor.rec)?,
        };

        // 4. The tree structure.
        let node_ptr = match node_ptr {
            Some(ptr) => ptr,
            None => btr_node_ptr_of_upper_half(
                &p, split_rec, index, tuple, n_ext, level,
            )?,
        };
        let tuple_size = match prefixes {
            true => rec_get_converted_size_for(index, tuple, n_ext)?,
            false => 0,
        };
        let high_key = prefixes
            .then(|| btr_limit_of_node_ptr(index, &node_ptr))
            .transpose()?;
        let high_key = high_key
            .as_ref()
            .map(|(bytes, header)| Some(HighKey { bytes, header: *header }));
        if let Some(Some(key)) = high_key {
            // The new page takes over the high key and the flag of the page.
            // It gets its limits before its records.
            let low = LowKey { bytes: key.bytes.to_vec(), cut: false };
            let flags =
                if page_is_unfinished(&p) { PAGE_UNFINISHED } else { 0 };
            let end = page_get_supremum_rec(&p);
            let mut coming = btr_size_of_recs(&p, move_limit, end, index)?;
            if !insert_left {
                coming = (coming.0 + tuple_size, coming.1 + 1);
            }
            let old = page_get_high_key(&p);
            if !btr_set_limits(io, index, new, low, old, flags, coming)? {
                return Err(DbErr::Corruption.into());
            }
        }
        btr_attach_half_pages(io, index, page, node_ptr, new, direction)?;
        let insert_will_fit = prefixes
            || !new_zip
                && btr_page_insert_fits(
                    &p, cursor.rec, split_rec, index, tuple, n_ext,
                )?;
        if insert_will_fit && level == 0 {
            io.release_index(index.root_page_id());
            if root_stays {
                io.release_page(index.root_page_id());
                #[cfg(all(test, innodb_shuttle))]
                super::btr0shuttle_tests::before_the_records_move();
            }
        }

        // 5. Move the records.
        let (left, right);
        if direction == Direction::FspDown {
            // page_move_rec_list_start.
            let copied = frame_mut(io, new)?.redo_zip(|np, z, r| {
                page_copy_rec_list_start(np, z, &p, move_limit, index, r)
            })?;
            match copied {
                Some(c) => {
                    frame_mut(io, page)?.redo_zip(|p, z, r| {
                        page_delete_rec_list_start_logged(
                            p, z, move_limit, index, r,
                        )
                    })?;
                    lock_move_copied(io, new, page, &c, false)?;
                }
                None => {
                    // Compressing the new page failed, even though it
                    // should contain fewer records than the original
                    // page. Copy the page byte for byte and then delete
                    // the records from both pages as appropriate.
                    let src_zip =
                        page_zip.as_ref().ok_or(DbErr::Corruption)?;
                    btr_page_zip_copy_recs(io, new, &p, src_zip, index)?;
                    frame_mut(io, new)?.redo_zip(|np, z, r| {
                        page_delete_rec_list_end_logged(
                            np, z, move_limit, index, None, r,
                        )
                    })?;
                    let moved = identity_moved(
                        &p,
                        page_get_infimum_rec(&p),
                        move_limit,
                    )?;
                    lock_move_copied(
                        io,
                        new,
                        page,
                        &CopiedRecs { ret: 0, moved, reorganized: None },
                        false,
                    )?;
                    frame_mut(io, page)?.redo_zip(|p, z, r| {
                        page_delete_rec_list_start_logged(
                            p, z, move_limit, index, r,
                        )
                    })?;
                }
            }
            io.modify_clock_inc(page);
            left = new;
            right = page;
            if let Some(sys) = io.lock_sys() {
                let rmin = first_user_heap_no(io, right)?;
                sys.update_split_left(
                    page_ref(io, right)?,
                    page_ref(io, left)?,
                    rmin,
                );
            }
        } else {
            // page_move_rec_list_end.
            let (old_size, old_n) = {
                let n = frame(io, new)?;
                (page_get_data_size(n), page_get_n_recs(n))
            };
            let copied = frame_mut(io, new)?.redo_zip(|np, z, r| {
                page_copy_rec_list_end(np, z, &p, move_limit, index, r)
            })?;
            match copied {
                Some(c) => {
                    let (new_size, new_n) = {
                        let n = frame(io, new)?;
                        (page_get_whole_data_size(n), page_get_n_recs(n))
                    };
                    let n_moved = new_n - old_n;
                    let size = new_size
                        - old_size
                        - n_moved * page_get_n_left_out(&p);
                    frame_mut(io, page)?.redo_zip(|p, z, r| {
                        page_delete_rec_list_end_logged(
                            p,
                            z,
                            move_limit,
                            index,
                            Some((n_moved, size)),
                            r,
                        )
                    })?;
                    lock_move_copied(io, new, page, &c, true)?;
                }
                None => {
                    // As above, the other way round.
                    let src_zip =
                        page_zip.as_ref().ok_or(DbErr::Corruption)?;
                    btr_page_zip_copy_recs(io, new, &p, src_zip, index)?;
                    frame_mut(io, new)?.redo_zip(|np, z, r| {
                        page_delete_rec_list_start_logged(
                            np, z, move_limit, index, r,
                        )
                    })?;
                    let moved = identity_moved(
                        &p,
                        move_limit,
                        page_get_supremum_rec(&p),
                    )?;
                    lock_move_copied(
                        io,
                        new,
                        page,
                        &CopiedRecs { ret: 0, moved, reorganized: None },
                        true,
                    )?;
                    frame_mut(io, page)?.redo_zip(|p, z, r| {
                        page_delete_rec_list_end_logged(
                            p, z, move_limit, index, None, r,
                        )
                    })?;
                }
            }
            io.modify_clock_inc(page);
            left = page;
            right = new;
            if let Some(sys) = io.lock_sys() {
                let rmin = first_user_heap_no(io, right)?;
                sys.update_split_right(
                    page_ref(io, right)?,
                    page_ref(io, left)?,
                    rmin,
                );
            }
        }
        debug_zip_validate(io, left);
        debug_zip_validate(io, right);
        if let Some(key) = high_key {
            let low = page_get_low_key(&p);
            let coming = if insert_left { (tuple_size, 1) } else { (0, 0) };
            if !btr_set_limits(io, index, page, low, key, 0, coming)? {
                return Err(DbErr::Corruption.into());
            }
        }

        // 6./7. Insert on the half the tuple belongs to.
        let insert_page = if insert_left { left } else { right };
        cursor.page = insert_page;
        cursor.rec = page_cur_search(
            frame(io, insert_page)?,
            index,
            tuple,
            PAGE_CUR_LE,
        )?;
        if let Some(rec) =
            btr_page_tuple_insert(io, cursor, index, tuple, n_ext)?
        {
            split_update_free_bits(io, index, level, left, right)?;
            debug_split_validate(io, left, right, index);
            return Ok(rec);
        }
        // 8. Reorganize and retry.
        if btr_page_reorganize(io, insert_page, index)? {
            cursor.rec = page_cur_search(
                frame(io, insert_page)?,
                index,
                tuple,
                PAGE_CUR_LE,
            )?;
            if let Some(rec) =
                btr_page_tuple_insert(io, cursor, index, tuple, n_ext)?
            {
                split_update_free_bits(io, index, level, left, right)?;
                debug_split_validate(io, left, right, index);
                return Ok(rec);
            }
        }
        // The insert did not fit: split the half again; play safe and
        // reset the free bits of the new page.
        if !index.is_clust() {
            ibuf_set_free_bits_low(io, new, 0)?;
        }
        n_iterations += 1;
        debug_assert!(n_iterations < 2 || new_zip);
        debug_assert!(!insert_will_fit);
        if n_iterations > 3 + usize::from(new_zip) * 60 {
            return Err(DbErr::Corruption.into());
        }
    }
}

/// The end of `btr_page_split_and_insert`: the insert fit, so the free
/// bits of both halves of a secondary leaf are set in this
/// mini-transaction.
pub(crate) fn split_update_free_bits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    left: PageId,
    right: PageId,
) -> Result<(), Stop> {
    if !index.is_clust() && level == 0 {
        ibuf_update_free_bits_for_two_pages_low(io, left, right)?;
    }
    Ok(())
}

pub(crate) fn debug_split_validate<IO: BtrIo + ?Sized>(
    io: &mut IO,
    left: PageId,
    right: PageId,
    index: &IndexDef,
) {
    if cfg!(debug_assertions) {
        for pg in [left, right] {
            if let Ok(p) = frame(io, pg)
                && let Err(e) = page_validate(p, index)
            {
                panic!("page {pg} invalid after split: {e}");
            }
            debug_zip_validate(io, pg);
        }
    }
}

/// `UNIV_ZIP_DEBUG`: in debug builds, the compressed image of `page` (if
/// any) decompresses to its frame (`page_zip_validate`).
pub(crate) fn debug_zip_validate<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) {
    if cfg!(debug_assertions)
        && let Ok((p, Some(z))) = io.page_zip(page)
    {
        assert!(page_zip_validate(z, p), "page {page}: page_zip_validate");
    }
}

/// `btr_level_list_remove`: unlinks `page` from its level list. `before` is
/// the page before it ([`btr_page_before`]).
fn btr_level_list_remove<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    before: Option<PageId>,
) -> Result<(), Stop> {
    let next = btr_page_get_next(frame(io, page)?);
    if let Some(pp) = before {
        io.try_latch(pp, PageLatch::X)?;
        let mut f = frame_mut(io, pp)?;
        debug_assert_eq!(btr_page_get_next(f.bytes()), page.page_no);
        btr_page_set_next(&mut f, next);
    }
    if next != FILL_NULL {
        let np = PageId { space_id: page.space_id, page_no: next };
        io.try_latch(np, PageLatch::X)?;
        let mut f = frame_mut(io, np)?;
        btr_page_set_prev(&mut f, before.map_or(FILL_NULL, |p| p.page_no));
    }
    Ok(())
}

/// `btr_set_min_rec_mark`: marks `rec` as the predefined minimum record
/// (the first record of the leftmost page of a non-leaf level) and logs
/// `MLOG_(COMP_)REC_MIN_MARK`.
pub fn btr_set_min_rec_mark(p: &mut [u8], rec: usize, r: &mut dyn PageRedo) {
    let comp = page_is_comp(p);
    let bits = rec_get_info_bits(p, rec, comp);
    rec_set_info_bits(p, rec, comp, bits | REC_INFO_MIN_REC_FLAG);
    r.log(
        if comp {
            MlogType::MLogCompRecMinMark
        } else {
            MlogType::MLogRecMinMark
        },
        MlogBody::MinMark { offset: rec as u16 },
    );
}

/// `btr_get_prev_user_rec`: the user record before `rec` on its leaf
/// level, possibly on the previous page (which the caller has latched).
pub fn btr_get_prev_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<Option<(PageId, usize)>, DbErr> {
    let p = frame(io, page)?;
    if !page_rec_is_infimum(rec) {
        let prev = page_rec_get_prev(p, rec)?;
        if !page_rec_is_infimum(prev) {
            return Ok(Some((page, prev)));
        }
    }
    let prev_no = btr_page_get_prev(p);
    if prev_no == FILL_NULL {
        return Ok(None);
    }
    let pp = PageId { space_id: page.space_id, page_no: prev_no };
    let pf = frame(io, pp)?;
    if btr_page_get_next(pf) != page.page_no {
        return Err(DbErr::Corruption);
    }
    Ok(Some((pp, page_rec_get_prev(pf, page_get_supremum_rec(pf))?)))
}

/// `btr_get_next_user_rec`: the user record after `rec` on its leaf
/// level, possibly on the next page (which the caller has latched).
pub fn btr_get_next_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<Option<(PageId, usize)>, DbErr> {
    let p = frame(io, page)?;
    if !page_rec_is_supremum(rec) {
        let next = page_rec_get_next(p, rec)?;
        if !page_rec_is_supremum(next) {
            return Ok(Some((page, next)));
        }
    }
    let next_no = btr_page_get_next(p);
    if next_no == FILL_NULL {
        return Ok(None);
    }
    let np = PageId { space_id: page.space_id, page_no: next_no };
    let nf = frame(io, np)?;
    if btr_page_get_prev(nf) != page.page_no {
        return Err(DbErr::Corruption);
    }
    Ok(Some((np, page_rec_get_next(nf, page_get_infimum_rec(nf))?)))
}

// ---------------------------------------------------------------------------
// Merges and discards.

/// `btr_node_ptr_delete`: deletes the node pointer to `page` from its
/// father, compressing the father if useful.
pub fn btr_node_ptr_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), Stop> {
    debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
    let (mut cursor, _) = btr_page_get_father_block(io, index, page)?;
    let compressed = btr_cur_delete_on_level(io, &mut cursor, index)?;
    if !compressed {
        btr_cur_compress_if_useful(io, &mut cursor, index)?;
    }
    Ok(())
}

/// The heap numbers of `page` in list order, for `lock_update_discard`.
fn heap_nos<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<Vec<usize>, DbErr> {
    page_heap_nos(frame(io, page)?)
}

/// `btr_lift_page_up`: moves the records of `page`, the only page on its
/// level, to its father, making the tree one level lower. If the father of a
/// leaf isn't the root, the father is lifted instead, and the leaf stays.
fn btr_lift_page_up<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), Stop> {
    let (page_level, src, src_zip) = {
        let (p, z) = io.page_zip(page)?;
        debug_assert_eq!(btr_page_get_prev(p), FILL_NULL);
        debug_assert_eq!(btr_page_get_next(p), FILL_NULL);
        (page_get_level(p), p.to_vec(), z.cloned())
    };
    let father_cur = btr_page_get_father_block(io, index, page)?.0;
    if page_level == 0 && father_cur.page.page_no != index.page {
        // The father is the only page of its level too. The leaf must not
        // take its place, which belongs to the segment of the upper levels.
        return btr_lift_page_up(io, index, father_cur.page);
    }
    // Find all ancestors first: once the father is replaced the tree
    // cannot be searched.
    let father = father_cur.page;
    let mut ancestors = vec![];
    let mut b = father;
    while b.page_no != index.page {
        let (c, _) = btr_page_get_father_block(io, index, b)?;
        b = c.page;
        ancestors.push(b);
    }
    btr_page_empty(io, father, index, page_level)?;
    let copied = frame_mut(io, father)?.redo_zip(|p, z, r| {
        page_copy_rec_list_end(
            p,
            z,
            &src,
            page_get_infimum_rec(&src),
            index,
            r,
        )
    })?;
    let copied = match copied {
        Some(c) => c,
        None => {
            // Copy the page byte for byte.
            let src_zip = src_zip.as_ref().ok_or(DbErr::Corruption)?;
            btr_page_zip_copy_recs(io, father, &src, src_zip, index)?;
            let moved = identity_moved(
                &src,
                page_get_infimum_rec(&src),
                page_get_supremum_rec(&src),
            )?;
            CopiedRecs { ret: 0, moved, reorganized: None }
        }
    };
    lock_move_copied(io, father, page, &copied, true)?;
    if let Some(sys) = io.lock_sys() {
        let (fref, pref) = (page_ref(io, father)?, page_ref(io, page)?);
        sys.update_copy_and_discard(fref, pref);
    }
    // Each ancestor goes one level down. (The 1.0.6 loop starts from the
    // lifted page's level, which would give the grandfather the level of
    // the father; we give every ancestor its old level minus one, which
    // is what its own debug assertion expects.)
    for a in ancestors {
        let mut f = frame_mut(io, a)?;
        let level = page_get_level(f.bytes());
        debug_assert!(level >= page_level + 2);
        btr_page_set_level(&mut f, level - 1);
    }
    btr_page_free(io, index, page)?;
    // Play safe and reset the free bits of the father.
    if !index.is_clust() {
        ibuf_set_free_bits_low(io, father, 0)?;
    }
    debug_assert!(page_validate(frame(io, father)?, index).is_ok());
    debug_zip_validate(io, father);
    Ok(())
}

/// The sibling that `btr_compress` merges a page into, and whether it is the
/// left one. `None` if the page is alone on its level.
fn btr_merge_sibling(
    space_id: SpaceId,
    left: Option<PageId>,
    right_no: PageNo,
) -> Option<(PageId, bool)> {
    let right = PageId { space_id, page_no: right_no };
    left.map(|left| (left, true))
        .or((right_no != FILL_NULL).then_some((right, false)))
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// Whether a merge on this thread may fill a page, as in 1.0.6. Then the
    /// shapes of our trees can be compared with those of 1.0.6.
    pub static MERGES_FILL_PAGES: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Whether `n_recs` records of `data_size` bytes can be merged into the page
/// `merge` once it is reorganized.
///
/// On a leaf, an eighth of the page has to stay free. 1.0.6 fills it. Then the
/// next insert splits the page, the next delete merges the halves again, and a
/// queue, where rows come at one end and go at the other, goes on like that.
/// (Less isn't enough: an insert into a clustered index may split a page when
/// less than a sixteenth is free.) An empty page always fits.
fn btr_merge_fits(merge: &[u8], n_recs: usize, data_size: usize) -> bool {
    let needs_room = page_is_leaf(merge) && n_recs > 0;
    #[cfg(any(test, feature = "test-hooks"))]
    let needs_room = needs_room && !MERGES_FILL_PAGES.get();
    let room = if needs_room { UNIV_PAGE_SIZE / 8 } else { 0 };
    page_get_max_insert_size_after_reorganize(merge, n_recs)
        >= data_size + room
}

/// Whether [`btr_compress`] would do nothing after the leaf `page` has lost a
/// record of `rec_size` bytes, because its sibling has no room. The page is
/// X-latched and not the root, so it keeps its siblings: whoever frees one or
/// puts a page in between has to change the links of `page`. The sibling is
/// latched without waiting, until the commit. `false` if that isn't possible,
/// and for what isn't an ordinary merge: a page that gets empty or is alone on
/// its level, and pages with prefixes. The link to the left sibling can be
/// wrong ([`btr_page_before`]), and a page can be damaged. So the sibling has to
/// be a leaf of the same tree, and to link back. `btr_compress` finds the right
/// one, or reports the damage.
pub(crate) fn btr_merge_is_futile<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec_size: usize,
) -> Result<bool, DbErr> {
    let p = frame(io, page)?;
    let (n_recs, data_size) = (page_get_n_recs(p), page_get_data_size(p));
    if page_has_prefixes(p) {
        return Ok(false);
    }
    let (index_id, comp) = (page_get_index_id(p), page_is_comp(p));
    let left_no = btr_page_get_prev(p);
    let left = (left_no != FILL_NULL)
        .then_some(PageId { space_id: page.space_id, page_no: left_no });
    let sibling = btr_merge_sibling(page.space_id, left, btr_page_get_next(p));
    let Some((merge, is_left)) = sibling else { return Ok(false) };
    if io.try_latch(merge, PageLatch::S).is_err() {
        return Ok(false);
    }
    let m = frame(io, merge)?;
    if FilHeader::of(m).page_type.get() != FilPageType::Index as u16
        || page_get_index_id(m) != index_id
        || !page_is_leaf(m)
        || page_is_comp(m) != comp
        || is_left && btr_page_get_next(m) != page.page_no
    {
        return Ok(false);
    }
    // An empty page always fits.
    Ok(!btr_merge_fits(m, n_recs - 1, data_size.saturating_sub(rec_size)))
}

/// `btr_compress`: merges the cursor page into its left sibling if it
/// fits, else into its right sibling, or lifts it up if it is the only
/// page on its level. The tree and the page (and on the leaf level its
/// siblings) must be X-latched; the page must not be empty. Returns
/// whether the page was merged (the cursor is then invalid).
pub fn btr_compress<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, Stop> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let page = cursor.page;
    let before = btr_page_before(io, index, page)?;
    let (right_no, n_recs, data_size) = {
        let p = frame(io, page)?;
        if page_is_comp(p) != index.comp {
            return Err(DbErr::Corruption.into());
        }
        (btr_page_get_next(p), page_get_n_recs(p), page_get_data_size(p))
    };
    let (father_cur, father_offsets) =
        btr_page_get_father_block(io, index, page)?;
    let sibling = btr_merge_sibling(index.space, before, right_no);
    let Some((merge, is_left)) = sibling else {
        btr_lift_page_up(io, index, page)?;
        return Ok(true);
    };
    io.try_latch(merge, PageLatch::X)?;
    let zip_size = io.page_zip(merge)?.1.map_or(0, |z| z.data.len());
    let (fits_reorg, merge_leaf) = {
        let m = frame(io, merge)?;
        debug_assert!(!is_left || btr_page_get_next(m) == page.page_no);
        (btr_merge_fits(m, n_recs, data_size), page_is_leaf(m))
    };
    // No space for the merge: play it safe and reset the free bits.
    let reset = zip_size != 0 && merge_leaf && !index.is_clust();
    if !fits_reorg {
        return btr_compress_err_exit(io, merge, reset);
    }
    if page_get_max_insert_size(frame(io, merge)?, n_recs) < data_size {
        if !btr_page_reorganize(io, merge, index)? {
            return btr_compress_err_exit(io, merge, reset);
        }
        if page_get_max_insert_size(frame(io, merge)?, n_recs) < data_size {
            return btr_compress_err_exit(io, merge, reset);
        }
    }
    // Most calls end before this.
    let src = frame(io, page)?.to_vec();
    if is_left {
        let copied = frame_mut(io, merge)?.redo_zip(|p, z, r| {
            page_copy_rec_list_start(
                p,
                z,
                &src,
                page_get_supremum_rec(&src),
                index,
                r,
            )
        })?;
        let Some(copied) = copied else {
            return btr_compress_err_exit(io, merge, reset);
        };
        let orig_pred = copied.ret;
        lock_move_copied(io, merge, page, &copied, false)?;
        btr_level_list_remove(io, page, before)?;
        btr_node_ptr_delete(io, index, page)?;
        if let Some(sys) = io.lock_sys() {
            let m = frame(io, merge)?;
            let next = page_rec_get_next(m, orig_pred)?;
            let next_heap_no = (!page_rec_is_supremum(next))
                .then(|| page_rec_get_heap_no(m, next));
            let (mref, pref) = (page_ref(io, merge)?, page_ref(io, page)?);
            sys.update_merge_left(mref, next_heap_no, pref);
        }
    } else {
        let copied = frame_mut(io, merge)?.redo_zip(|p, z, r| {
            let mut fil_page_prev = [0u8; 4];
            fil_page_prev
                .copy_from_slice(&p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]);
            let zip = z.is_some();
            if zip {
                // page_zip_compress, invoked by page_copy_rec_list_end,
                // requires that FIL_PAGE_PREV be FIL_NULL (the first
                // record will carry the min rec flag). Not logged: the
                // compressed page carries it, and btr_level_list_remove
                // writes the field again (FIL_NULL: a page is merged to
                // the right only when it has no left sibling).
                p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
                    .copy_from_slice(&FILL_NULL.to_be_bytes());
            }
            let c = page_copy_rec_list_end(
                p,
                z,
                &src,
                page_get_infimum_rec(&src),
                index,
                r,
            )?;
            if zip && c.is_some() {
                // Restore the frame's field until btr_level_list_remove
                // sets it (the pages are X-latched).
                p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4]
                    .copy_from_slice(&fil_page_prev);
            }
            Ok::<_, DbErr>(c)
        })?;
        // On failure FIL_PAGE_PREV was restored from the compressed page.
        let Some(copied) = copied else {
            return btr_compress_err_exit(io, merge, reset);
        };
        let orig_succ = copied.ret;
        lock_move_copied(io, merge, page, &copied, true)?;
        btr_level_list_remove(io, page, before)?;
        // The father's node pointer to the page now points to the merge
        // page; the merge page's own node pointer goes.
        btr_node_ptr_set_child_page_no(
            &mut frame_mut(io, father_cur.page)?,
            father_cur.rec,
            &father_offsets,
            right_no,
        );
        btr_node_ptr_delete(io, index, merge)?;
        if let Some(sys) = io.lock_sys() {
            let succ_heap_no =
                page_rec_get_heap_no(frame(io, merge)?, orig_succ);
            let (mref, pref) = (page_ref(io, merge)?, page_ref(io, page)?);
            sys.update_merge_right(mref, succ_heap_no, pref);
        }
    }
    if !index.is_clust() && page_is_leaf(frame(io, merge)?) {
        // 1.0.6 does this in a mini-transaction of its own, because no page of
        // the tree may be latched after a bitmap page. Here all of them are
        // latched already. On a compressed page the bits stay 0, as in 1.0.6.
        if zip_size != 0 {
            ibuf_set_free_bits_low(io, merge, 0)?;
        } else {
            ibuf_set_free_bits_held(io, merge)?;
        }
    }
    debug_assert!(page_validate(frame(io, merge)?, index).is_ok());
    debug_zip_validate(io, merge);
    btr_page_free(io, index, page)?;
    Ok(true)
}

/// The `err_exit` of `btr_compress`: no merge; the free bits of a
/// compressed secondary leaf `merge` are reset (`reset`).
fn btr_compress_err_exit<IO: BtrIo + ?Sized>(
    io: &mut IO,
    merge: PageId,
    reset: bool,
) -> Result<bool, Stop> {
    if reset {
        ibuf_set_free_bits_low(io, merge, 0)?;
    }
    Ok(false)
}

/// `btr_discard_only_page_on_level`: discards `page`, the only page on
/// its level, and its ancestors, leaving an empty root (only reached
/// through `btr_discard_page`, since `btr_compress` lifts such pages).
fn btr_discard_only_page_on_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    mut page: PageId,
) -> Result<(), Stop> {
    let max_trx_id = page_get_max_trx_id(frame(io, page)?);
    let mut page_level = 0;
    while page.page_no != index.page {
        {
            let p = frame(io, page)?;
            if page_get_n_recs(p) != 1
                || page_get_level(p) != page_level
                || btr_page_get_prev(p) != FILL_NULL
                || btr_page_get_next(p) != FILL_NULL
            {
                return Err(DbErr::Corruption.into());
            }
        }
        let (cur, _) = btr_page_get_father_block(io, index, page)?;
        let father = cur.page;
        if let Some(sys) = io.lock_sys() {
            let hn = heap_nos(io, page)?;
            let (fref, pref) = (page_ref(io, father)?, page_ref(io, page)?);
            sys.update_discard(fref, PAGE_HEAP_NO_SUPREMUM, pref, &hn);
        }
        btr_page_free(io, index, page)?;
        page = father;
        page_level += 1;
    }
    btr_page_empty(io, page, index, 0)?;
    if !index.is_clust() {
        // Play safe and reset the free bits of the root.
        ibuf_set_free_bits_low(io, page, 0)?;
        frame_mut(io, page)?.redo_zip(|p, z, r| {
            if page_is_leaf(p) {
                page_set_max_trx_id_zip(p, z, max_trx_id, r);
            }
        });
    }
    Ok(())
}

/// `btr_discard_page`: removes `cursor.page`, whose last record is being
/// deleted, from the tree; not for the root. Its locks go to the left
/// sibling's supremum, or to the right sibling's first record.
pub fn btr_discard_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
) -> Result<(), Stop> {
    let page = cursor.page;
    debug_assert_ne!(page.page_no, index.page);
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let before = btr_page_before(io, index, page)?;
    let (right_no, leaf) = {
        let p = frame(io, page)?;
        (btr_page_get_next(p), page_is_leaf(p))
    };
    let merge = if let Some(left) = before {
        left
    } else if right_no != FILL_NULL {
        PageId { space_id: page.space_id, page_no: right_no }
    } else {
        return btr_discard_only_page_on_level(io, index, page);
    };
    io.try_latch(merge, PageLatch::X)?;
    if page_is_comp(frame(io, merge)?) != page_is_comp(frame(io, page)?) {
        return Err(DbErr::Corruption.into());
    }
    if before.is_none() && !leaf {
        // The right sibling's first node pointer becomes the leftmost of
        // the level.
        frame_mut(io, merge)?.redo(|m, r| {
            let node_ptr = page_rec_get_next(m, page_get_infimum_rec(m))?;
            btr_set_min_rec_mark(m, node_ptr, r);
            Ok::<_, DbErr>(())
        })?;
    }
    btr_node_ptr_delete(io, index, page)?;
    btr_level_list_remove(io, page, before)?;
    if let Some(sys) = io.lock_sys() {
        let heir_heap_no = if before.is_some() {
            PAGE_HEAP_NO_SUPREMUM
        } else {
            // `lock_get_min_heap_no`.
            let m = frame(io, merge)?;
            page_rec_get_heap_no(
                m,
                page_rec_get_next(m, page_get_infimum_rec(m))?,
            )
        };
        let hn = heap_nos(io, page)?;
        let (mref, pref) = (page_ref(io, merge)?, page_ref(io, page)?);
        sys.update_discard(mref, heir_heap_no, pref, &hn);
    }
    btr_page_free(io, index, page)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Validation.

/// `btr_index_rec_validate`: the record has the index's number of fields
/// and fixed-size fields have their size.
pub fn btr_index_rec_validate(
    p: &[u8],
    rec: usize,
    index: &IndexDef,
) -> Result<(), String> {
    if index.type_ & DICT_UNIVERSAL != 0 {
        return Ok(());
    }
    if page_is_comp(p) != index.comp {
        return Err("compact flag mismatch".into());
    }
    let n = index.n_fields();
    if !index.comp && rec_get_n_fields_old(p, rec) != n {
        return Err(format!(
            "record {rec} has {} fields, should have {n}",
            rec_get_n_fields_old(p, rec)
        ));
    }
    let offsets = page_rec_get_offsets(p, rec, index, usize::MAX)
        .map_err(|e| format!("{e:?}"))?;
    for i in 0..n {
        let f = index.field(i);
        let fixed_size = dtype_get_fixed_size_low(
            f.mtype,
            f.prtype,
            f.col_len as usize,
            f.mbminlen as usize,
            f.mbmaxlen as usize,
            index.comp,
        );
        let len = if offsets.nth_sql_null(i) {
            UNIV_SQL_NULL
        } else {
            offsets.nth_size(i)
        };
        if (f.prefix_len == 0
            && len != UNIV_SQL_NULL
            && fixed_size != 0
            && len != fixed_size)
            || (f.prefix_len > 0
                && len != UNIV_SQL_NULL
                && len > f.prefix_len as usize)
        {
            return Err(format!(
                "record {rec} field {i} len is {len}, should be {fixed_size}"
            ));
        }
    }
    Ok(())
}

/// `btr_validate_index`: checks the whole tree level by level, as
/// `btr_validate_level` does: every page passes `page_validate` (and on
/// the leaf level `btr_index_rec_validate`), has the right level and
/// index id, the sibling links agree, records are ordered across
/// siblings, the leftmost node pointer of each non-leaf level carries
/// the minimum-record flag, and each page's father node pointer points
/// to it and (above the leaves) equals the node pointer built from the
/// page's first record. Additionally checks that every level is a
/// complete list reachable both through the node pointers and through
/// the sibling links. Starts and commits its own mini-transactions, but keeps
/// the index latch until the end. Otherwise a merge could free a page that is
/// among the node pointers read before. (1.0.6 lets go of the latch after each
/// page, but it doesn't compare the lists.)
pub async fn btr_validate_index<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<(), String> {
    let e = |e: DbErr| format!("{e:?}");
    io.lock_index(index, true).await.map_err(|e| format!("{e:?}"))?;
    let _check = note(Latch::Check(index.root_page_id()));
    let savepoint = io.savepoint();
    let root = btr_root_block_get(io, index).await.map_err(e)?;
    let (n, root_prev, root_next) = {
        let p = frame(io, root).map_err(e)?;
        (page_get_level(p), btr_page_get_prev(p), btr_page_get_next(p))
    };
    if root_prev != FILL_NULL || root_next != FILL_NULL {
        io.commit().await.map_err(|e| format!("{e:?}"))?;
        return Err("root has siblings".into());
    }
    // The pages of each level through the node pointers.
    let mut expected: Vec<PageNo> = vec![index.page];
    let mut result = Ok(());
    for level in (0..=n).rev() {
        let r =
            btr_validate_level(io, index, level, &expected, savepoint).await;
        match r {
            Ok(children) => expected = children,
            Err(msg) => {
                result = Err(format!("level {level}: {msg}"));
                break;
            }
        }
    }
    io.commit().await.map_err(|e| format!("{e:?}"))?;
    result
}

/// Validates one level; `expected` are its pages in order as found
/// through the node pointers of the level above. The latches held at
/// `savepoint`, that of the index, are kept. Returns the child pages of
/// this level's node pointers.
async fn btr_validate_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    expected: &[PageNo],
    savepoint: usize,
) -> Result<Vec<PageNo>, String> {
    let e = |e: DbErr| format!("{e:?}");
    let mut children = Vec::new();
    let mut walked = Vec::new();
    let mut page_no = *expected.first().ok_or("no pages")?;
    let mut prev_no = FILL_NULL;
    // The high key of the page before, or nothing for the first page.
    let mut limit = vec![];
    // Whether a split of the page before wasn't finished, so that this page
    // has no node pointer.
    let mut no_pointer = false;
    loop {
        if !no_pointer {
            walked.push(page_no);
        }
        if walked.len() > expected.len() {
            return Err(format!(
                "level list longer than the node pointers: {walked:?} vs {expected:?}"
            ));
        }
        let checked = waiting(io, |io| {
            match btr_validate_page(
                io, index, level, page_no, prev_no, &limit, no_pointer,
            ) {
                Err(Fault::Stop(stop)) => Err(stop),
                Err(Fault::Found(msg)) => Ok(Err(msg)),
                Ok(page) => Ok(Ok(page)),
            }
        });
        let CheckedPage { next_no, unfinished, high_key, pointers } =
            checked.await.map_err(e)??;
        limit = high_key;
        children.extend(pointers);
        no_pointer = unfinished;
        io.commit_to_savepoint(savepoint).await.map_err(e)?;
        if next_no == FILL_NULL {
            break;
        }
        // As in `BtrPcur::move_to_next_page`.
        tokio::task::coop::consume_budget().await;
        prev_no = page_no;
        page_no = next_no;
    }
    if walked != expected {
        return Err(format!(
            "level list {walked:?} differs from the node pointers {expected:?}"
        ));
    }
    Ok(children)
}

/// Why the check of a page has ended.
enum Fault {
    /// It has to wait, or can't read.
    Stop(Stop),
    /// It has found something wrong.
    Found(String),
}

impl From<Stop> for Fault {
    fn from(stop: Stop) -> Self {
        Fault::Stop(stop)
    }
}

impl From<String> for Fault {
    fn from(msg: String) -> Self {
        Fault::Found(msg)
    }
}

/// What the check of a page has to know about the one to its left, and of a
/// level about its pages.
struct CheckedPage {
    next_no: PageNo,
    /// The page to the right has no node pointer yet.
    unfinished: bool,
    /// Empty if there is none.
    high_key: Vec<u8>,
    /// The child pages, above the leaves.
    pointers: Vec<PageNo>,
}

/// Checks page `page_no` in one step. `limit` is the high key of page
/// `prev_no` to its left.
fn btr_validate_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    page_no: PageNo,
    prev_no: PageNo,
    limit: &[u8],
    no_pointer: bool,
) -> Result<CheckedPage, Fault> {
    let e = |e: DbErr| format!("{e:?}");
    let space = index.space;
    let page = PageId { space_id: space, page_no };
    io.try_latch(page, PageLatch::X)?;
    let (mut high_key, mut pointers) = (vec![], vec![]);
    let (p, zip) = {
        let (p, z) = io.page_zip(page).map_err(e)?;
        (p.to_vec(), z.cloned())
    };
    page_validate(&p, index).map_err(|m| format!("page {page_no}: {m}"))?;
    if let Some(z) = &zip
        && !page_zip_validate(z, &p)
    {
        return Err(format!("page {page_no}: page_zip_validate").into());
    }
    if page_get_level(&p) != level {
        return Err(format!(
            "page {page_no} has level {}, expected {level}",
            page_get_level(&p)
        )
        .into());
    }
    if page_get_index_id(&p) != index.id {
        return Err(format!(
            "page {page_no} has index id {}",
            page_get_index_id(&p)
        )
        .into());
    }
    if page_is_truncated(&p) && page_is_salvaged(&p) {
        return Err(format!("page {page_no} is damaged").into());
    }
    if page_has_prefixes(&p) != index.has_prefix_pages() {
        return Err(format!("page {page_no} has the wrong format").into());
    }
    if page_is_truncated(&p) != index.has_truncated_pages() {
        return Err(format!("page {page_no} has the wrong tail").into());
    }
    if page_is_truncated(&p) {
        let low = page_get_low_key(&p);
        let right = match low.cut {
            true => prev_no != FILL_NULL && limit.starts_with(&low.bytes),
            false => low.bytes == *limit,
        };
        if !right {
            return Err(format!(
                "page {page_no}: the low key isn't the high key of page {prev_no}"
            ).into());
        }
        high_key = page_get_high_key(&p).map_or(vec![], |k| k.bytes.to_vec());
    }
    // A split in steps leaves the link inexact (btr0blink.rs).
    let prev_is_right = |p: &[u8], prev_no| {
        let prev = btr_page_get_prev(p);
        prev == prev_no
            || page_has_prefixes(p)
                && prev != FILL_NULL
                && prev_no != FILL_NULL
    };
    if !prev_is_right(&p, prev_no) {
        return Err(format!(
            "page {page_no} prev {} != {prev_no}",
            btr_page_get_prev(&p)
        )
        .into());
    }
    let recs = page_get_user_recs(&p).map_err(e)?;
    // A tree in the prefix format may have empty leaves.
    let may_be_empty = page_no == index.page || page_has_prefixes(&p);
    if recs.is_empty() && !(level == 0 && may_be_empty) {
        return Err(format!("page {page_no} is empty").into());
    }
    for &r in &recs {
        if level == 0 {
            btr_index_rec_validate(&p, r, index)
                .map_err(|m| format!("page {page_no}: {m}"))?;
        } else {
            if rec_get_status(&p, r) != REC_STATUS_NODE_PTR && index.comp {
                return Err(format!(
                    "page {page_no}: rec {r} is not a node pointer"
                )
                .into());
            }
            let offsets =
                page_rec_get_offsets(&p, r, index, usize::MAX).map_err(e)?;
            pointers.push(
                btr_node_ptr_get_child_page_no(&p, r, &offsets).map_err(e)?,
            );
        }
    }
    if level > 0 && prev_no == FILL_NULL {
        let first = recs[0];
        if rec_get_info_bits(&p, first, index.comp) & REC_INFO_MIN_REC_FLAG
            == 0
        {
            return Err(format!(
                "page {page_no}: leftmost node pointer lacks the min rec flag"
            )
            .into());
        }
    }
    for &r in recs.iter().skip(1) {
        if level > 0
            && rec_get_info_bits(&p, r, index.comp) & REC_INFO_MIN_REC_FLAG
                != 0
        {
            return Err(
                format!("page {page_no}: min rec flag on rec {r}").into()
            );
        }
    }
    let next_no = btr_page_get_next(&p);
    let unfinished = page_has_prefixes(&p) && page_is_unfinished(&p);
    if page_has_prefixes(&p) {
        if page_get_high_key(&p).is_none() != (next_no == FILL_NULL) {
            return Err(format!(
                "page {page_no}: only the last page has no high key"
            )
            .into());
        }
        if unfinished && next_no == FILL_NULL {
            return Err(format!(
                "page {page_no}: the last page has an unfinished split"
            )
            .into());
        }
    }
    if next_no != FILL_NULL {
        let np = PageId { space_id: space, page_no: next_no };
        io.try_latch(np, PageLatch::X)?;
        let nf = frame(io, np).map_err(e)?.to_vec();
        if !prev_is_right(&nf, page_no) {
            return Err(format!(
                "broken FIL_PAGE_NEXT or FIL_PAGE_PREV links {page_no} -> {next_no}"
            ).into());
        }
        if page_is_comp(&nf) != page_is_comp(&p) {
            return Err("'compact' flag mismatch on adjacent pages"
                .to_string()
                .into());
        }
        let rec =
            page_rec_get_prev(&p, page_get_supremum_rec(&p)).map_err(e)?;
        let right_rec =
            page_rec_get_next(&nf, page_get_infimum_rec(&nf)).map_err(e)?;
        if page_rec_is_user_rec(rec) && page_rec_is_user_rec(right_rec) {
            let o1 =
                page_rec_get_offsets(&p, rec, index, usize::MAX).map_err(e)?;
            let o2 = page_rec_get_offsets(&nf, right_rec, index, usize::MAX)
                .map_err(e)?;
            let (mut b1, mut b2) = (Vec::new(), Vec::new());
            let r1 = page_rec_whole(&p, rec, &o1, &mut b1).map_err(e)?;
            let r2 =
                page_rec_whole(&nf, right_rec, &o2, &mut b2).map_err(e)?;
            if cmp_whole_recs(&r1, &r2, index) >= 0 {
                return Err(format!(
                    "records in wrong order on adjacent pages {page_no} and {next_no}: {} / {}",
                    rec_print(r1.b, r1.rec, &r1.offsets),
                    rec_print(r2.b, r2.rec, &r2.offsets)
                ).into());
            }
        }
    }
    if page_no != index.page && !no_pointer {
        check_father(io, index, page, &p, &recs, prev_no, next_no)?;
    }
    Ok(CheckedPage { next_no, unfinished, high_key, pointers })
}

fn check_father<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    p: &[u8],
    recs: &[usize],
    prev_no: PageNo,
    next_no: PageNo,
) -> Result<(), Fault> {
    let e = |e: DbErr| format!("{e:?}");
    let (node_cur, offsets) = btr_page_get_father_block(io, index, page)?;
    if let Some(&last) = recs.last() {
        let mut last_cur = BtrCur::new(page, last);
        btr_page_get_father_node_ptr(io, index, &mut last_cur)?;
        if last_cur.page != node_cur.page || last_cur.rec != node_cur.rec {
            return Err(format!(
                "page {}: node pointer to the page is wrong",
                page.page_no
            )
            .into());
        }
    }
    let fp = frame(io, node_cur.page).map_err(e)?.to_vec();
    let low = page_get_low_key(p);
    if !low.bytes.is_empty() && !low.cut {
        let level = page_get_level(&fp);
        let (key, _) =
            page_rec_build_high_key(index, &fp, node_cur.rec, level)
                .map_err(e)?;
        if low.bytes != key {
            return Err(format!(
                "page {}: the low key isn't that of its node pointer",
                page.page_no
            )
            .into());
        }
    }
    if !page_is_leaf(p) {
        let first = recs[0];
        let tuple = page_build_node_ptr(index, p, first, 0, page_get_level(p))
            .map_err(e)?;
        if page_rec_cmp(&tuple, &fp, node_cur.rec, &offsets) != 0 {
            return Err(format!(
                "page {}: node ptrs differ on levels > 0",
                page.page_no
            )
            .into());
        }
    }
    if prev_no == FILL_NULL
        && (node_cur.rec
            != page_rec_get_next(&fp, page_get_infimum_rec(&fp)).map_err(e)?
            || btr_page_get_prev(&fp) != FILL_NULL)
    {
        return Err(format!(
            "page {}: leftmost page not under the leftmost node pointer",
            page.page_no
        )
        .into());
    }
    if page_has_prefixes(p) && page_is_unfinished(p) {
        // The page to the right has no node pointer.
        return Ok(());
    }
    if next_no == FILL_NULL {
        if node_cur.rec
            != page_rec_get_prev(&fp, page_get_supremum_rec(&fp)).map_err(e)?
            || btr_page_get_next(&fp) != FILL_NULL
        {
            return Err(format!(
                "page {}: rightmost page not under the rightmost node pointer",
                page.page_no
            )
            .into());
        }
    } else {
        let right_node_ptr =
            page_rec_get_next(&fp, node_cur.rec).map_err(e)?;
        let np = PageId { space_id: page.space_id, page_no: next_no };
        let (right_cur, _) = btr_page_get_father_block(io, index, np)?;
        if let Some(high_key) =
            page_has_prefixes(p).then(|| page_get_high_key(p)).flatten()
        {
            let rfp = frame(io, right_cur.page).map_err(e)?;
            let level = page_get_level(rfp);
            let (bytes, header) =
                page_rec_build_high_key(index, rfp, right_cur.rec, level)
                    .map_err(e)?;
            if high_key != (HighKey { bytes: &bytes, header }) {
                return Err(format!(
                    "page {}: the high key isn't that of the node pointer to the right page",
                    page.page_no
                ).into());
            }
        }
        if !page_rec_is_supremum(right_node_ptr) {
            if right_cur.page != node_cur.page
                || right_cur.rec != right_node_ptr
            {
                return Err(format!(
                    "page {}: node pointer to the right page is wrong",
                    page.page_no
                )
                .into());
            }
        } else {
            let rfp = frame(io, right_cur.page).map_err(e)?.to_vec();
            if right_cur.rec
                != page_rec_get_next(&rfp, page_get_infimum_rec(&rfp))
                    .map_err(e)?
            {
                return Err(format!(
                    "page {}: node pointer 2 to the right page is wrong",
                    page.page_no
                )
                .into());
            }
            if right_cur.page.page_no != btr_page_get_next(&fp) {
                return Err(format!(
                    "page {}: node pointer 3 to the right page is wrong",
                    page.page_no
                )
                .into());
            }
        }
    }
    Ok(())
}

/// `btr_print_index`: the tree as text, level by level.
pub async fn btr_print_index<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<String, DbErr> {
    let mut out = String::new();
    io.lock_index(index, false).await?;
    let mut level_first = index.page;
    loop {
        let mut page_no = level_first;
        let mut first_child = None;
        let mut level = 0;
        while page_no != FILL_NULL {
            let page = PageId { space_id: index.space, page_no };
            io.latch_page(page, PageLatch::S).await?;
            let p = frame(io, page)?.to_vec();
            level = page_get_level(&p);
            let recs = page_get_user_recs(&p)?;
            let _ = writeln!(
                out,
                "level {level} page {page_no}: {} recs",
                recs.len()
            );
            for r in recs {
                let offsets = page_rec_get_offsets(&p, r, index, usize::MAX)?;
                let mut buf = Vec::new();
                let whole = page_rec_whole(&p, r, &offsets, &mut buf)?;
                let text = rec_print(whole.b, whole.rec, &whole.offsets);
                let _ = writeln!(out, "  {text}");
                if level > 0 && first_child.is_none() {
                    first_child =
                        Some(btr_node_ptr_get_child_page_no(&p, r, &offsets)?);
                }
            }
            page_no = btr_page_get_next(&p);
        }
        match (level, first_child) {
            (0, _) | (_, None) => break,
            (_, Some(c)) => level_first = c,
        }
    }
    io.commit().await?;
    Ok(out)
}
