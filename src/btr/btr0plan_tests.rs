//! The plan of a split (`plan_of_a_split`) against the split: it names all
//! pages of the tree that the split latches or changes.

use std::collections::{BTreeSet, HashMap};

use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use crate::{
    btr::{
        btr0btr::{
            btr_create_index, btr_node_ptr_get_child_page_no,
            btr_page_get_split_rec, btr_page_insert_fits, btr_segment_of,
            btr_validate_index,
        },
        btr0cur::*,
        btr0io::{MemBtr, Memo},
        btr0order::fits_on_its_half,
        btr0types::*,
        btr0upd::{Upd, UpdField},
    },
    data::data0types::{DATA_NOT_NULL, DATA_VARCHAR, DTuple},
    fsp::{
        fsp0ahead::Ahead,
        fsp0fsp::{fseg_alloc_free_page_of, fsp_header_init},
        fsp0types::Direction,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::PageId,
    log::log0recv::recv_parse_log_rec,
    page::{
        page0cur::PAGE_CUR_LE,
        page0key::page_rec_get_offsets,
        page0page::{
            page_get_level, page_get_max_insert_size, page_get_n_recs,
            page_get_user_recs, page_has_prefixes,
        },
    },
    rem::{
        rem0rec::rec_get_converted_size,
        rem0types::{FieldDef, IndexDef},
    },
    tests::test0rules::{Plant, plant},
    tests::test0utils::{
        block, kv_index, kv_index_prefix, kv_index_sys, kv_tuple, kv_val_field,
    },
};

const SP: u32 = 5;
const NO_LOG: usize =
    BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    Redundant,
    Compact,
    Prefix,
    Zip,
    /// A secondary index, which has free bits.
    Secondary,
}

/// An empty tree with long keys: a node pointer takes much room, so the tree
/// gets high with few pages.
fn new_tree(format: Format) -> (MemBtr, IndexDef) {
    let comp = format != Format::Redundant;
    let mut index = match format {
        Format::Prefix => kv_index_prefix(true),
        Format::Secondary => {
            let mut index = kv_index(comp);
            index.type_ = 0;
            index.n_uniq = 2;
            index
        }
        _ => kv_index_sys(comp),
    };
    if format != Format::Prefix {
        index.fields[0] = FieldDef::new(
            DATA_VARCHAR as u16,
            DATA_NOT_NULL as u32,
            767,
            comp,
        );
    }
    index.format_zip = format == Format::Zip;
    index.space = SP;
    let mut io = MemBtr::new();
    let zip_size = if format == Format::Zip { 8192 } else { 0 };
    match zip_size {
        0 => io.spaces.create_space(SP, 4096),
        _ => io.spaces.create_space_zip(SP, 4096, zip_size),
    }
    // The space flags of 8192-byte pages: DICT_TF_COMPACT and the size.
    let flags = if zip_size == 0 { 0 } else { 4 << 1 | 1 };
    fsp_header_init(&mut io, SP, 4096, flags).unwrap();
    let root = block(waiting(&mut io, |io| {
        btr_create_index(io, index.type_, SP, &index)
    }));
    index.page = root.unwrap().unwrap();
    block(io.commit()).unwrap();
    (io, index)
}

/// The row `k`, with a key of `6 + len` digits.
fn row(index: &IndexDef, k: u32, len: usize, value: &[u8]) -> DTuple {
    let mut t = kv_tuple(index, k, Some(value));
    let more = &mut ChaCha8Rng::seed_from_u64(k.into());
    let mut key = format!("{k:06}").into_bytes();
    key.extend((0..len).map(|_| more.random_range(b'0'..=b'9')));
    t.fields[0].len = key.len();
    t.fields[0].data = key;
    t
}

/// The pages of a tree, read from the root down.
struct Tree {
    /// The pages of each level from left to right, the leaves first.
    levels: Vec<Vec<PageId>>,
    father: HashMap<PageId, PageId>,
}

impl Tree {
    fn read(io: &mut MemBtr, index: &IndexDef) -> Self {
        let mut levels = vec![vec![index.root_page_id()]];
        let mut father = HashMap::new();
        loop {
            let mut below = Vec::new();
            for &page in &levels[levels.len() - 1] {
                let p = block(io.page(SP, page.page_no)).unwrap();
                if page_get_level(p) == 0 {
                    break;
                }
                for rec in page_get_user_recs(p).unwrap() {
                    let o = page_rec_get_offsets(p, rec, index, usize::MAX);
                    let no =
                        btr_node_ptr_get_child_page_no(p, rec, &o.unwrap());
                    let child = PageId { space_id: SP, page_no: no.unwrap() };
                    father.insert(child, page);
                    below.push(child);
                }
                block(io.commit()).unwrap();
            }
            block(io.commit()).unwrap();
            if below.is_empty() {
                levels.reverse();
                return Tree { levels, father };
            }
            levels.push(below);
        }
    }

