//! Merging the insert buffer: on page read (the pool's read hook), by
//! contraction (background and shutdown), on page creation and for a
//! discarded tablespace; and across a crash. The secondary index after
//! the merge holds what it would hold had nothing been buffered.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use proptest::prelude::*;
use rstest::rstest;
use tokio::time::timeout;

use crate::{
    btr::{
        btr0btr::{btr_validate_index, frame, frame_mut},
        btr0cur::{
            BtrCur, InsertResult, btr_cur_optimistic_insert,
            btr_cur_optimistic_update, btr_cur_search_to_nth_level,
        },
        btr0pcur::BtrPcur,
        btr0types::*,
        btr0upd::{Upd, UpdField},
    },
    buf::pool::{BufferPool, PoolImpl},
    fil::fil0types::FilType,
    fsp::{fsp0io::FspIo, fsp0types::FSP_IBUF_BITMAP_OFFSET},
    fut::fut0fut::waiting,
    ibuf::{
        Ibuf,
        ibuf0bitmap::{
            ibuf_index_page_calc_free, ibuf_index_page_calc_free_from_bits,
            ibuf_try_latch_bitmap_page,
        },
        ibuf0ibuf::mtr_on,
        ibuf0ibuf_tests::{
            SP, bits, check_sizes, cold_db, cold_db_with, ibuf_contents,
            sec_index, sec_insert, val,
        },
        ibuf0merge::{RECOVERY_NO_IBUF_MERGE, insert_to_index_page},
        ibuf0types::*,
    },
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
    mtr::mtr0env::{PageEnv, PoolStack},
    page::page0cur::PAGE_CUR_LE,
    page::page0key::page_rec_prefix_to_dtuple,
    page::page0page::{
        page_create_prefix_logged, page_get_max_insert_size_after_reorganize,
        page_get_n_recs, page_rec_is_user_rec, page_set_index_id_logged,
        page_set_level_logged,
    },
    rem::rem0types::{DICT_NORMALIZED, DICT_PREFIX_PAGES, IndexDef},
    srv::PageFormat,
    tests::{
        test0event::{MergedEntryDeleted, Recorder},
        test0pool::{PoolFixture, PoolOpts, pool_from_env},
        test0utils::kv_tuple,
    },
};

/// The rows of the secondary index in order, and its leaves. Reading
/// the leaves merges what is buffered for them.
pub(crate) async fn scan(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
) -> (Vec<(u32, Vec<u8>)>, Vec<PageId>) {
    let mut mtr = stack.mtr().await.unwrap();
    let mut pcur = BtrPcur::new(index);
    pcur.open_at_index_side(&mut mtr, true, index, BTR_SEARCH_LEAF)
        .await
        .unwrap();
    let mut rows = vec![];
    let mut leaves = vec![pcur.page()];
    while pcur.move_to_next(&mut mtr).await.unwrap() {
        if *leaves.last().unwrap() != pcur.page() {
            leaves.push(pcur.page());
        }
        if !page_rec_is_user_rec(pcur.rec()) {
            continue;
        }
        let p = frame(&mtr, pcur.page()).unwrap();
        let entry =
            page_rec_prefix_to_dtuple(p, pcur.rec(), index, 2).unwrap();
        let [k, v] = [0, 1].map(|i| entry.fields[i].data.clone());
        rows.push((u32::from_be_bytes(k.try_into().unwrap()), v));
    }
    mtr.commit().await.unwrap();
    (rows, leaves)
}

/// `rows == want`, reporting the difference briefly.
pub(crate) fn assert_same(rows: &[(u32, Vec<u8>)], want: &[(u32, Vec<u8>)]) {
    if rows == want {
        return;
    }
    let brief = |r: &[(u32, Vec<u8>)]| -> BTreeSet<(u32, usize)> {
        r.iter().map(|(k, v)| (*k, v.len())).collect()
    };
    let (a, b) = (brief(rows), brief(want));
    let first = rows.iter().zip(want).position(|(x, y)| x != y);
    panic!(
        "rows {} want {}; extra {:?}; missing {:?}; first difference at {:?}: {:?} vs {:?}",
        rows.len(),
        want.len(),
        a.difference(&b).collect::<Vec<_>>(),
        b.difference(&a).collect::<Vec<_>>(),
        first,
        first.map(|i| (rows[i].0, rows[i].1.len())),
        first.map(|i| (want[i].0, want[i].1.len())),
    );
}

/// `rows` in byte order (the index orders the values by their
/// collation).
pub(crate) fn sorted(rows: &[(u32, Vec<u8>)]) -> Vec<(u32, Vec<u8>)> {
    let mut v = rows.to_vec();
    v.sort();
    v
}

/// The rows a cold database of `n` entries holds after `inserts`.
fn expected(n: u32, inserts: &[(u32, usize)]) -> Vec<(u32, Vec<u8>)> {
    let mut rows: Vec<(u32, Vec<u8>)> =
        (0..n).map(|i| (i * 2, val(i * 2, 120))).collect();
    rows.extend(inserts.iter().map(|&(k, len)| (k, val(k, len))));
    rows.sort();
    rows
}

