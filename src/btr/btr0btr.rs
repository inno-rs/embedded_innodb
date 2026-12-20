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

use std::fmt::Write as _;

use crate::{
    btr::{
        btr0blob::RbCtx,
        btr0cur::{
            BtrCur, btr_cur_compress_if_useful, btr_cur_pessimistic_delete,
            btr_cur_pessimistic_insert, btr_cur_search_to_nth_level,
        },
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    data::data0types::{
        DATA_NOT_NULL, DATA_SYS_CHILD, DFieldBuilder, DTuple, DType,
    },
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_DATA_END, FIL_PAGE_NEXT, FIL_PAGE_PREV,
        FILL_NULL,
    },
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_alloc_free_page_general, fseg_create,
            fseg_free_page, fseg_free_step, fseg_free_step_not_header,
            fseg_n_reserved_pages,
        },
        fsp0types::{Direction, FSEG_HDR_OFFSET, FSEG_HDR_SPACE},
    },
    fut::fut0lst::{FilAddr, flst_add_first, flst_get_first, flst_remove},
    ibuf::ibuf0bitmap::{
        ibuf_reset_free_bits, ibuf_update_free_bits_for_two_pages_low,
        ibuf_update_free_bits_if_full,
    },
    innodb::innodb0types::{
        DbErr, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE, UNIV_SQL_NULL,
    },
    lock::lock0types::PageRef,
    log::{log0apply::mlog_index_desc, log0recv::MlogBody},
    mtr::{mtr0mtr::MtrPage, mtr0types::MlogType},
    page::{
        page0cur::{
            PAGE_CUR_LE, page_cur_search, page_cur_tuple_insert_logged,
        },
        page0page::*,
        page0types::{PageRedo, PageWrite},
    },
    rem::{
        rem0cmp::{cmp_dtuple_rec, cmp_rec_rec},
        rem0rec::{
            REC_INFO_MIN_REC_FLAG, REC_STATUS_NODE_PTR, RecOffsets,
            rec_convert_dtuple_to_owned, rec_copy_prefix_to_dtuple,
            rec_get_info_bits, rec_get_n_fields_old, rec_get_nth_field,
            rec_get_offsets, rec_get_status, rec_print, rec_set_info_bits,
        },
        rem0types::{
            DICT_CLUSTERED, DICT_IBUF, DICT_UNIVERSAL, IndexDef,
            dtype_get_fixed_size_low,
        },
    },
};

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

/// The frame of `page`, which the mini-transaction must have latched or
/// buffer-fixed.
pub(crate) async fn frame<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<&[u8], DbErr> {
    debug_assert!(
        io.page_latch(page).is_some(),
        "{page} accessed without a latch"
    );
    io.page(page.space_id, page.page_no).await
}

/// Logged write access to `page`; the mini-transaction must hold an
/// X-latch on it.
pub(crate) async fn frame_mut<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<MtrPage<'_>, DbErr> {
    debug_assert_eq!(
        io.page_latch(page),
        Some(PageLatch::X),
        "{page} modified without an X-latch"
    );
    io.page_mut(page.space_id, page.page_no).await
}

/// `btr_block_get`: latches `page` and returns nothing; use [`frame`].
pub async fn btr_block_get<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    latch: PageLatch,
) -> Result<(), DbErr> {
    io.latch_page(page, latch).await
}

/// The lock system's view of a page.
pub(crate) async fn page_ref<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<PageRef, DbErr> {
    Ok(PageRef::new(
        page,
        page_dir_get_n_heap(io.page(page.space_id, page.page_no).await?),
    ))
}

/// `btr_page_get_prev`.
pub fn btr_page_get_prev(p: &[u8]) -> PageNo {
    u32::from_be_bytes(
        p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].try_into().expect("4 bytes"),
    )
}

/// `btr_page_get_next`.
pub fn btr_page_get_next(p: &[u8]) -> PageNo {
    u32::from_be_bytes(
        p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].try_into().expect("4 bytes"),
    )
}

/// `btr_page_set_prev` (`MLOG_4BYTES`).
pub fn btr_page_set_prev(p: &mut impl PageWrite, prev: PageNo) {
    p.write_u32(FIL_PAGE_PREV, prev);
}

/// `btr_page_set_next` (`MLOG_4BYTES`).
pub fn btr_page_set_next(p: &mut impl PageWrite, next: PageNo) {
    p.write_u32(FIL_PAGE_NEXT, next);
}

fn seg_leaf(root: PageNo) -> FsegHeaderRef {
    FsegHeaderRef { page_no: root, off: PAGE_HEADER + PAGE_BTR_SEG_LEAF }
}

fn seg_top(root: PageNo) -> FsegHeaderRef {
    FsegHeaderRef { page_no: root, off: PAGE_HEADER + PAGE_BTR_SEG_TOP }
}

/// `btr_root_fseg_validate`.
fn btr_root_fseg_validate(
    p: &[u8],
    off: usize,
    space: SpaceId,
) -> Result<(), DbErr> {
    let h = FIL_PAGE_DATA + off;
    let hdr_space = u32::from_be_bytes(
        p[h + FSEG_HDR_SPACE..h + FSEG_HDR_SPACE + 4].try_into().expect("4"),
    );
    let hdr_off = u16::from_be_bytes(
        p[h + FSEG_HDR_OFFSET..h + FSEG_HDR_OFFSET + 2].try_into().expect("2"),
    ) as usize;
    if hdr_space != space
        || !(FIL_PAGE_DATA..=UNIV_PAGE_SIZE - FIL_PAGE_DATA_END)
            .contains(&hdr_off)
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
    let p = frame(io, root).await?;
    if page_is_comp(p) != index.comp {
        return Err(DbErr::Corruption);
    }
    if !index.is_ibuf() {
        btr_root_fseg_validate(p, PAGE_BTR_SEG_LEAF, index.space)?;
        btr_root_fseg_validate(p, PAGE_BTR_SEG_TOP, index.space)?;
    }
    Ok(root)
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
    let bytes: [u8; 4] = f.try_into().map_err(|_| DbErr::Corruption)?;
    let page_no = node_ptr_decode_page_no(bytes);
    if page_no == 0 {
        // A node pointer never points to page 0 (the FSP header page).
        return Err(DbErr::Corruption);
    }
    Ok(page_no)
}

/// `btr_node_ptr_set_child_page_no` (`MLOG_4BYTES`).
pub fn btr_node_ptr_set_child_page_no(
    b: &mut impl PageWrite,
    rec: usize,
    offsets: &RecOffsets,
    page_no: PageNo,
) {
    let (start, len) = offsets.nth(offsets.n_fields() - 1);
    debug_assert_eq!(len, Some(4));
    b.write_bytes(rec + start, &node_ptr_encode_page_no(page_no));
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
    Ok(tuple)
}

