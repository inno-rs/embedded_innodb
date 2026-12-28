//! B-tree workloads on the buffer-pool mini-transaction (`Mtr` over a
//! `HashPool` with an `MtrEnv`), not the in-memory double: every commit
//! runs the redo self-check, the trees are validated, the committed redo
//! replayed from zero pages reproduces the pool's pages, and concurrent
//! tasks share one index under the 1.0.6 latch protocol.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use rstest::rstest;

use crate::{
    btr::{
        btr0blink::btr_blink_finish_all,
        btr0blob::{RbCtx, btr_store_big_rec_extern_fields},
        btr0btr::{btr_create, btr_create_index, btr_validate_index},
        btr0cur::{
            BtrCur, InsertResult, UpdateResult,
            btr_cur_del_mark_set_clust_rec, btr_cur_del_mark_set_sec_rec,
            btr_cur_delete_on_leaf, btr_cur_optimistic_delete,
            btr_cur_optimistic_insert, btr_cur_optimistic_update,
            btr_cur_pessimistic_delete, btr_cur_pessimistic_insert,
            btr_cur_pessimistic_update, btr_cur_search_to_nth_level,
        },
        btr0io::{BtrIo, PageLatch},
        btr0merge::btr_merge_in_steps,
        btr0pcur::BtrPcur,
        btr0types::*,
        btr0upd::{Upd, UpdField},
    },
    buf::pool::{
        BufPoolConfig, BufferPool, HashPool, LatchMode, PoolImpl,
        runtime::BoxFuture, tests::conformance::Env,
    },
    data::data0types::{BigRec, DATA_BLOB, DTuple},
    fil::fil0types::FILL_NULL,
    fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_DATA_END},
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, FspHeader, fseg_alloc_free_page,
            fseg_alloc_free_page_of, fseg_create, fseg_free_page,
            fsp_header_init, fsp_reserve_free_extents,
            fsp_try_extend_data_file, fsp_validate,
        },
        fsp0io::{FspIo, SysAutoExtend},
        fsp0types::{AllocType, Direction},
    },
    fut::fut0fut::FilePages,
    ibuf::IbufHooks,
    innodb::innodb0types::{DbErr, PageId, PageNo, TrxId, UNIV_PAGE_SIZE},
    log::{log0apply::recv_apply_log_rec_body, log0recv::recv_parse_log_rec},
    mtr::{
        mtr0mtr::{Mtr, MtrEnv, redo_verified_pages},
        mtr0mtr_tests::Recorder,
        mtr0types::MlogType,
    },
    page::{
        page0cur::PAGE_CUR_LE, page0key::page_rec_get_offsets,
        page0page::page_rec_is_user_rec,
    },
    rem::{
        rem0rec::rec_get_nth_field,
        rem0types::{FieldDef, IndexDef},
    },
    tests::{
        test0pool::{BIG_SPACE_POOL, POOL_IMPLS, PoolFixture, pool_from_env},
        test0utils::{
            format_bits, kv_index_prefix, kv_index_sys, kv_key, kv_rec_key,
            kv_tuple, kv_val_field,
        },
    },
};

const SP: u32 = 0;
const NO_LOG: usize =
    BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

fn val(k: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (k as usize * 31 + i / 5) as u8).collect()
}

struct Fixture {
    _env: Env,
    pool: HashPool,
    log: Recorder,
    menv: MtrEnv,
}

impl Fixture {
    fn new(frames: usize) -> Self {
        let env = Env::new();
        let pool =
            HashPool::new(BufPoolConfig::with_frames(frames), env.deps())
                .unwrap();
        let log = Recorder::new(&env);
        let menv = MtrEnv::new(
            env.fil.clone(),
            Some(SysAutoExtend::default_for(256)),
            None,
        );
        Fixture { _env: env, pool, log, menv }
    }

    fn mtr(&self) -> Mtr<'_, HashPool, Recorder> {
        Mtr::with_env(&self.pool, &self.log, &self.menv)
    }
}

/// Space 0 and an empty tree of `index` (the root is set).
pub(super) async fn create_tree<IO: BtrIo>(
    io: &mut IO,
    index: &mut IndexDef,
    init_space: bool,
) {
    if init_space {
        fsp_header_init(io, SP, 256, 0).await.unwrap();
        io.commit().await.unwrap();
    }
    index.space = SP;
    index.type_ |= format_bits(index.comp);
    index.page = btr_create(io, index.type_, SP, index.id, index.comp)
        .await
        .unwrap()
        .unwrap();
    io.commit().await.unwrap();
}

/// A clustered `kv_index_sys` whose value column is a BLOB.
fn blob_index(comp: bool) -> IndexDef {
    let mut index = kv_index_sys(comp);
    index.fields[3] = FieldDef::new(DATA_BLOB as u16, 0, 0, comp);
    index.format_zip = false;
    index
}

async fn position<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    latch_mode: usize,
    cur: &mut BtrCur,
) -> bool {
    btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &kv_key(index, key),
        PAGE_CUR_LE,
        latch_mode,
        cur,
    )
    .await
    .unwrap();
    let p = io.page(cur.page.space_id, cur.page.page_no).await.unwrap();
    page_rec_is_user_rec(cur.rec) && kv_rec_key(p, index, cur.rec) == key
}

async fn store_big_rec<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    big_rec: Option<BigRec>,
) -> Result<(), DbErr> {
    let Some(big_rec) = big_rec else { return Ok(()) };
    let mut cur = BtrCur::for_index(index);
    assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur).await);
    let offsets = {
        let p = io.page(SP, cur.page.page_no).await?;
        page_rec_get_offsets(p, cur.rec, index, usize::MAX)?
    };
    let r = btr_store_big_rec_extern_fields(
        io, index, cur.page, cur.rec, &offsets, &big_rec,
    )
    .await;
    io.commit().await?;
    r
}

/// `row_ins_index_entry_low`: optimistic under `BTR_MODIFY_LEAF`, else
/// pessimistic under `BTR_MODIFY_TREE`.
pub(super) async fn insert<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    v: &[u8],
) -> Result<(), DbErr> {
    let mut entry = kv_tuple(index, key, Some(v));
    let mut cur = BtrCur::for_index(index);
    btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &entry,
        PAGE_CUR_LE,
        BTR_MODIFY_LEAF,
        &mut cur,
    )
    .await?;
    let mut big_rec = None;
    let r = btr_cur_optimistic_insert(
        io,
        NO_LOG,
        &mut cur,
        index,
        &mut entry,
        0,
        &mut None,
        &mut big_rec,
    )
    .await;
    io.commit().await?;
    if let InsertResult::Inserted(_) = r? {
        return store_big_rec(io, index, key, big_rec).await;
    }
    btr_cur_search_to_nth_level(
        io,
        index,
        0,
        &entry,
        PAGE_CUR_LE,
        BTR_MODIFY_TREE,
        &mut cur,
    )
    .await?;
    let r = btr_cur_pessimistic_insert(
        io,
        NO_LOG,
        &mut cur,
        index,
        &mut entry,
        0,
        &mut None,
        &mut big_rec,
    )
    .await;
    io.commit().await?;
    r?;
    store_big_rec(io, index, key, big_rec).await
}

