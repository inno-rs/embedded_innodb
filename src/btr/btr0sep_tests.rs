//! Tests of separators that are cut short: random trees of a secondary index
//! on a text, whose rows have many beginnings in common, and equal texts.

use std::collections::BTreeSet;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use crate::{
    btr::{
        btr0blink::{UnfinishedSplit, btr_blink_finish},
        btr0btr::{btr_create_index, btr_page_get_next, btr_validate_index},
        btr0btr_tests::tests::{SPACE, height, leaf_pages},
        btr0cur::{
            BtrCur, btr_cur_delete_on_leaf, btr_cur_pessimistic_delete,
            btr_cur_pessimistic_insert, btr_cur_search_to_nth_level,
        },
        btr0io::MemBtr,
        btr0merge::btr_merge_in_steps,
        btr0pcur::BtrPcur,
        btr0types::*,
    },
    data::data0types::{DATA_BINARY, DATA_VARCHAR, DTuple},
    fil::fil0types::FILL_NULL,
    fsp::fsp0fsp::fsp_header_init,
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::DbErr,
    page::{
        page0cur::{PAGE_CUR_GE, PAGE_CUR_LE},
        page0key::page_rec_prefix_to_dtuple,
        page0page::{
            page_get_high_key, page_get_n_recs, page_rec_is_user_rec,
        },
    },
    rem::{
        rem0key::KeyCol,
        rem0types::{
            DICT_NORMALIZED, DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES,
            FieldDef, IndexDef,
        },
    },
    row::row0types::{data_field, tuple_of},
    tests::{
        test0rules::{Plant, plant},
        test0utils::block,
    },
};

/// The encoded text, and the primary key.
type Key = (Vec<u8>, [u8; 4]);

/// The text, the primary key and the restore field.
fn new_tree(col: KeyCol, truncated: bool) -> (MemBtr, IndexDef) {
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 8192);
    fsp_header_init(&mut io, SPACE, 8192, 0).unwrap();
    let id = KeyCol::of(&FieldDef::encoded(4));
    let field = |k: KeyCol| {
        let mut f = FieldDef::encoded(k.fixed_len());
        f.key = Some(k);
        f
    };
    let fields = vec![field(col), field(id), FieldDef::encoded(0)];
    let mut type_ = DICT_NORMALIZED | DICT_PREFIX_PAGES;
    if truncated {
        type_ |= DICT_TRUNCATED_PAGES;
    }
    let mut index = IndexDef::new(7, SPACE, 0, true, type_, 2, fields);
    index.restore = true;
    index.page = block(waiting(&mut io, |io| {
        btr_create_index(io, type_, SPACE, &index)
    }))
    .unwrap()
    .unwrap();
    block(io.commit()).unwrap();
    (io, index)
}

fn entry(index: &IndexDef, key: &Key) -> DTuple {
    let fields = [&key.0[..], &key.1, b""].into_iter().zip(&index.fields);
    let mut t =
        tuple_of(fields.map(|(v, f)| data_field(f.dtype(), v)).collect());
    t.n_fields_cmp = 2;
    t
}

/// All texts begin with the same `common` bytes.
fn random_key(rng: &mut ChaCha8Rng, col: KeyCol, common: usize) -> Key {
    const WORDS: [&[u8]; 8] =
        [b"smith", b"smythe", b" ", b"\0", b"\x01", b"\x1f", b"son", b"\xff"];
    let text = (!rng.random_bool(0.02)).then(|| {
        let n = rng.random_range(0..6);
        let words = (0..n).map(|_| WORDS[rng.random_range(0..WORDS.len())]);
        let mut text = vec![b'c'; common];
        text.extend(words.flatten());
        // What nobody needs in a separator.
        text.extend((0..rng.random_range(0..200)).map(|_| rng.random::<u8>()));
        text
    });
    let mut key = vec![];
    col.encode(text.as_deref(), &mut key, &mut vec![]).unwrap();
    (key, rng.random_range(0u32..5000).to_be_bytes())
}

