//! Crashes inside splits, merges and shifts of node pointers in the truncated
//! format (docs/design/prefix-compression.md).
//!
//! A small tree grows and shrinks in memory. Of each kind of change, the first
//! ones are done again with a crash after every record of their log: the log up
//! to there goes to real log files, each page on disk is as old as chance
//! wants, and the recovery of the engine runs. It must drop a
//! mini-transaction that isn't complete. Then the tree is valid, it has the
//! rows from before or after the change, and the splits that are left behind
//! can be finished.

use std::collections::{BTreeMap, BTreeSet};

use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use crate::{
    btr::{
        btr0blink::{
            UnfinishedSplit, btr_blink_finish, btr_blink_finish_all,
            btr_page_high_key,
        },
        btr0btr::{
            btr_node_ptr_get_child_page_no, btr_page_get_next,
            btr_validate_index,
        },
        btr0btr_tests::tests::{SPACE, new_prefix_tree_of},
        btr0cur::{
            BtrCur, btr_cur_delete_on_leaf, btr_cur_pessimistic_delete,
            btr_cur_pessimistic_insert, btr_cur_search_to_nth_level,
        },
        btr0io::MemBtr,
        btr0merge::btr_merge_in_steps,
        btr0types::*,
    },
    buf::buf0checksum::buf_flush_init_for_writing,
    data::data0types::DTuple,
    fil::fil0types::FILL_NULL,
    fsp::fsp0fsp::fsp_validate,
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
    log::{
        log0apply::recv_apply_log_rec_body,
        log0group::LogGroupGeometry,
        log0log::Log,
        log0recovery::{
            LogFiles, RecoveryConfig, recv_recovery_from_checkpoint_start,
        },
        log0recv::recv_parse_log_rec,
        log0store::MemPageStore,
    },
    mtr::mtr0types::MlogType,
    os::os0io::default_backend,
    page::{
        page0cur::PAGE_CUR_LE,
        page0key::{page_rec_get_offsets, page_rec_prefix_to_dtuple},
        page0page::{
            page_get_high_key, page_get_infimum_rec, page_get_level,
            page_get_low_key, page_get_n_left_out, page_get_user_recs,
            page_is_unfinished, page_rec_get_next,
        },
    },
    rem::{rem0rec::rec_get_nth_field, rem0types::IndexDef},
    tests::{
        test0rules::{Plant, plant},
        test0utils::{block, kv_tuple, kv_val_field},
    },
};

/// The number of rows, and the pages of the tablespace. Pages with nested keys
/// have room for more rows.
const N_ROWS: u32 = 60;
const N_ROWS_NESTED: u32 = 156;
const N_PAGES: u32 = 256;
/// The same for the tree without crashes.
const N_ROWS_BIG: u32 = 624;
const N_PAGES_BIG: u32 = 1024;
const LOG_BUF: usize = 256 * 1024;
/// How many changes of each kind get crashes.
const OF_EACH_KIND: usize = 2;

/// Which keys the rows have.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Keys {
    /// Neighbours have nothing in common, and the keys are nearly as long as
    /// they can be. So a page may have no room for its low key.
    Different,
    /// Four digits below 5, each 700 times. So what the keys of a page have in
    /// common depends on where the page is in the tree.
    Nested,
}

/// The key and the value of the row `id`: below 256 for different keys, and
/// below 625 for nested ones.
fn row(index: &IndexDef, keys: Keys, id: u32) -> DTuple {
    let (key, len) = match keys {
        Keys::Different => {
            (vec![id as u8; 3057], if id % 2 == 0 { 900 } else { 3390 })
        }
        Keys::Nested => {
            let digits = [125, 25, 5, 1].map(|n| (id / n % 5) as u8);
            (digits.iter().flat_map(|&d| [d; 700]).collect(), 100)
        }
    };
    let mut t = kv_tuple(index, 0, Some(&vec![id as u8; len]));
    (t.fields[0].len, t.fields[0].data) = (key.len(), key);
    t
}

fn search(
    io: &mut MemBtr,
    index: &IndexDef,
    row: &DTuple,
    latch: usize,
) -> BtrCur {
    let mut cur = BtrCur::for_index(index);
    block(btr_cur_search_to_nth_level(
        io,
        index,
        0,
        row,
        PAGE_CUR_LE,
        latch,
        &mut cur,
    ))
    .unwrap();
    cur
}