pub(super) async fn delete<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
) -> Result<bool, DbErr> {
    let mut cur = BtrCur::for_index(index);
    if !position(io, index, key, BTR_MODIFY_LEAF, &mut cur).await {
        io.commit().await?;
        return Ok(false);
    }
    let r = btr_cur_optimistic_delete(io, &mut cur, index).await;
    io.commit().await?;
    if r? {
        return Ok(true);
    }
    assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur).await);
    let r =
        btr_cur_pessimistic_delete(io, false, &mut cur, index, RbCtx::None)
            .await;
    io.commit().await?;
    r.map(|_| true)
}

async fn update<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    v: &[u8],
) -> Result<(), DbErr> {
    let f = kv_val_field(index);
    let update = Upd {
        info_bits: 0,
        fields: vec![UpdField {
            field_no: f,
            new_val: kv_tuple(index, key, Some(v)).fields[f].clone(),
            orig_len: 0,
        }],
    };
    let mut cur = BtrCur::for_index(index);
    assert!(position(io, index, key, BTR_MODIFY_LEAF, &mut cur).await);
    let r = btr_cur_optimistic_update(
        io, NO_LOG, &mut cur, index, &update, 0, &mut None,
    )
    .await;
    io.commit().await?;
    if r? == UpdateResult::Success {
        return Ok(());
    }
    assert!(position(io, index, key, BTR_MODIFY_TREE, &mut cur).await);
    let mut big_rec = None;
    let r = btr_cur_pessimistic_update(
        io,
        NO_LOG,
        &mut cur,
        index,
        &update,
        0,
        &mut None,
        &mut big_rec,
    )
    .await;
    io.commit().await?;
    r?;
    store_big_rec(io, index, key, big_rec).await
}

/// The value of `key`, if present (a `BTR_SEARCH_LEAF` read).
pub(super) async fn get<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
) -> Option<Vec<u8>> {
    get_ext(io, index, key, true).await
}

/// [`get`]; with `blobs == false` an externally stored value is returned
/// as its local part. Without transactions a reader can see a record
/// between its insert and the mtr that writes its BLOB (zero field
/// reference), which 1.0.6 hides behind the inserter's implicit lock.
async fn get_ext<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    blobs: bool,
) -> Option<Vec<u8>> {
    let mut cur = BtrCur::for_index(index);
    let found = position(io, index, key, BTR_SEARCH_LEAF, &mut cur).await;
    let out = if found {
        let p = io.page(SP, cur.page.page_no).await.unwrap();
        let offsets =
            page_rec_get_offsets(p, cur.rec, index, usize::MAX).unwrap();
        if blobs && offsets.nth_extern(kv_val_field(index)) {
            Some(
                crate::btr::btr0blob::btr_rec_copy_externally_stored_field(
                    io,
                    index,
                    cur.page,
                    cur.rec,
                    &offsets,
                    kv_val_field(index),
                )
                .await
                .unwrap(),
            )
        } else {
            rec_get_nth_field(p, cur.rec, &offsets, kv_val_field(index))
                .map(<[u8]>::to_vec)
        }
    } else {
        None
    };
    io.commit().await.unwrap();
    out
}

pub(super) async fn validate<IO: BtrIo>(io: &mut IO, index: &IndexDef) {
    if let Err(e) = btr_validate_index(io, index).await {
        panic!("btr_validate_index: {e}");
    }
    io.commit().await.unwrap();
}

/// Applies every committed group on zero pages (a page is zeroed at its
/// `MLOG_INIT_FILE_PAGE`, as the pool creates it); returns the page
/// images and the record types seen.
fn replay(log: &Recorder) -> (HashMap<PageId, Vec<u8>>, BTreeSet<String>) {
    let mut imgs: HashMap<PageId, Vec<u8>> = HashMap::new();
    let mut types = BTreeSet::new();
    for (_, _, group) in log.groups.lock().iter() {
        let mut pos = 0;
        while pos < group.len() {
            let (r, len) = recv_parse_log_rec(&group[pos..]).unwrap();
            pos += len;
            if matches!(
                r.ty,
                MlogType::MLogMultiRecEnd | MlogType::MLogDummyRecord
            ) {
                continue;
            }
            types.insert(format!("{:?}", r.ty));
            let id = PageId { space_id: r.space, page_no: r.page_no };
            let img =
                imgs.entry(id).or_insert_with(|| vec![0u8; UNIV_PAGE_SIZE]);
            if r.ty == MlogType::MLogInitFilePage {
                // The pool's create zeroes the frame (design 10, a
                // deviation in bytes no structure reads); 1.0.6 and its
                // recovery leave the previous contents of a re-allocated
                // page in place.
                img.fill(0);
            }
            recv_apply_log_rec_body(&r, img)
                .unwrap_or_else(|e| panic!("{:?} on {id}: {e:?}", r.ty));
        }
    }
    (imgs, types)
}

