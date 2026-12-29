//! The insert path of the insert buffer on a real pool: entries for
//! leaves that are not in the buffer pool go to the ibuf tree.

use std::{collections::BTreeMap, sync::Arc};

use crate::{
    btr::{
        btr0btr::{btr_create, btr_validate_index, frame},
        btr0cur::{
            BtrCur, InsertResult, btr_cur_optimistic_insert,
            btr_cur_pessimistic_insert, btr_cur_try_search,
        },
        btr0io::PageLatch,
        btr0pcur::BtrPcur,
        btr0types::*,
    },
    buf::pool::{BufferPool, PoolImpl},
    data::data0types::DTuple,
    fsp::{fsp0fsp::fsp_header_init, fsp0sys::create_system_tablespace},
    fut::fut0fut::{FilePages, waiting},
    ibuf::{
        Ibuf,
        ibuf0bitmap::{
            ibuf_bitmap_get_bits, ibuf_index_page_calc_free_from_bits,
        },
        ibuf0ibuf::{IbufData, mtr_on, read_seg_used},
        ibuf0rec::IbufRec,
        ibuf0types::*,
    },
    innodb::innodb0types::{PageId, TrxId},
    mtr::mtr0env::{PageEnv, PoolStack},
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{page_get_max_trx_id, page_rec_is_supremum},
        page0types::PageWrite,
    },
    rem::rem0types::IndexDef,
    tests::{
        test0cancel::{Cut, drop_at},
        test0crash::CrashIo,
        test0pool::{PoolFixture, PoolOpts, pool_from_env},
        test0utils::{format_bits, kv_index, kv_tuple},
    },
};

pub(crate) const SP: u32 = 7;
const TRX: TrxId = TrxId(77);

/// A value of `len` < 256 bytes. Those of the same key begin differently, so
/// that none is the beginning of another: normalised keys rely on that.
pub(crate) fn val(k: u32, len: usize) -> Vec<u8> {
    assert!(len < 256);
    (0..len).map(|i| (k as usize * 7 + len + i) as u8).collect()
}

/// Inserts `(k, val)` into the secondary `index`; with `ibuf`, through
/// a `BTR_INSERT` search that may buffer it. Returns whether it was
/// buffered.
pub(crate) async fn sec_insert(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
    k: u32,
    len: usize,
    ibuf: bool,
) -> bool {
    let entry = kv_tuple(index, k, Some(&val(k, len)));
    insert_entry(stack, index, entry, ibuf).await
}

/// [`sec_insert`] of `entry`.
pub(crate) async fn insert_entry(
    stack: &Arc<PoolStack>,
    index: &IndexDef,
    mut entry: DTuple,
    ibuf: bool,
) -> bool {
    let mut cur = BtrCur::for_index(index);
    if ibuf {
        cur.thr_trx_id = Some(TRX);
    }
    let mode = BTR_MODIFY_LEAF | BTR_INSERT;
    let env = PageEnv::from(stack.clone());
    let step = env.step(|io| {
        btr_cur_try_search(io, index, &entry, PAGE_CUR_LE, mode, &mut cur)?;
        if cur.flag == BtrCurFlag::InsertToIbuf {
            return Ok(None);
        }
        btr_cur_optimistic_insert(
            io,
            BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
            &mut cur,
            index,
            &mut entry,
            0,
            &mut None,
            &mut None,
        )
        .map(Some)
    });
    match step.await.unwrap() {
        None => return true,
        Some(InsertResult::Inserted(_)) => return false,
        Some(InsertResult::Fail) => {}
    }
    let mut mtr = stack.mtr().await.unwrap();
    waiting(&mut mtr, |io| {
        let mode = BTR_MODIFY_TREE;
        btr_cur_try_search(io, index, &entry, PAGE_CUR_LE, mode, &mut cur)?;
        btr_cur_pessimistic_insert(
            io,
            BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
            &mut cur,
            index,
            &mut entry,
            0,
            &mut None,
            &mut None,
        )
    })
    .await
    .unwrap();
    mtr.commit().await.unwrap();
    false
}