/// With `in_steps`, a split isn't finished.
fn insert(
    io: &mut MemBtr,
    index: &IndexDef,
    mut row: DTuple,
    in_steps: bool,
) -> Option<UnfinishedSplit> {
    let latch = if in_steps { BTR_MODIFY_SPLIT } else { BTR_MODIFY_TREE };
    let mut cur = search(io, index, &row, latch);
    let flags = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
    block(waiting(io, |io| {
        btr_cur_pessimistic_insert(
            io, flags, &mut cur, index, &mut row, 0, &mut None, &mut None,
        )
    }))
    .unwrap();
    block(io.commit()).unwrap();
    cur.split.take()
}

fn delete(io: &mut MemBtr, index: &IndexDef, row: &DTuple, in_steps: bool) {
    let latch = if in_steps { BTR_MODIFY_LEAF } else { BTR_MODIFY_TREE };
    let mut cur = search(io, index, row, latch);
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

/// The keys and the values of the rows.
type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// What a page shows of its place in the tree.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    level: usize,
    high: Vec<u8>,
    unfinished: bool,
    low_is_cut: bool,
    n_left_out: usize,
}

/// The pages of the tree, the keys and values of its rows, and the splits that
/// aren't finished, from the leaves upwards. Without rows, the leaves are left
/// out.
struct Walk {
    pages: BTreeMap<u32, Seen>,
    rows: Rows,
    unfinished: Vec<UnfinishedSplit>,
}

fn walk(io: &mut MemBtr, index: &IndexDef, with_rows: bool) -> Walk {
    let (mut pages, mut rows) = (BTreeMap::new(), vec![]);
    let mut unfinished = vec![];
    let mut first = index.page;
    loop {
        let mut page_no = first;
        while page_no != FILL_NULL {
            let p = io.spaces.frame(SPACE, page_no).unwrap();
            let level = page_get_level(p);
            let seen = Seen {
                level,
                high: page_get_high_key(p)
                    .map_or(vec![], |k| k.bytes.to_vec()),
                unfinished: page_is_unfinished(p),
                low_is_cut: page_get_low_key(p).cut,
                n_left_out: page_get_n_left_out(p),
            };
            if seen.unfinished {
                let key = btr_page_high_key(p, index).unwrap();
                unfinished.push(UnfinishedSplit { level, key });
            }
            pages.insert(page_no, seen);
            for rec in page_get_user_recs(p).unwrap() {
                if level == 0 {
                    let key = page_rec_prefix_to_dtuple(p, rec, index, 1);
                    let offsets =
                        page_rec_get_offsets(p, rec, index, usize::MAX)
                            .unwrap();
                    let n = kv_val_field(index);
                    let val = rec_get_nth_field(p, rec, &offsets, n).unwrap();
                    rows.push((
                        key.unwrap().fields[0].data.clone(),
                        val.to_vec(),
                    ));
                }
            }
            page_no = btr_page_get_next(p);
        }
        let p = io.spaces.frame(SPACE, first).unwrap();
        if page_get_level(p) == usize::from(!with_rows)
            || page_get_level(p) == 0
        {
            unfinished.reverse();
            return Walk { pages, rows, unfinished };
        }
        let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        let offsets = page_rec_get_offsets(p, rec, index, usize::MAX).unwrap();
        first = btr_node_ptr_get_child_page_no(p, rec, &offsets).unwrap();
    }
}

/// A shift gives a page another low key. There is no room for the new one, as
/// there was none for the old one, but it has more in common with the high key.
const NO_ROOM_TWICE: &str = "shift between low keys without room";