/// Inserts (ascending, descending and random, some with BLOBs), updates
/// that keep and change the size, deletes down to a few records, delete
/// marks on a clustered and a secondary tree: on the pool with the redo
/// self-check, validated, and reproduced by replaying the redo.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn btr_workload_on_the_pool_replays_from_redo() {
    for comp in [true, false] {
        let f = Fixture::new(256);
        let verified = redo_verified_pages();
        let mut m = f.mtr();
        let mut index = blob_index(comp);
        create_tree(&mut m, &mut index, true).await;
        let mut sec = kv_index_sys(comp);
        sec.id = 8;
        sec.type_ = format_bits(sec.comp);
        create_tree(&mut m, &mut sec, false).await;

        let mut model: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let mut rng = 0x9e37_79b9_u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        // Ascending (splits to the right), descending (to the left),
        // random.
        let mut keys: Vec<u32> = (0..400).map(|k| k * 10).collect();
        keys.extend((0..400).rev().map(|k| 5000 + k * 10));
        keys.extend((0..600).map(|_| next() % 20_000));
        for (i, k) in keys.into_iter().enumerate() {
            if model.contains_key(&k) {
                continue;
            }
            let len = if i % 97 == 0 {
                20_000 + (next() % 20_000) as usize
            } else {
                (next() % 300) as usize
            };
            let v = val(k, len);
            insert(&mut m, &index, k, &v).await.unwrap();
            model.insert(k, v);
            if k % 3 == 0 {
                insert(&mut m, &sec, k, &val(k, 20)).await.unwrap();
            }
        }
        validate(&mut m, &index).await;
        validate(&mut m, &sec).await;
        // Updates: same size (in place), other sizes (delete + insert,
        // reorganize).
        let keys: Vec<u32> = model.keys().copied().collect();
        for (i, &k) in keys.iter().enumerate().step_by(3) {
            let len = model[&k].len();
            let len = match i % 4 {
                0 => len,
                1 => len / 2,
                2 => len + 150,
                _ => 9000,
            };
            let v = val(k + 1, len);
            update(&mut m, &index, k, &v).await.unwrap();
            model.insert(k, v);
        }
        validate(&mut m, &index).await;
        // Delete marks.
        for &k in keys.iter().step_by(11) {
            let mut cur = BtrCur::for_index(&index);
            assert!(
                position(&mut m, &index, k, BTR_MODIFY_LEAF, &mut cur).await
            );
            // No transaction: the record keeps its system columns
            // (logged with BTR_KEEP_SYS_FLAG).
            btr_cur_del_mark_set_clust_rec(
                &mut m,
                BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
                &cur,
                &index,
                true,
                &mut None,
            )
            .await
            .unwrap();
            m.commit().await.unwrap();
            let mut cur = BtrCur::for_index(&sec);
            if position(&mut m, &sec, k, BTR_MODIFY_LEAF, &mut cur).await {
                btr_cur_del_mark_set_sec_rec(
                    &mut m,
                    BTR_NO_LOCKING_FLAG,
                    &cur,
                    &sec,
                    true,
                    &mut None,
                )
                .await
                .unwrap();
            }
            m.commit().await.unwrap();
        }
        // Deletes (merges, discards, lifts).
        for &k in keys.iter() {
            if next() % 8 != 0 {
                assert!(delete(&mut m, &index, k).await.unwrap());
                model.remove(&k);
            }
        }
        for &k in keys.iter().filter(|k| *k % 3 == 0) {
            delete(&mut m, &sec, k).await.unwrap();
        }
        validate(&mut m, &index).await;
        validate(&mut m, &sec).await;
        fsp_validate(&mut m, SP).await.unwrap();
        m.commit().await.unwrap();
        for (k, v) in &model {
            assert_eq!(get(&mut m, &index, *k).await.as_ref(), Some(v), "{k}");
        }
        assert!(redo_verified_pages() > verified);

        let (imgs, types) = replay(&f.log);
        let c = if comp { "Comp" } else { "" };
        let mut want = vec![
            "MLog1Byte".to_string(),
            "MLog2Bytes".into(),
            "MLog4Bytes".into(),
            "MLog8Bytes".into(),
            "MLogWriteString".into(),
            "MLogInitFilePage".into(),
            "MLogRecSecDeleteMark".into(),
        ];
        for t in [
            "RecInsert",
            "RecDelete",
            "PageCreate",
            "ListEndCopyCreated",
            "ListEndDelete",
            "ListStartDelete",
            "PageReorganize",
            "RecMinMark",
            "RecClustDeleteMark",
            "RecUpdateInPlace",
        ] {
            if matches!(t, "RecMinMark" | "ListStartDelete")
                && index.has_prefix_pages()
            {
                // Merges never delete the first node pointer of a page, and
                // splits always move the upper half.
                continue;
            }
            want.push(match t {
                "PageCreate" if index.has_truncated_pages() => {
                    "MLogPageCreateTruncated".into()
                }
                "PageCreate" if index.has_prefix_pages() => {
                    "MLogPageCreatePrefix".into()
                }
                _ => format!("MLog{c}{t}"),
            });
        }
        for t in &want {
            assert!(types.contains(t), "{t} not emitted: {types:?}");
        }
        eprintln!("comp={comp}: {types:?}");
        for (id, img) in &imgs {
            let s = m.get_s(*id).await.unwrap();
            let frame = m.bytes(s);
            let range = FIL_PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END;
            if let Some(i) = range.clone().find(|&i| img[i] != frame[i]) {
                panic!(
                    "page {id} differs from its redo at {i}: redo {:?} \
                     frame {:?} (type redo {:?} frame {:?})",
                    &img[i..(i + 16).min(UNIV_PAGE_SIZE)],
                    &frame[i..(i + 16).min(UNIV_PAGE_SIZE)],
                    &img[24..26],
                    &frame[24..26],
                );
            }
            m.release_s(s);
        }
        m.commit().await.unwrap();
    }
}

/// Several tasks insert, update, delete and read on one index of the
/// pool at the same time (splits and merges under the index X latch,
/// leaf operations under S with latch coupling). Every operation has a
/// timeout, so a latch-order bug fails instead of hanging.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_tasks_share_an_index() {
    const TASKS: u32 = 6;
    const PER_TASK: u32 = 300;
    let f = Arc::new(Fixture::new(512));
    let mut index = blob_index(true);
    {
        let mut m = f.mtr();
        create_tree(&mut m, &mut index, true).await;
    }
    let index = Arc::new(index);
    let limit = Duration::from_secs(60);
    let mut tasks = Vec::new();
    for t in 0..TASKS {
        let f = f.clone();
        let index = index.clone();
        tasks.push(tokio::spawn(async move {
            let mut m = f.mtr();
            let mut mine = BTreeMap::new();
            for i in 0..PER_TASK {
                let k = i * TASKS + t;
                let len =
                    if i % 50 == 7 { 12_000 } else { (k % 200) as usize };
                let v = val(k, len);
                tokio::time::timeout(limit, insert(&mut m, &index, k, &v))
                    .await
                    .expect("insert hung")
                    .unwrap();
                mine.insert(k, v);
                // Read a neighbour's key (present or not).
                let other = k.wrapping_sub(1);
                tokio::time::timeout(
                    limit,
                    get_ext(&mut m, &index, other, false),
                )
                .await
                .expect("search hung");
                if i % 5 == 4 {
                    let k = (i - 2) * TASKS + t;
                    let v = val(k + 7, (k % 333) as usize);
                    tokio::time::timeout(limit, update(&mut m, &index, k, &v))
                        .await
                        .expect("update hung")
                        .unwrap();
                    mine.insert(k, v);
                }
                if i % 7 == 6 {
                    let k = (i - 3) * TASKS + t;
                    let gone =
                        tokio::time::timeout(limit, delete(&mut m, &index, k))
                            .await
                            .expect("delete hung")
                            .unwrap();
                    assert!(gone);
                    mine.remove(&k);
                }
            }
            mine
        }));
    }
    let mut model = BTreeMap::new();
    for t in tasks {
        model.extend(t.await.unwrap());
    }
    let mut m = f.mtr();
    validate(&mut m, &index).await;
    fsp_validate(&mut m, SP).await.unwrap();
    m.commit().await.unwrap();
    for (k, v) in &model {
        assert_eq!(get(&mut m, &index, *k).await.as_ref(), Some(v), "{k}");
    }
}

/// Tasks that split pages in steps, all with the shared index latch, from an
/// empty tree on. Another task's row is found at any time after its insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn tasks_split_pages_side_by_side() {
    const TASKS: u32 = 8;
    const PER_TASK: u32 = 250;
    for round in 0..4 {
        let f = Arc::new(Fixture::new(1024));
        let mut index = kv_index_prefix(true);
        {
            let mut m = f.mtr();
            create_prefix_tree(&mut m, &mut index).await;
        }
        let index = Arc::new(index);
        let done: Arc<Vec<AtomicBool>> = Arc::new(
            (0..TASKS * PER_TASK).map(|_| AtomicBool::new(false)).collect(),
        );
        let mut tasks = Vec::new();
        for t in 0..TASKS {
            let (f, index, done) = (f.clone(), index.clone(), done.clone());
            tasks.push(tokio::spawn(async move {
                let mut m = f.mtr();
                for i in 0..PER_TASK {
                    // Neighbours at the same time, in rising, falling or
                    // mixed order.
                    let k = i * TASKS + t;
                    let k = match round {
                        0 => k,
                        1 => TASKS * PER_TASK - 1 - k,
                        _ => k * 677 % (TASKS * PER_TASK),
                    };
                    let v = val(k, (k % 700) as usize);
                    insert_in_steps(&mut m, &index, k, &v).await.unwrap();
                    done[k as usize].store(true, Ordering::Release);
                    let other = (k * 31 + i) % (TASKS * PER_TASK);
                    let is_there =
                        done[other as usize].load(Ordering::Acquire);
                    let found = get(&mut m, &index, other).await;
                    assert!(found.is_some() || !is_there, "{other}");
                }
            }));
        }
        for t in tasks {
            tokio::time::timeout(Duration::from_secs(120), t)
                .await
                .expect("a task hung")
                .unwrap();
        }
        let mut m = f.mtr();
        validate(&mut m, &index).await;
        for k in 0..TASKS * PER_TASK {
            let v = val(k, (k % 700) as usize);
            assert_eq!(get(&mut m, &index, k).await, Some(v), "{k}");
        }
    }
}