/// `btr_page_get_father_node_ptr`: positions `cursor` (on a user record
/// of a page) on the node pointer to its page, X-latching the father
/// page. The tree must be X-latched.
pub async fn btr_page_get_father_node_ptr<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    cursor: &mut BtrCur,
) -> Result<RecOffsets, DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let page_no = cursor.page.page_no;
    let (tuple, level) = {
        let p = frame(io, cursor.page).await?;
        let level = page_get_level(p);
        if !page_rec_is_user_rec(cursor.rec) {
            return Err(DbErr::Corruption);
        }
        (dict_index_build_node_ptr(index, p, cursor.rec, 0, level)?, level)
    };
    btr_cur_search_to_nth_level(
        io,
        index,
        level + 1,
        &tuple,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        cursor,
    )
    .await?;
    let p = frame(io, cursor.page).await?;
    let node_ptr = cursor.rec;
    if !page_rec_is_user_rec(node_ptr) {
        return Err(DbErr::Corruption);
    }
    let offsets = rec_get_offsets(p, node_ptr, index, usize::MAX)?;
    let child = btr_node_ptr_get_child_page_no(p, node_ptr, &offsets)?;
    if child != page_no {
        tracing::error!(
            "corruption of an index tree: index {} father ptr page no {child}, child page no {page_no}",
            index.id
        );
        return Err(DbErr::Corruption);
    }
    Ok(offsets)
}

/// `btr_page_get_father_block`: a cursor on the node pointer to `page`.
pub async fn btr_page_get_father_block<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(BtrCur, RecOffsets), DbErr> {
    let rec = {
        let p = frame(io, page).await?;
        page_rec_get_next(p, page_get_infimum_rec(p))?
    };
    let mut cursor = BtrCur::new(page, rec);
    let offsets = btr_page_get_father_node_ptr(io, index, &mut cursor).await?;
    Ok((cursor, offsets))
}

// ---------------------------------------------------------------------------
// Creating, allocating and freeing.

/// `btr_page_create`: formats `page` as an empty index page of `index`
/// at `level` (not used for the root or for reorganization).
pub async fn btr_page_create<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    level: usize,
) -> Result<(), DbErr> {
    frame_mut(io, page).await?.redo(|p, r| {
        page_create_logged(p, index.comp, r)?;
        page_set_level_logged(p, level, r);
        page_set_index_id_logged(p, index.id, r);
        Ok::<_, DbErr>(())
    })?;
    io.modify_clock_inc(page);
    Ok(())
}

/// `btr_page_alloc`: allocates a page for `level` from the tree's leaf
/// or non-leaf segment and X-latches it. The caller has reserved free
/// extents. Returns `None` if the space is full.
pub async fn btr_page_alloc<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    hint: PageNo,
    direction: Direction,
    level: usize,
) -> Result<Option<PageId>, DbErr> {
    if index.is_ibuf() {
        return btr_page_alloc_for_ibuf(io, index).await.map(Some);
    }
    btr_root_block_get(io, index).await?;
    let seg =
        if level == 0 { seg_leaf(index.page) } else { seg_top(index.page) };
    let page_no = fseg_alloc_free_page_general(
        io,
        index.space,
        seg,
        hint,
        direction,
        true,
    )
    .await?;
    if page_no == FILL_NULL {
        return Ok(None);
    }
    let page = PageId { space_id: index.space, page_no };
    io.latch_page(page, PageLatch::X).await?;
    Ok(Some(page))
}

/// The free list of the insert buffer tree, on its root.
fn ibuf_free_list(index: &IndexDef) -> FilAddr {
    FilAddr::new(index.page, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST)
}

/// `btr_page_alloc_for_ibuf`: takes the first page of the insert buffer
/// free list (which the insert buffer keeps long enough) and X-latches
/// it.
async fn btr_page_alloc_for_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<PageId, DbErr> {
    btr_root_block_get(io, index).await?;
    let base = ibuf_free_list(index);
    let node = flst_get_first(io, index.space, base).await?;
    if node.is_null() {
        return Err(DbErr::Corruption);
    }
    let page = PageId { space_id: index.space, page_no: node.page_no };
    io.latch_page(page, PageLatch::X).await?;
    flst_remove(
        io,
        index.space,
        base,
        FilAddr::new(node.page_no, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST_NODE),
    )
    .await?;
    Ok(page)
}

/// `btr_page_free_for_ibuf`: puts `page` (X-latched) first in the insert
/// buffer free list.
async fn btr_page_free_for_ibuf<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), DbErr> {
    btr_root_block_get(io, index).await?;
    flst_add_first(
        io,
        index.space,
        ibuf_free_list(index),
        FilAddr::new(page.page_no, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST_NODE),
    )
    .await
}

/// `btr_page_free_low`: returns `page` (X-latched) at `level` to its
/// segment.
pub async fn btr_page_free_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    level: usize,
) -> Result<(), DbErr> {
    io.modify_clock_inc(page);
    if index.is_ibuf() {
        return btr_page_free_for_ibuf(io, index, page).await;
    }
    btr_root_block_get(io, index).await?;
    let seg =
        if level == 0 { seg_leaf(index.page) } else { seg_top(index.page) };
    fseg_free_page(io, index.space, seg, page.page_no).await
}

/// `btr_page_free`.
pub async fn btr_page_free<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), DbErr> {
    let level = page_get_level(frame(io, page).await?);
    btr_page_free_low(io, index, page, level).await
}

/// `btr_create`: creates the two file segments of a new tree in `space`
/// and its empty root page. Returns the root page number, or `None` if
/// the space is full. Insert buffer trees are created by
/// `fsp0sys::ibuf_tree_create`.
pub async fn btr_create<IO: BtrIo + ?Sized>(
    io: &mut IO,
    type_: u32,
    space: SpaceId,
    index_id: u64,
    comp: bool,
) -> Result<Option<PageNo>, DbErr> {
    if type_ & DICT_IBUF != 0 {
        return Err(DbErr::Error);
    }
    let Some(page_no) =
        fseg_create(io, space, 0, PAGE_HEADER + PAGE_BTR_SEG_TOP).await?
    else {
        return Ok(None);
    };
    if fseg_create(io, space, page_no, PAGE_HEADER + PAGE_BTR_SEG_LEAF)
        .await?
        .is_none()
    {
        // 1.0.6 returns FIL_NULL here and leaves the top segment.
        return Ok(None);
    }
    let page = PageId { space_id: space, page_no };
    io.latch_page(page, PageLatch::X).await?;
    {
        let mut p = frame_mut(io, page).await?;
        p.redo(|p, r| {
            page_create_logged(p, comp, r)?;
            page_set_level_logged(p, 0, r);
            page_set_index_id_logged(p, index_id, r);
            Ok::<_, DbErr>(())
        })?;
        btr_page_set_next(&mut p, FILL_NULL);
        btr_page_set_prev(&mut p, FILL_NULL);
    }
    io.modify_clock_inc(page);
    if type_ & DICT_CLUSTERED == 0 {
        // Reset in a separate mini-transaction, so that several trees
        // can be created in one: a bitmap latch would prevent it because
        // of the latching order.
        ibuf_reset_free_bits(io, page).await?;
    }
    Ok(Some(page_no))
}

/// `btr_free_but_not_root`: frees all pages of a tree but the root, one
/// step per mini-transaction.
pub async fn btr_free_but_not_root<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), DbErr> {
    let root_id = PageId { space_id: space, page_no: root };
    loop {
        io.latch_page(root_id, PageLatch::X).await?;
        let p = frame(io, root_id).await?;
        btr_root_fseg_validate(p, PAGE_BTR_SEG_LEAF, space)?;
        btr_root_fseg_validate(p, PAGE_BTR_SEG_TOP, space)?;
        let finished = fseg_free_step(io, space, seg_leaf(root)).await?;
        io.commit().await?;
        if finished {
            break;
        }
    }
    loop {
        io.latch_page(root_id, PageLatch::X).await?;
        btr_root_fseg_validate(
            frame(io, root_id).await?,
            PAGE_BTR_SEG_TOP,
            space,
        )?;
        let finished =
            fseg_free_step_not_header(io, space, seg_top(root)).await?;
        io.commit().await?;
        if finished {
            break;
        }
    }
    Ok(())
}

