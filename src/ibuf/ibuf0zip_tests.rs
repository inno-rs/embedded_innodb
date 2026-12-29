//! The insert buffer on compressed tablespaces (1.0.6 `ibuf_insert_low`
//! and `ibuf_merge_or_delete_for_page` with `zip_size != 0`): inserts
//! into secondary index leaves of a compressed space that are not in the
//! buffer pool are buffered, the free bits count in `zip_size / 32` byte
//! units and include the room in the modification log
//! (`ibuf_index_page_calc_free_zip`), and the merge inserts into the
//! compressed page (`page_cur_tuple_insert` with `page_zip`, reorganizing
//! if the record does not fit).

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::{
    btr::{
        btr0btr::{btr_create_index, btr_validate_index, frame},
        btr0cur::{
            BtrCur, btr_cur_del_mark_set_sec_rec, btr_cur_pessimistic_delete,
            btr_cur_search_to_nth_level, btr_cur_try_search,
        },
        btr0io::{BtrIo, PageLatch},
        btr0types::*,
    },
    buf::pool::{BufferPool, GetMode, LatchMode, PoolImpl},
    fsp::{fsp0fsp::fsp_header_init, fsp0sys::create_system_tablespace},
    fut::fut0fut::{FilePages, waiting},
    ibuf::{
        Ibuf,
        ibuf0bitmap::{
            ibuf_bitmap_page_id, ibuf_index_page_calc_free_from_bits_low,
            ibuf_index_page_calc_free_zip,
            ibuf_update_free_bits_for_two_pages_low,
        },
        ibuf0ibuf::mtr_on,
        ibuf0ibuf_tests::{
            SP, bits, check_sizes, ibuf_contents, sec_index, sec_insert, val,
        },
        ibuf0merge_tests::{assert_same, scan, sorted, started},
        ibuf0types::*,
    },
    innodb::innodb0types::PageId,
    mtr::mtr0env::{PageEnv, PoolStack},
    page::{
        page0cur::PAGE_CUR_LE, page0page::page_is_leaf,
        page0zip::page_zip_validate,
    },
    rem::rem0types::IndexDef,
    tests::{
        test0pool::{PoolFixture, PoolOpts, pool_from_env, zip_space_flags},
        test0utils::kv_tuple,
    },
};

const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

/// The value length of the rows of the cold index on pages of
/// `zip_size`.
fn cold_len(zip_size: usize) -> usize {
    if zip_size <= 2048 { 24 } else { 60 }
}

/// The value length of a buffered row (small enough that a 1K page's
/// free bits can promise room for some).
fn ins_len(k: u32) -> usize {
    8 + (k as usize % 23)
}

/// The pages of space `SP` on pages of `zip_size`.
fn sp_pages(zip_size: usize) -> u32 {
    (4 * 1024 * 1024 / zip_size) as u32
}