/// An empty tree of [`kv_index_prefix`] in a new tablespace.
async fn create_prefix_tree<IO: BtrIo>(io: &mut IO, index: &mut IndexDef) {
    fsp_header_init(io, SP, 256, 0).await.unwrap();
    io.commit().await.unwrap();
    index.space = SP;
    index.page =
        btr_create_index(io, index.type_, SP, index).await.unwrap().unwrap();
    io.commit().await.unwrap();
}

/// The delete of `row_purge_remove_clust_if_poss` in the prefix format.
async fn delete_in_steps<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
) -> Result<bool, DbErr> {
    let mut cur = BtrCur::for_index(index);
    let found = position(io, index, key, BTR_MODIFY_LEAF, &mut cur).await;
    if found {
        assert!(btr_cur_delete_on_leaf(io, &mut cur, index, true).await?);
    }
    io.commit().await?;
    if let Some(key) = cur.merge.take() {
        btr_merge_in_steps(io, index, &key).await?;
    }
    Ok(found)
}

/// The insert of `row_ins_index_entry` in the prefix format.
async fn insert_in_steps<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    v: &[u8],
) -> Result<(), DbErr> {
    let mut entry = kv_tuple(index, key, Some(v));
    let mut cur = BtrCur::for_index(index);
    for latch_mode in [BTR_MODIFY_LEAF, BTR_MODIFY_SPLIT] {
        io.lock_index(index, false).await?;
        let savepoint = io.savepoint();
        btr_cur_search_to_nth_level(
            io,
            index,
            0,
            &entry,
            PAGE_CUR_LE,
            latch_mode,
            &mut cur,
        )
        .await?;
        let done = if latch_mode == BTR_MODIFY_LEAF {
            let r = btr_cur_optimistic_insert(
                io, NO_LOG, &mut cur, index, &mut entry, 0, &mut None,
                &mut None,
            )
            .await?;
            matches!(r, InsertResult::Inserted(_))
        } else {
            // With BTR_NO_UNDO_LOG_FLAG nothing would be reserved.
            let flags = NO_LOG & !BTR_NO_UNDO_LOG_FLAG;
            btr_cur_pessimistic_insert(
                io, flags, &mut cur, index, &mut entry, 0, &mut None,
                &mut None,
            )
            .await?;
            if let Some(split) = cur.split.take() {
                btr_blink_finish_all(io, index, savepoint, split).await?;
            }
            true
        };
        io.commit().await?;
        if done {
            break;
        }
    }
    Ok(())
}

/// An index with 1 000 rows in 200 leaves, all of them in the pool. A task may
/// take 128 steps before Tokio wants to have the thread back.
async fn many_leaves(imp: PoolImpl) -> (PoolFixture, IndexDef) {
    let fx = PoolFixture::new(imp, &[(SP, 256)], 512, None).await;
    let mut index = kv_index_sys(true);
    let env = fx.env();
    let mut m = env.mtr().await.unwrap();
    create_tree(&mut m, &mut index, true).await;
    for k in 0..1000 {
        insert(&mut m, &index, k, &val(k, 3000)).await.unwrap();
    }
    drop(m);
    drop(env);
    (fx, index)
}

/// A scan has latched the page that a writer waits for. All pages are in the
/// pool, so the scan itself never waits. The writer gets the page before the
/// end of the scan, although the scan wakes it on its own thread.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_lets_a_writer_go_on(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
) {
    let (fx, index) = many_leaves(imp).await;
    let env = fx.env();
    let (send, first) = tokio::sync::oneshot::channel();
    let had_it = Arc::new(AtomicBool::new(false));
    let (e, w) = (env.clone(), had_it.clone());
    let writer = tokio::spawn(async move {
        let mut m = e.mtr().await.unwrap();
        m.latch_page(first.await.unwrap(), PageLatch::X).await.unwrap();
        w.store(true, Ordering::Release);
        m.commit().await.unwrap();
    });
    let stack = fx.stack.clone();
    let scan = tokio::spawn(async move {
        let mut m = env.mtr().await.unwrap();
        let mut c = BtrPcur::new(&index);
        c.open_at_index_side(&mut m, true, &index, BTR_SEARCH_LEAF)
            .await
            .unwrap();
        let page = c.page();
        send.send(page).unwrap();
        // No new reader gets the page once the writer waits for it.
        while stack.pool.try_get(page, LatchMode::Shared).is_some() {
            tokio::task::yield_now().await;
        }
        let mut n = 0;
        while c.move_to_next_user_rec(&mut m).await.unwrap() {
            n += 1;
        }
        assert_eq!(n, 1000);
        assert!(had_it.load(Ordering::Acquire), "it waits for the whole scan");
        m.commit().await.unwrap();
    });
    scan.await.unwrap();
    writer.await.unwrap();
}

/// The check of a tree and the insert, read and removal of a long value let
/// the other tasks of the thread run, too.
#[rstest]
#[tokio::test]
async fn long_loops_give_way_to_other_tasks(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
) {
    async fn gives_way<T>(what: &str, f: impl Future<Output = T>) -> T {
        // From here on, this task has all its steps left.
        tokio::task::yield_now().await;
        let other = tokio::spawn(async {});
        let r = f.await;
        assert!(other.is_finished(), "{what} doesn't give way");
        r
    }
    let (fx, index) = many_leaves(imp).await;
    let env = fx.env();
    let mut m = env.mtr().await.unwrap();
    gives_way("the check", validate(&mut m, &index)).await;
    drop(m);
    drop(env);
    drop(fx);

    let fx = PoolFixture::new(imp, &[(SP, 256)], 512, None).await;
    let mut index = blob_index(true);
    let env = fx.env();
    let mut m = env.mtr().await.unwrap();
    create_tree(&mut m, &mut index, true).await;
    let v = val(1, 170 * 16_000);
    let i = insert(&mut m, &index, 1, &v);
    gives_way("the insert", i).await.unwrap();
    let read = gives_way("the read", get(&mut m, &index, 1)).await;
    assert!(read == Some(v));
    gives_way("the removal", delete(&mut m, &index, 1)).await.unwrap();
}

/// Scans in both directions, while other tasks insert and delete runs of
/// keys. The keys that are multiples of 8 below `STABLE` stay all the time:
/// every scan must return them all. No scan may go back or repeat a key.
/// Above `STABLE` nothing stays, so whole pages become empty and go.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn scans_meet_splits_and_merges(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
    #[values(false, true)] comp: bool,
) {
    changes_side_by_side(imp, kv_index_sys(comp), false).await;
}