/// What a change has done to the tree. It can be more than one thing.
fn kinds(
    old: &Walk,
    new: &Walk,
    in_steps: bool,
    finishes: bool,
) -> Vec<String> {
    let mut kinds = vec![];
    let way = if in_steps { "in steps" } else { "alone" };
    let has_split = new.pages.keys().any(|no| !old.pages.contains_key(no));
    let has_merged = old.pages.keys().any(|no| !new.pages.contains_key(no));
    if finishes {
        kinds.push("finish".to_owned());
    } else if has_split {
        kinds.push(format!("split {way}"));
    } else if has_merged {
        kinds.push(format!("merge {way}"));
    }
    let level_stays = |level: usize| {
        let of = |w: &Walk| -> BTreeSet<u32> {
            let pages = w.pages.iter().filter(|(_, s)| s.level == level);
            pages.map(|(no, _)| *no).collect()
        };
        of(old) == of(new)
    };
    // The high keys of a level only change with its pages, or in a shift.
    if new.pages.iter().any(|(no, s)| {
        s.level > 0
            && level_stays(s.level)
            && old.pages.get(no).is_some_and(|o| o.high != s.high)
    }) {
        kinds.push("shift".to_owned());
        if new.pages.iter().any(|(no, s)| {
            s.level > 0
                && level_stays(s.level)
                && s.n_left_out != old.pages[no].n_left_out
        }) {
            kinds.push("shift that changes P".to_owned());
        }
        if new.pages.iter().any(|(no, s)| {
            s.level > 0
                && s.low_is_cut
                && old.pages.get(no).is_some_and(|o| {
                    o.low_is_cut
                        && o.high == s.high
                        && o.n_left_out != s.n_left_out
                })
        }) {
            kinds.push(NO_ROOM_TWICE.to_owned());
        }
    }
    let inner = |a: &Walk, b: &Walk| {
        a.pages.iter().any(|(no, s)| {
            s.level > 0 && s.n_left_out > 0 && !b.pages.contains_key(no)
        })
    };
    if inner(new, old) {
        kinds.push("inner split with P > 0".to_owned());
    }
    if inner(old, new) {
        kinds.push("inner merge with P > 0".to_owned());
    }
    if new.pages.iter().any(|(no, s)| {
        s.low_is_cut && old.pages.get(no).is_none_or(|o| !o.low_is_cut)
    }) {
        kinds.push("low key without room".to_owned());
    }
    // A page whose split isn't finished is split again, or merged.
    if !finishes
        && old.pages.iter().any(|(no, o)| {
            o.unfinished && new.pages.get(no).is_none_or(|n| n.high != o.high)
        })
    {
        kinds.push("on an unfinished split".to_owned());
    }
    kinds
}

type Page = Box<[u8; UNIV_PAGE_SIZE]>;

/// The states of the pages after each mini-transaction that has changed them,
/// each with the number of these before it is there.
type Versions = BTreeMap<u32, Vec<(usize, Page)>>;

/// The end of each record in `group`, with the record.
fn records(group: &[u8]) -> Vec<(usize, crate::log::log0recv::MlogRecord)> {
    let (mut at, mut out) = (0, vec![]);
    while at < group.len() {
        let (rec, len) = recv_parse_log_rec(&group[at..]).unwrap();
        at += len;
        out.push((at, rec));
    }
    out
}

fn versions(image: &[u8], groups: &[Vec<u8>]) -> Versions {
    let pages = image.as_chunks::<UNIV_PAGE_SIZE>().0.iter();
    let mut out: Versions =
        (0..).zip(pages.map(|p| vec![(0, Box::new(*p))])).collect();
    for (n, group) in groups.iter().enumerate() {
        for (_, rec) in records(group) {
            if rec.ty == MlogType::MLogMultiRecEnd {
                continue;
            }
            assert_eq!(rec.space, SPACE);
            let of_page = out.get_mut(&rec.page_no).unwrap();
            if of_page.last().unwrap().0 != n + 1 {
                let last = of_page.last().unwrap().1.clone();
                of_page.push((n + 1, last));
            }
            let (_, p) = of_page.last_mut().unwrap();
            recv_apply_log_rec_body(&rec, &mut p[..]).unwrap();
        }
    }
    out
}