/// A database with the system tablespace and the compressed space `SP`
/// holding a secondary index of `n` rows (even keys), shut down and
/// opened again with `frames` frames: no leaf is in the buffer pool.
/// `delete_marked`: those keys of the cold index are delete-marked.
async fn cold_zip_db(
    imp: PoolImpl,
    zip_size: usize,
    n: u32,
    frames: usize,
    delete_marked: &[u32],
) -> (PoolFixture, IndexDef) {
    let mut index = sec_index(true);
    index.type_ = 0;
    let opts = PoolOpts::new(imp, 256);
    let fx = PoolFixture::create_zip(
        &opts,
        &[(0, 640, 0), (SP, sp_pages(zip_size), zip_size)],
    )
    .await;
    {
        let mut mtr = fx.stack.mtr().await.unwrap();
        waiting(&mut mtr, |io| create_system_tablespace(io, 640))
            .await
            .unwrap();
        mtr.commit().await.unwrap();
        let mut mtr = fx.stack.mtr().await.unwrap();
        waiting(&mut mtr, |io| {
            fsp_header_init(
                io,
                SP,
                sp_pages(zip_size),
                zip_space_flags(zip_size) as u32,
            )
        })
        .await
        .unwrap();
        mtr.commit().await.unwrap();
        let mut mtr = fx.stack.mtr().await.unwrap();
        index.page = waiting(&mut mtr, |io| {
            btr_create_index(io, index.type_, SP, &index)
        })
        .await
        .unwrap()
        .unwrap();
        mtr.commit().await.unwrap();
    }
    for i in 0..n {
        let k = (i * 7919 % n) * 2;
        assert!(
            !sec_insert(&fx.stack, &index, k, cold_len(zip_size), false).await
        );
    }
    for &k in delete_marked {
        let v = val(k, cold_len(zip_size));
        let entry = kv_tuple(&index, k, Some(&v));
        let mut mtr = fx.stack.mtr().await.unwrap();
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
        assert_eq!(cur.low_match, 2, "key {k}");
        btr_cur_del_mark_set_sec_rec(
            &mut mtr,
            BTR_NO_LOCKING_FLAG,
            &cur,
            &index,
            true,
            &mut None,
        )
        .unwrap();
        mtr.commit().await.unwrap();
    }
    let (dir, _, _) = fx.shutdown().await;
    let (fx, _) = PoolFixture::open_zip(
        dir,
        &[(0, 0), (SP, zip_size)],
        &PoolOpts::new(imp, frames),
    )
    .await
    .unwrap();
    (fx, index)
}

/// The rows of the cold index plus `inserts`, in byte order.
fn expected(zip_size: usize, n: u32, inserts: &[u32]) -> Vec<(u32, Vec<u8>)> {
    let mut rows: Vec<(u32, Vec<u8>)> =
        (0..n).map(|i| (i * 2, val(i * 2, cold_len(zip_size)))).collect();
    rows.extend(inserts.iter().map(|&k| (k, val(k, ins_len(k)))));
    rows.sort();
    rows
}

/// The free bits of the compressed leaf `page` as 1.0.6 computes them
/// (`ibuf_index_page_calc_free_zip`), and whether its image is valid.
async fn zip_free_bits(stack: &PoolStack, page: PageId) -> u8 {
    let mut mtr = mtr_on(stack);
    FilePages::latch_page(&mut mtr, page, PageLatch::S).await.unwrap();
    let (p, z) = mtr.page_zip(page).unwrap();
    let z = z.expect("a compressed page");
    assert!(page_is_leaf(p));
    assert!(page_zip_validate(z, p), "{page}: page_zip_validate");
    let free = ibuf_index_page_calc_free_zip(p, z);
    mtr.commit().await.unwrap();
    free
}

/// After a full merge: every leaf has a clear BUFFERED bit, a valid
/// compressed image, and FREE bits not above its free space (equal to it
/// on the pages in `merged_exact`); the insert buffer is empty and both
/// trees are valid.
pub(crate) async fn check_merged_zip(
    stack: &Arc<PoolStack>,
    ibuf: &Ibuf,
    index: &IndexDef,
    leaves: &[PageId],
    merged_exact: &HashSet<PageId>,
) {
    for &leaf in leaves {
        assert_eq!(bits(stack, leaf, IBUF_BITMAP_BUFFERED).await, 0, "{leaf}");
        let free = zip_free_bits(stack, leaf).await;
        let b = bits(stack, leaf, IBUF_BITMAP_FREE).await;
        if merged_exact.contains(&leaf) {
            assert_eq!(b, free, "{leaf}: free bits after the merge");
        } else {
            assert!(b <= free, "{leaf}: bits {b} > free {free}");
        }
    }
    assert!(ibuf_contents(stack, ibuf).await.0.is_empty());
    let mut mtr = mtr_on(stack);
    btr_validate_index(&mut mtr, index).await.unwrap();
    btr_validate_index(&mut mtr, ibuf.index()).await.unwrap();
    mtr.commit().await.unwrap();
    check_sizes(stack, ibuf).await;
}