    fn pages(&self) -> BTreeSet<PageId> {
        self.levels.iter().flatten().copied().collect()
    }

    /// The pages above `page` and the page before it, up to the first one
    /// that both have in common.
    fn way_to_the_left(&self, level: usize, page: PageId) -> Vec<PageId> {
        let pages = &self.levels[level];
        let at = pages.iter().position(|p| *p == page).unwrap();
        let mut way = Vec::new();
        if at > 0 {
            let (mut a, mut b) = (page, pages[at - 1]);
            while a != b {
                (a, b) = (self.father[&a], self.father[&b]);
                way.extend([a, b]);
            }
        }
        way
    }
}

/// What the splits of a test needed.
#[derive(Debug, Default)]
struct Seen {
    height: usize,
    splits: usize,
    /// Splits without a run on copies.
    simple: usize,
    /// Pages in the plans, and those of them that the splits needed.
    planned: usize,
    needed: usize,
    /// The most old pages that one split needed.
    most: usize,
    /// Splits of a page whose left neighbour has another father.
    far: usize,
    /// How often a record would not fit on its half, and how often it would.
    judged: [usize; 2],
}

/// The plan judges as the split does whether a record fits on its half, for a
/// value of each length.
fn judge_the_halves(
    io: &mut MemBtr,
    cur: &BtrCur,
    index: &IndexDef,
    entry: &DTuple,
    seen: &mut Seen,
) {
    let p = io.held(cur.page).unwrap();
    // With prefixes, the split looks for the right place itself. The only record
    // of a page is left out of the plan.
    if page_has_prefixes(p) || page_get_n_recs(p) == 1 {
        return;
    }
    let f = kv_val_field(index);
    let mut entry = entry.clone();
    for len in (0..8000).step_by(50) {
        entry.fields[f].data = vec![0; len];
        entry.fields[f].len = len;
        let size = rec_get_converted_size(index, &entry, 0).unwrap();
        let fits = fits_on_its_half(p, index, cur.rec, size).unwrap();
        let split = btr_page_get_split_rec(p, cur.rec, index, &entry);
        let (_, split) = split.unwrap();
        let judge = btr_page_insert_fits;
        let real = judge(p, cur.rec, split, index, &entry, 0).unwrap();
        assert_eq!(fits, real, "{len} bytes, split at {split:?}");
        seen.judged[usize::from(fits)] += 1;
    }
}