/// Starts the engine's recovery with a log that has the first `n` of `groups`
/// and `rest`, the beginning of the next one. Returns the file image.
async fn recover(
    versions: &Versions,
    groups: &[Vec<u8>],
    rest: &[u8],
    rng: &mut ChaCha8Rng,
) -> Result<Vec<u8>, String> {
    let dir = tempfile::tempdir().unwrap();
    let backend = default_backend();
    let geometry = LogGroupGeometry::new(2, 512 * 1024);
    let log = Log::create(&*backend, dir.path(), geometry, LOG_BUF);
    let log = log.await.unwrap();
    log.checkpoint(None, true).await.unwrap();
    // Where each mini-transaction ends. The pages from before are older.
    let mut ends: Vec<Lsn> = vec![1];
    for group in groups {
        let end = log.append_with(group, |r| r.end_lsn);
        ends.push(end);
    }
    let start = log.get_lsn();
    if !rest.is_empty() {
        log.append(rest);
    }
    log.flush_up_to(log.get_lsn()).await.unwrap();
    drop(log);

    let store = MemPageStore::new();
    store.create_space(SPACE, N_PAGES);
    for (no, of_page) in versions {
        let n = of_page.partition_point(|(n, _)| *n <= groups.len());
        let (n, page) = &of_page[rng.random_range(..n)];
        if page.iter().any(|&b| b != 0) {
            let mut page = page.clone();
            buf_flush_init_for_writing(&mut page, ends[*n], true);
            store.put_page(SPACE, *no, &page[..]);
        }
    }
    let files = LogFiles::open(&*backend, dir.path(), 2).await.unwrap();
    let cfg = RecoveryConfig::new(LOG_BUF, 0);
    let recovery = recv_recovery_from_checkpoint_start(files, &store, &cfg)
        .await
        .map_err(|e| format!("the recovery fails: {e:?}"))?;
    let (_log, report) = recovery
        .finish(&store)
        .await
        .map_err(|e| format!("the recovery fails: {e:?}"))?;
    if report.found_corrupt_log {
        return Err("the log is damaged".into());
    }
    if !groups.is_empty() && report.recovered_lsn != start {
        return Err(format!(
            "recovered up to {} and not {start}",
            report.recovered_lsn
        ));
    }
    let mut image = vec![];
    for no in 0..N_PAGES {
        let page = store.page(SPACE, no);
        image.extend_from_slice(
            &page.map_or([0; UNIV_PAGE_SIZE], |page| *page),
        );
    }
    Ok(image)
}

/// Checks a tree and its space, and returns its rows.
fn check(io: &mut MemBtr, index: &IndexDef) -> Result<Rows, String> {
    block(btr_validate_index(io, index))?;
    block(io.commit()).unwrap();
    fsp_validate(io, SPACE).map_err(|e| format!("space: {e:?}"))?;
    block(io.commit()).unwrap();
    Ok(walk(io, index, true).rows)
}

/// A crash after each record of `groups`, the log of a change of the tree in
/// `image`. Returns the number of crashes.
fn crash_after_each_record(
    index: &IndexDef,
    image: &[u8],
    groups: &[Vec<u8>],
    [before, after]: [&Walk; 2],
    rng: &mut ChaCha8Rng,
) -> Result<usize, String> {
    let versions = versions(image, groups);
    // Where the log ends: complete groups, and the records after them.
    let mut cuts = vec![(0, 0)];
    for (n, group) in groups.iter().enumerate() {
        cuts.extend(records(group).into_iter().map(|(end, _)| {
            if end == group.len() { (n + 1, 0) } else { (n, end) }
        }));
    }
    let n_cuts = cuts.len();
    let mut is_done = false;
    for (nth, (n, rest)) in cuts.into_iter().enumerate() {
        let place = |e: String| {
            format!("crash after {nth} of {} records: {e}", n_cuts - 1)
        };
        let rest = groups.get(n).map_or(&[][..], |g| &g[..rest]);
        let image = block(recover(&versions, &groups[..n], rest, rng))
            .map_err(place)?;
        let mut io = MemBtr::new();
        io.spaces.load_space(SPACE, &image);
        let rows = check(&mut io, index).map_err(place)?;
        // The rows change once, in one mini-transaction.
        is_done |= rows != before.rows;
        let want = if is_done { after } else { before };
        if rows != want.rows || n == 0 && is_done {
            return Err(place("wrong rows".into()));
        }
        // Others finish what was left behind.
        for split in walk(&mut io, index, true).unfinished {
            block(btr_blink_finish_all(&mut io, index, split)).unwrap();
            block(io.commit()).unwrap();
        }
        let e = |e| place(format!("after the splits are finished: {e}"));
        if check(&mut io, index).map_err(e)? != rows {
            return Err(place("finishing a split changes the rows".into()));
        }
        if !walk(&mut io, index, true).unfinished.is_empty() {
            return Err(place("a split can't be finished".into()));
        }
    }
    if before.rows != after.rows && !is_done {
        return Err("the change isn't in the log".into());
    }
    Ok(n_cuts)
}