/// The same with splits and merges in steps. With long keys, the tree has
/// three levels.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn scans_meet_changes_in_steps(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
    #[values(false, true)] long_keys: bool,
) {
    changes_side_by_side(imp, kv_index_prefix(long_keys), true).await;
}

async fn changes_side_by_side(
    imp: PoolImpl,
    mut index: IndexDef,
    in_steps: bool,
) {
    const STABLE: u32 = 3000;
    const KEYS: u32 = 5000;
    const WRITERS: u32 = 3;
    let fx = PoolFixture::new(imp, &[(SP, 256)], 512, None).await;
    let env = fx.env();
    {
        let mut m = env.mtr().await.unwrap();
        if in_steps {
            create_prefix_tree(&mut m, &mut index).await;
        } else {
            create_tree(&mut m, &mut index, true).await;
        }
        for k in (0..STABLE).step_by(8) {
            insert(&mut m, &index, k, &val(k, 150)).await.unwrap();
        }
    }
    let index = Arc::new(index);
    let limit = Duration::from_secs(120);
    let mut writers = Vec::new();
    for t in 0..WRITERS {
        let (env, index) = (env.clone(), index.clone());
        writers.push(tokio::spawn(async move {
            let mut m = env.mtr().await.unwrap();
            let mut rng = 0x9e37_79b9_u32 ^ (t + 1);
            let mut next = |n: u32| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                rng % n
            };
            for round in 0..40 {
                let from = next(KEYS);
                let mut run: Vec<u32> = (from..from + 100 + next(300))
                    .filter(|k| k % 8 == 1 + t)
                    .collect();
                if round % 2 == 0 {
                    run.reverse();
                }
                for &k in &run {
                    let v = val(k, 100 + next(300) as usize);
                    if in_steps {
                        insert_in_steps(&mut m, &index, k, &v).await.unwrap();
                    } else {
                        insert(&mut m, &index, k, &v).await.unwrap();
                    }
                }
                for &k in &run {
                    assert!(if in_steps {
                        delete_in_steps(&mut m, &index, k).await.unwrap()
                    } else {
                        delete(&mut m, &index, k).await.unwrap()
                    });
                }
            }
        }));
    }
    let done = Arc::new(AtomicBool::new(false));
    let mut scans = Vec::new();
    for t in 0..4 {
        let (env, index, done) = (env.clone(), index.clone(), done.clone());
        scans.push(tokio::spawn(async move {
            let forward = t % 2 == 0;
            let latch = if t < 2 { BTR_SEARCH_LEAF } else { BTR_MODIFY_LEAF };
            let mut m = env.mtr().await.unwrap();
            let mut n = 0;
            while !done.load(Ordering::Acquire) || n == 0 {
                n += 1;
                let mut c = BtrPcur::new(&index);
                c.btr_cur.keep_low = !forward;
                c.open_at_index_side(&mut m, forward, &index, latch)
                    .await
                    .unwrap();
                let mut keys = Vec::new();
                while if forward {
                    c.move_to_next_user_rec(&mut m).await.unwrap()
                } else {
                    c.move_to_prev_user_rec(&mut m, &index).await.unwrap()
                } {
                    let p = m.page(SP, c.page().page_no).await.unwrap();
                    keys.push(kv_rec_key(p, &index, c.rec()));
                }
                m.commit().await.unwrap();
                if !forward {
                    keys.reverse();
                }
                assert!(keys.is_sorted_by(|a, b| a < b), "scan {t}: order");
                keys.retain(|k| k % 8 == 0);
                assert!(
                    keys.iter().copied().eq((0..STABLE).step_by(8)),
                    "scan {t}: rows are missing"
                );
            }
            n
        }));
    }
    for w in writers {
        tokio::time::timeout(limit, w).await.expect("writer hung").unwrap();
    }
    done.store(true, Ordering::Release);
    let mut n = Vec::new();
    for s in scans {
        n.push(tokio::time::timeout(limit, s).await.expect("hung").unwrap());
    }
    eprintln!("{imp:?} in_steps={in_steps}: {n:?} scans");
    let mut m = env.mtr().await.unwrap();
    validate(&mut m, &index).await;
    fsp_validate(&mut m, SP).await.unwrap();
    m.commit().await.unwrap();
}

/// A thread restores a cursor while its mini-transaction holds a leaf of
/// another index, as purge does. The page where the cursor was stored has been
/// freed. If another index uses it now, the thread may hold it itself, or
/// somebody else may, who waits for the thread. So it must not wait for the
/// page, and not let go of it.
#[rstest]
#[tokio::test]
async fn a_restored_cursor_does_not_wait_for_its_old_page(
    #[values(false, true)] own: bool,
) {
    let f = Fixture::new(64);
    let mut index = kv_index_prefix(false);
    let mut m = f.mtr();
    create_prefix_tree(&mut m, &mut index).await;
    let mut pages = vec![];
    for k in 0..400 {
        insert_in_steps(&mut m, &index, k, &val(k, 100)).await.unwrap();
        let mut cur = BtrCur::for_index(&index);
        position(&mut m, &index, k, BTR_SEARCH_LEAF, &mut cur).await;
        m.commit().await.unwrap();
        pages.push(cur.page);
    }
    let last = *pages.last().unwrap();
    let mut pcur = BtrPcur::new(&index);
    let row = kv_tuple(&index, 399, None);
    pcur.open(&mut m, &index, &row, PAGE_CUR_LE, BTR_SEARCH_LEAF)
        .await
        .unwrap();
    assert_eq!(pcur.page(), last);
    pcur.store_position(&mut m, &index).await.unwrap();
    m.commit().await.unwrap();
    for k in 1..399 {
        assert!(delete_in_steps(&mut m, &index, k).await.unwrap());
    }

    let mut others = f.mtr();
    let holder = if own { &mut m } else { &mut others };
    holder.latch_page(last, PageLatch::X).await.unwrap();
    let restored = pcur.restore_position(&mut m, &index, BTR_SEARCH_LEAF);
    let restored = tokio::time::timeout(Duration::from_secs(10), restored);
    assert!(restored.await.expect("it waits").unwrap());
    assert_ne!(pcur.page(), last);
    let p = FilePages::page(&mut m, SP, pcur.page().page_no).await.unwrap();
    assert_eq!(kv_rec_key(p, &index, pcur.rec()), 399);
    assert_eq!(m.page_latch(last), own.then_some(PageLatch::X));
    m.commit().await.unwrap();
    others.commit().await.unwrap();
}

