//! Tests of the ibuf bitmap and of the free bits the B-tree maintains.

use proptest::prelude::*;

use crate::{
    btr::{
        btr0btr::{btr_create, btr_create_index, btr_validate_index},
        btr0cur::*,
        btr0io::MemBtr,
        btr0types::*,
    },
    fil::fil0types::{FIL_PAGE_TYPE, FilPageType},
    fsp::fsp0fsp::fsp_header_init,
    fut::fut0fut::{FilePages, waiting},
    ibuf::{ibuf0bitmap::*, ibuf0types::*},
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
    log::log0apply::ibuf_bitmap_page_init,
    page::{
        page0cur::PAGE_CUR_LE,
        page0key::page_rec_get_offsets,
        page0page::{
            PAGE_DATA, page_get_max_insert_size_after_reorganize,
            page_is_leaf, page_rec_is_user_rec,
        },
    },
    rem::rem0types::{DICT_NORMALIZED, DICT_PREFIX_PAGES, FieldDef, IndexDef},
    tests::{
        test0rules::{Plant, plant},
        test0utils::{block, format_bits, kv_index, kv_rec_key, kv_tuple},
    },
};

#[test]
fn bitmap_positions() {
    assert_eq!(ibuf_bitmap_page_no_calc(0, 0), 1);
    assert_eq!(ibuf_bitmap_page_no_calc(0, 16383), 1);
    assert_eq!(ibuf_bitmap_page_no_calc(0, 16384), 16385);
    assert_eq!(ibuf_bitmap_page_no_calc(0, 40000), 32769);
    assert_eq!(
        ibuf_bitmap_bit_pos(0, 5, IBUF_BITMAP_FREE),
        (PAGE_DATA + 2, 4)
    );
    assert_eq!(
        ibuf_bitmap_bit_pos(0, 5, IBUF_BITMAP_IBUF),
        (PAGE_DATA + 2, 7)
    );
    assert_eq!(ibuf_bitmap_bit_pos(0, 16384 + 6, 0), (PAGE_DATA + 3, 0));
    assert!(ibuf_bitmap_page(0, 1) && ibuf_bitmap_page(0, 16385));
    assert!(!ibuf_bitmap_page(0, 2));
    assert!(ibuf_fixed_addr_page(0, 0, 4) && !ibuf_fixed_addr_page(1, 0, 4));
    // Compressed spaces: a bitmap page per zip_size pages, describing
    // zip_size pages (ibuf_bitmap_page_no_calc with zip_size).
    assert_eq!(ibuf_bitmap_page_no_calc(1024, 1023), 1);
    assert_eq!(ibuf_bitmap_page_no_calc(1024, 1024), 1025);
    assert_eq!(ibuf_bitmap_page_no_calc(8192, 40000), 32769);
    assert_eq!(
        ibuf_bitmap_bit_pos(1024, 1024 + 5, IBUF_BITMAP_FREE),
        (PAGE_DATA + 2, 4)
    );
    assert_eq!(ibuf_bitmap_bit_pos(2048, 2047, 3), (PAGE_DATA + 1023, 7));
    assert!(ibuf_bitmap_page(1024, 1025) && !ibuf_bitmap_page(2048, 1025));
    assert!(fsp_descr_page(4096, 8192) && !fsp_descr_page(0, 8192));
}