/// Every leaf has a clear BUFFERED bit and FREE bits equal to its free
/// space; the insert buffer is empty.
pub(crate) async fn check_merged(
    stack: &Arc<PoolStack>,
    ibuf: &Ibuf,
    index: &IndexDef,
    leaves: &[PageId],
) {
    for &leaf in leaves {
        assert_eq!(bits(stack, leaf, IBUF_BITMAP_BUFFERED).await, 0, "{leaf}");
        let mut mtr = mtr_on(stack);
        crate::fut::fut0fut::FilePages::latch_page(
            &mut mtr,
            leaf,
            crate::btr::btr0io::PageLatch::S,
        )
        .await
        .unwrap();
        let free = ibuf_index_page_calc_free(frame(&mtr, leaf).unwrap());
        mtr.commit().await.unwrap();
        assert!(bits(stack, leaf, IBUF_BITMAP_FREE).await <= free, "{leaf}");
    }
    assert!(ibuf_contents(stack, ibuf).await.0.is_empty());
    let mut mtr = mtr_on(stack);
    btr_validate_index(&mut mtr, index).await.unwrap();
    btr_validate_index(&mut mtr, ibuf.index()).await.unwrap();
    mtr.commit().await.unwrap();
    check_sizes(stack, ibuf).await;
}

pub(crate) async fn started(fx: &PoolFixture) -> std::sync::Arc<Ibuf> {
    let ibuf =
        Ibuf::init_at_db_start(&fx.stack, IbufUse::Insert).await.unwrap();
    ibuf.install().unwrap();
    ibuf.set_merge_enabled(true);
    ibuf
}

/// Buffers `keys` (value length 200); returns those buffered.
async fn buffer(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
    keys: impl Iterator<Item = u32>,
) -> Vec<u32> {
    let mut out = vec![];
    for k in keys {
        if sec_insert(stack, index, k, 200, true).await {
            out.push(k);
        }
    }
    out
}

/// Inserts `(k, val(k, 30))` only if the insert buffer takes it.
async fn ibuf_only_insert(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
    k: u32,
) -> bool {
    let v = val(k, 30);
    let entry = crate::tests::test0utils::kv_tuple(index, k, Some(&v));
    let mut cur = crate::btr::btr0cur::BtrCur::for_index(index);
    cur.thr_trx_id = Some(crate::innodb::innodb0types::TrxId(5));
    let mode = BTR_MODIFY_LEAF | BTR_INSERT;
    let env = PageEnv::from(stack.clone());
    let step = env.step(|io| {
        crate::btr::btr0cur::btr_cur_try_search(
            io,
            index,
            &entry,
            crate::page::page0cur::PAGE_CUR_LE,
            mode,
            &mut cur,
        )
    });
    step.await.unwrap();
    cur.flag == BtrCurFlag::InsertToIbuf
}