/// A secondary index on (INT, VARCHAR) in space `SP`.
pub(crate) fn sec_index(comp: bool) -> IndexDef {
    let mut index = kv_index(comp);
    index.id = 31;
    index.type_ = format_bits(comp);
    index.n_uniq = 2;
    index.space = SP;
    index
}

/// A database with the system tablespace and space `SP` holding a
/// secondary index of `n` entries (even keys), shut down and opened
/// again with `frames` frames: no leaf is in the buffer pool.
pub(crate) async fn cold_db(
    imp: PoolImpl,
    comp: bool,
    n: u32,
    frames: usize,
) -> (PoolFixture, IndexDef) {
    cold_db_with(imp, sec_index(comp), n, frames).await
}

/// [`cold_db`] with the index `index` (of [`sec_index`]'s shape).
pub(crate) async fn cold_db_with(
    imp: PoolImpl,
    mut index: IndexDef,
    n: u32,
    frames: usize,
) -> (PoolFixture, IndexDef) {
    let comp = index.comp;
    let fx = PoolFixture::new(imp, &[(0, 640), (SP, 640)], 256, None).await;
    {
        let mut mtr = fx.stack.mtr().await.unwrap();
        waiting(&mut mtr, |io| create_system_tablespace(io, 640))
            .await
            .unwrap();
        mtr.commit().await.unwrap();
        let mut mtr = fx.stack.mtr().await.unwrap();
        waiting(&mut mtr, |io| fsp_header_init(io, SP, 640, 0)).await.unwrap();
        mtr.commit().await.unwrap();
        let mut mtr = fx.stack.mtr().await.unwrap();
        index.page = waiting(&mut mtr, |io| {
            btr_create(io, index.type_, SP, index.id, comp)
        })
        .await
        .unwrap()
        .unwrap();
        mtr.commit().await.unwrap();
    }
    for i in 0..n {
        assert!(
            !sec_insert(&fx.stack, &index, (i * 7919 % n) * 2, 120, false)
                .await
        );
    }
    let (dir, spaces, _) = fx.shutdown().await;
    let (fx, _) = PoolFixture::open(dir, &spaces, &PoolOpts::new(imp, frames))
        .await
        .unwrap();
    (fx, index)
}

/// The ibuf tree records as `(space, page, entry key)`, with the max trx
/// id of each leaf.
pub(crate) async fn ibuf_contents(
    stack: &Arc<PoolStack>,
    ibuf: &Ibuf,
) -> (Vec<(PageId, u32, usize)>, Vec<TrxId>) {
    let index = ibuf.index().clone();
    let mut mtr = mtr_on(stack);
    let mut pcur = BtrPcur::new(&index);
    pcur.open_at_index_side(&mut mtr, true, &index, BTR_SEARCH_LEAF)
        .await
        .unwrap();
    let mut out = vec![];
    let mut trx_ids = vec![];
    let mut last_page = None;
    loop {
        if !pcur.move_to_next(&mut mtr).await.unwrap() {
            break;
        }
        let p = frame(&mtr, pcur.page()).unwrap().to_vec();
        if last_page != Some(pcur.page()) {
            last_page = Some(pcur.page());
            trx_ids.push(page_get_max_trx_id(&p));
        }
        if page_rec_is_supremum(pcur.rec())
            || crate::page::page0page::page_rec_is_infimum(pcur.rec())
        {
            continue;
        }
        let r = IbufRec::new(&p, pcur.rec()).unwrap();
        let (space, page_no) = r.space_page().unwrap();
        let (e, _) = r.build_entry().unwrap();
        let k = u32::from_be_bytes(e.fields[0].data[..4].try_into().unwrap());
        out.push((
            PageId { space_id: space, page_no },
            k,
            r.volume().unwrap(),
        ));
    }
    mtr.commit().await.unwrap();
    (out, trx_ids)
}

pub(crate) async fn bits(stack: &PoolStack, page: PageId, bit: usize) -> u8 {
    let mut mtr = mtr_on(stack);
    let b = waiting(&mut mtr, |io| ibuf_bitmap_get_bits(io, page, bit))
        .await
        .unwrap()
        .unwrap();
    mtr.commit().await.unwrap();
    b
}