/// The check of a tree reads it page by page. A delete that frees a leaf in the
/// meantime waits until the check is over, whichever way it merges. Otherwise
/// the leaf is among the node pointers, but not in the list of the leaves.
#[rstest]
#[tokio::test]
async fn the_check_of_a_tree_meets_a_merge(
    #[values(false, true)] in_steps: bool,
) {
    let f = Fixture::new(64);
    let mut index = kv_index_prefix(false);
    let mut m = f.mtr();
    create_prefix_tree(&mut m, &mut index).await;
    for k in 0..800 {
        insert_in_steps(&mut m, &index, k, &val(k, 100)).await.unwrap();
    }
    // The first keys of the leaves.
    let mut leaves: Vec<(PageId, u32)> = vec![];
    for k in 0..800 {
        let mut cur = BtrCur::for_index(&index);
        position(&mut m, &index, k, BTR_SEARCH_LEAF, &mut cur).await;
        m.commit().await.unwrap();
        if leaves.last().is_none_or(|l| l.0 != cur.page) {
            leaves.push((cur.page, k));
        }
    }
    assert!(leaves.len() >= 5);
    // One row is left on the third leaf.
    let last = leaves[3].1 - 1;
    for k in leaves[2].1..last {
        assert!(delete_in_steps(&mut m, &index, k).await.unwrap());
    }

    // Both wait for the index latch, first the check, then the delete.
    let (mut checks, mut deletes) = (f.mtr(), f.mtr());
    m.lock_index(&index, true).await.unwrap();
    let (checked, deleted, _) = tokio::join!(
        btr_validate_index(&mut checks, &index),
        async {
            if in_steps {
                delete_in_steps(&mut deletes, &index, last).await
            } else {
                delete(&mut deletes, &index, last).await
            }
        },
        async { m.commit().await.unwrap() },
    );
    assert_eq!(checked, Ok(()));
    assert!(deleted.unwrap());
    let mut cur = BtrCur::for_index(&index);
    position(&mut m, &index, last, BTR_SEARCH_LEAF, &mut cur).await;
    assert_ne!(cur.page, leaves[2].0, "no merge");
    m.commit().await.unwrap();
    validate(&mut m, &index).await;
}

/// The pool has no address space for more pages of a tablespace. The size in
/// the header and the file stay then, also at the next attempt (trees E6).
#[tokio::test]
async fn a_tablespace_outgrows_the_address_space() {
    let n = 1472;
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(SP, n)], 64, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, SP, n, 0).await.unwrap();
    m.commit().await.unwrap();
    let mut sizes = Vec::new();
    let mut n_failed = 0;
    while n_failed < 3 {
        let r = fsp_try_extend_data_file(&mut m, SP).await;
        m.commit().await.unwrap();
        let page = FilePages::page(&mut m, SP, 0).await.unwrap();
        let size = FspHeader::new_checked(page).unwrap().size();
        assert_eq!(fx.fil.space_get_size(SP).await, size as usize);
        sizes.push(size);
        m.commit().await.unwrap();
        let (_, added) = r.unwrap();
        if n_failed > 0 || added == 0 {
            assert_eq!(added, 0, "{sizes:?}");
            n_failed += 1;
        }
    }
    // One arena has 1024 pages, so the segments 0 to 4 are all there can be.
    assert!(sizes.ends_with(&[31 * 64; 3]), "{sizes:?}");
}

/// An insert buffer that fails for the second new page, three times.
struct FailingIbuf {
    error: DbErr,
    /// It already fails when it is asked for the pages with entries.
    at_once: bool,
    /// How many pages were created.
    calls: AtomicUsize,
}

impl IbufHooks for FailingIbuf {
    fn should_try(&self, _: &IndexDef, _: bool) -> bool {
        false
    }

    fn insert(
        self: Arc<Self>,
        _: IndexDef,
        _: DTuple,
        _: PageId,
        _: TrxId,
    ) -> BoxFuture<'static, Result<bool, DbErr>> {
        unreachable!("should_try")
    }

    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async { Ok(()) })
    }

    fn buffered_pages(
        self: Arc<Self>,
        _: PageId,
    ) -> BoxFuture<'static, Result<Vec<PageNo>, DbErr>> {
        let r = match self.at_once {
            true => Err(self.error.clone()),
            false => Ok((0..256).collect()),
        };
        Box::pin(async { r })
    }

    fn page_created(
        self: Arc<Self>,
        _: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let r = match n {
            1..4 => Err(self.error.clone()),
            _ => Ok(()),
        };
        Box::pin(async { r })
    }
}

/// A page that leaves the pool and comes back into the same frame has another
/// modify clock, so that nobody takes it for the one that stayed.
#[tokio::test]
async fn a_page_that_comes_back_has_another_clock() {
    use crate::buf::pool::{BufferPool, LatchMode};
    const PAGES: u32 = 256;
    for imp in POOL_IMPLS {
        let fx = PoolFixture::new(imp, &[(SP, PAGES)], 64, None).await;
        let id = PageId { space_id: SP, page_no: 5 };
        let mut seen = std::collections::BTreeMap::new();
        let mut n_same_frame = 0;
        for _ in 0..200 {
            let mut m = fx.stack.mtr().await.unwrap();
            let s = m.get_x(id).await.unwrap();
            let (frame, clock) = m.modify_clock(s);
            m.commit().await.unwrap();
            if let Some(before) = seen.insert(frame, clock) {
                assert_ne!(clock, before, "{imp:?}");
                n_same_frame += 1;
            }
            for page_no in 6..PAGES {
                let mut m = fx.stack.mtr().await.unwrap();
                let id = PageId { page_no, ..id };
                m.get_s(id).await.unwrap();
                m.commit().await.unwrap();
            }
            assert!(fx.stack.pool.try_get(id, LatchMode::Shared).is_none());
        }
        assert!(n_same_frame > 5, "{imp:?}: {n_same_frame}");
    }
}

/// A new page of a split may still have entries in the insert buffer, which
/// are deleted in mini-transactions of their own. If these find no free frame,
/// the split waits, because it has changed something. After another error the
/// engine stops.
#[rstest]
#[tokio::test]
async fn the_entries_of_a_new_page_stay(
    #[values(DbErr::OutOfMemory, DbErr::IoError)] error: DbErr,
) {
    let fx = PoolFixture::new(pool_from_env(), &[(SP, 256)], 64, None).await;
    let mut index = kv_index_sys(true);
    let mut m = fx.stack.mtr().await.unwrap();
    create_tree(&mut m, &mut index, true).await;
    for k in 0..40 {
        insert(&mut m, &index, k * 10, &val(k, 3000)).await.unwrap();
    }
    let calls = AtomicUsize::new(0);
    let ibuf =
        Arc::new(FailingIbuf { error: error.clone(), at_once: false, calls });
    fx.stack.env.set_ibuf_hooks(Some(ibuf.clone()));
    let mut r = Ok(());
    let mut n = 0;
    while r.is_ok() && ibuf.calls.load(Ordering::SeqCst) < 6 {
        r = insert(&mut m, &index, n * 10 + 5, &val(n, 3000)).await;
        n += 1;
    }
    if error == DbErr::IoError {
        assert_eq!(r, Err(DbErr::IoError));
        assert!(fx.stack.env.has_stopped(), "half a change");
        return;
    }
    assert_eq!(r, Ok(()));
    assert!(!fx.stack.env.has_stopped());
    validate(&mut m, &index).await;
}