#[test]
fn bitmap_bits_golden() {
    let mut p = vec![0u8; UNIV_PAGE_SIZE];
    ibuf_bitmap_page_init(&mut p);
    assert!(is_bitmap_page(&p));
    let set = |p: &mut Vec<u8>, page, bit, val| {
        let (off, v) = ibuf_bitmap_set_bits_byte(p, 0, page, bit, val);
        p[off] = v;
    };
    // FREE: the first bit is the high bit of the value.
    for (val, byte) in [(0u8, 0x00u8), (1, 0x20), (2, 0x10), (3, 0x30)] {
        set(&mut p, 5, IBUF_BITMAP_FREE, val);
        assert_eq!(p[PAGE_DATA + 2], byte, "FREE {val}");
        assert_eq!(ibuf_bitmap_page_get_bits(&p, 0, 5, IBUF_BITMAP_FREE), val);
    }
    set(&mut p, 5, IBUF_BITMAP_BUFFERED, 1);
    set(&mut p, 5, IBUF_BITMAP_IBUF, 1);
    assert_eq!(p[PAGE_DATA + 2], 0xF0);
    set(&mut p, 4, IBUF_BITMAP_FREE, 2);
    assert_eq!(p[PAGE_DATA + 2], 0xF1);
    set(&mut p, 5, IBUF_BITMAP_FREE, 1);
    assert_eq!(p[PAGE_DATA + 2], 0xE1);
    assert_eq!(ibuf_bitmap_page_get_bits(&p, 0, 5, IBUF_BITMAP_BUFFERED), 1);
    assert_eq!(ibuf_bitmap_page_get_bits(&p, 0, 4, IBUF_BITMAP_FREE), 2);
    assert_eq!(ibuf_bitmap_page_get_bits(&p, 0, 4, IBUF_BITMAP_IBUF), 0);
    // The same page of the next group shares the byte position.
    assert_eq!(
        ibuf_bitmap_page_get_bits(&p, 0, 16384 + 5, IBUF_BITMAP_BUFFERED),
        1
    );
}

#[test]
fn free_bits_arithmetic() {
    let unit = UNIV_PAGE_SIZE / IBUF_PAGE_SIZE_PER_FREE_SPACE;
    assert_eq!(unit, 512);
    assert_eq!(ibuf_index_page_calc_free_bits(0), 0);
    assert_eq!(ibuf_index_page_calc_free_bits(511), 0);
    assert_eq!(ibuf_index_page_calc_free_bits(512), 1);
    assert_eq!(ibuf_index_page_calc_free_bits(1024), 2);
    // Three units round down to 2: 3 means "at least 4 units".
    assert_eq!(ibuf_index_page_calc_free_bits(1536), 2);
    assert_eq!(ibuf_index_page_calc_free_bits(2047), 2);
    assert_eq!(ibuf_index_page_calc_free_bits(2048), 3);
    assert_eq!(ibuf_index_page_calc_free_bits(16000), 3);
    assert_eq!(ibuf_index_page_calc_free_from_bits(0), 0);
    assert_eq!(ibuf_index_page_calc_free_from_bits(2), 1024);
    assert_eq!(ibuf_index_page_calc_free_from_bits(3), 2048);
}

const SPACE: u32 = 6;
const FLAGS: usize = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG;

/// A tablespace with an empty secondary index tree on (INT, VARCHAR).
fn sec_tree(comp: bool) -> (MemBtr, IndexDef) {
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 256);
    fsp_header_init(&mut io, SPACE, 256, 0).unwrap();
    let root = block(waiting(&mut io, |io| {
        btr_create(io, format_bits(comp), SPACE, 11, comp)
    }))
    .unwrap()
    .unwrap();
    block(io.commit()).unwrap();
    let mut index = kv_index(comp);
    index.id = 11;
    index.type_ = format_bits(comp);
    index.n_uniq = 2;
    index.space = SPACE;
    index.page = root;
    (io, index)
}

fn bits(io: &mut MemBtr, page: PageId) -> u8 {
    let r = block(waiting(io, |io| {
        ibuf_bitmap_get_bits(io, page, IBUF_BITMAP_FREE)
    }))
    .unwrap()
    .unwrap();
    block(io.commit()).unwrap();
    r
}