/// Buffers `(k, val(k, len))` if the insert buffer takes it; never
/// inserts into the leaf. Returns whether it was buffered.
async fn ibuf_only_insert(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
    k: u32,
    len: usize,
) -> bool {
    let v = val(k, len);
    let entry = kv_tuple(index, k, Some(&v));
    let mut cur = BtrCur::for_index(index);
    cur.thr_trx_id = Some(crate::innodb::innodb0types::TrxId(5));
    let mode = BTR_MODIFY_LEAF | BTR_INSERT;
    let env = PageEnv::from(stack.clone());
    let step = env.step(|io| {
        btr_cur_try_search(io, index, &entry, PAGE_CUR_LE, mode, &mut cur)
    });
    step.await.unwrap();
    cur.flag == BtrCurFlag::InsertToIbuf
}

/// Buffers `keys` where the insert buffer takes them, never inserting
/// into a leaf (a leaf a search reads is merged then). Returns the keys
/// buffered and the volume still buffered per leaf, after checking that
/// it fits in what the leaf's free bits promise in `zip_size / 32` byte
/// units.
async fn buffer_held(
    stack: &Arc<PoolStack>,
    ibuf: &Ibuf,
    index: &IndexDef,
    zip_size: usize,
    keys: &[u32],
) -> (Vec<u32>, HashMap<PageId, usize>) {
    let mut buffered = vec![];
    for &k in keys {
        if ibuf_only_insert(stack, index, k, ins_len(k)).await {
            buffered.push(k);
        }
    }
    let (recs, _) = ibuf_contents(stack, ibuf).await;
    assert!(recs.len() <= buffered.len());
    let mut per_page: HashMap<PageId, usize> = HashMap::new();
    for (page, _, vol) in &recs {
        assert_eq!(page.space_id, SP);
        *per_page.entry(*page).or_default() += vol;
    }
    for (&page, &vol) in &per_page {
        assert_eq!(bits(stack, page, IBUF_BITMAP_BUFFERED).await, 1);
        let b = bits(stack, page, IBUF_BITMAP_FREE).await;
        assert!(
            vol <= ibuf_index_page_calc_free_from_bits_low(zip_size, b),
            "{page}: {vol} bytes buffered, bits {b}, zip_size {zip_size}"
        );
    }
    (buffered, per_page)
}