/// A split looks for the entries of new pages before it changes anything. If it
/// can't, it is undone, and the engine goes on.
#[rstest]
#[tokio::test]
async fn a_split_fails_before_its_first_change(
    #[values(DbErr::OutOfMemory, DbErr::IoError)] error: DbErr,
) {
    let fx = PoolFixture::new(pool_from_env(), &[(SP, 256)], 64, None).await;
    let mut index = kv_index_sys(true);
    let mut m = fx.stack.mtr().await.unwrap();
    create_tree(&mut m, &mut index, true).await;
    let calls = AtomicUsize::new(0);
    let ibuf = FailingIbuf { error: error.clone(), at_once: true, calls };
    fx.stack.env.set_ibuf_hooks(Some(Arc::new(ibuf)));
    let mut n = 0;
    let r = loop {
        let r = insert(&mut m, &index, n * 10, &val(n, 3000)).await;
        if r.is_err() {
            break r;
        }
        n += 1;
        assert!(n < 20, "nothing fails");
    };
    assert_eq!(r, Err(error));
    assert!(!fx.stack.env.has_stopped());
    fx.stack.env.set_ibuf_hooks(None);
    validate(&mut m, &index).await;
    insert(&mut m, &index, n * 10, &val(n, 3000)).await.unwrap();
    validate(&mut m, &index).await;
}

/// A reservation looks for them first, too, because a small file may grow.
#[tokio::test]
async fn a_small_file_does_not_grow_before_the_first_look() {
    let fx = PoolFixture::new(pool_from_env(), &[(7, 3)], 64, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, 7, 3, 0).await.unwrap();
    m.commit().await.unwrap();
    let (error, calls) = (DbErr::IoError, AtomicUsize::new(0));
    let ibuf = FailingIbuf { error, at_once: true, calls };
    fx.stack.env.set_ibuf_hooks(Some(Arc::new(ibuf)));
    let r = fsp_reserve_free_extents(&mut m, 7, 2, AllocType::Normal).await;
    assert_eq!(r, Err(DbErr::IoError));
    assert!(!m.has_modifications());
    fx.stack.env.set_ibuf_hooks(None);
    // Two of its three pages are in use, and it needs two more.
    let r = fsp_reserve_free_extents(&mut m, 7, 2, AllocType::Normal).await;
    assert_eq!(r, Ok((true, 0)));
    assert!(m.has_modifications());
    m.commit().await.unwrap();
}

/// The pool refuses to let a tablespace grow, but it still has free extents.
/// They can be used, but for the usual reserve.
#[tokio::test]
async fn a_tablespace_that_cannot_grow_has_pages() {
    let n = 1472;
    let fx = PoolFixture::new(PoolImpl::VmCache, &[(SP, n)], 64, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, SP, n, 0).await.unwrap();
    let page_no = fseg_create(&mut m, SP, 0, 1000).await.unwrap().unwrap();
    m.commit().await.unwrap();
    loop {
        let header = FsegHeaderRef { page_no, off: 1000 };
        let up = Direction::FspUp;
        let r = fseg_alloc_free_page(&mut m, SP, header, 0, up).await;
        m.commit().await.unwrap();
        if r.unwrap() == FILL_NULL {
            break;
        }
    }
    let page = FilePages::page(&mut m, SP, 0).await.unwrap();
    let h = FspHeader::new_checked(page).unwrap();
    assert_eq!((h.size(), h.free_limit()), (31 * 64, 29 * 64));
}

/// An insert buffer that can't read the second bitmap page of a tablespace.
struct NoSecondBitmap(DbErr, AtomicUsize);

impl IbufHooks for NoSecondBitmap {
    fn should_try(&self, _: &IndexDef, _: bool) -> bool {
        false
    }

    fn insert(
        self: Arc<Self>,
        _: IndexDef,
        _: DTuple,
        _: PageId,
        _: TrxId,
    ) -> BoxFuture<'static, Result<bool, DbErr>> {
        unreachable!("should_try")
    }

    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async { Ok(()) })
    }

    fn buffered_pages(
        self: Arc<Self>,
        bitmap: PageId,
    ) -> BoxFuture<'static, Result<Vec<PageNo>, DbErr>> {
        Box::pin(async move {
            if bitmap.page_no == 1 {
                return Ok(Vec::new());
            }
            self.1.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Err(self.0.clone())
        })
    }

    fn page_created(
        self: Arc<Self>,
        _: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async { Ok(()) })
    }
}

/// A damaged page number leads out of the tablespace. That is the same error
/// with each pool, which `force_recovery` passes over, and none reserves memory
/// up to that page.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_outside_its_tablespace(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
    #[values(256, 5000, 0x7FFF_FFFF)] page_no: u32,
) {
    let fx = PoolFixture::new(imp, &[(SP, 256)], 64, None).await;
    let id = PageId { space_id: SP, page_no };
    use crate::buf::pool::{GetMode, LatchMode, api::BufferPool};
    let get = fx.stack.pool.get(id, LatchMode::Shared, GetMode::Always);
    assert_eq!(get.await.err(), Some(DbErr::Error));
}

/// A tree whose leaves are behind the first 16384 pages. A split there looks
/// for old entries before its first change, too: it fails, and the engine
/// goes on.
#[rstest]
#[tokio::test]
async fn a_split_in_the_second_group_fails_before_its_first_change(
    #[values(DbErr::OutOfMemory, DbErr::IoError)] error: DbErr,
    #[values(false, true)] with_update: bool,
) {
    let n = 16384 + 1024;
    let fx = PoolFixture::new(BIG_SPACE_POOL, &[(SP, n)], 256, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, SP, n, 0).await.unwrap();
    let page_no = fseg_create(&mut m, SP, 0, 1000).await.unwrap().unwrap();
    m.commit().await.unwrap();
    let header = FsegHeaderRef { page_no, off: 1000 };
    let up = Direction::FspUp;
    let mut last = 0;
    while last < 16384 + 64 {
        last = fseg_alloc_free_page(&mut m, SP, header, last + 1, up)
            .await
            .unwrap();
        m.commit().await.unwrap();
    }
    let mut index = kv_index_sys(true);
    create_tree(&mut m, &mut index, false).await;
    for k in 0..400 {
        insert(&mut m, &index, k * 10, &val(k, 3000)).await.unwrap();
    }
    validate(&mut m, &index).await;
    let ibuf = Arc::new(NoSecondBitmap(error.clone(), AtomicUsize::new(0)));
    fx.stack.env.set_ibuf_hooks(Some(ibuf.clone()));
    let work = async {
        for k in 300..399 {
            let v = val(k, 7000);
            match with_update {
                true => update(&mut m, &index, k * 10, &v).await?,
                false => insert(&mut m, &index, k * 10 + 5, &v).await?,
            }
        }
        Ok(())
    };
    let r = tokio::time::timeout(Duration::from_secs(20), work).await;
    let n = ibuf.1.load(Ordering::SeqCst);
    let stopped = fx.stack.env.has_stopped();
    assert_eq!((r, stopped), (Ok(Err(error)), false), "{n} looks");
}

/// An insert buffer that counts the new pages whose entries weren't looked up
/// before the first change.
struct LateLooks(AtomicUsize);

impl IbufHooks for LateLooks {
    fn should_try(&self, _: &IndexDef, _: bool) -> bool {
        false
    }

    fn insert(
        self: Arc<Self>,
        _: IndexDef,
        _: DTuple,
        _: PageId,
        _: TrxId,
    ) -> BoxFuture<'static, Result<bool, DbErr>> {
        unreachable!("should_try")
    }

    fn free_excess_pages(
        self: Arc<Self>,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        Box::pin(async { Ok(()) })
    }

    fn buffered_pages(
        self: Arc<Self>,
        _: PageId,
    ) -> BoxFuture<'static, Result<Vec<PageNo>, DbErr>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn page_created(
        self: Arc<Self>,
        _: PageId,
    ) -> BoxFuture<'static, Result<(), DbErr>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