/// A tree grows and shrinks three times. Returns how many changes there were of
/// each kind: with `crashes`, only those that had crashes.
fn run(
    keys: Keys,
    crashes: bool,
    seed: u64,
) -> Result<BTreeMap<String, usize>, String> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (n_rows, n_pages) = match (crashes, keys) {
        (true, Keys::Different) => (N_ROWS, N_PAGES),
        (true, Keys::Nested) => (N_ROWS_NESTED, N_PAGES),
        (false, _) => (N_ROWS_BIG, N_PAGES_BIG),
    };
    // The small tree has rows from everywhere, too.
    let step = if keys == Keys::Nested { N_ROWS_BIG / n_rows } else { 1 };
    let (mut io, index) = new_prefix_tree_of(true, true, n_pages);
    let io = &mut io;
    let mut unfinished: Vec<UnfinishedSplit> = vec![];
    let mut tested = BTreeMap::new();
    let mut n_crashes = 0;
    for round in 0..3 {
        let mut ids: Vec<u32> = (1..=n_rows).collect();
        ids.shuffle(&mut rng);
        let inserts = ids.into_iter().map(|id| (true, id));
        // From one end or the middle, inner pages run out of node pointers.
        let deletes: Vec<u32> = match round {
            0 => (1..=n_rows).collect(),
            1 => (1..=n_rows).rev().collect(),
            _ => (n_rows / 2..=n_rows).chain((1..n_rows / 2).rev()).collect(),
        };
        let deletes = deletes.into_iter().map(|n| (false, n));
        let changes: Vec<_> = inserts.chain(deletes).collect();
        for (nth, (grows, n)) in changes.into_iter().enumerate() {
            let id = n * step;
            if nth % 50 == 0 {
                check(io, &index)?;
            }
            // The change, and sometimes a split that is finished later.
            let finish_first = unfinished.len() > 3 || rng.random_bool(0.3);
            for finishes in [true, false] {
                if finishes && (!finish_first || unfinished.is_empty()) {
                    continue;
                }
                let in_steps = rng.random_bool(0.5);
                let image = crashes.then(|| io.spaces.image(SPACE).unwrap());
                let before = walk(io, &index, crashes);
                io.spaces.committed.clear();
                if finishes {
                    let at = rng.random_range(..unfinished.len());
                    let split = unfinished.swap_remove(at);
                    let more = btr_blink_finish(io, &index, &split);
                    block(io.commit()).unwrap();
                    unfinished.extend(more.unwrap());
                } else if grows {
                    let row = row(&index, keys, id);
                    unfinished.extend(insert(io, &index, row, in_steps));
                } else {
                    delete(io, &index, &row(&index, keys, id), in_steps);
                }
                let groups = std::mem::take(&mut io.spaces.committed);
                let after = walk(io, &index, crashes);
                let kinds = kinds(&before, &after, in_steps, finishes);
                let Some(image) = image else {
                    for kind in kinds {
                        *tested.entry(kind).or_default() += 1;
                    }
                    continue;
                };
                if kinds
                    .iter()
                    .all(|k| tested.get(k).is_some_and(|n| *n >= OF_EACH_KIND))
                {
                    continue;
                }
                n_crashes += crash_after_each_record(
                    &index,
                    &image,
                    &groups,
                    [&before, &after],
                    &mut rng,
                )
                .map_err(|e| format!("row {id}, {kinds:?}: {e}"))?;
                for kind in kinds {
                    *tested.entry(kind).or_default() += 1;
                }
            }
        }
        while let Some(split) = unfinished.pop() {
            block(btr_blink_finish_all(io, &index, split)).unwrap();
            block(io.commit()).unwrap();
        }
        check(io, &index)?;
    }
    println!("{keys:?}: {n_crashes} crashes, {tested:?}");
    Ok(tested)
}

/// Changes of inner pages whose node pointers leave something out.
const OF_INNER_PAGES: [&str; 3] = [
    "inner split with P > 0",
    "inner merge with P > 0",
    "shift that changes P",
];