/// Inserts `keys` into the cold compressed index with and without the
/// insert buffer, merges (by reads, or by the shutdown contraction) and
/// compares the two.
async fn buffered_equals_unbuffered(
    imp: PoolImpl,
    zip_size: usize,
    by_contract: bool,
) {
    let n = 1200;
    let keys: Vec<u32> =
        (0..600u32).map(|i| (i * 7919 % 600) * 4 + 1).collect();

    // The model: the same inserts, nothing buffered.
    let (fx, index) = cold_zip_db(imp, zip_size, n, 64, &[]).await;
    for &k in &keys {
        assert!(!sec_insert(&fx.stack, &index, k, ins_len(k), false).await);
    }
    let (plain, _) = scan(&fx.stack, &index).await;
    fx.shutdown().await;
    assert_same(&sorted(&plain), &expected(zip_size, n, &keys));

    let (fx, index) = cold_zip_db(imp, zip_size, n, 64, &[]).await;
    let ibuf = started(&fx).await;
    // For the contraction, the leaves the searches read stay unmerged.
    ibuf.set_hold_merges(by_contract);
    let (buffered, per_page) =
        buffer_held(&fx.stack, &ibuf, &index, zip_size, &keys).await;
    ibuf.set_hold_merges(false);
    assert!(
        buffered.len() > 5,
        "zip_size {zip_size}: {} buffered",
        buffered.len()
    );
    if by_contract {
        assert_eq!(
            ibuf_contents(&fx.stack, &ibuf).await.0.len(),
            buffered.len()
        );
        assert!(ibuf.shutdown_merge(100).await.unwrap() > 0);
        assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    }
    // The rest goes in directly (reading and merging the leaves).
    for &k in &keys {
        if !buffered.contains(&k) {
            assert!(
                !sec_insert(&fx.stack, &index, k, ins_len(k), false).await
            );
        }
    }
    let n_buffered = buffered.len() as u64;
    let (rows, leaves) = scan(&fx.stack, &index).await;
    assert_same(&rows, &plain);
    let d = ibuf.data();
    assert_eq!(d.n_merged_recs, n_buffered);
    assert!(d.empty || d.n_merges > 0);
    let exact: HashSet<PageId> = per_page.keys().copied().collect();
    check_merged_zip(&fx.stack, &ibuf, &index, &leaves, &exact).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_inserts_are_buffered_and_merged_by_reads() {
    for (i, zip_size) in ZIP_SIZES.into_iter().enumerate() {
        let imp = if i % 2 == 0 { PoolImpl::Hash } else { PoolImpl::VmCache };
        buffered_equals_unbuffered(imp, zip_size, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_inserts_are_merged_by_contraction() {
    for (i, zip_size) in ZIP_SIZES.into_iter().enumerate() {
        let imp = if i % 2 == 0 { PoolImpl::VmCache } else { PoolImpl::Hash };
        buffered_equals_unbuffered(imp, zip_size, true).await;
    }
}

/// The free bits of a compressed leaf promise `bits * zip_size / 32`
/// bytes (`4 * zip_size / 32` for 3), and a buffered insert that would
/// exceed them is not buffered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_free_bits_limit_what_is_buffered() {
    for zip_size in [1024, 4096] {
        let (fx, index) =
            cold_zip_db(pool_from_env(), zip_size, 800, 64, &[]).await;
        let ibuf = started(&fx).await;
        // The cold leaves' bits are those of their compressed images.
        let (_, leaves) = {
            ibuf.set_hold_merges(true);
            let r = scan(&fx.stack, &index).await;
            ibuf.set_hold_merges(false);
            r
        };
        for &leaf in &leaves {
            let b = bits(&fx.stack, leaf, IBUF_BITMAP_FREE).await;
            assert!(b <= zip_free_bits(&fx.stack, leaf).await, "{leaf}");
        }
        ibuf.uninstall();
        fx.shutdown().await;

        // Many inserts into one leaf's key range: only what the bits
        // promise is buffered.
        let (fx, index) =
            cold_zip_db(pool_from_env(), zip_size, 800, 64, &[]).await;
        let ibuf = started(&fx).await;
        let keys: Vec<u32> = (0..40).map(|i| 401 + 2 * i).collect();
        let (buffered, per_page) =
            buffer_held(&fx.stack, &ibuf, &index, zip_size, &keys).await;
        assert!(!buffered.is_empty());
        assert!(buffered.len() < keys.len(), "{zip_size}: all buffered");
        let (rows, leaves) = scan(&fx.stack, &index).await;
        assert_eq!(sorted(&rows), expected(zip_size, 800, &buffered));
        let exact: HashSet<PageId> = per_page.keys().copied().collect();
        check_merged_zip(&fx.stack, &ibuf, &index, &leaves, &exact).await;
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

/// A buffered entry equal to a delete-marked record of the compressed
/// page is merged by clearing the delete mark
/// (`btr_cur_del_unmark_for_ibuf` with `page_zip`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_merge_unmarks_a_delete_marked_record() {
    let zip_size = 4096;
    let marked: Vec<u32> = (0..30).map(|i| 200 + 40 * i).collect();
    let (fx, index) =
        cold_zip_db(PoolImpl::VmCache, zip_size, 1200, 64, &marked).await;
    let ibuf = started(&fx).await;
    let mut unmarked = vec![];
    for &k in &marked {
        if ibuf_only_insert(&fx.stack, &index, k, cold_len(zip_size)).await {
            unmarked.push(k);
        }
    }
    assert!(!unmarked.is_empty());
    let (rows, leaves) = scan(&fx.stack, &index).await;
    // The scan sees delete-marked records too: the rows are the same.
    assert_eq!(rows.len(), 1200);
    let mut n_marked = 0;
    for &leaf in &leaves {
        let mut mtr = mtr_on(&fx.stack);
        FilePages::latch_page(&mut mtr, leaf, PageLatch::S).await.unwrap();
        let p = frame(&mtr, leaf).unwrap();
        let mut rec = crate::page::page0page::page_rec_get_next(
            p,
            crate::page::page0page::page_get_infimum_rec(p),
        )
        .unwrap();
        while crate::page::page0page::page_rec_is_user_rec(rec) {
            if crate::rem::rem0rec::rec_get_deleted_flag(p, rec, true) {
                n_marked += 1;
            }
            rec = crate::page::page0page::page_rec_get_next(p, rec).unwrap();
        }
        mtr.commit().await.unwrap();
    }
    assert_eq!(n_marked, marked.len() - unmarked.len());
    check_merged_zip(&fx.stack, &ibuf, &index, &leaves, &HashSet::new()).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// Entries buffered for compressed pages survive a crash (the ibuf tree
/// and the bitmap are redo logged) and are merged after recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_buffered_entries_survive_a_crash() {
    for (imp, zip_size) in [(PoolImpl::Hash, 2048), (PoolImpl::VmCache, 8192)]
    {
        let n = 1200;
        let keys: Vec<u32> =
            (0..600u32).map(|i| (i * 7919 % 600) * 4 + 3).collect();
        let (fx, index) = cold_zip_db(imp, zip_size, n, 64, &[]).await;
        let ibuf = started(&fx).await;
        let mut buffered = 0;
        for &k in &keys {
            if sec_insert(&fx.stack, &index, k, ins_len(k), true).await {
                buffered += 1;
            }
        }
        assert!(buffered > 20, "{buffered}");
        // Merge a part (the first leaves are read), then crash with the
        // log written and nothing flushed.
        {
            let mut mtr = fx.stack.mtr().await.unwrap();
            let mut pcur = crate::btr::btr0pcur::BtrPcur::new(&index);
            pcur.open_at_index_side(&mut mtr, true, &index, BTR_SEARCH_LEAF)
                .await
                .unwrap();
            for _ in 0..100 {
                pcur.move_to_next(&mut mtr).await.unwrap();
            }
            mtr.commit().await.unwrap();
        }
        ibuf.uninstall();
        drop(ibuf);
        fx.log.flush_up_to(fx.log.get_lsn()).await.unwrap();
        let PoolFixture { dir, stack, .. } = fx;
        drop(stack);
        let (fx, _) = PoolFixture::open_zip(
            dir,
            &[(0, 0), (SP, zip_size)],
            &PoolOpts::new(imp, 64),
        )
        .await
        .unwrap();
        let ibuf = started(&fx).await;
        check_sizes(&fx.stack, &ibuf).await;
        let (rows, leaves) = scan(&fx.stack, &index).await;
        assert_eq!(sorted(&rows), expected(zip_size, n, &keys));
        check_merged_zip(&fx.stack, &ibuf, &index, &leaves, &HashSet::new())
            .await;
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

/// The entries of a dropped compressed tablespace are deleted without
/// reading its pages or bitmap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_discarded_space_entries_are_deleted() {
    let zip_size = 1024;
    let (fx, index) =
        cold_zip_db(pool_from_env(), zip_size, 1200, 64, &[]).await;
    let ibuf = started(&fx).await;
    let keys: Vec<u32> =
        (0..600u32).map(|i| (i * 7919 % 600) * 4 + 1).collect();
    ibuf.set_hold_merges(true);
    let (buffered, _) =
        buffer_held(&fx.stack, &ibuf, &index, zip_size, &keys).await;
    ibuf.set_hold_merges(false);
    assert!(!buffered.is_empty());
    ibuf.set_merge_enabled(false);
    let before = ibuf.data().n_merged_recs;
    let left = ibuf_contents(&fx.stack, &ibuf).await.0.len() as u64;
    assert!(left > 0);
    ibuf.drop_space(SP).await.unwrap();
    assert!(ibuf_contents(&fx.stack, &ibuf).await.0.is_empty());
    assert_eq!(ibuf.data().n_merged_recs, before + left);
    check_sizes(&fx.stack, &ibuf).await;
    ibuf.uninstall();
    fx.shutdown().await;
}

/// A deletion takes room in the modification log of a compressed page, also
/// if the page becomes too empty and can't be merged. The bits must not
/// promise more than is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_deletes_lower_the_bits() {
    for zip_size in [1024, 8192] {
        let n = 600;
        let (fx, index) =
            cold_zip_db(pool_from_env(), zip_size, n, 256, &[]).await;
        for k in (0..n).map(|i| i * 7919 % n * 2) {
            let v = val(k, cold_len(zip_size));
            let entry = kv_tuple(&index, k, Some(&v));
            let mut mtr = fx.stack.mtr().await.unwrap();
            let mut cur = BtrCur::for_index(&index);
            btr_cur_search_to_nth_level(
                &mut mtr,
                &index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_TREE,
                &mut cur,
            )
            .await
            .unwrap();
            let leaf = cur.page;
            let merged = waiting(&mut mtr, |io| {
                btr_cur_pessimistic_delete(io, false, &mut cur, &index)
            })
            .await
            .unwrap();
            mtr.commit().await.unwrap();
            if !merged {
                let free = zip_free_bits(&fx.stack, leaf).await;
                let bits = bits(&fx.stack, leaf, IBUF_BITMAP_FREE).await;
                assert!(bits <= free, "{leaf} after {k}: {bits} > {free}");
            }
        }
        fx.shutdown().await;
    }
}

/// Two leaves with different bitmap pages: whoever sets the bits of both waits
/// for the lower bitmap page, whichever leaf comes first, and has no latch
/// meanwhile.
#[tokio::test]
async fn two_bitmap_pages_go_by_their_number() {
    let (zip_size, imp) = (1024, pool_from_env());
    let (fx, index) = cold_zip_db(imp, zip_size, 1, 256, &[]).await;
    // The roots of new indexes are leaves. A bitmap page is for 1024 pages.
    let (low, mut high) = (index.root_page_id(), index.root_page_id());
    while high.page_no < 1024 {
        let mut mtr = fx.stack.mtr().await.unwrap();
        let root = waiting(&mut mtr, |io| {
            btr_create_index(io, index.type_, SP, &index)
        })
        .await;
        mtr.commit().await.unwrap();
        high.page_no = root.unwrap().unwrap();
    }
    let bitmap = |p| ibuf_bitmap_page_id(zip_size, p);
    let pool = &fx.stack.pool;
    for (first, second) in [(low, high), (high, low)] {
        let mode = (LatchMode::Exclusive, GetMode::Always);
        let held = pool.get(bitmap(low), mode.0, mode.1).await.unwrap();
        drop(pool.get(bitmap(high), mode.0, mode.1).await.unwrap());
        let stack = fx.stack.clone();
        let mut both = tokio::spawn(async move {
            let mut mtr = stack.mtr().await.unwrap();
            waiting(&mut mtr, |io| {
                for page in [first, second] {
                    io.try_page(page.space_id, page.page_no)?;
                }
                ibuf_update_free_bits_for_two_pages_low(io, first, second)
            })
            .await
            .unwrap();
            mtr.commit().await.unwrap();
        });
        let wait = tokio::time::timeout(Duration::from_millis(300), &mut both);
        assert!(wait.await.is_err(), "it doesn't wait");
        for free in [low, high, bitmap(high)] {
            assert!(pool.try_get(free, LatchMode::Shared).is_ok());
        }
        drop(held);
        both.await.unwrap();
        for leaf in [low, high] {
            let free = zip_free_bits(&fx.stack, leaf).await;
            assert_eq!(bits(&fx.stack, leaf, IBUF_BITMAP_FREE).await, free);
        }
    }
    fx.shutdown().await;
}