/// Inserts `entry`, or with `update` makes the value of that row as long. If
/// that needs a split, compares it with its plan.
fn change(
    io: &mut MemBtr,
    index: &IndexDef,
    entry: &mut DTuple,
    update: bool,
    seen: &mut Seen,
) {
    let f = kv_val_field(index);
    let new_val = entry.fields[f].clone();
    let field = UpdField { field_no: f, new_val, orig_len: 0 };
    let upd = Upd { info_bits: 0, fields: vec![field] };
    let mut key = entry.clone();
    key.fields.truncate(1);
    key.n_fields_cmp = 1;
    let mut cur = BtrCur::for_index(index);
    let position = |io: &mut MemBtr, mode, cur: &mut BtrCur| {
        let r = btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &key,
            PAGE_CUR_LE,
            mode,
            cur,
        );
        block(r).unwrap();
    };
    position(io, BTR_MODIFY_LEAF, &mut cur);
    let trx = &mut None;
    let mut big_rec = None;
    let done = match update {
        true => {
            let r = waiting(io, |io| {
                btr_cur_optimistic_update(
                    io, NO_LOG, &mut cur, index, &upd, 0, trx,
                )
            });
            block(r).unwrap() == UpdateResult::Success
        }
        false => {
            let r = waiting(io, |io| {
                btr_cur_optimistic_insert(
                    io,
                    NO_LOG,
                    &mut cur,
                    index,
                    entry,
                    0,
                    trx,
                    &mut big_rec,
                )
            });
            matches!(block(r).unwrap(), InsertResult::Inserted(_))
        }
    };
    block(io.commit()).unwrap();
    if done {
        return;
    }
    let tree = Tree::read(io, index);
    let (old, height) = (tree.pages(), tree.levels.len());

    // The plan, in a mini-transaction of its own.
    position(io, BTR_MODIFY_TREE, &mut cur);
    let leaf = cur.page;
    let what = match update {
        true => Change::Update(&upd),
        false => Change::Insert(entry, 0),
    };
    if !update && !index.format_zip {
        judge_the_halves(io, &cur, index, entry, seen);
    }
    let plan = plan_of_a_split(io, &cur, index, what);
    let plan = plan.unwrap();
    block(io.commit()).unwrap();
    io.spaces.committed.clear();

    // The split. The search has latched some pages before.
    position(io, BTR_MODIFY_TREE, &mut cur);
    let is_page = |m: &Memo| match m {
        Memo::Page(page, _) => Some(*page),
        _ => None,
    };
    let before = io.memo().iter().filter_map(is_page).count();
    if update {
        let r = waiting(io, |io| {
            btr_cur_pessimistic_update(
                io,
                NO_LOG,
                &mut cur,
                index,
                &upd,
                0,
                trx,
                &mut big_rec,
            )
        });
        block(r).unwrap();
    } else {
        let r = waiting(io, |io| {
            btr_cur_pessimistic_insert(
                io,
                NO_LOG,
                &mut cur,
                index,
                entry,
                0,
                trx,
                &mut big_rec,
            )
        });
        block(r).unwrap();
    }
    assert!(big_rec.is_none());
    let late = io.memo().iter().filter_map(is_page).skip(before);
    let mut needed: BTreeSet<PageId> = late.collect();
    block(io.commit()).unwrap();
    for group in &io.spaces.committed {
        let mut pos = 0;
        while pos < group.len() {
            let (r, len) = recv_parse_log_rec(&group[pos..]).unwrap();
            pos += len;
            needed.insert(PageId { space_id: r.space, page_no: r.page_no });
        }
    }
    let new = Tree::read(io, index);
    let n = new.pages().difference(&old).count();
    if n == 0 {
        // The page was only reorganized.
        return;
    }
    // The page for a raised root counts for the level that the root had.
    let is_new = |page: &&PageId| !old.contains(*page);
    if plan.orders.is_some() {
        assert_eq!(n, 1, "{plan:?}");
        seen.simple += 1;
    }
    let leaves = new.levels[0].iter().filter(is_new).count();
    let [max_leaves, max_upper] = plan.new_pages;
    assert!(leaves <= max_leaves && n - leaves <= max_upper, "{n} {plan:?}");
    let leaf_is_split = new.levels[0].len() > tree.levels[0].len();
    if leaf_is_split && leaf != index.root_page_id() {
        let expected = (!index.is_clust()).then_some(leaf);
        assert_eq!(plan.free_bits, expected);
    }
    needed.retain(|page| old.contains(page));
    // The search has latched the pages that lead to the leaf's left neighbour.
    // So they are taken from the tree. In the prefix format, a split doesn't
    // need that page.
    let mut page = leaf;
    for (level, pages) in tree.levels.iter().enumerate() {
        let split = new.levels[level].len() > pages.len();
        if split && page == index.root_page_id() {
            assert!(plan.raises_root, "{plan:?}");
        } else if split {
            assert!(plan.split.contains(&page), "{page}: {plan:?}");
        }
        if split && !index.has_prefix_pages() {
            let way = tree.way_to_the_left(level, page);
            seen.far += usize::from(way.len() > 2);
            needed.extend(way);
        }
        page = tree.father.get(&page).copied().unwrap_or(page);
    }
    let missing: Vec<_> = needed.difference(&plan.old).collect();
    assert!(missing.is_empty(), "{missing:?} of {needed:?} not in {plan:?}");
    assert!(plan.old.is_subset(&old));
    assert!(plan.old.len() <= 3 * height - 2, "{height} levels: {plan:?}");
    seen.height = seen.height.max(height);
    seen.splits += 1;
    seen.planned += plan.old.len();
    seen.needed += needed.len();
    seen.most = seen.most.max(needed.len());
}

/// The run on copies finds that a split needs more than its plan names.
#[test]
#[should_panic(expected = "not in the plan")]
fn a_split_below_a_full_father_is_not_simple() {
    let (mut io, index) = new_tree(Format::Compact);
    plant(Some(Plant::FatherHasRoom));
    for k in 0..3000 {
        let mut entry = row(&index, k, 700, &[0; 200]);
        change(&mut io, &index, &mut entry, false, &mut Seen::default());
    }
}