/// `btr_free_root`: frees the root page (after
/// [`btr_free_but_not_root`]).
pub async fn btr_free_root<IO: BtrIo + ?Sized>(
    io: &mut IO,
    space: SpaceId,
    root: PageNo,
) -> Result<(), DbErr> {
    let root_id = PageId { space_id: space, page_no: root };
    io.latch_page(root_id, PageLatch::X).await?;
    btr_root_fseg_validate(
        frame(io, root_id).await?,
        PAGE_BTR_SEG_TOP,
        space,
    )?;
    io.modify_clock_inc(root_id);
    while !fseg_free_step(io, space, seg_top(root)).await? {}
    Ok(())
}

/// `btr_get_size(BTR_N_LEAF_PAGES).await` / `btr_get_size(BTR_TOTAL_SIZE).await`:
/// pages used by the leaf segment / reserved by both segments.
pub async fn btr_get_size<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    leaf_pages: bool,
) -> Result<usize, DbErr> {
    io.lock_index(index.root_page_id(), false).await?;
    btr_root_block_get(io, index).await?;
    let n = if leaf_pages {
        fseg_n_reserved_pages(io, index.space, seg_leaf(index.page)).await?.1
            as usize
    } else {
        (fseg_n_reserved_pages(io, index.space, seg_top(index.page)).await?.0
            + fseg_n_reserved_pages(io, index.space, seg_leaf(index.page))
                .await?
                .0) as usize
    };
    io.commit().await?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// Reorganization.

/// `btr_page_reorganize_low`: rebuilds `page` with its records laid out
/// consecutively, freeing the garbage. Moves the record locks unless in
/// `recovery`.
pub async fn btr_page_reorganize_low<IO: BtrIo + ?Sized>(
    io: &mut IO,
    recovery: bool,
    page: PageId,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    let temp = frame(io, page).await?.to_vec();
    let data_size1 = page_get_data_size(&temp);
    let max_ins_size1 = page_get_max_insert_size_after_reorganize(&temp, 1);
    // One MLOG_(COMP_)PAGE_REORGANIZE; the rebuild itself runs with
    // MTR_LOG_NONE in 1.0.6 (recovery redoes it with the same code).
    let (data_size2, max_ins_size2, new_heap_nos) =
        frame_mut(io, page).await?.redo(|p, r| {
            r.log(
                if index.comp {
                    MlogType::MLogCompPageReorganize
                } else {
                    MlogType::MLogPageReorganize
                },
                MlogBody::PageReorganize { index: mlog_index_desc(index) },
            );
            // 1.0.6 calls page_create, which leaves the level in place.
            page_create(p, index.comp)?;
            page_copy_rec_list_end_no_locks(
                p,
                &temp,
                page_get_infimum_rec(&temp),
                index,
            )?;
            if index.is_sec_or_ibuf() && page_is_leaf(p) {
                page_set_max_trx_id(p, page_get_max_trx_id(&temp));
            }
            Ok::<_, DbErr>((
                page_get_data_size(p),
                page_get_max_insert_size_after_reorganize(p, 1),
                page_heap_nos(p)?,
            ))
        })?;
    io.modify_clock_inc(page);
    if !recovery && let Some(sys) = io.lock_sys() {
        let old = page_heap_nos(&temp)?;
        if old.len() != new_heap_nos.len() {
            return Err(DbErr::Corruption);
        }
        let map: Vec<(usize, usize)> =
            old.into_iter().zip(new_heap_nos).collect();
        sys.move_reorganize_page(page_ref(io, page).await?, &map);
    }
    if data_size1 != data_size2 || max_ins_size1 != max_ins_size2 {
        tracing::error!(
            "page old data size {data_size1} new data size {data_size2}, \
             old max ins size {max_ins_size1} new max ins size {max_ins_size2}"
        );
        return Ok(false);
    }
    Ok(true)
}

/// `btr_page_reorganize`.
pub async fn btr_page_reorganize<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    btr_page_reorganize_low(io, false, page, index).await
}

/// `btr_page_empty`: recreates `page` as an empty page at `level`,
/// keeping the FIL header and the segment headers.
pub async fn btr_page_empty<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    index: &IndexDef,
    level: usize,
) -> Result<(), DbErr> {
    frame_mut(io, page).await?.redo(|p, r| {
        page_create_logged(p, index.comp, r)?;
        page_set_level_logged(p, level, r);
        Ok::<_, DbErr>(())
    })?;
    io.modify_clock_inc(page);
    Ok(())
}

// ---------------------------------------------------------------------------
// Splits.

/// `btr_root_raise_and_insert`: makes the tree one level higher by
/// moving the root's records to a new page, leaving a single node
/// pointer to it in the root, then splits the new page and inserts
/// `tuple`. The cursor must be on the root; it ends on the predecessor
/// of the inserted record.
pub async fn btr_root_raise_and_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<usize, DbErr> {
    let root = cursor.page;
    if root.page_no != index.page {
        return Err(DbErr::Corruption);
    }
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let (level, root_copy) = {
        let p = frame(io, root).await?;
        if !index.is_ibuf() {
            btr_root_fseg_validate(p, PAGE_BTR_SEG_LEAF, index.space)?;
            btr_root_fseg_validate(p, PAGE_BTR_SEG_TOP, index.space)?;
        }
        (page_get_level(p), p.to_vec())
    };
    let new = btr_page_alloc(io, index, 0, Direction::FspNoDir, level)
        .await?
        .ok_or(DbErr::OutOfFileSpace)?;
    btr_page_create(io, new, index, level).await?;
    let moved = {
        let mut np = frame_mut(io, new).await?;
        btr_page_set_next(&mut np, FILL_NULL);
        btr_page_set_prev(&mut np, FILL_NULL);
        np.redo(|p, r| {
            page_copy_rec_list_end_logged(
                p,
                &root_copy,
                page_get_infimum_rec(&root_copy),
                index,
                r,
            )
        })?
        .1
    };
    if let Some(sys) = io.lock_sys() {
        let (nref, rref) =
            (page_ref(io, new).await?, page_ref(io, root).await?);
        sys.move_rec_list_end(nref, rref, &moved);
        sys.update_root_raise(nref, rref);
    }
    let node_ptr = {
        let np = frame(io, new).await?;
        let rec = page_rec_get_next(np, page_get_infimum_rec(np))?;
        let mut t =
            dict_index_build_node_ptr(index, np, rec, new.page_no, level)?;
        t.info_bits |= REC_INFO_MIN_REC_FLAG as usize;
        t
    };
    btr_page_empty(io, root, index, level + 1).await?;
    {
        let mut rp = frame_mut(io, root).await?;
        btr_page_set_next(&mut rp, FILL_NULL);
        btr_page_set_prev(&mut rp, FILL_NULL);
        rp.redo(|p, r| {
            let inf = page_get_infimum_rec(p);
            page_cur_tuple_insert_logged(p, inf, index, &node_ptr, 0, r)
        })?
        .ok_or(DbErr::Corruption)?;
    }
    // Play safe and reset the free bits of the new page.
    if !index.is_clust() {
        ibuf_reset_free_bits(io, new).await?;
    }
    let np = frame(io, new).await?;
    cursor.page = new;
    cursor.rec = page_cur_search(np, index, tuple, PAGE_CUR_LE)?;
    btr_page_split_and_insert(io, cursor, index, tuple, n_ext).await
}