pub(crate) async fn check_sizes(stack: &PoolStack, ibuf: &Ibuf) -> IbufData {
    let d = ibuf.data();
    let mut mtr = mtr_on(stack);
    let used = read_seg_used(&mut mtr).await.unwrap() as usize;
    mtr.commit().await.unwrap();
    assert_eq!(d.seg_size, used);
    assert_eq!(d.size, d.seg_size - 1 - d.free_list_len);
    d
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inserts_for_cold_leaves_are_buffered() {
    for (imp, comp) in [(PoolImpl::Hash, true), (PoolImpl::VmCache, false)] {
        let (fx, index) = cold_db(imp, comp, 3000, 512).await;
        let stack = fx.stack.clone();
        let ibuf =
            Ibuf::init_at_db_start(&stack, IbufUse::Insert).await.unwrap();
        let d = check_sizes(&stack, &ibuf).await;
        assert_eq!(
            (d.seg_size, d.size, d.free_list_len, d.height, d.empty),
            (2, 1, 0, 1, true)
        );
        assert_eq!(d.max_size, 512 / 2);

        // Without the hooks nothing is buffered, nor with merges off.
        assert!(!sec_insert(&stack, &index, 1, 120, true).await);
        ibuf.install().unwrap();
        assert!(!sec_insert(&stack, &index, 3, 120, true).await);
        ibuf.set_merge_enabled(true);
        // The leaves read by the normal inserts below merge their
        // entries; keep the merges out of this test.
        ibuf.set_hold_merges(true);
        let mut buffered = BTreeMap::new();
        for i in 0..2000u32 {
            let k = (i * 7919 % 2000) * 3 + 5;
            if sec_insert(&stack, &index, k, 200, true).await {
                buffered.insert(k, ());
            }
        }
        assert!(buffered.len() > 200, "{} buffered", buffered.len());

        let (recs, trx_ids) = ibuf_contents(&stack, &ibuf).await;
        assert_eq!(recs.len(), buffered.len());
        assert!(trx_ids.iter().all(|t| *t == TRX));
        let mut per_page: BTreeMap<u32, usize> = BTreeMap::new();
        for (page, k, vol) in &recs {
            assert_eq!(page.space_id, SP);
            assert!(buffered.contains_key(k));
            *per_page.entry(page.page_no).or_default() += vol;
        }
        // Every page with entries has its BUFFERED bit, and the entries
        // fit in the free space its bits promise.
        for (&page_no, vol) in &per_page {
            let page = PageId { space_id: SP, page_no };
            assert_eq!(bits(&stack, page, IBUF_BITMAP_BUFFERED).await, 1);
            let free = bits(&stack, page, IBUF_BITMAP_FREE).await;
            assert!(*vol <= ibuf_index_page_calc_free_from_bits(free));
        }
        let d = check_sizes(&stack, &ibuf).await;
        assert!(!d.empty);
        assert_eq!(d.n_inserts as usize, buffered.len());
        assert!(d.size > 1, "the ibuf tree grew: {d:?}");
        // The tree is valid, and its free list pages carry the IBUF bit.
        let mut mtr = mtr_on(&stack);
        btr_validate_index(&mut mtr, ibuf.index()).await.unwrap();
        mtr.commit().await.unwrap();
        ibuf.uninstall();
        fx.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_list_grows_and_excess_is_freed() {
    let (fx, index) = cold_db(pool_from_env(), true, 50, 256).await;
    let stack = fx.stack.clone();
    let ibuf = Ibuf::init_at_db_start(&stack, IbufUse::Insert).await.unwrap();
    let mut added = vec![];
    for _ in 0..10 {
        assert!(ibuf.add_free_page().await.unwrap());
        let d = check_sizes(&stack, &ibuf).await;
        added.push(d.free_list_len);
    }
    assert_eq!(added, (1..=10).collect::<Vec<_>>());
    // The free list pages are typed and marked in the bitmap.
    let mut mtr = mtr_on(&stack);
    let mut node = waiting(&mut mtr, |io| {
        crate::fut::fut0lst::flst_get_first(
            io,
            0,
            crate::ibuf::ibuf0ibuf::free_list_base(),
        )
    })
    .await
    .unwrap();
    let mut n = 0;
    let mut pages = vec![];
    while !node.is_null() {
        pages.push(node.page_no);
        let p = FilePages::page(&mut mtr, 0, node.page_no).await.unwrap();
        assert_eq!(
            u16::from_be_bytes([
                p[crate::fil::fil0types::FIL_PAGE_TYPE],
                p[crate::fil::fil0types::FIL_PAGE_TYPE + 1]
            ]),
            crate::fil::fil0types::FilPageType::IbufFreeList as u16
        );
        node = waiting(&mut mtr, |io| {
            crate::fut::fut0lst::flst_get_next_addr(io, 0, node)
        })
        .await
        .unwrap();
        n += 1;
    }
    mtr.commit().await.unwrap();
    assert_eq!(n, 10);
    for &no in &pages {
        let id = PageId { space_id: 0, page_no: no };
        assert_eq!(bits(&stack, id, IBUF_BITMAP_IBUF).await, 1);
    }
    // size 1, height 1: more than 3 + 0 + 3 free pages is too many; at
    // most 4 go per call.
    ibuf.free_excess_pages().await.unwrap();
    assert_eq!(check_sizes(&stack, &ibuf).await.free_list_len, 6);
    ibuf.free_excess_pages().await.unwrap();
    assert_eq!(check_sizes(&stack, &ibuf).await.free_list_len, 5);
    for &no in &pages[5..] {
        let id = PageId { space_id: 0, page_no: no };
        assert_eq!(bits(&stack, id, IBUF_BITMAP_IBUF).await, 0);
    }
    // A segment operation on space 0 frees excess pages through the hook.
    for _ in 0..5 {
        ibuf.add_free_page().await.unwrap();
    }
    assert_eq!(ibuf.data().free_list_len, 10);
    ibuf.install().unwrap();
    {
        let mut mtr = stack.mtr().await.unwrap();
        waiting(&mut mtr, |io| crate::fsp::fsp0fsp::fseg_create(io, 0, 0, 38))
            .await
            .unwrap()
            .unwrap();
        mtr.commit().await.unwrap();
    }
    assert_eq!(ibuf.data().free_list_len, 6);
    ibuf.uninstall();
    let _ = index;
    fx.shutdown().await;
}

/// A call that changes the size of the insert buffer.
#[derive(Debug, Clone, Copy)]
enum Resizes {
    Add,
    Remove,
    Insert,
}

/// A call is dropped at every point where it waits. Then the counts are those
/// of the tree, and the engine goes on (trees K15). Every I/O lets the call
/// wait once, so the points don't depend on the speed of the disk.
#[rstest::rstest]
#[tokio::test(start_paused = true)]
async fn a_dropped_call_leaves_the_right_counts(
    #[values(Resizes::Add, Resizes::Remove, Resizes::Insert)] call: Resizes,
) {
    let (mut n_right, mut n_stopped) = (0, 0);
    let mut at = 1;
    'databases: loop {
        let (fx, index) = cold_db(pool_from_env(), true, 3000, 128).await;
        let (dir, spaces, _) = fx.shutdown().await;
        let io = CrashIo::new();
        let mut opts = PoolOpts::new(pool_from_env(), 128);
        opts.backend = Some(io.backend());
        let fx = PoolFixture::open(dir, &spaces, &opts).await.unwrap().0;
        io.suspend();
        let stack = fx.stack.clone();
        let ibuf = Ibuf::init_at_db_start(&stack, IbufUse::Insert);
        let ibuf = ibuf.await.unwrap();
        ibuf.install().unwrap();
        ibuf.set_merge_enabled(true);
        ibuf.set_hold_merges(true);
        let free = if matches!(call, Resizes::Insert) { 0 } else { 10 };
        for _ in 0..free {
            assert!(ibuf.add_free_page().await.unwrap());
        }
        let mut keys = (0..90u32).map(|i| (i * 7919 % 1500) * 4 + 1);
        if matches!(call, Resizes::Insert) {
            // The first page of the tree is nearly full then.
            for k in keys.by_ref().take(60) {
                assert!(sec_insert(&stack, &index, k, 200, true).await);
            }
        }
        let mut dropped = false;
        loop {
            // The call has to read its pages.
            stack.pool.ensure_free(128).await.unwrap();
            let cut = match call {
                Resizes::Add => {
                    drop_at(async { ibuf.add_free_page().await.map(drop) }, at)
                        .await
                }
                Resizes::Remove => drop_at(ibuf.remove_free_page(), at).await,
                Resizes::Insert => {
                    // Each insert is another one, and all are dropped at the
                    // same point.
                    let Some(k) = keys.next() else {
                        if !dropped {
                            assert!(ibuf.data().size > 1, "too few entries");
                            break 'databases;
                        }
                        at += 1;
                        ibuf.uninstall();
                        continue 'databases;
                    };
                    let insert = async {
                        sec_insert(&stack, &index, k, 200, true).await;
                        Ok(())
                    };
                    drop_at(insert, at).await
                }
            };
            dropped |= matches!(cut, Cut::Dropped);
            stack.pool.wait_io_idle().await;
            let mut m = stack.mtr().await.unwrap();
            let root = ibuf_root_page_id();
            let stopped = m.get_s(root).await.map(drop).is_err();
            m.commit().await.unwrap();
            if stopped {
                n_stopped += 1;
                at += 1;
                ibuf.uninstall();
                continue 'databases;
            }
            assert!(!matches!(cut, Cut::Panicked(_)), "{cut:?}");
            check_sizes(&stack, &ibuf).await;
            n_right += 1;
            match (cut, call) {
                (_, Resizes::Insert) => {}
                (Cut::Done(r), _) => {
                    r.unwrap();
                    break 'databases;
                }
                _ => at += 1,
            }
        }
    }
    println!("{call:?}: {n_right} right, {n_stopped} stopped");
    assert!(n_right > 2, "{n_right}");
    // No call waits after its first change.
    assert_eq!(n_stopped, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unique_and_clustered_indexes_are_not_buffered() {
    let (fx, mut index) = cold_db(pool_from_env(), false, 600, 256).await;
    let stack = fx.stack.clone();
    let ibuf = Ibuf::init_at_db_start(&stack, IbufUse::Insert).await.unwrap();
    ibuf.install().unwrap();
    ibuf.set_merge_enabled(true);
    index.type_ = crate::rem::rem0types::DICT_UNIQUE;
    assert!(!sec_insert(&stack, &index, 1, 50, true).await);
    index.type_ = 0;
    assert!(sec_insert(&stack, &index, 1197, 50, true).await);
    let none = Ibuf::init_at_db_start(&stack, IbufUse::None).await.unwrap();
    none.install().unwrap();
    none.set_merge_enabled(true);
    assert!(!sec_insert(&stack, &index, 601, 50, true).await);
    none.uninstall();
    drop(ibuf);
    fx.shutdown().await;
}

/// A step of the insert buffer stops after its first change, by mistake. It
/// must not begin again as if nothing had happened.
#[tokio::test]
#[should_panic(expected = "after a change")]
async fn a_late_stop_of_the_insert_buffer_is_noticed() {
    let spaces = [(0, 640), (SP, 64)];
    let fx = PoolFixture::new(PoolImpl::VmCache, &spaces, 256, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    waiting(&mut m, |io| create_system_tablespace(io, 640)).await.unwrap();
    m.commit().await.unwrap();
    let ibuf = Ibuf::init_at_db_start(&fx.stack, IbufUse::Insert);
    let ibuf: Arc<Ibuf> = ibuf.await.unwrap();
    let page = PageId { space_id: SP, page_no: 9 };
    let mut n = 0;
    let r = ibuf.step(&fx.stack, |m| {
        m.try_latch(page, PageLatch::X)?;
        n += 1;
        m.held_mut(page)?.write_u8(100, n);
        if n == 1 { Err(crate::mtr::mtr0stop::Stop::Turn) } else { Ok(()) }
    });
    let r = r.await;
    assert!(fx.stack.env.has_stopped(), "it changed the page twice: {r:?}");
}