fn insert(io: &mut MemBtr, index: &IndexDef, k: u32, len: usize) {
    let v = vec![b'v'; len];
    let mut entry = kv_tuple(index, k, Some(&v));
    let mut cur = BtrCur::for_index(index);
    block(btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &entry,
        PAGE_CUR_LE,
        BTR_MODIFY_LEAF,
        &mut cur,
    ))
    .unwrap();
    let r = block(waiting(io, |io| {
        btr_cur_optimistic_insert(
            io, FLAGS, &mut cur, index, &mut entry, 0, &mut None, &mut None,
        )
    }))
    .unwrap();
    block(io.commit()).unwrap();
    if matches!(r, InsertResult::Inserted(_)) {
        return;
    }
    block(btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &entry,
        PAGE_CUR_LE,
        BTR_MODIFY_TREE,
        &mut cur,
    ))
    .unwrap();
    block(waiting(io, |io| {
        btr_cur_pessimistic_insert(
            io, FLAGS, &mut cur, index, &mut entry, 0, &mut None, &mut None,
        )
    }))
    .unwrap();
    block(io.commit()).unwrap();
}

/// Deletes the entry `(k, 'v' * len)`. A secondary index orders by the
/// whole entry, so the search uses all of it: a search by the key prefix
/// alone can descend through a node pointer `(k, v_old)` left by an
/// earlier entry of the same key into the wrong leaf.
fn delete(
    io: &mut MemBtr,
    index: &IndexDef,
    k: u32,
    len: usize,
) -> Result<(), DbErr> {
    let v = vec![b'v'; len];
    let entry = kv_tuple(index, k, Some(&v));
    let mut cur = BtrCur::for_index(index);
    for mode in [BTR_MODIFY_LEAF, BTR_MODIFY_TREE] {
        block(btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &entry,
            PAGE_CUR_LE,
            mode,
            &mut cur,
        ))?;
        let p = block(io.page(SPACE, cur.page.page_no))?.to_vec();
        assert!(page_rec_is_user_rec(cur.rec));
        assert_eq!(kv_rec_key(&p, index, cur.rec), k);
        let r = if mode == BTR_MODIFY_LEAF {
            let size =
                page_rec_get_offsets(&p, cur.rec, index, usize::MAX)?.size();
            let r = block(waiting(io, |io| {
                btr_cur_optimistic_delete(io, &mut cur, index)
            }));
            if r == Ok(true) {
                let new = block(io.page(SPACE, cur.page.page_no))?;
                let max = page_get_max_insert_size_after_reorganize(&p, 1);
                assert_eq!(
                    ibuf_delete_changes_free_bits(&p, size),
                    ibuf_index_page_calc_free_bits(max)
                        != ibuf_index_page_calc_free(new),
                );
            }
            r
        } else {
            block(waiting(io, |io| {
                btr_cur_pessimistic_delete(io, false, &mut cur, index)
            }))
            .map(|_| true)
        };
        block(io.commit())?;
        if r? {
            return Ok(());
        }
    }
    unreachable!()
}

/// The leaves of the tree, with their free bits and their free space.
fn leaves(io: &mut MemBtr, index: &IndexDef) -> Vec<(PageId, u8, u8)> {
    let mut out = vec![];
    for no in 0..256 {
        let id = PageId { space_id: SPACE, page_no: no };
        let p = block(io.page(SPACE, no)).unwrap().to_vec();
        block(io.commit()).unwrap();
        let ty = u16::from_be_bytes([p[FIL_PAGE_TYPE], p[FIL_PAGE_TYPE + 1]]);
        if ty != FilPageType::Index as u16
            || crate::page::page0page::page_get_index_id(&p) != 11
            || !page_is_leaf(&p)
        {
            continue;
        }
        let free = ibuf_index_page_calc_free_bits(
            page_get_max_insert_size_after_reorganize(&p, 1),
        );
        out.push((id, bits(io, id), free));
    }
    out
}