/// Inner pages are split and merged, and give each other node pointers, while
/// these leave out more or less of their keys. There are no crashes.
#[test]
fn inner_pages_leave_out_more_or_less() {
    let seen = run(Keys::Nested, false, 1).unwrap();
    for kind in OF_INNER_PAGES {
        assert!(seen.contains_key(kind), "no {kind}: {seen:?}");
    }
}

/// The right page still leaves out what it had in common with its old low key.
#[test]
fn a_shift_that_keeps_the_low_key_is_found() {
    plant(Some(Plant::ShiftKeepsLowKey));
    let run = || run(Keys::Nested, false, 1);
    let found = std::panic::catch_unwind(run);
    plant(None);
    assert!(!matches!(found, Ok(Ok(_))));
}

#[rstest]
fn crashes_inside_splits_merges_and_shifts(
    #[values(Keys::Different, Keys::Nested)] keys: Keys,
) {
    let tested = run(keys, true, 1).unwrap();
    let mut want = vec![
        "split in steps",
        "split alone",
        "finish",
        "merge in steps",
        "merge alone",
        "shift",
        "on an unfinished split",
    ];
    want.extend(match keys {
        Keys::Different => &["low key without room"][..],
        Keys::Nested => &OF_INNER_PAGES[..],
    });
    for kind in want {
        assert!(tested.contains_key(kind), "no {kind}: {tested:?}");
    }
}

/// Without a crash, this mistake can't be seen when all splits are finished.
#[test]
fn a_low_key_that_comes_late_is_found() {
    plant(Some(Plant::LowKeyWhenFinished));
    let found = run(Keys::Nested, true, 1);
    plant(None);
    let e = found.expect_err("the mistake is not found");
    assert!(e.contains("crash after") && e.contains("low key"), "{e}");
}

/// The first bytes and the length of the first key on each leaf, for
/// [`a_shift_between_low_keys_without_room`]. They are also the keys of the
/// node pointers.
const FIRST_KEYS: [(&[u8], usize); 14] = [
    // These fill an inner page. There is no room for a high key of 600 bytes.
    (&[0, 0], 100),
    (&[0, 1], 3000),
    (&[0, 2], 3000),
    (&[0, 3], 3000),
    (&[0, 4], 3000),
    (&[0, 5], 1400),
    (&[0, 6], 2700),
    // So the next page begins here. With its high key, the last one, it has
    // about 400 bytes left.
    (&[0, 7], 10),
    (&[1], 600),
    (&[2, 1], 3000),
    (&[2, 2], 3050),
    (&[2, 3], 3050),
    (&[2, 4], 3050),
    (&[2, 5], 3000),
];

/// An inner page gives its first two node pointers to its left neighbour. Then
/// its low key has 600 bytes, and after that 3,000. It has no room for either,
/// but only the second one begins like its high key, so that its records leave
/// out one byte more, although the high key and the flags stay as they are.
#[test]
fn a_shift_between_low_keys_without_room() {
    let (mut io, index) = new_prefix_tree_of(true, true, N_PAGES);
    let io = &mut io;
    // Two of these rows fill a leaf.
    let row = |(head, len): (&[u8], usize), last| {
        let mut key = head.to_vec();
        key.resize(len - 1, 5);
        key.push(last);
        let mut t = kv_tuple(&index, 0, Some(&vec![1; 6400 - len]));
        (t.fields[0].len, t.fields[0].data) = (key.len(), key);
        t
    };
    let rows: Vec<_> =
        FIRST_KEYS.iter().flat_map(|&f| [row(f, 1), row(f, 2)]).collect();
    for row in &rows {
        assert!(insert(io, &index, row.clone(), false).is_none());
    }
    check(io, &index).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let mut n_found = 0;
    for row in &rows {
        let image = io.spaces.image(SPACE).unwrap();
        let before = walk(io, &index, true);
        io.spaces.committed.clear();
        delete(io, &index, row, false);
        let groups = std::mem::take(&mut io.spaces.committed);
        let after = walk(io, &index, true);
        check(io, &index).unwrap();
        let kinds = kinds(&before, &after, false, false);
        if kinds.iter().any(|k| k == NO_ROOM_TWICE) {
            let walks = [&before, &after];
            crash_after_each_record(&index, &image, &groups, walks, &mut rng)
                .unwrap();
            n_found += 1;
        }
    }
    assert_eq!(n_found, 1);
}