/// `btr_page_get_split_rec_to_left`: if inserts converge to the left at
/// the cursor, the split record: `Some(None)` means the new tuple should
/// be first on the upper half.
pub fn btr_page_get_split_rec_to_left(
    p: &[u8],
    insert_point: usize,
) -> Result<Option<Option<usize>>, DbErr> {
    let next = page_rec_get_next(p, insert_point)?;
    if page_header_get_field(p, PAGE_LAST_INSERT) != next {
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
    if page_header_get_field(p, PAGE_LAST_INSERT) != insert_point {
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

/// `btr_page_get_sure_split_rec`: a split record such that the tuple will
/// certainly fit on its half (`None`: the tuple is first on the upper
/// half).
fn btr_page_get_sure_split_rec(
    p: &[u8],
    ins_rec: usize,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<Option<usize>, DbErr> {
    let insert_size = rec_get_converted_size_for(index, tuple, n_ext)?;
    let free_space = page_get_free_space_of_empty(page_is_comp(p));
    let total_data = page_get_data_size(p) + insert_size;
    let total_n_recs = page_get_n_recs(p) + 1;
    let total_space = total_data + page_dir_calc_reserved_space(total_n_recs);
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
                incl_data += rec_get_offsets(p, r, index, usize::MAX)?.size();
            }
        }
        n += 1;
        if incl_data + page_dir_calc_reserved_space(n) >= total_space / 2 {
            break;
        }
    }
    if incl_data + page_dir_calc_reserved_space(n) <= free_space {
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
fn btr_page_insert_fits(
    p: &[u8],
    cursor_rec: usize,
    split_rec: Option<usize>,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<bool, DbErr> {
    let insert_size = rec_get_converted_size_for(index, tuple, n_ext)?;
    let free_space = page_get_free_space_of_empty(page_is_comp(p));
    let mut total_data = page_get_data_size(p) + insert_size;
    let mut total_n_recs = page_get_n_recs(p) + 1;
    let (mut rec, end_rec) = match split_rec {
        None => (
            page_rec_get_next(p, page_get_infimum_rec(p))?,
            page_rec_get_next(p, cursor_rec)?,
        ),
        Some(s) => {
            let offsets = rec_get_offsets(p, s, index, usize::MAX)?;
            if cmp_dtuple_rec(index.cmp, tuple, p, s, &offsets) >= 0 {
                (page_rec_get_next(p, page_get_infimum_rec(p))?, s)
            } else {
                (s, page_get_supremum_rec(p))
            }
        }
    };
    if total_data + page_dir_calc_reserved_space(total_n_recs) <= free_space {
        return Ok(true);
    }
    while rec != end_rec {
        total_data -= rec_get_offsets(p, rec, index, usize::MAX)?.size();
        total_n_recs -= 1;
        if total_data + page_dir_calc_reserved_space(total_n_recs)
            <= free_space
        {
            return Ok(true);
        }
        rec = page_rec_get_next(p, rec)?;
    }
    Ok(false)
}

/// `btr_insert_on_non_leaf_level`: inserts a node pointer on `level`.
pub async fn btr_insert_on_non_leaf_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    tuple: &mut DTuple,
) -> Result<(), DbErr> {
    debug_assert!(level > 0);
    let mut cursor = BtrCur::for_index(index);
    btr_cur_search_to_nth_level(
        io,
        index,
        level,
        tuple,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        &mut cursor,
    )
    .await?;
    btr_cur_pessimistic_insert(
        io,
        BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG_FLAG,
        &mut cursor,
        index,
        tuple,
        0,
        &mut None,
        &mut None,
    )
    .await?;
    Ok(())
}

/// `btr_attach_half_pages`: links the new half page into the tree: the
/// node pointer to the upper half on the father level, and the sibling
/// links on this level. `first_rec` is the first record of the upper
/// half, in `first_buf`.
async fn btr_attach_half_pages<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    first_buf: &[u8],
    first_rec: usize,
    new: PageId,
    direction: Direction,
) -> Result<(), DbErr> {
    let (lower, upper) = if direction == Direction::FspDown {
        // The new page becomes the lower half: point the father's node
        // pointer to it.
        let (cur, offsets) =
            btr_page_get_father_block(io, index, page).await?;
        let mut fp = frame_mut(io, cur.page).await?;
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
    let level = page_get_level(frame(io, page).await?);
    debug_assert_eq!(level, page_get_level(frame(io, new).await?));
    let mut node_ptr_upper = dict_index_build_node_ptr(
        index,
        first_buf,
        first_rec,
        upper.page_no,
        level,
    )?;
    btr_insert_on_non_leaf_level(io, index, level + 1, &mut node_ptr_upper)
        .await?;

    let (prev, next) = {
        let p = frame(io, page).await?;
        (btr_page_get_prev(p), btr_page_get_next(p))
    };
    let space = page.space_id;
    if prev != FILL_NULL {
        let pp = PageId { space_id: space, page_no: prev };
        io.latch_page(pp, PageLatch::X).await?;
        let mut f = frame_mut(io, pp).await?;
        debug_assert_eq!(btr_page_get_next(f.bytes()), page.page_no);
        btr_page_set_next(&mut f, lower.page_no);
    }
    if next != FILL_NULL {
        let np = PageId { space_id: space, page_no: next };
        io.latch_page(np, PageLatch::X).await?;
        let mut f = frame_mut(io, np).await?;
        debug_assert_eq!(btr_page_get_prev(f.bytes()), page.page_no);
        btr_page_set_prev(&mut f, upper.page_no);
    }
    let mut lp = frame_mut(io, lower).await?;
    btr_page_set_prev(&mut lp, prev);
    btr_page_set_next(&mut lp, upper.page_no);
    let mut up = frame_mut(io, upper).await?;
    btr_page_set_prev(&mut up, lower.page_no);
    btr_page_set_next(&mut up, next);
    Ok(())
}

/// The heap number of the first user record of `page`.
async fn first_user_heap_no<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<usize, DbErr> {
    let p = frame(io, page).await?;
    let r = page_rec_get_next(p, page_get_infimum_rec(p))?;
    Ok(page_rec_get_heap_no(p, r))
}

/// `btr_page_split_and_insert`: splits the cursor page in two and
/// inserts `tuple`. The split point follows the 1.0.6 heuristics:
/// sequential inserts to the right (`PAGE_LAST_INSERT` is the insert
/// point) split at the insert point (`FSP_UP`), inserts converging to the
/// left split before it (`FSP_DOWN`), otherwise the page is split in the
/// middle. If the tuple still does not fit, a split that is sure to make
/// room is made on the half it belongs to. The cursor ends on the
/// predecessor of the inserted record. The tree must be X-latched.
pub async fn btr_page_split_and_insert<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
    tuple: &DTuple,
    n_ext: usize,
) -> Result<usize, DbErr> {
    let n_uniq = index.n_unique_in_tree();
    let mut n_iterations = 0;
    loop {
        debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
        let page = cursor.page;
        debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
        let p = frame(io, page).await?.to_vec();
        if page_get_n_recs(&p) < 1 {
            return Err(DbErr::Corruption);
        }
        let page_no = page.page_no;
        let level = page_get_level(&p);

        // 1. The split record (None: the tuple is first on the upper half).
        let (direction, hint, split_rec) = if n_iterations > 0 {
            (
                Direction::FspUp,
                page_no + 1,
                btr_page_get_sure_split_rec(
                    &p, cursor.rec, index, tuple, n_ext,
                )?,
            )
        } else if let Some(s) =
            btr_page_get_split_rec_to_right(&p, cursor.rec)?
        {
            (Direction::FspUp, page_no + 1, s)
        } else if let Some(s) = btr_page_get_split_rec_to_left(&p, cursor.rec)?
        {
            (Direction::FspDown, page_no.wrapping_sub(1), s)
        } else if page_get_n_recs(&p) == 1 {
            let first = page_rec_get_next(&p, page_get_infimum_rec(&p))?;
            let offsets = rec_get_offsets(&p, first, index, n_uniq)?;
            if cmp_dtuple_rec(index.cmp, tuple, &p, first, &offsets) < 0 {
                (Direction::FspUp, page_no + 1, Some(page_get_middle_rec(&p)?))
            } else {
                (Direction::FspUp, page_no + 1, None)
            }
        } else {
            (Direction::FspUp, page_no + 1, Some(page_get_middle_rec(&p)?))
        };

        // 2. Allocate the new page.
        let new = btr_page_alloc(io, index, hint, direction, level)
            .await?
            .ok_or(DbErr::OutOfFileSpace)?;
        btr_page_create(io, new, index, level).await?;

        // 3. The first record on the upper half, and the first record of
        // the original page that ends up there (move_limit).
        let (first_buf, first_rec, move_limit, insert_left);
        match split_rec {
            Some(s) => {
                first_buf = p.clone();
                first_rec = s;
                move_limit = s;
                let offsets = rec_get_offsets(&p, s, index, n_uniq)?;
                insert_left =
                    cmp_dtuple_rec(index.cmp, tuple, &p, s, &offsets) < 0;
            }
            None => {
                let (buf, rec) =
                    rec_convert_dtuple_to_owned(index, tuple, n_ext)?;
                first_buf = buf;
                first_rec = rec;
                move_limit = page_rec_get_next(&p, cursor.rec)?;
                insert_left = false;
            }
        }

        // 4. The tree structure.
        btr_attach_half_pages(
            io, index, page, &first_buf, first_rec, new, direction,
        )
        .await?;
        let insert_will_fit = btr_page_insert_fits(
            &p, cursor.rec, split_rec, index, tuple, n_ext,
        )?;
        if insert_will_fit && level == 0 {
            io.release_index(index.root_page_id());
        }

        // 5. Move the records.
        let (left, right);
        if direction == Direction::FspDown {
            // page_move_rec_list_start.
            let src = frame(io, page).await?.to_vec();
            let (_, moved) = frame_mut(io, new).await?.redo(|p, r| {
                page_copy_rec_list_start_logged(p, &src, move_limit, index, r)
            })?;
            frame_mut(io, page).await?.redo(|p, r| {
                page_delete_rec_list_start_logged(
                    p, None, move_limit, index, r,
                )
            })?;
            io.modify_clock_inc(page);
            left = new;
            right = page;
            if let Some(sys) = io.lock_sys() {
                let (nref, oref) =
                    (page_ref(io, new).await?, page_ref(io, page).await?);
                sys.move_rec_list_start(nref, oref, &moved);
                let rmin = first_user_heap_no(io, right).await?;
                sys.update_split_left(
                    page_ref(io, right).await?,
                    page_ref(io, left).await?,
                    rmin,
                );
            }
        } else {
            // page_move_rec_list_end.
            let src = frame(io, page).await?.to_vec();
            let (old_size, old_n) = {
                let n = frame(io, new).await?;
                (page_get_data_size(n), page_get_n_recs(n))
            };
            let (_, moved) = frame_mut(io, new).await?.redo(|p, r| {
                page_copy_rec_list_end_logged(p, &src, move_limit, index, r)
            })?;
            let (new_size, new_n) = {
                let n = frame(io, new).await?;
                (page_get_data_size(n), page_get_n_recs(n))
            };
            frame_mut(io, page).await?.redo(|p, r| {
                page_delete_rec_list_end_logged(
                    p,
                    None,
                    move_limit,
                    index,
                    Some((new_n - old_n, new_size - old_size)),
                    r,
                )
            })?;
            io.modify_clock_inc(page);
            left = page;
            right = new;
            if let Some(sys) = io.lock_sys() {
                let (nref, oref) =
                    (page_ref(io, new).await?, page_ref(io, page).await?);
                sys.move_rec_list_end(nref, oref, &moved);
                let rmin = first_user_heap_no(io, right).await?;
                sys.update_split_right(
                    page_ref(io, right).await?,
                    page_ref(io, left).await?,
                    rmin,
                );
            }
        }

        // 6./7. Insert on the half the tuple belongs to.
        let insert_page = if insert_left { left } else { right };
        cursor.page = insert_page;
        cursor.rec = page_cur_search(
            frame(io, insert_page).await?,
            index,
            tuple,
            PAGE_CUR_LE,
        )?;
        let cur = cursor.rec;
        if let Some(rec) = frame_mut(io, insert_page).await?.redo(|p, r| {
            page_cur_tuple_insert_logged(p, cur, index, tuple, n_ext, r)
        })? {
            split_update_free_bits(io, index, level, left, right).await?;
            debug_split_validate(io, left, right, index).await;
            return Ok(rec);
        }
        // 8. Reorganize and retry.
        if btr_page_reorganize(io, insert_page, index).await? {
            cursor.rec = page_cur_search(
                frame(io, insert_page).await?,
                index,
                tuple,
                PAGE_CUR_LE,
            )?;
            let cur = cursor.rec;
            if let Some(rec) =
                frame_mut(io, insert_page).await?.redo(|p, r| {
                    page_cur_tuple_insert_logged(
                        p, cur, index, tuple, n_ext, r,
                    )
                })?
            {
                split_update_free_bits(io, index, level, left, right).await?;
                debug_split_validate(io, left, right, index).await;
                return Ok(rec);
            }
        }
        // Split the half again; play safe and reset the free bits of the
        // new page.
        if !index.is_clust() {
            ibuf_reset_free_bits(io, new).await?;
        }
        n_iterations += 1;
        debug_assert!(n_iterations < 2);
        debug_assert!(!insert_will_fit);
        if n_iterations > 3 {
            return Err(DbErr::Corruption);
        }
    }
}

/// The end of `btr_page_split_and_insert`: the insert fit, so the free
/// bits of both halves of a secondary leaf are set in this
/// mini-transaction.
async fn split_update_free_bits<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    left: PageId,
    right: PageId,
) -> Result<(), DbErr> {
    if !index.is_clust() && level == 0 {
        ibuf_update_free_bits_for_two_pages_low(io, left, right).await?;
    }
    Ok(())
}

async fn debug_split_validate<IO: BtrIo + ?Sized>(
    io: &mut IO,
    left: PageId,
    right: PageId,
    index: &IndexDef,
) {
    if cfg!(debug_assertions) {
        for pg in [left, right] {
            if let Ok(p) = frame(io, pg).await
                && let Err(e) = page_validate(p, index)
            {
                panic!("page {pg} invalid after split: {e}");
            }
        }
    }
}

/// `btr_level_list_remove`: unlinks `page` from its level list.
pub async fn btr_level_list_remove<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<(), DbErr> {
    let (prev, next) = {
        let p = frame(io, page).await?;
        (btr_page_get_prev(p), btr_page_get_next(p))
    };
    if prev != FILL_NULL {
        let pp = PageId { space_id: page.space_id, page_no: prev };
        io.latch_page(pp, PageLatch::X).await?;
        let mut f = frame_mut(io, pp).await?;
        debug_assert_eq!(btr_page_get_next(f.bytes()), page.page_no);
        btr_page_set_next(&mut f, next);
    }
    if next != FILL_NULL {
        let np = PageId { space_id: page.space_id, page_no: next };
        io.latch_page(np, PageLatch::X).await?;
        let mut f = frame_mut(io, np).await?;
        debug_assert_eq!(btr_page_get_prev(f.bytes()), page.page_no);
        btr_page_set_prev(&mut f, prev);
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
pub async fn btr_get_prev_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<Option<(PageId, usize)>, DbErr> {
    let p = frame(io, page).await?;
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
    let pf = frame(io, pp).await?;
    if btr_page_get_next(pf) != page.page_no {
        return Err(DbErr::Corruption);
    }
    Ok(Some((pp, page_rec_get_prev(pf, page_get_supremum_rec(pf))?)))
}

/// `btr_get_next_user_rec`: the user record after `rec` on its leaf
/// level, possibly on the next page (which the caller has latched).
pub async fn btr_get_next_user_rec<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
    rec: usize,
) -> Result<Option<(PageId, usize)>, DbErr> {
    let p = frame(io, page).await?;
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
    let nf = frame(io, np).await?;
    if btr_page_get_prev(nf) != page.page_no {
        return Err(DbErr::Corruption);
    }
    Ok(Some((np, page_rec_get_next(nf, page_get_infimum_rec(nf))?)))
}

// ---------------------------------------------------------------------------
// Merges and discards.

/// `btr_node_ptr_delete`: deletes the node pointer to `page` from its
/// father, compressing the father if useful.
pub async fn btr_node_ptr_delete<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), DbErr> {
    debug_assert_eq!(io.page_latch(page), Some(PageLatch::X));
    let (mut cursor, _) = btr_page_get_father_block(io, index, page).await?;
    let compressed =
        btr_cur_pessimistic_delete(io, true, &mut cursor, index, RbCtx::None)
            .await?;
    if !compressed {
        btr_cur_compress_if_useful(io, &mut cursor, index).await?;
    }
    Ok(())
}

/// The heap numbers of `page` in list order, for `lock_update_discard`.
async fn heap_nos<IO: BtrIo + ?Sized>(
    io: &mut IO,
    page: PageId,
) -> Result<Vec<usize>, DbErr> {
    page_heap_nos(frame(io, page).await?)
}

/// `btr_lift_page_up`: moves the records of `page`, the only page on its
/// level, to its father, making the tree one level lower.
async fn btr_lift_page_up<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
) -> Result<(), DbErr> {
    let (page_level, src) = {
        let p = frame(io, page).await?;
        debug_assert_eq!(btr_page_get_prev(p), FILL_NULL);
        debug_assert_eq!(btr_page_get_next(p), FILL_NULL);
        (page_get_level(p), p.to_vec())
    };
    // Find all ancestors first: once the father is replaced the tree
    // cannot be searched.
    let (father_cur, _) = btr_page_get_father_block(io, index, page).await?;
    let father = father_cur.page;
    let mut ancestors = vec![];
    let mut b = father;
    while b.page_no != index.page {
        let (c, _) = btr_page_get_father_block(io, index, b).await?;
        b = c.page;
        ancestors.push(b);
    }
    btr_page_empty(io, father, index, page_level).await?;
    let moved = frame_mut(io, father)
        .await?
        .redo(|p, r| {
            page_copy_rec_list_end_logged(
                p,
                &src,
                page_get_infimum_rec(&src),
                index,
                r,
            )
        })?
        .1;
    if let Some(sys) = io.lock_sys() {
        let (fref, pref) =
            (page_ref(io, father).await?, page_ref(io, page).await?);
        sys.move_rec_list_end(fref, pref, &moved);
        sys.update_copy_and_discard(fref, pref);
    }
    // Each ancestor goes one level down. (The 1.0.6 loop starts from the
    // lifted page's level, which would give the grandfather the level of
    // the father; we give every ancestor its old level minus one, which
    // is what its own debug assertion expects.)
    for a in ancestors {
        frame_mut(io, a).await?.redo(|p, r| {
            let level = page_get_level(p);
            debug_assert!(level >= page_level + 2);
            page_set_level_logged(p, level - 1, r);
        });
    }
    btr_page_free(io, index, page).await?;
    // Play safe and reset the free bits of the father.
    if !index.is_clust() {
        ibuf_reset_free_bits(io, father).await?;
    }
    debug_assert!(page_validate(frame(io, father).await?, index).is_ok());
    Ok(())
}