fn search(
    io: &mut MemBtr,
    index: &IndexDef,
    key: &Key,
    latch: usize,
) -> BtrCur {
    let mut cur = BtrCur::for_index(index);
    let t = entry(index, key);
    block(btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &t,
        PAGE_CUR_LE,
        latch,
        &mut cur,
    ))
    .unwrap();
    cur
}

fn key_at(io: &mut MemBtr, index: &IndexDef, cur: &BtrCur) -> Key {
    let p = io.spaces.frame(SPACE, cur.page.page_no).unwrap();
    let key = page_rec_prefix_to_dtuple(p, cur.rec, index, 2).unwrap();
    let field = |i: usize| &key.fields[i].data[..];
    (field(0).to_vec(), field(1).try_into().unwrap())
}

/// With `in_steps`, a split isn't finished.
fn insert(
    io: &mut MemBtr,
    index: &IndexDef,
    key: &Key,
    in_steps: bool,
) -> Option<UnfinishedSplit> {
    let latch = if in_steps { BTR_MODIFY_SPLIT } else { BTR_MODIFY_TREE };
    let mut cur = search(io, index, key, latch);
    block(waiting(io, |io| {
        btr_cur_pessimistic_insert(
            io,
            BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG,
            &mut cur,
            index,
            &mut entry(index, key),
            0,
            &mut None,
            &mut None,
        )
    }))
    .unwrap();
    block(io.commit()).unwrap();
    cur.split.take()
}

fn delete(io: &mut MemBtr, index: &IndexDef, key: &Key, in_steps: bool) {
    let latch = if in_steps { BTR_MODIFY_LEAF } else { BTR_MODIFY_TREE };
    let mut cur = search(io, index, key, latch);
    assert_eq!(&key_at(io, index, &cur), key);
    if in_steps {
        let r = block(waiting(io, |io| {
            btr_cur_delete_on_leaf(io, &mut cur, index, true)
        }));
        assert!(r.unwrap());
    } else {
        block(waiting(io, |io| {
            btr_cur_pessimistic_delete(io, false, &mut cur, index)
        }))
        .unwrap();
    }
    block(io.commit()).unwrap();
    if let Some(key) = cur.merge.take() {
        block(btr_merge_in_steps(io, index, &key)).unwrap();
    }
}

fn finish(
    io: &mut MemBtr,
    index: &IndexDef,
    split: UnfinishedSplit,
) -> Option<UnfinishedSplit> {
    let r = btr_blink_finish(io, index, &split);
    block(io.commit()).unwrap();
    r.unwrap()
}

/// Scans in both directions see the rows, and a search finds the first row
/// that isn't below a key.
fn check(
    io: &mut MemBtr,
    index: &IndexDef,
    rows: &BTreeSet<Key>,
    keys: &[Key],
) -> Result<(), DbErr> {
    for from_left in [true, false] {
        let mut cur = BtrPcur::new(index);
        cur.btr_cur.keep_low = true;
        block(cur.open_at_index_side(io, from_left, index, BTR_SEARCH_LEAF))?;
        let mut found = vec![];
        while if from_left {
            block(cur.move_to_next_user_rec(io))?
        } else {
            block(cur.move_to_prev_user_rec(io, index))?
        } {
            found.push(key_at(io, index, &cur.btr_cur));
        }
        block(io.commit())?;
        if !from_left {
            found.reverse();
        }
        assert!(found.iter().eq(rows));
    }
    for key in keys {
        let mut cur = BtrPcur::new(index);
        let t = entry(index, key);
        block(cur.open_with_no_init(
            io,
            index,
            &t,
            PAGE_CUR_GE,
            BTR_SEARCH_LEAF,
        ))?;
        let p = io.spaces.frame(SPACE, cur.btr_cur.page.page_no).unwrap();
        let on_row = page_rec_is_user_rec(cur.btr_cur.rec)
            && page_get_n_recs(p) > 0
            || block(cur.move_to_next_user_rec(io))?;
        let found = on_row.then(|| key_at(io, index, &cur.btr_cur));
        assert_eq!(found.as_ref(), rows.range(key..).next());
        block(io.commit())?;
    }
    Ok(())
}