/// A split runs on copies only if the father has less room than the node pointer
/// needs, even if that is one byte.
#[rstest]
fn a_father_with_just_enough_room_makes_a_split_simple(
    #[values(Format::Redundant, Format::Compact)] format: Format,
    #[values(0, 1)] missing: usize,
) {
    let (mut io, index) = new_tree(format);
    let mut seen = Seen::default();
    let read = |io: &mut MemBtr, page_no| {
        let p = block(io.page(SP, page_no)).unwrap().to_vec();
        block(io.commit()).unwrap();
        p
    };
    // Rising keys and two rows on a leaf: each second row splits the last leaf,
    // and its key goes to the root.
    let value = [0; 5000];
    let (k, room, header) = (0..100)
        .find_map(|k| {
            change(
                &mut io,
                &index,
                &mut row(&index, k, 700, &value),
                false,
                &mut seen,
            );
            let last = *Tree::read(&mut io, &index).levels[0].last().unwrap();
            let is_full = page_get_n_recs(&read(&mut io, last.page_no)) == 2;
            let p = &read(&mut io, index.page);
            let room = page_get_max_insert_size(p, 1);
            let rec = *page_get_user_recs(p).unwrap().last()?;
            let ptr =
                page_rec_get_offsets(p, rec, &index, usize::MAX).unwrap();
            (is_full && (200..700).contains(&room))
                .then(|| (k, room, ptr.size() - 706))
        })
        .unwrap();
    let n_ptrs = page_get_n_recs(&read(&mut io, index.page));
    let simple = seen.simple;
    let mut entry = row(&index, k + 1, room + missing - header - 6, &value);
    change(&mut io, &index, &mut entry, false, &mut seen);
    let is_simple = missing == 0;
    assert_eq!(seen.simple - simple, usize::from(is_simple));
    let p = &read(&mut io, index.page);
    if is_simple {
        assert_eq!((page_get_level(p), page_get_n_recs(p)), (1, n_ptrs + 1));
        assert!(page_get_max_insert_size(p, 1) < 3);
    } else {
        assert_eq!(page_get_level(p), 2);
    }
    block(btr_validate_index(&mut io, &index)).unwrap();
}

/// The rehearsal of an allocation builds no copy of the new page. If something
/// reads the page, it is as after the allocation.
#[rstest]
fn a_new_page_has_a_copy_only_if_it_is_read(
    #[values(Format::Compact, Format::Zip)] format: Format,
) {
    let (mut io, index) = new_tree(format);
    let r = waiting(&mut io, |io| {
        let inode = btr_segment_of(io, &index, 0)?;
        let mut ahead = Ahead::new(io);
        let dir = Direction::FspNoDir;
        fseg_alloc_free_page_of(&mut ahead, SP, inode, 0, dir)?;
        let new = *ahead.created().last().unwrap();
        assert!(ahead.copy_of(new).is_none());
        let copy = ahead.held(new)?.to_vec();
        assert!(ahead.copy_of(new).is_some());
        ahead.finish()?;
        let page_no = fseg_alloc_free_page_of(io, SP, inode, 0, dir)?;
        assert_eq!(page_no, new.page_no);
        assert!(io.held(new)? == copy);
        Ok(())
    });
    block(r).unwrap();
}

#[rstest]
fn a_plan_names_all_pages_of_a_split(
    #[values(
        Format::Redundant,
        Format::Compact,
        Format::Prefix,
        Format::Zip,
        Format::Secondary
    )]
    format: Format,
    #[values("random", "up", "down")] order: &str,
) {
    let (mut io, index) = new_tree(format);
    let rng = &mut ChaCha8Rng::seed_from_u64(1029);
    let mut keys: Vec<u32> = (0..3000).collect();
    match order {
        "random" => keys.shuffle(rng),
        "down" => keys.reverse(),
        _ => {}
    }
    let mut inserts = Seen::default();
    let mut updates = Seen::default();
    for (i, &k) in keys.iter().enumerate() {
        // Mostly long keys: a father has room for about 20 of them.
        let len = |k: u32| if k % 8 == 0 { 20 } else { 700 };
        let value = vec![k as u8; rng.random_range(0..400)];
        let mut entry = row(&index, k, len(k), &value);
        change(&mut io, &index, &mut entry, false, &mut inserts);
        // The value of the secondary index is part of its key.
        if i % 4 == 0 && index.is_clust() {
            let k = keys[rng.random_range(0..=i)];
            let value = vec![k as u8; rng.random_range(400..3000)];
            let mut entry = row(&index, k, len(k), &value);
            change(&mut io, &index, &mut entry, true, &mut updates);
        }
    }
    block(btr_validate_index(&mut io, &index)).unwrap();
    let far = inserts.far + updates.far;
    println!("{format:?} {order}: inserts {inserts:?}, updates {updates:?}");
    assert!(inserts.height >= 3);
    if !matches!(format, Format::Prefix | Format::Zip) {
        // With rising or falling keys, the half of the new record is nearly
        // empty.
        let [no, yes] = inserts.judged;
        assert!(yes > 100, "{inserts:?}");
        assert!(no > 100 || order != "random", "{inserts:?}");
    }
    let has_simple = !matches!(format, Format::Prefix | Format::Zip);
    assert_eq!(inserts.simple > 100, has_simple, "{inserts:?}");
    assert!(inserts.simple < inserts.splits);
    assert_eq!(updates.simple, 0);
    assert!(updates.splits > 0 || !index.is_clust());
    // Without updates, falling keys always split the first page of a level.
    let only_first = order == "down" && !index.is_clust();
    assert!(far > 0 || format == Format::Prefix || only_first);
}