#[test]
fn btr_create_resets_and_inserts_lower_the_bits() {
    let (mut io, index) = sec_tree(true);
    let root = index.root_page_id();
    assert_eq!(bits(&mut io, root), 0);
    // Pretend the page was empty and the bits said so.
    block(waiting(&mut io, |io| {
        ibuf_bitmap_set_bits(io, root, IBUF_BITMAP_FREE, 3)
    }))
    .unwrap();
    block(io.commit()).unwrap();
    for k in 0..30 {
        insert(&mut io, &index, k, 300);
        let l = leaves(&mut io, &index);
        assert_eq!(l.len(), 1);
        let (_, b, free) = l[0];
        // Inserts only lower the bits, to the free space.
        assert_eq!(b, free.min(3), "after {k}");
    }
}

#[test]
fn splits_set_both_halves_and_deletes_update() {
    for comp in [false, true] {
        let (mut io, index) = sec_tree(comp);
        for k in 0..200 {
            insert(&mut io, &index, k * 7 % 200, 150);
        }
        let l = leaves(&mut io, &index);
        assert!(l.len() > 2);
        for &(id, b, free) in &l {
            assert!(b <= free, "{id}: bits {b} > free {free}");
        }
        for k in (0..200).step_by(3) {
            delete(&mut io, &index, k, 150).unwrap();
        }
        for &(id, b, free) in &leaves(&mut io, &index) {
            assert!(b <= free, "{id}: bits {b} > free {free}");
        }
        block(btr_validate_index(&mut io, &index)).unwrap();
        block(io.commit()).unwrap();
    }
}

/// In the prefix format, an empty leaf takes over the rows of a full one.
/// Its free bits said that it has room.
fn merge_into_an_empty_leaf() -> Result<(), String> {
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 256);
    fsp_header_init(&mut io, SPACE, 256, 0).unwrap();
    let type_ = DICT_NORMALIZED | DICT_PREFIX_PAGES;
    let fields = vec![kv_index(true).fields[0].clone(), FieldDef::encoded(0)];
    let mut index = IndexDef::new(11, SPACE, 0, true, type_, 2, fields);
    index.page = block(waiting(&mut io, |io| {
        btr_create_index(io, index.type_, SPACE, &index)
    }))
    .unwrap()
    .unwrap();
    block(io.commit()).unwrap();
    for k in 0..400 {
        insert(&mut io, &index, k, 150);
    }
    let mut lowered = false;
    let mut old = leaves(&mut io, &index);
    for k in 0..200 {
        delete(&mut io, &index, k, 150).unwrap();
        let new = leaves(&mut io, &index);
        // Without inserts, only a merge lowers them.
        lowered |= old.iter().zip(&new).any(|(o, n)| n.1 < o.1);
        for &(id, bits, free) in &new {
            if bits > free {
                return Err(format!("{id}: bits {bits} > free {free}"));
            }
        }
        old = new;
    }
    assert!(lowered);
    Ok(())
}

#[test]
fn merges_lower_the_free_bits() {
    merge_into_an_empty_leaf().unwrap();
    plant(Some(Plant::MergeKeepsFreeBits));
    let found = merge_into_an_empty_leaf();
    plant(None);
    assert!(found.is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// The free bits of a secondary leaf never exceed its free space.
    #[test]
    fn free_bits_never_exceed_free_space(
        ops in prop::collection::vec((0u32..300, 1usize..400, any::<bool>()), 1..300),
        comp in any::<bool>(),
    ) {
        let (mut io, index) = sec_tree(comp);
        let mut present = std::collections::BTreeMap::new();
        for (k, len, del) in ops {
            if del && let Some(&old) = present.get(&k) {
                delete(&mut io, &index, k, old).unwrap();
                present.remove(&k);
            } else if let std::collections::btree_map::Entry::Vacant(e) =
                present.entry(k)
            {
                insert(&mut io, &index, k, len);
                e.insert(len);
            }
        }
        for (id, b, free) in leaves(&mut io, &index) {
            prop_assert!(b <= free, "{}: bits {} > free {}", id, b, free);
        }
    }
}