/// Buffers small entries for `keys` with merges held back, never
/// inserting into a leaf (those the searches read stay resident and
/// unmerged), so that they stay in the insert buffer. Returns the keys
/// buffered.
async fn buffer_unmerged(
    stack: &Arc<PoolStack>,
    ibuf: &Ibuf,
    index: &IndexDef,
    keys: impl Iterator<Item = u32>,
) -> Vec<u32> {
    ibuf.set_hold_merges(true);
    let mut out = vec![];
    for k in keys {
        if ibuf_only_insert(stack, index, k).await {
            out.push(k);
        }
    }
    // Pages that got too full are still being read, and would be merged.
    stack.pool.wait_io_idle().await;
    ibuf.set_hold_merges(false);
    assert_eq!(ibuf_contents(stack, ibuf).await.0.len(), out.len());
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_a_page_merges_its_entries() {
    // An entry doesn't say that the keys of a truncated page are normalised.
    let truncated = PageFormat::Truncated.index_type() | DICT_NORMALIZED;
    for (imp, index) in [
        (PoolImpl::Hash, sec_index(false)),
        (PoolImpl::VmCache, sec_index(true)),
        (PoolImpl::Hash, IndexDef { type_: truncated, ..sec_index(true) }),
    ] {
        let n = 3000;
        let (fx, index) = cold_db_with(imp, index, n, 256).await;
        let ibuf = started(&fx).await;
        let keys: Vec<u32> =
            (0..1500u32).map(|i| (i * 7919 % 1500) * 4 + 1).collect();
        let buffered = buffer(&fx.stack, &index, keys.iter().copied()).await;
        assert!(buffered.len() > 100, "{}", buffered.len());
        let before = ibuf.data();
        assert!(!before.empty);
        // A full scan reads every leaf; the read hook merges.
        let (rows, leaves) = scan(&fx.stack, &index).await;
        let inserts: Vec<(u32, usize)> =
            keys.iter().map(|&k| (k, 200)).collect();
        assert_eq!(sorted(&rows), expected(n, &inserts));
        check_merged(&fx.stack, &ibuf, &index, &leaves).await;
        let after = ibuf.data();
        assert_eq!(after.n_merged_recs, buffered.len() as u64);
        assert!(after.n_merges > 0);
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

/// A merge deletes an entry with all of the insert buffer latched only if its
/// tree can lose a page. A leaf that is less than half full isn't enough for
/// that: mostly its sibling has no room.
#[tokio::test]
async fn only_deletes_that_may_free_a_page_need_the_whole_tree() {
    let events = Recorder::default();
    let _listening = events.listen();
    let n = 9000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let keys = (0..n).map(|i| (i * 7919 % n) * 2 + 1);
    let keys = buffer_unmerged(&fx.stack, &ibuf, &index, keys).await;
    let size = ibuf.data().size;
    assert!(size >= 10, "{size}");
    ibuf.shutdown_merge(200).await.unwrap();
    let (rows, leaves) = scan(&fx.stack, &index).await;
    let inserts: Vec<_> = keys.iter().map(|&k| (k, 30)).collect();
    assert_same(&sorted(&rows), &expected(n, &inserts));
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    let trace = events.trace();
    let whole_tree = trace.all::<MergedEntryDeleted>().count();
    assert!(whole_tree <= 2 * size, "{whole_tree} of {} {size}", keys.len());
    ibuf.uninstall();
    fx.shutdown().await;
}

/// In the prefix format a leaf can be empty when its entries are merged.
/// They used to be thrown away, as for a page with other fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_leaf_with_prefixes_takes_entries() {
    let (fx, index) =
        cold_db_with(pool_from_env(), sec_index(true), 0, 256).await;
    let page = index.root_page_id();
    let mut mtr = mtr_on(&fx.stack);
    crate::fut::fut0fut::FilePages::latch_page(
        &mut mtr,
        page,
        crate::btr::btr0io::PageLatch::X,
    )
    .await
    .unwrap();
    frame_mut(&mut mtr, page).unwrap().redo(|p, r| {
        page_create_prefix_logged(p, r).unwrap();
        page_set_level_logged(p, 0, r);
        page_set_index_id_logged(p, index.id, r);
    });
    let v = val(7, 30);
    let entry = crate::tests::test0utils::kv_tuple(&index, 7, Some(&v));
    insert_to_index_page(&mut mtr, page, &entry, &index).unwrap();
    assert_eq!(page_get_n_recs(frame(&mtr, page).unwrap()), 1);
    mtr.commit().await.unwrap();
    drop(mtr);
    fx.shutdown().await;
}

/// Many short entries for a leaf that has just the room its bits promise:
/// all of them fit when they are merged. An entry needs up to 1.5 bytes of
/// the directory in the prefix format, instead of 0.5.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_entries_fit_where_the_bits_promise_room() {
    for type_ in [0, DICT_PREFIX_PAGES | DICT_NORMALIZED] {
        let n = 300;
        let index = IndexDef { type_, ..sec_index(true) };
        let (fx, index) = cold_db_with(pool_from_env(), index, n, 256).await;
        let leaf = *scan(&fx.stack, &index).await.1.last().unwrap();
        let mut inserts = vec![];
        loop {
            let mut mtr = mtr_on(&fx.stack);
            crate::fut::fut0fut::FilePages::latch_page(
                &mut mtr,
                leaf,
                crate::btr::btr0io::PageLatch::S,
            )
            .await
            .unwrap();
            let p = frame(&mtr, leaf).unwrap();
            let room = page_get_max_insert_size_after_reorganize(p, 1);
            mtr.commit().await.unwrap();
            let more =
                room.checked_sub(ibuf_index_page_calc_free_from_bits(3));
            let more = more.expect("the leaf is too full");
            if more < 25 {
                break;
            }
            let (k, len) =
                (2 * n + inserts.len() as u32, (more - 20).min(200));
            assert!(!sec_insert(&fx.stack, &index, k, len, false).await);
            inserts.push((k, len));
        }
        let (dir, spaces, _) = fx.shutdown().await;
        let opts = PoolOpts::new(pool_from_env(), 256);
        let (fx, _) = PoolFixture::open(dir, &spaces, &opts).await.unwrap();
        let ibuf = started(&fx).await;
        assert_eq!(bits(&fx.stack, leaf, IBUF_BITMAP_FREE).await, 3);
        // The first one that isn't buffered reads the leaf.
        for k in 3 * n.. {
            inserts.push((k, 0));
            if !sec_insert(&fx.stack, &index, k, 0, true).await {
                break;
            }
        }
        assert!(ibuf.data().n_inserts > 100, "{:?}", ibuf.data());
        let (rows, leaves) = scan(&fx.stack, &index).await;
        assert_same(&sorted(&rows), &expected(n, &inserts));
        check_merged(&fx.stack, &ibuf, &index, &leaves).await;
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

/// An insert can take the place of a deleted entry with the same key whose
/// value was shorter, for example without spaces at its end. The leaf then has
/// less room than before, and its bits must not promise more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn updates_that_need_room_lower_the_bits() {
    let n = 300;
    let (fx, index) =
        cold_db_with(pool_from_env(), sec_index(true), n, 256).await;
    let mut lowered = 0;
    for k in (0..2 * n).step_by(2) {
        let mut mtr = fx.stack.mtr().await.unwrap();
        let entry = kv_tuple(&index, k, Some(&val(k, 120)));
        let mut cur = BtrCur::for_index(&index);
        btr_cur_search_to_nth_level(
            &mut mtr,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )
        .await
        .unwrap();
        let mut longer = val(k, 120);
        longer.resize(200, b' ');
        let update = Upd {
            info_bits: 0,
            fields: vec![UpdField {
                field_no: 1,
                new_val: kv_tuple(&index, k, Some(&longer)).fields[1].clone(),
                orig_len: 0,
            }],
        };
        let flags =
            BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
        waiting(&mut mtr, |io| {
            btr_cur_optimistic_update(
                io, flags, &mut cur, &index, &update, 0, &mut None,
            )
        })
        .await
        .unwrap();
        mtr.commit().await.unwrap();
        drop(mtr);
        for leaf in scan(&fx.stack, &index).await.1 {
            let mut mtr = mtr_on(&fx.stack);
            crate::fut::fut0fut::FilePages::latch_page(
                &mut mtr,
                leaf,
                crate::btr::btr0io::PageLatch::S,
            )
            .await
            .unwrap();
            let free = ibuf_index_page_calc_free(frame(&mtr, leaf).unwrap());
            mtr.commit().await.unwrap();
            let bits = bits(&fx.stack, leaf, IBUF_BITMAP_FREE).await;
            assert!(bits <= free, "{leaf} after {k}: {bits} > {free}");
            lowered += usize::from(free < 3);
        }
    }
    assert!(lowered > 0);
    fx.shutdown().await;
}

/// An insert that must lower the free bits, but can't read the bitmap page,
/// leaves the leaf as it was. Otherwise the bits would promise the room that
/// it took, and a buffered entry would be lost. The engine goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_insert_that_cannot_lower_the_bits_changes_nothing() {
    let n = 300;
    let (fx, index) =
        cold_db_with(pool_from_env(), sec_index(true), n, 256).await;
    let bitmap = PageId { space_id: SP, page_no: FSP_IBUF_BITMAP_OFFSET };
    let damaged = [0xAB; UNIV_PAGE_SIZE];
    fx.stack.env.fil.write_page(bitmap, &damaged).await.unwrap();
    let mut inserts = vec![];
    // Until the last leaf has less room than its bits say.
    for k in 2 * n.. {
        let mut mtr = fx.stack.mtr().await.unwrap();
        let mut entry = kv_tuple(&index, k, Some(&val(k, 200)));
        let mut cur = BtrCur::for_index(&index);
        btr_cur_search_to_nth_level(
            &mut mtr,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )
        .await
        .unwrap();
        let flags = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG;
        let r = waiting(&mut mtr, |io| {
            btr_cur_optimistic_insert(
                io, flags, &mut cur, &index, &mut entry, 0, &mut None,
                &mut None,
            )
        })
        .await;
        let is_changed = mtr.has_modifications();
        mtr.commit().await.unwrap();
        if let Err(e) = r {
            assert_eq!((e, is_changed), (DbErr::Corruption, false));
            break;
        }
        assert!(matches!(r, Ok(InsertResult::Inserted(_))));
        inserts.push((k, 200));
    }
    let rows = scan(&fx.stack, &index).await.0;
    assert_same(&sorted(&rows), &expected(n, &inserts));
    assert!(!fx.stack.env.has_stopped());
    fx.shutdown().await;
}

/// An insert buffer that is far beyond its maximum size takes nothing more.
/// The insert that finds it so wakes the background merge, which makes it small
/// enough. No row is lost.
#[tokio::test(start_paused = true)]
async fn a_full_insert_buffer_is_contracted_at_once() {
    let n = 9000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let mut keys = (0..n).map(|i| (i * 7919 % n) * 2 + 1).step_by(3);
    let mut inserts = vec![];
    let limit = 2 + IBUF_CONTRACT_DO_NOT_INSERT;
    ibuf.set_max_size(1000);
    // The insert below merges the entries of its own page. That is not enough.
    while ibuf.data().size < limit + 5 {
        let k = keys.next().expect("the insert buffer doesn't grow");
        sec_insert(&fx.stack, &index, k, 200, true).await;
        inserts.push((k, 200));
    }
    ibuf.set_max_size(2);
    let bg = ibuf.spawn_background(Arc::new(AtomicU64::new(200)));
    // Its next turn comes in a second.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(ibuf.data().size >= limit + 5);
    let k = keys.next().unwrap();
    assert!(!sec_insert(&fx.stack, &index, k, 200, true).await);
    inserts.push((k, 200));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let d = ibuf.data();
    assert!(d.size < limit && d.n_merged_recs > 0, "{d:?}");
    for k in keys {
        sec_insert(&fx.stack, &index, k, 200, true).await;
        inserts.push((k, 200));
    }
    bg.stop().await.unwrap();

    let (rows, leaves) = scan(&fx.stack, &index).await;
    assert_same(&sorted(&rows), &expected(n, &inserts));
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// An insert buffer that is a bit over its maximum size still takes entries,
/// but one that needs a new page wakes the background merge.
#[tokio::test(start_paused = true)]
async fn an_insert_buffer_over_its_size_stops_growing() {
    let n = 9000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let keys: Vec<u32> =
        (0..n).map(|i| (i * 7919 % n) * 2 + 1).step_by(3).collect();
    ibuf.set_max_size(2);
    let limit = 2 + IBUF_CONTRACT_DO_NOT_INSERT;
    // It merges only a few pages each time.
    let bg = ibuf.spawn_background(Arc::new(AtomicU64::new(1)));
    let (mut largest, mut refused) = (0, 0);
    for &k in &keys {
        // At this size it takes nothing.
        refused += usize::from(ibuf.data().size >= limit);
        sec_insert(&fx.stack, &index, k, 200, true).await;
        largest = largest.max(ibuf.data().size);
        // It doesn't wait for the merges.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    bg.stop().await.unwrap();
    // An insert just below the limit can still split a page.
    assert!(largest <= limit, "{largest} pages");
    // With one merge a second, it reaches the limit again and again.
    assert!(refused < 5, "{refused} entries came at the limit");

    let (rows, leaves) = scan(&fx.stack, &index).await;
    let inserts: Vec<_> = keys.iter().map(|&k| (k, 200)).collect();
    assert_same(&sorted(&rows), &expected(n, &inserts));
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// If nothing merges, the insert buffer grows up to its limit and then refuses
/// entries. Those rows go to their leaves, and none is lost.
#[tokio::test]
async fn an_insert_buffer_without_merges_has_a_limit() {
    let n = 9000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let keys: Vec<u32> =
        (0..n).map(|i| (i * 7919 % n) * 2 + 1).step_by(3).collect();
    ibuf.set_max_size(2);
    let limit = 2 + IBUF_CONTRACT_DO_NOT_INSERT;
    let (mut largest, mut refused) = (0, 0);
    for &k in &keys {
        let is_full = ibuf.data().size >= limit;
        let buffered = sec_insert(&fx.stack, &index, k, 200, true).await;
        assert!(!(is_full && buffered), "{:?}", ibuf.data());
        refused += usize::from(is_full);
        largest = largest.max(ibuf.data().size);
    }
    assert_eq!(largest, limit);
    assert!(refused > 0);

    let (rows, leaves) = scan(&fx.stack, &index).await;
    let inserts: Vec<_> = keys.iter().map(|&k| (k, 200)).collect();
    assert_same(&sorted(&rows), &expected(n, &inserts));
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// The background merge follows a change of `io_capacity`.
#[tokio::test(start_paused = true)]
async fn a_higher_io_capacity_speeds_up_the_background() {
    let n = 9000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let keys = (0..n).map(|i| (i * 7919 % n) * 2 + 1).step_by(8);
    ibuf.set_max_size(1000);
    buffer(&fx.stack, &index, keys).await;
    let io_capacity = Arc::new(AtomicU64::new(1));
    let bg = ibuf.spawn_background(io_capacity.clone());
    let merged = || ibuf.data().n_merges;
    let start = merged();
    while merged() == start {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    io_capacity.store(100_000, Ordering::Relaxed);
    // One batch a second would need more than ten seconds.
    let all = async {
        while !ibuf.data().empty {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let r = tokio::time::timeout(Duration::from_secs(6), all).await;
    assert!(r.is_ok(), "{:?}", ibuf.data());
    bg.stop().await.unwrap();
    ibuf.uninstall();
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_merge_and_background_empty_the_insert_buffer() {
    let n = 3000;
    let (fx, index) = cold_db(pool_from_env(), true, n, 256).await;
    let ibuf = started(&fx).await;
    let keys: Vec<u32> =
        (0..1200u32).map(|i| (i * 7919 % 1200) * 4 + 3).collect();
    let held =
        buffer_unmerged(&fx.stack, &ibuf, &index, keys.iter().copied()).await;
    assert!(held.len() > 50, "{}", held.len());
    // Merges disabled: the contraction does nothing.
    ibuf.set_merge_enabled(false);
    assert_eq!(ibuf.shutdown_merge(200).await.unwrap(), 0);
    assert_eq!(ibuf_contents(&fx.stack, &ibuf).await.0.len(), held.len());
    ibuf.set_merge_enabled(true);
    let merged = ibuf.shutdown_merge(200).await.unwrap();
    assert!(merged > 0);
    assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    assert!(ibuf.data().empty);

    // The background task merges what is buffered next.
    let more: Vec<u32> =
        (0..800u32).map(|i| (i * 7919 % 800) * 4 + 4801).collect();
    let b2 = buffer(&fx.stack, &index, more.iter().copied()).await;
    assert!(!b2.is_empty());
    let bg = ibuf.spawn_background(Arc::new(AtomicU64::new(200)));
    for _ in 0..600 {
        if ibuf_contents(&fx.stack, &ibuf).await.0.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    bg.stop().await.unwrap();
    assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    let (rows, leaves) = scan(&fx.stack, &index).await;
    let inserts: Vec<(u32, usize)> = held
        .iter()
        .map(|&k| (k, 30))
        .chain(more.iter().map(|&k| (k, 200)))
        .collect();
    assert_eq!(sorted(&rows), expected(n, &inserts));
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_recovery_and_disabled_merges_leave_entries() {
    let (fx, index) = cold_db(pool_from_env(), false, 2000, 256).await;
    let ibuf = started(&fx).await;
    let c = buffer_unmerged(
        &fx.stack,
        &ibuf,
        &index,
        (0..600u32).map(|i| (i * 7919 % 600) * 4 + 1),
    )
    .await
    .len();
    assert!(c > 50, "{c}");
    // Pages read with merges disabled, or with force_recovery >= 4, are
    // not merged; the contraction does nothing.
    ibuf.set_merge_enabled(false);
    let (rows, _) = scan(&fx.stack, &index).await;
    assert_eq!(rows.len(), 2000);
    ibuf.set_merge_enabled(true);
    ibuf.set_force_recovery(RECOVERY_NO_IBUF_MERGE);
    let (rows, _) = scan(&fx.stack, &index).await;
    assert_eq!(rows.len(), 2000);
    assert_eq!(ibuf.shutdown_merge(200).await.unwrap(), 0);
    assert_eq!(ibuf_contents(&fx.stack, &ibuf).await.0.len(), c);
    // Then the contraction merges the resident pages too.
    ibuf.set_force_recovery(0);
    ibuf.shutdown_merge(200).await.unwrap();
    let (rows, leaves) = scan(&fx.stack, &index).await;
    assert_eq!(rows.len(), 2000 + c);
    check_merged(&fx.stack, &ibuf, &index, &leaves).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_space_entries_are_deleted() {
    let (fx, index) = cold_db(pool_from_env(), true, 3000, 256).await;
    let ibuf = started(&fx).await;
    let c = buffer_unmerged(
        &fx.stack,
        &ibuf,
        &index,
        (0..1000u32).map(|i| (i * 7919 % 1000) * 4 + 1),
    )
    .await
    .len() as u64;
    ibuf.set_merge_enabled(false);
    assert!(c > 0);
    let merged_before = ibuf.data().n_merged_recs;
    assert_eq!(ibuf.max_tablespace_id().await.unwrap(), SP);
    ibuf.drop_space(SP).await.unwrap();
    assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    assert_eq!(ibuf.max_tablespace_id().await.unwrap(), 0);
    assert_eq!(ibuf.data().n_merged_recs, merged_before + c);
    check_sizes(&fx.stack, &ibuf).await;
    let _ = index;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// Entries are deleted if their tablespace is gone, but not if it just can't
/// be opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_stay_if_the_tablespace_cannot_be_opened() {
    let (fx, index) = cold_db(pool_from_env(), true, 3000, 256).await;
    let ibuf = started(&fx).await;
    let keys = (0..1000u32).map(|i| (i * 7919 % 1000) * 4 + 1);
    let buffered = buffer_unmerged(&fx.stack, &ibuf, &index, keys).await.len();
    let entries = async || ibuf_contents(&fx.stack, &ibuf).await.0;
    let page = entries().await[0].0;
    // Its file is a directory now, and it is opened to find out its size.
    let path = fx.dir.path().join("no file");
    std::fs::create_dir(&path).unwrap();
    assert!(fx.fil.space_free(SP));
    assert!(fx.fil.space_create("t", SP, 0, FilType::FilTablespace));
    let path = path.to_str().unwrap();
    assert!(fx.fil.node_create(path, 0, SP, false));
    let failed = Err(DbErr::IoError);
    for sync in [true, false] {
        assert_eq!(ibuf.read_merge_pages(sync, &[page]).await, failed);
    }
    let r = ibuf.merge_or_delete_for_page(&mut None, page, true).await;
    assert_eq!(r, failed);
    assert_eq!(entries().await.len(), buffered);
    assert!(fx.fil.space_free(SP));
    ibuf.read_merge_pages(true, &[page]).await.unwrap();
    let left = entries().await;
    assert!(left.len() < buffered && left.iter().all(|e| e.0 != page));
    ibuf.uninstall();
}

/// A drop that was cancelled while it waited for a merge can be repeated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_drop_is_repeated() {
    let (fx, index) = cold_db(pool_from_env(), true, 3000, 256).await;
    let ibuf = started(&fx).await;
    let keys = (0..1000u32).map(|i| (i * 7919 % 1000) * 4 + 1);
    let c = buffer_unmerged(&fx.stack, &ibuf, &index, keys).await.len();
    assert!(c > 0);
    let page = PageId { space_id: SP, page_no: 7 };
    let merge = ibuf.pending_merges_inc(page).await.unwrap();
    let wait = Duration::from_millis(50);
    timeout(wait, ibuf.drop_space(SP)).await.unwrap_err();
    // No other merge begins, and nothing is deleted under this one.
    assert!(ibuf.pending_merges_inc(page).await.is_none());
    assert_eq!(ibuf_contents(&fx.stack, &ibuf).await.0.len(), c);
    timeout(wait, ibuf.drop_space(SP)).await.unwrap_err();
    drop(merge);
    ibuf.drop_space(SP).await.unwrap();
    assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    assert!(ibuf.pending_merges_inc(page).await.is_some());
    check_sizes(&fx.stack, &ibuf).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// `is_latched`: the step has latched the bitmap page for something else, for
/// example a split for the free bits of its leaf.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creating_a_page_deletes_stale_entries(
    #[values(false, true)] is_latched: bool,
) {
    let (fx, index) = cold_db(pool_from_env(), false, 3000, 256).await;
    let ibuf = started(&fx).await;
    let c = buffer_unmerged(
        &fx.stack,
        &ibuf,
        &index,
        (0..800u32).map(|i| (i * 7919 % 800) * 4 + 1),
    )
    .await
    .len();
    assert!(c > 0);
    ibuf.set_merge_enabled(false);
    let (recs, _) = ibuf_contents(&fx.stack, &ibuf).await;
    let page = recs[0].0;
    let n_for_page = recs.iter().filter(|r| r.0 == page).count();
    // As if the index were dropped and its leaf reused: buf_page_create.
    let env = PageEnv::from(fx.stack.clone());
    let create = env.step(|io| {
        if is_latched {
            ibuf_try_latch_bitmap_page(io, page)?;
        }
        io.create_ahead(&[page])?;
        io.page_create(page.space_id, page.page_no).map(drop)
    });
    timeout(Duration::from_secs(20), create).await.unwrap().unwrap();
    let (after, _) = ibuf_contents(&fx.stack, &ibuf).await;
    assert_eq!(after.len(), recs.len() - n_for_page);
    assert!(after.iter().all(|r| r.0 != page));
    assert_eq!(bits(&fx.stack, page, IBUF_BITMAP_BUFFERED).await, 0);
    let _ = index;
    ibuf.uninstall();
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_entries_survive_a_crash() {
    for (imp, comp) in [(PoolImpl::Hash, true), (PoolImpl::VmCache, false)] {
        let n = 3000;
        let (fx, index) = cold_db(imp, comp, n, 256).await;
        let ibuf = started(&fx).await;
        let keys: Vec<u32> =
            (0..1500u32).map(|i| (i * 7919 % 1500) * 4 + 1).collect();
        let buffered = buffer(&fx.stack, &index, keys.iter().copied()).await;
        assert!(buffered.len() > 100);
        // Merge part of it (a few leaves are read), then crash with the
        // log written but no page flushed.
        {
            let mut mtr = fx.stack.mtr().await.unwrap();
            let mut pcur = BtrPcur::new(&index);
            pcur.open_at_index_side(&mut mtr, true, &index, BTR_SEARCH_LEAF)
                .await
                .unwrap();
            for _ in 0..200 {
                pcur.move_to_next(&mut mtr).await.unwrap();
            }
            mtr.commit().await.unwrap();
        }
        ibuf.uninstall();
        drop(ibuf);
        fx.log.flush_up_to(fx.log.get_lsn()).await.unwrap();
        let PoolFixture { dir, stack, spaces, .. } = fx;
        drop(stack);
        let (fx, _) =
            PoolFixture::open(dir, &spaces, &PoolOpts::new(imp, 256))
                .await
                .unwrap();
        let ibuf = started(&fx).await;
        check_sizes(&fx.stack, &ibuf).await;
        let (rows, leaves) = scan(&fx.stack, &index).await;
        let inserts: Vec<(u32, usize)> =
            keys.iter().map(|&k| (k, 200)).collect();
        assert_eq!(sorted(&rows), expected(n, &inserts));
        check_merged(&fx.stack, &ibuf, &index, &leaves).await;
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

/// One random workload: inserts into a cold index with the insert buffer
/// on (a small pool), point reads in between, then a merge by
/// contraction or by reads. The rows equal those of the same inserts
/// done without the insert buffer.
fn run_case(
    imp: PoolImpl,
    comp: bool,
    not_null: bool,
    ops: Vec<(u32, usize, bool)>,
    by_contract: bool,
) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let n = 1500;
        let mut seen = BTreeSet::new();
        // Secondary entries are unique (they end with the primary key):
        // no entry twice, and none equal to a row of the cold index. Equal
        // as the index compares them: the VARCHAR collation pads with
        // spaces, so values differing only in trailing spaces are equal.
        let collated = |k: u32, len: usize| {
            let mut v = val(k, len);
            while v.last() == Some(&b' ') {
                v.pop();
            }
            (k, v)
        };
        let ops: Vec<_> = ops
            .into_iter()
            .filter(|&(k, len, _)| {
                !(k % 2 == 0
                    && k < 2 * n
                    && collated(k, len) == collated(k, 120))
            })
            .filter(|&(k, len, _)| seen.insert(collated(k, len)))
            .collect();
        let inserts: Vec<(u32, usize)> =
            ops.iter().map(|&(k, len, _)| (k, len)).collect();

        // Without the insert buffer.
        let mut index = crate::ibuf::ibuf0ibuf_tests::sec_index(comp);
        if not_null {
            index.fields[1].prtype |=
                crate::data::data0types::DATA_NOT_NULL as u32;
            index.n_nullable = 0;
        }
        let (fx, index) = cold_db_with(imp, index.clone(), n, 96).await;
        for &(k, len) in &inserts {
            assert!(!sec_insert(&fx.stack, &index, k, len, true).await);
        }
        let (plain, _) = scan(&fx.stack, &index).await;
        fx.shutdown().await;
        assert_eq!(sorted(&plain), expected(n, &inserts));

        // With it.
        let (fx, index) = cold_db_with(imp, index, n, 96).await;
        let ibuf = started(&fx).await;
        let mut read = BTreeMap::new();
        for &(k, len, touch) in &ops {
            sec_insert(&fx.stack, &index, k, len, true).await;
            if touch {
                // A point read of another key's leaf merges it.
                let mut mtr = fx.stack.mtr().await.unwrap();
                let mut cur = crate::btr::btr0cur::BtrCur::for_index(&index);
                let key =
                    crate::tests::test0utils::kv_key(&index, (k * 31) % 3000);
                crate::btr::btr0cur::btr_cur_search_to_nth_level(
                    &mut mtr,
                    &index,
                    0,
                    &key,
                    crate::page::page0cur::PAGE_CUR_LE,
                    BTR_SEARCH_LEAF,
                    &mut cur,
                )
                .await
                .unwrap();
                mtr.commit().await.unwrap();
                *read.entry(cur.page.page_no).or_insert(0) += 1;
            }
        }
        if by_contract {
            ibuf.shutdown_merge(100).await.unwrap();
            assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
        }
        let (rows, leaves) = scan(&fx.stack, &index).await;
        assert_same(&rows, &plain);
        check_merged(&fx.stack, &ibuf, &index, &leaves).await;
        ibuf.uninstall();
        fx.shutdown().await;
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn merged_index_equals_unbuffered_index(
        ops in prop::collection::vec((0u32..3200, 1usize..256, prop::bool::weighted(0.05)), 1..700),
        vm in any::<bool>(),
        comp in any::<bool>(),
        not_null in any::<bool>(),
        by_contract in any::<bool>(),
    ) {
        let imp = if vm { PoolImpl::VmCache } else { PoolImpl::Hash };
        run_case(imp, comp, not_null, ops, by_contract);
    }
}

/// A leaf with a damaged record has to be laid out anew for a buffered entry.
/// That fails in the middle, and the merge must not write the page with the
/// few records that were copied before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_merge_keeps_the_records_of_a_damaged_leaf() {
    use crate::page::{
        page0page::{
            PAGE_GARBAGE, PAGE_HEADER, PAGE_HEAP_TOP, PAGE_N_DIR_SLOTS,
            page_get_infimum_rec, page_rec_get_next,
        },
        page0types::PageWrite,
    };
    let (fx, index) = cold_db(pool_from_env(), true, 3000, 256).await;
    let ibuf = started(&fx).await;
    let stack = &fx.stack;
    buffer_unmerged(stack, &ibuf, &index, (0..3000).map(|k| k * 2 + 1)).await;
    let leaf = ibuf_contents(stack, &ibuf).await.0.last().unwrap().0;

    // All free space is between the records, and the second one leads nowhere.
    ibuf.set_hold_merges(true);
    let mut m = stack.mtr().await.unwrap();
    let latch = crate::btr::btr0io::PageLatch::X;
    crate::fut::fut0fut::FilePages::latch_page(&mut m, leaf, latch)
        .await
        .unwrap();
    let mut p = frame_mut(&mut m, leaf).unwrap();
    let b = p.as_ref();
    let at = |off: usize| {
        let off = PAGE_HEADER + off;
        usize::from(u16::from_be_bytes([b[off], b[off + 1]]))
    };
    let end = UNIV_PAGE_SIZE - 8 - 2 * at(PAGE_N_DIR_SLOTS);
    let garbage = at(PAGE_GARBAGE) + end - at(PAGE_HEAP_TOP);
    let n = page_get_n_recs(b);
    let first = page_rec_get_next(b, page_get_infimum_rec(b)).unwrap();
    let second = page_rec_get_next(b, first).unwrap();
    p.write_u16(PAGE_HEADER + PAGE_HEAP_TOP, end as u16);
    p.write_u16(PAGE_HEADER + PAGE_GARBAGE, garbage as u16);
    p.write_u16(second - 2, 5u16.wrapping_sub(second as u16));
    m.commit().await.unwrap();
    let evict = async || {
        fx.log.make_checkpoint_at(&stack.pool, None, true).await.unwrap();
        stack.pool.ensure_free(usize::MAX).await.unwrap();
        assert!(!stack.pool.peek(leaf));
    };
    evict().await;
    let no = leaf.page_no;
    let on_disk =
        fx.fil.read(leaf.space_id, no, 0, UNIV_PAGE_SIZE).await.unwrap();
    ibuf.set_hold_merges(false);

    assert_eq!(m.get_s(leaf).await, Err(DbErr::Corruption));
    m.commit().await.unwrap();
    // It is written and discarded, without a checkpoint.
    assert!(!stack.pool.peek(leaf));
    ibuf.set_hold_merges(true);
    m.get_s(leaf).await.unwrap();
    let now = page_get_n_recs(frame(&m, leaf).unwrap());
    m.commit().await.unwrap();
    drop(m);
    assert_eq!(now, n, "records on the page");

    // The power fails when the log of the merge is written, but not the page.
    fx.log.flush_up_to(fx.log.get_lsn()).await.unwrap();
    ibuf.uninstall();
    drop(ibuf);
    let PoolFixture { dir, fil, stack, spaces, .. } = fx;
    drop(stack);
    fil.write(leaf.space_id, no, 0, &on_disk).await.unwrap();
    drop(fil);
    let opts = PoolOpts::new(pool_from_env(), 256);
    let (fx, _) = PoolFixture::open(dir, &spaces, &opts).await.unwrap();
    let mut m = fx.stack.mtr().await.unwrap();
    m.get_s(leaf).await.unwrap();
    let now = page_get_n_recs(frame(&m, leaf).unwrap());
    m.commit().await.unwrap();
    drop(m);
    assert_eq!(now, n, "records after the recovery");
    fx.shutdown().await;
}