/// `btr_compress`: merges the cursor page into its left sibling if it
/// fits, else into its right sibling, or lifts it up if it is the only
/// page on its level. The tree and the page (and on the leaf level its
/// siblings) must be X-latched; the page must not be empty. Returns
/// whether the page was merged (the cursor is then invalid).
pub async fn btr_compress<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &mut BtrCur,
    index: &IndexDef,
) -> Result<bool, DbErr> {
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let page = cursor.page;
    let space = index.space;
    let (left_no, right_no, n_recs, data_size, src) = {
        let p = frame(io, page).await?;
        if page_is_comp(p) != index.comp {
            return Err(DbErr::Corruption);
        }
        (
            btr_page_get_prev(p),
            btr_page_get_next(p),
            page_get_n_recs(p),
            page_get_data_size(p),
            p.to_vec(),
        )
    };
    let (father_cur, father_offsets) =
        btr_page_get_father_block(io, index, page).await?;
    let is_left = left_no != FILL_NULL;
    let merge = if is_left {
        PageId { space_id: space, page_no: left_no }
    } else if right_no != FILL_NULL {
        PageId { space_id: space, page_no: right_no }
    } else {
        btr_lift_page_up(io, index, page).await?;
        return Ok(true);
    };
    io.latch_page(merge, PageLatch::X).await?;
    {
        let m = frame(io, merge).await?;
        debug_assert_eq!(
            if is_left { btr_page_get_next(m) } else { btr_page_get_prev(m) },
            page.page_no
        );
        if page_get_max_insert_size_after_reorganize(m, n_recs) < data_size {
            // No space for the merge.
            return Ok(false);
        }
    }
    if page_get_max_insert_size(frame(io, merge).await?, n_recs) < data_size {
        if !btr_page_reorganize(io, merge, index).await? {
            return Ok(false);
        }
        if page_get_max_insert_size(frame(io, merge).await?, n_recs)
            < data_size
        {
            return Ok(false);
        }
    }
    if is_left {
        let (orig_pred, moved) =
            frame_mut(io, merge).await?.redo(|p, r| {
                page_copy_rec_list_start_logged(
                    p,
                    &src,
                    page_get_supremum_rec(&src),
                    index,
                    r,
                )
            })?;
        if let Some(sys) = io.lock_sys() {
            let (mref, pref) =
                (page_ref(io, merge).await?, page_ref(io, page).await?);
            sys.move_rec_list_start(mref, pref, &moved);
        }
        btr_level_list_remove(io, page).await?;
        btr_node_ptr_delete(io, index, page).await?;
        if let Some(sys) = io.lock_sys() {
            let m = frame(io, merge).await?;
            let next = page_rec_get_next(m, orig_pred)?;
            let next_heap_no = (!page_rec_is_supremum(next))
                .then(|| page_rec_get_heap_no(m, next));
            let (mref, pref) =
                (page_ref(io, merge).await?, page_ref(io, page).await?);
            sys.update_merge_left(mref, next_heap_no, pref);
        }
    } else {
        let (orig_succ, moved) =
            frame_mut(io, merge).await?.redo(|p, r| {
                page_copy_rec_list_end_logged(
                    p,
                    &src,
                    page_get_infimum_rec(&src),
                    index,
                    r,
                )
            })?;
        if let Some(sys) = io.lock_sys() {
            let (mref, pref) =
                (page_ref(io, merge).await?, page_ref(io, page).await?);
            sys.move_rec_list_end(mref, pref, &moved);
        }
        btr_level_list_remove(io, page).await?;
        // The father's node pointer to the page now points to the merge
        // page; the merge page's own node pointer goes.
        btr_node_ptr_set_child_page_no(
            &mut frame_mut(io, father_cur.page).await?,
            father_cur.rec,
            &father_offsets,
            right_no,
        );
        btr_node_ptr_delete(io, index, merge).await?;
        if let Some(sys) = io.lock_sys() {
            let succ_heap_no =
                page_rec_get_heap_no(frame(io, merge).await?, orig_succ);
            let (mref, pref) =
                (page_ref(io, merge).await?, page_ref(io, page).await?);
            sys.update_merge_right(mref, succ_heap_no, pref);
        }
    }
    // On uncompressed pages the free bits never increase here, so they
    // can be written accurately in a separate mini-transaction (not in
    // this one: btr_compress may recurse, and no B-tree page may be
    // latched after a bitmap page).
    if !index.is_clust() && page_is_leaf(frame(io, merge).await?) {
        ibuf_update_free_bits_if_full(io, merge, UNIV_PAGE_SIZE, None).await?;
    }
    debug_assert!(page_validate(frame(io, merge).await?, index).is_ok());
    btr_page_free(io, index, page).await?;
    Ok(true)
}