/// The free extents of a tablespace are in three groups by turns, so a tree
/// often gets a page of another group than that of its hint. It always looks
/// for old entries there before its first change.
#[tokio::test]
async fn changes_look_in_the_groups_of_all_new_pages() {
    let n = 2 * 16384 + 1024;
    let fx = PoolFixture::new(BIG_SPACE_POOL, &[(SP, n)], 256, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, SP, n, 0).await.unwrap();
    let page_no = fseg_create(&mut m, SP, 0, 1000).await.unwrap().unwrap();
    m.commit().await.unwrap();
    let header = FsegHeaderRef { page_no, off: 1000 };
    let up = Direction::FspUp;
    let mut last = 0;
    while last < 2 * 16384 + 640 {
        last = fseg_alloc_free_page(&mut m, SP, header, last + 1, up)
            .await
            .unwrap();
        m.commit().await.unwrap();
    }
    for extent in 2..10 {
        for group in 0..3 {
            for page in 0..64 {
                let page = group * 16384 + extent * 64 + page;
                fseg_free_page(&mut m, SP, header, page).await.unwrap();
                m.commit().await.unwrap();
            }
        }
    }
    let mut index = kv_index_sys(true);
    create_tree(&mut m, &mut index, false).await;
    for k in 0..400 {
        insert(&mut m, &index, k * 10, &val(k, 3000)).await.unwrap();
    }
    let ibuf = Arc::new(LateLooks(AtomicUsize::new(0)));
    fx.stack.env.set_ibuf_hooks(Some(ibuf.clone()));
    for k in 0..400 {
        update(&mut m, &index, k * 10, &val(k, 7000)).await.unwrap();
    }
    assert_eq!(ibuf.0.load(Ordering::SeqCst), 0);
    validate(&mut m, &index).await;

    // A father may be in a group that nobody has looked at. After a change,
    // the new page isn't taken from there.
    let segs = index.segs.get().unwrap();
    let normal = AllocType::Normal;
    let r = fsp_reserve_free_extents(&mut m, SP, 1, normal).await;
    assert_eq!(r, Ok((true, 1)));
    m.buffered.retain(|(bitmap, _)| bitmap.page_no != 2 * 16384 + 1);
    let mut pages = Vec::new();
    for hint in [0, 2 * 16384 + 5] {
        let top = segs.top;
        let page = fseg_alloc_free_page_of(&mut m, SP, top, hint, up).await;
        pages.push(page.unwrap());
        assert!(m.has_modifications());
    }
    assert_eq!(ibuf.0.load(Ordering::SeqCst), 0, "{pages:?}");
    m.release_free_extents(SP, 1);
    m.commit().await.unwrap();
}

/// The same for splits in steps: a step that splits a father reserves nothing,
/// and its page can come from another group than the father.
#[tokio::test]
async fn steps_look_in_the_groups_of_all_new_pages() {
    let n = 2 * 16384 + 1024;
    let fx = PoolFixture::new(BIG_SPACE_POOL, &[(SP, n)], 256, None).await;
    let mut m = fx.stack.mtr().await.unwrap();
    fsp_header_init(&mut m, SP, n, 0).await.unwrap();
    let page_no = fseg_create(&mut m, SP, 0, 1000).await.unwrap().unwrap();
    m.commit().await.unwrap();
    let header = FsegHeaderRef { page_no, off: 1000 };
    let up = Direction::FspUp;
    let mut last = 0;
    while last < 16384 + 640 {
        last = fseg_alloc_free_page(&mut m, SP, header, last + 1, up)
            .await
            .unwrap();
        m.commit().await.unwrap();
    }
    let mut index = kv_index_prefix(true);
    index.space = SP;
    index.page = btr_create_index(&mut m, index.type_, SP, &index)
        .await
        .unwrap()
        .unwrap();
    m.commit().await.unwrap();
    let ibuf = Arc::new(LateLooks(AtomicUsize::new(0)));
    fx.stack.env.set_ibuf_hooks(Some(ibuf.clone()));
    for k in 0..3000 {
        insert_in_steps(&mut m, &index, k, &val(k, 500)).await.unwrap();
    }
    assert_eq!(ibuf.0.load(Ordering::SeqCst), 0);
    validate(&mut m, &index).await;
}

/// An insert meets a page that can't be laid out anew. The page stays as it
/// was, so it is an error of the statement, and the engine goes on.
#[tokio::test]
async fn an_insert_into_a_damaged_page_changes_nothing() {
    use crate::page::{
        page0page::{
            PAGE_GARBAGE, PAGE_HEADER, PAGE_HEAP_TOP, PAGE_N_DIR_SLOTS,
            page_get_infimum_rec, page_rec_get_next,
        },
        page0types::PageWrite,
    };
    let fx = PoolFixture::new(pool_from_env(), &[(SP, 256)], 64, None).await;
    let mut index = kv_index_sys(true);
    let mut m = fx.stack.mtr().await.unwrap();
    create_tree(&mut m, &mut index, true).await;
    for k in 0..60 {
        insert(&mut m, &index, k, &val(k, 100)).await.unwrap();
    }
    // All free space is between the records, and the second one leads nowhere.
    let mut p = FilePages::page_mut(&mut m, SP, index.page).await.unwrap();
    let b = p.as_ref();
    let at = |off: usize| {
        let off = PAGE_HEADER + off;
        usize::from(u16::from_be_bytes([b[off], b[off + 1]]))
    };
    let end = UNIV_PAGE_SIZE - 8 - 2 * at(PAGE_N_DIR_SLOTS);
    let garbage = at(PAGE_GARBAGE) + end - at(PAGE_HEAP_TOP);
    let first = page_rec_get_next(b, page_get_infimum_rec(b)).unwrap();
    let second = page_rec_get_next(b, first).unwrap();
    p.write_u16(PAGE_HEADER + PAGE_HEAP_TOP, end as u16);
    p.write_u16(PAGE_HEADER + PAGE_GARBAGE, garbage as u16);
    p.write_u16(second - 2, 5u16.wrapping_sub(second as u16));
    m.commit().await.unwrap();
    let before =
        FilePages::page(&mut m, SP, index.page).await.unwrap().to_vec();
    m.commit().await.unwrap();

    let mut entry = kv_tuple(&index, 100, Some(&val(100, 100)));
    let mut cur = BtrCur::for_index(&index);
    btr_cur_search_to_nth_level(
        &mut m,
        &index,
        0,
        &entry,
        PAGE_CUR_LE,
        BTR_MODIFY_LEAF,
        &mut cur,
    )
    .await
    .unwrap();
    let r = btr_cur_optimistic_insert(
        &mut m, NO_LOG, &mut cur, &index, &mut entry, 0, &mut None, &mut None,
    )
    .await;
    assert_eq!(r.as_ref().err(), Some(&DbErr::Corruption));
    let now = FilePages::page(&mut m, SP, index.page).await.unwrap();
    assert!(now == &before[..], "the page has changed");
    let r = m.commit_after(&r).await;
    assert_eq!((r, fx.stack.env.has_stopped()), (Ok(()), false));
}