/// The mean length of the high keys of the leaves.
fn separators(io: &mut MemBtr, index: &IndexDef) -> usize {
    let (mut sum, mut n) = (0, 0);
    for page_no in leaf_pages(io, index) {
        let p = io.spaces.frame(SPACE, page_no).unwrap();
        if btr_page_get_next(p) != FILL_NULL {
            let high = page_get_high_key(p).unwrap();
            sum += high.bytes.len() - high.header;
            n += 1;
        }
    }
    sum / n
}

/// The tree grows, shrinks and grows again. Returns its greatest height and
/// the mean length of the separators at the end.
fn run(
    seed: u64,
    col: KeyCol,
    truncated: bool,
    common: usize,
    n_ops: usize,
) -> Result<(usize, usize), String> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (mut io, index) = new_tree(col, truncated);
    let mut rows = BTreeSet::new();
    let mut unfinished: Vec<UnfinishedSplit> = vec![];
    let mut max_height = 0;
    for i in 0..3 * n_ops {
        let grow = rng.random_bool(if i / n_ops == 1 { 0.1 } else { 0.95 });
        let in_steps = rng.random_bool(0.5);
        let key = random_key(&mut rng, col, common);
        if grow && rows.insert(key.clone()) {
            unfinished.extend(insert(&mut io, &index, &key, in_steps));
        } else if !grow
            && let Some(key) =
                rows.range(key.clone()..).next().or(rows.first()).cloned()
        {
            rows.remove(&key);
            delete(&mut io, &index, &key, in_steps);
        }
        if unfinished.len() > 10 {
            let at = rng.random_range(..unfinished.len());
            let split = unfinished.swap_remove(at);
            unfinished.extend(finish(&mut io, &index, split));
        }
        if i % 100 == 0 {
            block(btr_validate_index(&mut io, &index))?;
            let keys: Vec<Key> =
                (0..20).map(|_| random_key(&mut rng, col, common)).collect();
            check(&mut io, &index, &rows, &keys)
                .map_err(|e| format!("{e:?}"))?;
            max_height = max_height.max(height(&mut io, &index));
        }
    }
    while let Some(split) = unfinished.pop() {
        unfinished.extend(finish(&mut io, &index, split));
    }
    block(btr_validate_index(&mut io, &index))?;
    Ok((max_height, separators(&mut io, &index)))
}

fn text(mtype: usize) -> KeyCol {
    let charset = if mtype == DATA_BINARY { 63 << 16 } else { 0 };
    KeyCol::of(&FieldDef::new(mtype as u16, charset, 300, true))
}

#[rstest]
fn trees_with_short_separators(
    #[values(DATA_VARCHAR, DATA_BINARY)] mtype: usize,
    #[values(false, true)] truncated: bool,
    #[values(0, 1500)] common: usize,
) {
    // Pages that leave out the long beginnings have room for more rows.
    let n_ops = match (common, truncated) {
        (0, _) => 3000,
        (_, false) => 600,
        (_, true) => 1500,
    };
    let (height, len) = run(1, text(mtype), truncated, common, n_ops).unwrap();
    // With long beginnings, inner pages are split, too.
    assert!(height >= if common == 0 { 2 } else { 3 }, "{height}");
    // The rows have about 110 more bytes than the common ones.
    assert!(len < common + 30, "{len}");
}

#[rstest]
#[case(Plant::SeparatorTooShort)]
#[case(Plant::SeparatorIsLeftKey)]
#[case(Plant::InnerSeparatorCut)]
fn mistakes_in_separators_are_found(#[case] bug: Plant) {
    let test = || run(1, text(DATA_VARCHAR), false, 1500, 600);
    plant(Some(bug));
    let found = std::panic::catch_unwind(test);
    plant(None);
    assert!(!matches!(found, Ok(Ok(_))));
}