/// `btr_discard_only_page_on_level`: discards `page`, the only page on
/// its level, and its ancestors, leaving an empty root (only reached
/// through `btr_discard_page`, since `btr_compress` lifts such pages).
async fn btr_discard_only_page_on_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    mut page: PageId,
) -> Result<(), DbErr> {
    let max_trx_id = page_get_max_trx_id(frame(io, page).await?);
    let mut page_level = 0;
    while page.page_no != index.page {
        {
            let p = frame(io, page).await?;
            if page_get_n_recs(p) != 1
                || page_get_level(p) != page_level
                || btr_page_get_prev(p) != FILL_NULL
                || btr_page_get_next(p) != FILL_NULL
            {
                return Err(DbErr::Corruption);
            }
        }
        let (cur, _) = btr_page_get_father_block(io, index, page).await?;
        let father = cur.page;
        if let Some(sys) = io.lock_sys() {
            let hn = heap_nos(io, page).await?;
            let (fref, pref) =
                (page_ref(io, father).await?, page_ref(io, page).await?);
            sys.update_discard(fref, PAGE_HEAP_NO_SUPREMUM, pref, &hn);
        }
        btr_page_free(io, index, page).await?;
        page = father;
        page_level += 1;
    }
    btr_page_empty(io, page, index, 0).await?;
    if !index.is_clust() {
        // Play safe and reset the free bits of the root.
        ibuf_reset_free_bits(io, page).await?;
        frame_mut(io, page).await?.redo(|p, r| {
            if page_is_leaf(p) {
                page_set_max_trx_id_logged(p, max_trx_id, r);
            }
        });
    }
    Ok(())
}

/// `btr_discard_page`: removes `cursor.page`, whose last record is being
/// deleted, from the tree; not for the root. Its locks go to the left
/// sibling's supremum, or to the right sibling's first record.
pub async fn btr_discard_page<IO: BtrIo + ?Sized>(
    io: &mut IO,
    cursor: &BtrCur,
    index: &IndexDef,
) -> Result<(), DbErr> {
    let page = cursor.page;
    debug_assert_ne!(page.page_no, index.page);
    debug_assert_eq!(io.index_latch(index.root_page_id()), Some(true));
    let (left_no, right_no, leaf) = {
        let p = frame(io, page).await?;
        (btr_page_get_prev(p), btr_page_get_next(p), page_is_leaf(p))
    };
    let merge = if left_no != FILL_NULL {
        PageId { space_id: page.space_id, page_no: left_no }
    } else if right_no != FILL_NULL {
        PageId { space_id: page.space_id, page_no: right_no }
    } else {
        return btr_discard_only_page_on_level(io, index, page).await;
    };
    io.latch_page(merge, PageLatch::X).await?;
    if page_is_comp(frame(io, merge).await?)
        != page_is_comp(frame(io, page).await?)
    {
        return Err(DbErr::Corruption);
    }
    if left_no == FILL_NULL && !leaf {
        // The right sibling's first node pointer becomes the leftmost of
        // the level.
        frame_mut(io, merge).await?.redo(|m, r| {
            let node_ptr = page_rec_get_next(m, page_get_infimum_rec(m))?;
            btr_set_min_rec_mark(m, node_ptr, r);
            Ok::<_, DbErr>(())
        })?;
    }
    btr_node_ptr_delete(io, index, page).await?;
    btr_level_list_remove(io, page).await?;
    if let Some(sys) = io.lock_sys() {
        let heir_heap_no = if left_no != FILL_NULL {
            PAGE_HEAP_NO_SUPREMUM
        } else {
            // `lock_get_min_heap_no`.
            let m = frame(io, merge).await?;
            page_rec_get_heap_no(
                m,
                page_rec_get_next(m, page_get_infimum_rec(m))?,
            )
        };
        let hn = heap_nos(io, page).await?;
        let (mref, pref) =
            (page_ref(io, merge).await?, page_ref(io, page).await?);
        sys.update_discard(mref, heir_heap_no, pref, &hn);
    }
    btr_page_free(io, index, page).await?;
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
    let offsets = rec_get_offsets(p, rec, index, usize::MAX)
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
/// the sibling links. Starts and commits its own mini-transactions.
pub async fn btr_validate_index<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
) -> Result<(), String> {
    let e = |e: DbErr| format!("{e:?}");
    io.lock_index(index.root_page_id(), true)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let root = btr_root_block_get(io, index).await.map_err(e)?;
    let (n, root_prev, root_next) = {
        let p = frame(io, root).await.map_err(e)?;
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
        let r = btr_validate_level(io, index, level, &expected).await;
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
/// through the node pointers of the level above. Returns the child pages
/// of this level's node pointers.
async fn btr_validate_level<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    level: usize,
    expected: &[PageNo],
) -> Result<Vec<PageNo>, String> {
    let e = |e: DbErr| format!("{e:?}");
    let space = index.space;
    let mut children = Vec::new();
    let mut walked = Vec::new();
    let mut page_no = *expected.first().ok_or("no pages")?;
    let mut prev_no = FILL_NULL;
    loop {
        let page = PageId { space_id: space, page_no };
        io.lock_index(index.root_page_id(), true)
            .await
            .map_err(|e| format!("{e:?}"))?;
        io.latch_page(page, PageLatch::X).await.map_err(e)?;
        walked.push(page_no);
        if walked.len() > expected.len() {
            return Err(format!(
                "level list longer than the node pointers: {walked:?} vs {expected:?}"
            ));
        }
        let p = frame(io, page).await.map_err(e)?.to_vec();
        page_validate(&p, index)
            .map_err(|m| format!("page {page_no}: {m}"))?;
        if page_get_level(&p) != level {
            return Err(format!(
                "page {page_no} has level {}, expected {level}",
                page_get_level(&p)
            ));
        }
        if page_get_index_id(&p) != index.id {
            return Err(format!(
                "page {page_no} has index id {}",
                page_get_index_id(&p)
            ));
        }
        if btr_page_get_prev(&p) != prev_no {
            return Err(format!(
                "page {page_no} prev {} != {prev_no}",
                btr_page_get_prev(&p)
            ));
        }
        let recs = page_get_user_recs(&p).map_err(e)?;
        if recs.is_empty() && !(level == 0 && page_no == index.page) {
            return Err(format!("page {page_no} is empty"));
        }
        for &r in &recs {
            if level == 0 {
                btr_index_rec_validate(&p, r, index)
                    .map_err(|m| format!("page {page_no}: {m}"))?;
            } else {
                if rec_get_status(&p, r) != REC_STATUS_NODE_PTR && index.comp {
                    return Err(format!(
                        "page {page_no}: rec {r} is not a node pointer"
                    ));
                }
                let offsets =
                    rec_get_offsets(&p, r, index, usize::MAX).map_err(e)?;
                children.push(
                    btr_node_ptr_get_child_page_no(&p, r, &offsets)
                        .map_err(e)?,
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
                ));
            }
        }
        for &r in recs.iter().skip(1) {
            if level > 0
                && rec_get_info_bits(&p, r, index.comp) & REC_INFO_MIN_REC_FLAG
                    != 0
            {
                return Err(format!(
                    "page {page_no}: min rec flag on rec {r}"
                ));
            }
        }
        let next_no = btr_page_get_next(&p);
        if next_no != FILL_NULL {
            let np = PageId { space_id: space, page_no: next_no };
            io.latch_page(np, PageLatch::X).await.map_err(e)?;
            let nf = frame(io, np).await.map_err(e)?.to_vec();
            if btr_page_get_prev(&nf) != page_no {
                return Err(format!(
                    "broken FIL_PAGE_NEXT or FIL_PAGE_PREV links {page_no} -> {next_no}"
                ));
            }
            if page_is_comp(&nf) != page_is_comp(&p) {
                return Err("'compact' flag mismatch on adjacent pages".into());
            }
            let rec =
                page_rec_get_prev(&p, page_get_supremum_rec(&p)).map_err(e)?;
            let right_rec = page_rec_get_next(&nf, page_get_infimum_rec(&nf))
                .map_err(e)?;
            let o1 = rec_get_offsets(&p, rec, index, usize::MAX).map_err(e)?;
            let o2 = rec_get_offsets(&nf, right_rec, index, usize::MAX)
                .map_err(e)?;
            if cmp_rec_rec(&p, rec, &o1, &nf, right_rec, &o2, index) >= 0 {
                return Err(format!(
                    "records in wrong order on adjacent pages {page_no} and {next_no}: {} / {}",
                    rec_print(&p, rec, &o1),
                    rec_print(&nf, right_rec, &o2)
                ));
            }
        }
        if page_no != index.page {
            check_father(io, index, page, &p, &recs, prev_no, next_no).await?;
        }
        io.commit().await.map_err(|e| format!("{e:?}"))?;
        if next_no == FILL_NULL {
            break;
        }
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

async fn check_father<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &IndexDef,
    page: PageId,
    p: &[u8],
    recs: &[usize],
    prev_no: PageNo,
    next_no: PageNo,
) -> Result<(), String> {
    let e = |e: DbErr| format!("{e:?}");
    let (node_cur, offsets) =
        btr_page_get_father_block(io, index, page).await.map_err(e)?;
    let mut last_cur = BtrCur::new(page, *recs.last().ok_or("empty page")?);
    btr_page_get_father_node_ptr(io, index, &mut last_cur).await.map_err(e)?;
    if last_cur.page != node_cur.page || last_cur.rec != node_cur.rec {
        return Err(format!(
            "page {}: node pointer to the page is wrong",
            page.page_no
        ));
    }
    let fp = frame(io, node_cur.page).await.map_err(e)?.to_vec();
    if !page_is_leaf(p) {
        let first = recs[0];
        let tuple =
            dict_index_build_node_ptr(index, p, first, 0, page_get_level(p))
                .map_err(e)?;
        if cmp_dtuple_rec(index.cmp, &tuple, &fp, node_cur.rec, &offsets) != 0
        {
            return Err(format!(
                "page {}: node ptrs differ on levels > 0",
                page.page_no
            ));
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
        ));
    }
    if next_no == FILL_NULL {
        if node_cur.rec
            != page_rec_get_prev(&fp, page_get_supremum_rec(&fp)).map_err(e)?
            || btr_page_get_next(&fp) != FILL_NULL
        {
            return Err(format!(
                "page {}: rightmost page not under the rightmost node pointer",
                page.page_no
            ));
        }
    } else {
        let right_node_ptr =
            page_rec_get_next(&fp, node_cur.rec).map_err(e)?;
        let np = PageId { space_id: page.space_id, page_no: next_no };
        let (right_cur, _) =
            btr_page_get_father_block(io, index, np).await.map_err(e)?;
        if !page_rec_is_supremum(right_node_ptr) {
            if right_cur.page != node_cur.page
                || right_cur.rec != right_node_ptr
            {
                return Err(format!(
                    "page {}: node pointer to the right page is wrong",
                    page.page_no
                ));
            }
        } else {
            let rfp = frame(io, right_cur.page).await.map_err(e)?.to_vec();
            if right_cur.rec
                != page_rec_get_next(&rfp, page_get_infimum_rec(&rfp))
                    .map_err(e)?
            {
                return Err(format!(
                    "page {}: node pointer 2 to the right page is wrong",
                    page.page_no
                ));
            }
            if right_cur.page.page_no != btr_page_get_next(&fp) {
                return Err(format!(
                    "page {}: node pointer 3 to the right page is wrong",
                    page.page_no
                ));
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
    io.lock_index(index.root_page_id(), false).await?;
    let mut level_first = index.page;
    loop {
        let mut page_no = level_first;
        let mut first_child = None;
        let mut level = 0;
        while page_no != FILL_NULL {
            let page = PageId { space_id: index.space, page_no };
            io.latch_page(page, PageLatch::S).await?;
            let p = frame(io, page).await?.to_vec();
            level = page_get_level(&p);
            let recs = page_get_user_recs(&p)?;
            let _ = writeln!(
                out,
                "level {level} page {page_no}: {} recs",
                recs.len()
            );
            for r in recs {
                let offsets = rec_get_offsets(&p, r, index, usize::MAX)?;
                let _ = writeln!(out, "  {}", rec_print(&p, r, &offsets));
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
