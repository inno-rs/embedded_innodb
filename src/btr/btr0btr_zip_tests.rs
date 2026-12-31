//! B-trees in compressed tablespaces (`ROW_FORMAT=COMPRESSED`): every
//! zip path of `btr0btr` / `btr0cur` under workloads on each compressed
//! page size, on the in-memory double (every commit runs the redo
//! self-check, which rejects an uncompressed write to a compressed index
//! page) and on the buffer pool with a crash and recovery. Trees are
//! validated (`page_zip_validate` of every page), compared with a model
//! and with the same operations on an uncompressed tree, and rebuilt
//! byte for byte by replaying their redo log.
#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use proptest::prelude::*;
use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use crate::{
    btr::{
        btr0btr::{
            btr_create_index, btr_page_get_next, btr_print_index,
            btr_validate_index, frame_mut,
        },
        btr0btr_tests::tests::{
            SPACE, new_tree, scan, tree_delete, tree_insert, tree_update,
            validate,
        },
        btr0cur::*,
        btr0io::{BtrIo, MemBtr, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::*,
        btr0upd::{RollPtr, Upd, UpdField, dict_index_get_sys_col_pos},
    },
    buf::pool::PoolImpl,
    data::data0types::{
        BigRec, DATA_BLOB, DATA_INT, DATA_NOT_NULL, DATA_TRX_ID,
        DATA_UNSIGNED, DATA_VARCHAR, DTuple,
    },
    fil::fil0types::{FIL_PAGE_TYPE, FILL_NULL},
    fsp::{
        fsp0ahead::Ahead,
        fsp0fsp::{
            FspHeader, fsp_alloc_free_page, fsp_free_page, fsp_header_init,
            fsp_validate,
        },
    },
    fut::fut0fut::{FilePages, waiting},
    ibuf::{
        ibuf0bitmap::{ibuf_bitmap_get_bits, ibuf_index_page_calc_free_low},
        ibuf0types::IBUF_BITMAP_FREE,
    },
    innodb::innodb0types::{DbErr, PageId, SpaceId, TrxId, UNIV_PAGE_SIZE},
    lock::lock0types::PageRef,
    log::{
        log0apply::recv_apply_log_rec_body_page, log0recv::recv_parse_log_rec,
    },
    mtr::{mtr0stop::Stop, mtr0types::MlogType},
    page::{
        page0cur::{PAGE_CUR_LE, page_cur_delete_rec_logged},
        page0page::{
            page_get_level, page_get_max_insert_size, page_get_user_recs,
            page_is_leaf, page_rec_is_user_rec,
        },
        page0zip::{
            PageZipDes, page_zip_available, page_zip_compress,
            page_zip_rec_needs_ext, page_zip_validate,
        },
    },
    rem::{
        rem0rec::{rec_get_deleted_flag, rec_get_nth_field, rec_get_offsets},
        rem0types::{DICT_CLUSTERED, DICT_NORMALIZED, FieldDef, IndexDef},
    },
    tests::{
        test0blob::*,
        test0pool::{PoolFixture, PoolOpts},
        test0utils::{
            block, kv_index_sys, kv_key, kv_key_bytes, kv_rec_key, kv_tuple,
            kv_val_field,
        },
    },
};

/// The compressed page sizes.
const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];
const NO_LOG: usize =
    BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;

/// `FSP_SPACE_FLAGS` of a compact table with `zip_size` pages.
fn zflags(zip_size: usize) -> u32 {
    (((zip_size / 512).trailing_zeros()) << 1) | 1
}

/// The longest value whose record never needs external storage on a
/// page of `zip_size`.
fn max_val(zip_size: usize) -> usize {
    match zip_size {
        1024 => 150,
        2048 => 300,
        _ => 400,
    }
}

fn val(k: u32, len: usize, salt: u8) -> Vec<u8> {
    (0..len).map(|i| (k as usize * 7 + i / 3) as u8 ^ salt).collect()
}

/// A compressed tablespace of `n_pages` with an empty tree of `index`.
async fn create_zip_tree<IO: BtrIo>(
    io: &mut IO,
    space: u32,
    n_pages: u32,
    zip_size: usize,
    index: &mut IndexDef,
) {
    waiting(io, |io| fsp_header_init(io, space, n_pages, zflags(zip_size)))
        .await
        .unwrap();
    io.commit().await.unwrap();
    index.space = space;
    index.page =
        waiting(io, |io| btr_create_index(io, index.type_, space, index))
            .await
            .unwrap()
            .unwrap();
    io.commit().await.unwrap();
}

/// An empty clustered [`kv_index_sys`] tree in a compressed space.
fn new_zip_tree(zip_size: usize, n_pages: u32) -> (MemBtr, IndexDef) {
    let mut io = MemBtr::new();
    io.spaces.create_space_zip(SPACE, n_pages, zip_size);
    let mut index = kv_index_sys(true);
    block(create_zip_tree(&mut io, SPACE, n_pages, zip_size, &mut index));
    (io, index)
}

/// A secondary index `(value VARCHAR(100), key INT)` of a compact table.
fn sec_index() -> IndexDef {
    IndexDef::new(
        9,
        0,
        0,
        true,
        0,
        2,
        vec![
            FieldDef::new(DATA_VARCHAR as u16, 0, 100, true),
            FieldDef::new(
                DATA_INT as u16,
                (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                4,
                true,
            ),
        ],
    )
}

fn sec_tuple(index: &IndexDef, key: u32, v: &[u8]) -> DTuple {
    let mut t =
        kv_tuple(&crate::tests::test0utils::kv_index(true), key, Some(v));
    t.fields.swap(0, 1);
    t.fields[0].dtype = index.fields[0].dtype();
    t.fields[1].dtype = index.fields[1].dtype();
    t.n_fields_cmp = 2;
    t
}

// ---------------------------------------------------------------------------
// A transaction that writes system columns (no locks, no undo log).

struct TestTrx {
    id: u64,
    roll: RollPtr,
}

impl<IO: BtrIo + ?Sized> BtrTrx<IO> for TestTrx {
    fn undo_reserve(
        &mut self,
        _: &mut IO,
        _: &IndexDef,
        _: UndoFor<'_>,
    ) -> Result<(), Stop> {
        Ok(())
    }

    fn undo_ahead(
        &mut self,
        _: &mut Ahead<'_>,
        _: SpaceId,
    ) -> Result<(), Stop> {
        Ok(())
    }

    fn undo_write(&mut self, _: &mut IO) -> Result<RollPtr, DbErr> {
        self.roll += 1;
        Ok(self.roll)
    }

    fn insert_check_and_lock(
        &mut self,
        _: usize,
        _: &IndexDef,
        _: PageRef,
        _: usize,
    ) -> Result<bool, DbErr> {
        Ok(false)
    }

    fn trx_id(&self) -> TrxId {
        TrxId(self.id)
    }

    fn modify_check_and_lock(
        &mut self,
        _: usize,
        _: &IndexDef,
        _: PageRef,
        _: usize,
        _: Option<TrxId>,
    ) -> Result<(), DbErr> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Operations, generic over the page environment.

/// A row of the model: value, delete mark, `DB_TRX_ID`.
type Row = (Option<Vec<u8>>, bool, u64);

async fn position<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    search: &DTuple,
    latch_mode: usize,
    cur: &mut BtrCur,
) {
    *cur = BtrCur::for_index(index);
    btr_cur_search_to_nth_level(
        io,
        index,
        0,
        search,
        PAGE_CUR_LE,
        latch_mode,
        cur,
    )
    .await
    .unwrap();
}

fn flags_of(trx: &Option<&mut TestTrx>) -> usize {
    if trx.is_some() { BTR_NO_LOCKING_FLAG } else { NO_LOG }
}

/// `row_ins_index_entry_low`.
async fn insert<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    mut entry: DTuple,
    mut trx: Option<&mut TestTrx>,
) -> Result<(), DbErr> {
    let flags = flags_of(&trx);
    let mut cur = BtrCur::for_index(index);
    position(io, index, &entry, BTR_MODIFY_LEAF, &mut cur).await;
    let mut big = None;
    let r = {
        let mut thr: Option<&mut dyn BtrTrx<_>> =
            trx.as_mut().map(|t| &mut **t as &mut dyn BtrTrx<_>);
        waiting(io, |io| {
            btr_cur_optimistic_insert(
                io, flags, &mut cur, index, &mut entry, 0, &mut thr, &mut big,
            )
        })
        .await
    };
    io.commit().await.unwrap();
    if let InsertResult::Inserted(_) = r? {
        store_big(io, index, &entry, big).await?;
        return Ok(());
    }
    position(io, index, &entry, BTR_MODIFY_TREE, &mut cur).await;
    let r = {
        let mut thr: Option<&mut dyn BtrTrx<_>> =
            trx.as_mut().map(|t| &mut **t as &mut dyn BtrTrx<_>);
        waiting(io, |io| {
            btr_cur_pessimistic_insert(
                io, flags, &mut cur, index, &mut entry, 0, &mut thr, &mut big,
            )
        })
        .await
    };
    io.commit().await.unwrap();
    r?;
    store_big(io, index, &entry, big).await?;
    Ok(())
}

/// The second half of `row_ins_index_entry_low` / `row_upd_clust_rec`:
/// writes the externally stored columns of the record `search` (in
/// compressed BLOB pages in a compressed space) under `BTR_MODIFY_TREE`.
async fn store_big<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    search: &DTuple,
    big: Option<BigRec>,
) -> Result<(), DbErr> {
    let Some(big) = big else { return Ok(()) };
    let mut cur = BtrCur::for_index(index);
    position(io, index, search, BTR_MODIFY_TREE, &mut cur).await;
    let offsets = {
        let p = io.page(cur.page.space_id, cur.page.page_no).await.unwrap();
        rec_get_offsets(p, cur.rec, index, usize::MAX).unwrap()
    };
    let r = btr_store_big_rec_extern_fields(
        io, index, cur.page, cur.rec, &offsets, &big,
    )
    .await;
    io.commit().await.unwrap();
    r
}

/// Positions on `key` of the clustered tree; whether it exists.
async fn find<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    latch_mode: usize,
    cur: &mut BtrCur,
) -> bool {
    position(io, index, &kv_key(index, key), latch_mode, cur).await;
    let p = io.page(cur.page.space_id, cur.page.page_no).await.unwrap();
    page_rec_is_user_rec(cur.rec) && kv_rec_key(p, index, cur.rec) == key
}

/// `row_upd_clust_rec`: the value of `key` becomes `v`. Returns the
/// outcome of the optimistic update.
async fn update<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    key: u32,
    v: Option<&[u8]>,
    mut trx: Option<&mut TestTrx>,
) -> Result<UpdateResult, DbErr> {
    let flags = flags_of(&trx);
    let f = kv_val_field(index);
    let update = Upd {
        info_bits: 0,
        fields: vec![UpdField {
            field_no: f,
            new_val: kv_tuple(index, key, v).fields[f].clone(),
            orig_len: 0,
        }],
    };
    if trx.is_none() {
        let search = kv_key(index, key);
        btr_free_values_before(io, index, &search, Some(&update)).await?;
    }
    let mut cur = BtrCur::for_index(index);
    assert!(find(io, index, key, BTR_MODIFY_LEAF, &mut cur).await);
    let r = {
        let mut thr: Option<&mut dyn BtrTrx<_>> =
            trx.as_mut().map(|t| &mut **t as &mut dyn BtrTrx<_>);
        waiting(io, |io| {
            btr_cur_optimistic_update(
                io, flags, &mut cur, index, &update, 0, &mut thr,
            )
        })
        .await
    };
    io.commit().await.unwrap();
    let optim = r?;
    if optim == UpdateResult::Success {
        return Ok(optim);
    }
    assert!(find(io, index, key, BTR_MODIFY_TREE, &mut cur).await);
    let mut big = None;
    let r = {
        let mut thr: Option<&mut dyn BtrTrx<_>> =
            trx.as_mut().map(|t| &mut **t as &mut dyn BtrTrx<_>);
        waiting(io, |io| {
            btr_cur_pessimistic_update(
                io, flags, &mut cur, index, &update, 0, &mut thr, &mut big,
            )
        })
        .await
    };
    io.commit().await.unwrap();
    r?;
    store_big(io, index, &kv_key(index, key), big).await?;
    Ok(optim)
}

/// `row_purge_remove_clust_if_poss` / `row_purge_remove_sec_if_poss`.
async fn delete<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    search: &DTuple,
) -> Result<(), DbErr> {
    btr_free_values_before(io, index, search, None).await?;
    let mut cur = BtrCur::for_index(index);
    position(io, index, search, BTR_MODIFY_LEAF, &mut cur).await;
    assert!(page_rec_is_user_rec(cur.rec));
    let r =
        waiting(io, |io| btr_cur_optimistic_delete(io, &mut cur, index)).await;
    io.commit().await.unwrap();
    if r? {
        return Ok(());
    }
    position(io, index, search, BTR_MODIFY_TREE, &mut cur).await;
    let r = waiting(io, |io| {
        btr_cur_pessimistic_delete(io, false, &mut cur, index)
    })
    .await;
    io.commit().await.unwrap();
    r.map(|_| ())
}

/// `btr_cur_del_mark_set_clust_rec` / `_sec_rec` of the record `search`.
async fn del_mark<IO: BtrIo>(
    io: &mut IO,
    index: &IndexDef,
    search: &DTuple,
    on: bool,
    mut trx: Option<&mut TestTrx>,
) -> Result<(), DbErr> {
    let flags = flags_of(&trx);
    let mut cur = BtrCur::for_index(index);
    position(io, index, search, BTR_MODIFY_LEAF, &mut cur).await;
    assert!(page_rec_is_user_rec(cur.rec));
    let r = {
        let mut thr: Option<&mut dyn BtrTrx<_>> =
            trx.as_mut().map(|t| &mut **t as &mut dyn BtrTrx<_>);
        if index.is_clust() {
            waiting(io, |io| {
                btr_cur_del_mark_set_clust_rec(
                    io, flags, &cur, index, on, &mut thr,
                )
            })
            .await
        } else {
            btr_cur_del_mark_set_sec_rec(io, flags, &cur, index, on, &mut thr)
        }
    };
    io.commit().await.unwrap();
    r
}

/// The leaf pages from the left, latched one at a time.
async fn leaves<IO: BtrIo>(io: &mut IO, index: &IndexDef) -> Vec<PageId> {
    let mut cur = BtrCur::for_index(index);
    btr_cur_open_at_index_side(io, true, index, BTR_SEARCH_LEAF, &mut cur)
        .await
        .unwrap();
    io.commit().await.unwrap();
    let mut out = vec![cur.page];
    loop {
        let last = *out.last().unwrap();
        io.latch_page(last, PageLatch::S).await.unwrap();
        let next = btr_page_get_next(
            io.page(last.space_id, last.page_no).await.unwrap(),
        );
        io.commit().await.unwrap();
        if next == FILL_NULL {
            return out;
        }
        out.push(PageId { space_id: last.space_id, page_no: next });
    }
}

/// The clustered rows: key, value, delete mark and `DB_TRX_ID`.
async fn rows<IO: BtrIo>(io: &mut IO, index: &IndexDef) -> BTreeMap<u32, Row> {
    let trx_pos = dict_index_get_sys_col_pos(index, DATA_TRX_ID).unwrap();
    let mut out = BTreeMap::new();
    for page in leaves(io, index).await {
        io.latch_page(page, PageLatch::S).await.unwrap();
        let p = io.page(page.space_id, page.page_no).await.unwrap().to_vec();
        for r in page_get_user_recs(&p).unwrap() {
            let offsets = rec_get_offsets(&p, r, index, usize::MAX).unwrap();
            let f = kv_val_field(index);
            let v = if offsets.nth_extern(f) {
                Some(
                    btr_rec_copy_externally_stored_field(
                        io, index, page, r, &offsets, f,
                    )
                    .await
                    .unwrap(),
                )
            } else {
                rec_get_nth_field(&p, r, &offsets, f).map(<[u8]>::to_vec)
            };
            let t = rec_get_nth_field(&p, r, &offsets, trx_pos).unwrap();
            let mut id = [0u8; 8];
            id[2..].copy_from_slice(t);
            out.insert(
                kv_rec_key(&p, index, r),
                (v, rec_get_deleted_flag(&p, r, true), u64::from_be_bytes(id)),
            );
        }
        io.commit().await.unwrap();
    }
    out
}

/// Asserts `got == want`, naming the first differing keys.
#[track_caller]
fn assert_rows(got: &BTreeMap<u32, Row>, want: &BTreeMap<u32, Row>) {
    if got == want {
        return;
    }
    let keys: std::collections::BTreeSet<u32> =
        got.keys().chain(want.keys()).copied().collect();
    let diff: Vec<String> = keys
        .into_iter()
        .filter(|k| got.get(k) != want.get(k))
        .take(5)
        .map(|k| {
            let f = |r: Option<&Row>| {
                r.map(|r| {
                    (
                        r.0.as_ref().map(|v| (v.len(), v.first().copied())),
                        r.1,
                        r.2,
                    )
                })
            };
            format!("{k}: got {:?} want {:?}", f(got.get(&k)), f(want.get(&k)))
        })
        .collect();
    panic!("rows differ: {diff:#?}");
}

/// `btr_validate_index` (which validates every compressed page), and
/// every compressed page decompresses to its frame.
async fn check<IO: BtrIo>(io: &mut IO, index: &IndexDef) {
    if let Err(e) = btr_validate_index(io, index).await {
        let dump = btr_print_index(io, index).await.unwrap_or_default();
        panic!("btr_validate_index: {e}\n{dump}");
    }
}

/// The free bits of every leaf of the secondary `index` never promise
/// more than the page has.
async fn check_free_bits<IO: BtrIo>(io: &mut IO, index: &IndexDef) {
    for page in leaves(io, index).await {
        io.latch_page(page, PageLatch::X).await.unwrap();
        let actual = {
            let (p, z) = io.page_zip(page).unwrap();
            assert!(z.is_some());
            ibuf_index_page_calc_free_low(p, z)
        };
        let bits =
            waiting(io, |io| ibuf_bitmap_get_bits(io, page, IBUF_BITMAP_FREE))
                .await
                .unwrap()
                .unwrap();
        io.commit().await.unwrap();
        assert!(bits <= actual, "page {page}: free bits {bits} > {actual}");
    }
}

// ---------------------------------------------------------------------------
// Redo replay on the in-memory double.

/// Replays every committed record group of `io` from zero pages
/// (compressed pages from zero images) and compares every index page,
/// frame and compressed image, with the pages of `io`.
fn replay_matches(io: &mut MemBtr, zip_size: usize) -> usize {
    let mut imgs: HashMap<u32, (Vec<u8>, PageZipDes)> = HashMap::new();
    for group in &io.spaces.committed {
        let mut pos = 0;
        while pos < group.len() {
            let (r, len) = recv_parse_log_rec(&group[pos..]).unwrap();
            pos += len;
            if matches!(
                r.ty,
                MlogType::MLogMultiRecEnd | MlogType::MLogDummyRecord
            ) || r.space != SPACE
            {
                continue;
            }
            let (f, z) = imgs.entry(r.page_no).or_insert_with(|| {
                (vec![0u8; UNIV_PAGE_SIZE], PageZipDes::new(zip_size))
            });
            if r.ty == MlogType::MLogInitFilePage {
                f.fill(0);
            }
            recv_apply_log_rec_body_page(&r, f, Some(z)).unwrap_or_else(|e| {
                panic!("{:?} on page {}: {e:?}", r.ty, r.page_no)
            });
        }
    }
    let mut n = 0;
    for (no, (f, z)) in &imgs {
        let index_page =
            u16::from_be_bytes([f[FIL_PAGE_TYPE], f[FIL_PAGE_TYPE + 1]])
                == crate::fil::fil0types::FilPageType::Index as u16;
        let (pf, pz) = io.spaces.page_and_zip(SPACE, *no).unwrap();
        let live =
            u16::from_be_bytes([pf[FIL_PAGE_TYPE], pf[FIL_PAGE_TYPE + 1]])
                == crate::fil::fil0types::FilPageType::Index as u16;
        if !index_page || !live {
            continue;
        }
        let pz = pz.unwrap();
        assert!(page_zip_validate(z, f), "page {no}: replayed image");
        assert_eq!(&z.data[..], &pz.data[..], "page {no}: compressed image");
        assert!(f[..] == pf[..], "page {no}: frame differs after replay");
        n += 1;
    }
    n
}

// ---------------------------------------------------------------------------
// The workloads.

/// Random inserts, size-changing and in-place updates (some writing the
/// system columns), delete marks and deletes on a clustered tree of each
/// compressed page size: every structural operation (splits, root raises,
/// merges, lifts and discards) runs, the tree matches the model, and
/// replaying the redo log rebuilds every page byte for byte.
#[rstest]
fn clustered_workload(
    #[values(1024, 2048, 4096, 8192, 16384)] zip_size: usize,
) {
    let (mut io, index) = new_zip_tree(zip_size, 1024);
    let mut rng = ChaCha8Rng::seed_from_u64(zip_size as u64);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    let mut trx = TestTrx { id: 77, roll: 0 };
    let n = 900u32;
    let mut keys: Vec<u32> = (0..n).collect();
    keys.shuffle(&mut rng);
    let cap = max_val(zip_size);
    for (i, &k) in keys.iter().enumerate() {
        let v = val(k, rng.random_range(0..cap), 0);
        let t = (i % 3 == 0).then_some(&mut trx);
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), t))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
        if i % 300 == 0 {
            block(check(&mut io, &index));
        }
    }
    block(check(&mut io, &index));
    assert!(
        page_get_level(io.spaces.frame(SPACE, index.page).unwrap()) >= 1,
        "the tree grew"
    );
    assert_rows(&block(rows(&mut io, &index)), &model);

    // Updates: same size (in place), other sizes, NULL.
    for i in 0..600u32 {
        let k = rng.random_range(0..n);
        let v = match i % 4 {
            0 => {
                let old = model[&k].0.as_ref().map_or(0, Vec::len);
                (old > 0).then(|| val(k, old, 0x5a))
            }
            1 => None,
            _ => Some(val(k, rng.random_range(0..cap), i as u8)),
        };
        let with_trx = i % 2 == 0;
        let t = with_trx.then_some(&mut trx);
        block(update(&mut io, &index, k, v.as_deref(), t)).unwrap();
        let row = model.get_mut(&k).unwrap();
        row.0 = v;
        if with_trx {
            row.2 = 77;
        }
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);

    // Delete marks with and without system columns, and back.
    for i in 0..200u32 {
        let k = rng.random_range(0..n);
        let on = !model[&k].1;
        let with_trx = i % 2 == 0;
        trx.id = 100 + u64::from(i);
        let t = with_trx.then_some(&mut trx);
        block(del_mark(&mut io, &index, &kv_key(&index, k), on, t)).unwrap();
        let row = model.get_mut(&k).unwrap();
        row.1 = on;
        if with_trx {
            row.2 = 100 + u64::from(i);
        }
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    let n_pages = replay_matches(&mut io, zip_size);
    assert!(n_pages > 2);

    // Delete everything but a few, in random order.
    keys.shuffle(&mut rng);
    for (i, &k) in keys.iter().enumerate().take(n as usize - 3) {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
        if i % 200 == 0 {
            block(check(&mut io, &index));
            assert_rows(&block(rows(&mut io, &index)), &model);
        }
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    assert_eq!(
        page_get_level(io.spaces.frame(SPACE, index.page).unwrap()),
        0,
        "the tree shrank to its root"
    );
    replay_matches(&mut io, zip_size);
    let mut io2 = io;
    assert!(fsp_validate(&mut io2, SPACE).is_ok());
}

/// Ascending and descending inserts (the split point heuristics, and the
/// insert into an empty upper half of a compressed page) with long
/// records, then deleting from both ends.
#[rstest]
fn sequential_inserts(
    #[values(1024, 2048, 4096, 8192, 16384)] zip_size: usize,
    #[values(true, false)] ascending: bool,
) {
    let (mut io, index) = new_zip_tree(zip_size, 1024);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    let n = 500u32;
    let cap = max_val(zip_size);
    for i in 0..n {
        let k = if ascending { i } else { n - i };
        let v = val(k, cap - (i as usize % 16), 1);
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), None))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    let keys: Vec<u32> = model.keys().copied().collect();
    let (lo, hi) = keys.split_at(keys.len() / 2);
    for k in lo.iter().copied().chain(hi.iter().rev().copied()) {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
    }
    block(check(&mut io, &index));
    assert!(block(rows(&mut io, &index)).is_empty());
    replay_matches(&mut io, zip_size);
}

/// A secondary index on a compressed space: inserts, delete marks
/// (raising `PAGE_MAX_TRX_ID`) and deletes keep the insert buffer free
/// bits of every leaf within the page's free space.
#[rstest]
fn secondary_index_free_bits(#[values(1024, 4096, 16384)] zip_size: usize) {
    let mut io = MemBtr::new();
    io.spaces.create_space_zip(SPACE, 1024, zip_size);
    let mut index = sec_index();
    block(create_zip_tree(&mut io, SPACE, 1024, zip_size, &mut index));
    let mut rng = ChaCha8Rng::seed_from_u64(3);
    let mut trx = TestTrx { id: 5, roll: 0 };
    let mut present = BTreeMap::new();
    for i in 0..1500u32 {
        let k = rng.random_range(0..4000u32);
        let v = val(k, rng.random_range(0..100), 2);
        if present.contains_key(&(v.clone(), k)) {
            continue;
        }
        let t = (i % 2 == 0).then_some(&mut trx);
        block(insert(&mut io, &index, sec_tuple(&index, k, &v), t)).unwrap();
        present.insert((v, k), false);
    }
    block(check(&mut io, &index));
    block(check_free_bits(&mut io, &index));
    let all: Vec<_> = present.keys().cloned().collect();
    for (i, (v, k)) in all.iter().enumerate() {
        match i % 3 {
            0 => {
                block(del_mark(
                    &mut io,
                    &index,
                    &sec_tuple(&index, *k, v),
                    true,
                    Some(&mut trx),
                ))
                .unwrap();
            }
            1 => {
                block(delete(&mut io, &index, &sec_tuple(&index, *k, v)))
                    .unwrap();
                present.remove(&(v.clone(), *k));
            }
            _ => {}
        }
    }
    block(check(&mut io, &index));
    block(check_free_bits(&mut io, &index));
    // The entries left, in order.
    let mut left = Vec::new();
    for page in block(leaves(&mut io, &index)) {
        let p = io.spaces.frame(SPACE, page.page_no).unwrap().to_vec();
        assert!(page_is_leaf(&p));
        for r in page_get_user_recs(&p).unwrap() {
            let offsets = rec_get_offsets(&p, r, &index, usize::MAX).unwrap();
            let v = rec_get_nth_field(&p, r, &offsets, 0).unwrap().to_vec();
            let k = rec_get_nth_field(&p, r, &offsets, 1).unwrap();
            left.push((v, u32::from_be_bytes(k.try_into().unwrap())));
        }
    }
    left.sort();
    assert_eq!(left, present.keys().cloned().collect::<Vec<_>>());
    replay_matches(&mut io, zip_size);
}

/// Inserts rows until the tablespace of `max` pages is full, then updates and
/// deletes them. A change that finds no space changes nothing. Returns how many
/// inserts and other changes found none.
fn change_in_a_full_space(
    io: &mut MemBtr,
    index: &IndexDef,
    seed: u64,
    max: u32,
    cap: usize,
) -> [usize; 2] {
    io.spaces.set_max_size(SPACE, Some(max));
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut trx = TestTrx { id: 1, roll: 0 };
    let mut model: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut full = [0; 2];
    for i in 0..20_000 {
        let k = rng.random_range(0..100_000);
        let inserts = full[0] < 5;
        if index.fields[0].col_len == 0 && kv_key_bytes(index, k).len() < 1500
        {
            continue;
        }
        // Most new versions are longer.
        let len = rng.random_range(0..cap / 2);
        let len = match i % 16 {
            _ if inserts => len,
            0 => 0,
            _ => len + cap / 2,
        };
        let v: Vec<u8> = (0..len).map(|_| rng.random()).collect();
        let old = model.range(k..).next().map(|(k, _)| *k);
        let (key, new, r) = match old {
            Some(k) if !inserts && i % 64 == 0 => {
                (k, None, block(delete(io, index, &kv_key(index, k))))
            }
            Some(k) if !inserts => {
                let r = update(io, index, k, Some(&v), Some(&mut trx));
                let r = block(r).map(|_| ());
                (k, Some(v), r)
            }
            _ if model.contains_key(&k) => continue,
            _ => {
                let t = kv_tuple(index, k, Some(&v));
                (k, Some(v), block(insert(io, index, t, Some(&mut trx))))
            }
        };
        match r {
            Ok(()) => {
                match new {
                    Some(v) => model.insert(key, v),
                    None => model.remove(&key),
                };
                continue;
            }
            Err(DbErr::OutOfFileSpace) => full[usize::from(!inserts)] += 1,
            Err(e) => panic!("seed {seed}, {max} pages, change {i}: {e:?}"),
        }
        if let Err(e) = block(btr_validate_index(io, index)) {
            panic!("seed {seed}, {max} pages, change {i}: {e}");
        }
        let got = block(rows(io, index)).into_iter();
        let got: BTreeMap<_, _> =
            got.map(|(k, r)| (k, r.0.unwrap())).collect();
        assert!(got == model, "seed {seed}, {max} pages, change {i}");
        if full[1] == 100 {
            break;
        }
    }
    assert_eq!(io.spaces.n_reserved_extents(SPACE), 0);
    full
}

/// A small file that can grow has two unused pages at most, as in 1.0.6,
/// although a split may need more in the worst case.
#[test]
fn a_small_file_grows_no_earlier() {
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 4);
    fsp_header_init(&mut io, SPACE, 4, 0).unwrap();
    let mut index = kv_index_sys(true);
    index.space = SPACE;
    let root = block(waiting(&mut io, |io| {
        btr_create_index(io, index.type_, SPACE, &index)
    }));
    index.page = root.unwrap().unwrap();
    block(io.commit()).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let mut trx = TestTrx { id: 1, roll: 0 };
    let state = |io: &mut MemBtr| {
        let p = io.spaces.frame(SPACE, 0).unwrap();
        let h = FspHeader::new_checked(p).unwrap();
        (h.size(), h.frag_n_used())
    };
    let (mut size, mut used) = state(&mut io);
    let mut keys = BTreeSet::new();
    while size < 32 {
        let k = rng.random_range(0..1_000_000);
        if !keys.insert(k) {
            continue;
        }
        let v = vec![1; rng.random_range(0..1000)];
        let t = kv_tuple(&index, k, Some(&v));
        block(insert(&mut io, &index, t, Some(&mut trx))).unwrap();
        let after = state(&mut io);
        assert!(after.0 <= size.max(used + 2), "{size} {used} {after:?}");
        (size, used) = after;
    }
    let root = io.spaces.frame(SPACE, index.page).unwrap();
    assert_eq!(page_get_level(root), 1);
}

/// The tree of a new file of 6 pages, which can grow to `max`. Its long keys are
/// not cut in the node pointers.
fn tree_with_long_keys(max: u32) -> (MemBtr, IndexDef) {
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 6);
    io.spaces.set_max_size(SPACE, Some(max));
    let mut index = kv_index_sys(true);
    index.type_ |= DICT_NORMALIZED;
    index.fields[0] = FieldDef::encoded(0);
    index.space = SPACE;
    fsp_header_init(&mut io, SPACE, 6, 0).unwrap();
    let root = block(waiting(&mut io, |io| {
        btr_create_index(io, index.type_, SPACE, &index)
    }));
    index.page = root.unwrap().unwrap();
    block(io.commit()).unwrap();
    (io, index)
}

fn used_pages(io: &mut MemBtr) -> u32 {
    let p = io.spaces.frame(SPACE, 0).unwrap();
    FspHeader::new_checked(p).unwrap().frag_n_used()
}

/// Changes rows in a file that can grow to 31 pages. Returns the changes that
/// took pages, and how many. If `full` is one of them, the file has one page
/// less than that when its turn comes, and is full otherwise. Then the change
/// is done, or it fails and changes nothing. Returns whether it failed.
fn change_rows(
    seed: u64,
    full: Option<(usize, u32)>,
) -> (Vec<(usize, u32)>, bool) {
    let (mut io, index) = tree_with_long_keys(31);
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut trx = TestTrx { id: 1, roll: 0 };
    let mut model: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut taken = Vec::new();
    for i in 0..400 {
        let k = loop {
            let k = rng.random_range(0..100_000);
            if kv_key_bytes(&index, k).len() >= 1500 {
                break k;
            }
        };
        let len = rng.random_range(0..3000);
        let v: Vec<u8> = (0..len).map(|_| rng.random()).collect();
        let old = model.range(k..).next().map(|(k, _)| *k);
        let now = full.filter(|f| f.0 == i);
        if let Some((_, n)) = now {
            let size = block(io.spaces.page(SPACE, 0)).unwrap();
            let size = FspHeader::new_checked(size).unwrap().size();
            io.spaces.set_max_size(SPACE, Some(size));
            let mut pages = Vec::new();
            loop {
                let p = fsp_alloc_free_page(&mut io, SPACE, 0);
                match p.unwrap() {
                    FILL_NULL => break,
                    p => pages.push(p),
                }
            }
            for p in pages.into_iter().take(n as usize - 1) {
                fsp_free_page(&mut io, SPACE, p).unwrap();
            }
            block(io.commit()).unwrap();
        }
        let used = used_pages(&mut io);
        let mut new = model.clone();
        let r = match old {
            Some(k) if i % 8 == 1 => {
                new.remove(&k);
                block(delete(&mut io, &index, &kv_key(&index, k)))
            }
            Some(k) if i % 2 == 1 => {
                new.insert(k, v.clone());
                let r = update(&mut io, &index, k, Some(&v), Some(&mut trx));
                block(r).map(|_| ())
            }
            _ if model.contains_key(&k) => continue,
            _ => {
                new.insert(k, v.clone());
                let t = kv_tuple(&index, k, Some(&v));
                block(insert(&mut io, &index, t, Some(&mut trx)))
            }
        };
        if r.is_ok() {
            model = new;
        }
        if now.is_some() || r.is_err() {
            assert!(matches!(r, Ok(()) | Err(DbErr::OutOfFileSpace)), "{r:?}");
            block(btr_validate_index(&mut io, &index)).unwrap();
            let got = block(rows(&mut io, &index)).into_iter();
            let got: BTreeMap<_, _> =
                got.map(|(k, r)| (k, r.0.unwrap())).collect();
            assert!(got == model, "seed {seed}, change {i}: {r:?}");
            return (taken, r.is_err());
        }
        let n = used_pages(&mut io).saturating_sub(used);
        if n > 0 {
            taken.push((i, n));
        }
    }
    (taken, false)
}

/// A change meets a file that has some of the pages it needs, but not all.
#[test]
fn a_change_with_too_few_pages() {
    let (mut large, mut failed) = (0, 0);
    for seed in 0..6 {
        for (i, n) in change_rows(seed, None).0 {
            failed += usize::from(change_rows(seed, Some((i, n))).1);
            large += usize::from(n > 2);
        }
    }
    assert!(large > 3 && failed > 30, "{large} {failed}");
}

/// In a small tablespace on a full disk, no split stops half way: a leaf, its
/// father and the root can all be full.
#[test]
fn splits_in_a_small_full_space() {
    let mut high = 0;
    for seed in 0..30 {
        let max = 8 + seed as u32 % 15;
        let (mut io, index) = tree_with_long_keys(max);
        let full = change_in_a_full_space(&mut io, &index, seed, max, 1500);
        assert_eq!(full[0], 5, "seed {seed}");
        let root = io.spaces.frame(SPACE, index.page).unwrap();
        high += usize::from(page_get_level(root) > 1);
    }
    assert!(high > 10, "{high} high trees");
}

/// The same with compressed pages, where a page can also be split because the
/// new version of a row doesn't compress.
#[rstest]
fn changes_in_a_full_compressed_space(#[values(1024, 2048)] zip_size: usize) {
    let cap = max_val(zip_size);
    let mut n = 0;
    for seed in 0..40 {
        let (mut io, index) = new_zip_tree(zip_size, 6);
        let max = 8 + seed as u32 % 23;
        n += change_in_a_full_space(&mut io, &index, seed, max, cap)[1];
    }
    assert!(n > 1000, "{n}");
}

/// Incompressible values on small compressed pages: updates in place
/// overflow the modification log (`DB_ZIP_OVERFLOW`, then a
/// recompression or a pessimistic update), and copies of record lists
/// fail to compress (the byte-for-byte `page_zip_copy_recs` fallbacks).
#[rstest]
fn incompressible_values(#[values(1024, 2048, 4096)] zip_size: usize) {
    let (mut io, index) = new_zip_tree(zip_size, 1024);
    let mut rng = ChaCha8Rng::seed_from_u64(11);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    let cap = max_val(zip_size);
    let noise = |rng: &mut ChaCha8Rng, len: usize| -> Vec<u8> {
        (0..len).map(|_| rng.random()).collect()
    };
    let mut keys: Vec<u32> = (0..400).collect();
    keys.shuffle(&mut rng);
    for &k in &keys {
        let len = rng.random_range(cap / 2..cap);
        let v = noise(&mut rng, len);
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), None))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
    }
    block(check(&mut io, &index));
    let mut results: BTreeMap<String, usize> = BTreeMap::new();
    for i in 0..1500u32 {
        let k = keys[rng.random_range(0..keys.len())];
        let old = model[&k].0.as_ref().map_or(0, Vec::len);
        // Mostly the same size (in place), sometimes longer or shorter.
        let len = match i % 5 {
            0 => rng.random_range(0..cap),
            _ => old,
        };
        let v = noise(&mut rng, len);
        let r = block(update(&mut io, &index, k, Some(&v), None)).unwrap();
        *results.entry(format!("{r:?}")).or_default() += 1;
        model.get_mut(&k).unwrap().0 = Some(v);
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    assert!(results.contains_key("ZipOverflow"), "{results:?}");
    keys.shuffle(&mut rng);
    for &k in &keys[..380] {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    // Descending and ascending runs of long incompressible records
    // around the keys left.
    for i in 0..300u32 {
        let k = if i % 2 == 0 { 10_000 - i } else { 20_000 + i };
        let v = noise(&mut rng, cap - (i as usize % 7));
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), None))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    let all: Vec<u32> = model.keys().copied().collect();
    for k in all {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
    }
    block(check(&mut io, &index));
    assert!(block(rows(&mut io, &index)).is_empty());
    replay_matches(&mut io, zip_size);
}

/// The redo self-check notices records that have gone or moved on a page whose
/// modify clock is the same.
#[test]
fn a_commit_notices_an_old_clock() {
    let delete = |raises_clock| {
        let (mut io, index) = new_tree(true);
        for k in 0..3 {
            tree_insert(&mut io, &index, k, None).unwrap();
        }
        let root = index.root_page_id();
        block(io.latch_page(root, PageLatch::X)).unwrap();
        frame_mut(&mut io, root).unwrap().redo_zip(|p, z, r| {
            let rec = page_get_user_recs(p).unwrap()[1];
            let offsets = rec_get_offsets(p, rec, &index, usize::MAX).unwrap();
            page_cur_delete_rec_logged(p, z, rec, &index, &offsets, r).unwrap()
        });
        if raises_clock {
            io.modify_clock_inc(root);
        }
        io.commit_sync();
    };
    delete(true);
    assert!(std::panic::catch_unwind(|| delete(false)).is_err());
}

/// A stored position leads back to its record after every change, also if a
/// merge has reorganized the page that takes over the records. Then its own
/// records have moved.
#[rstest]
fn positions_outlive_merges(#[values(1024, 2048)] zip_size: usize) {
    let (mut io, index) = new_zip_tree(zip_size, 1024);
    let mut rng = ChaCha8Rng::seed_from_u64(5);
    let cap = max_val(zip_size);
    let mut keys = BTreeSet::new();
    for i in 0..1500 {
        // The tree grows and shrinks.
        let share = if i / 300 % 2 == 0 { 0.8 } else { 0.2 };
        let mut stored = Vec::new();
        for &k in &keys {
            let mut pcur = BtrPcur::new(&index);
            let key = kv_key(&index, k);
            let (mode, latch) = (PAGE_CUR_LE, BTR_SEARCH_LEAF);
            block(pcur.open(&mut io, &index, &key, mode, latch)).unwrap();
            pcur.store_position(&mut io, &index).unwrap();
            block(pcur.commit_specify_mtr(&mut io)).unwrap();
            stored.push((k, pcur));
        }
        let k = rng.random_range(0..100);
        if rng.random_bool(share) && keys.insert(k) {
            let len = rng.random_range(0..cap);
            let v: Vec<u8> = (0..len).map(|_| rng.random()).collect();
            let row = kv_tuple(&index, k, Some(&v));
            block(insert(&mut io, &index, row, None)).unwrap();
        } else if keys.remove(&k) {
            block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        }
        for (k, mut pcur) in stored {
            let r = pcur.restore_position(&mut io, &index, BTR_SEARCH_LEAF);
            let is_same = block(r).unwrap();
            assert_eq!(is_same, keys.contains(&k), "key {k} at step {i}");
            if is_same {
                let p = io.held(pcur.page()).unwrap();
                assert_eq!(kv_rec_key(p, &index, pcur.rec()), k);
            }
            block(io.commit()).unwrap();
        }
    }
}

/// An update whose new version just fits on a compressed page while the old
/// one is still there. The deletion of the old one takes the last bytes of the
/// modification log, and the page can't be compressed any smaller: the new
/// version is noise, and neighbours in the heap have the same words, but
/// neighbours in the order of the keys haven't. With `garbage`, deleted
/// records leave no room in the heap, so the page must be reorganized.
#[rstest]
fn updates_that_just_fit(
    #[values(4096, 8192)] zip_size: usize,
    #[values(false, true)] garbage: bool,
    #[values(1, 2, 3)] seed: u64,
) {
    const KEY: u32 = 1000;
    let (mut io, mut index) = new_zip_tree(zip_size, 256);
    index.fields[3] = FieldDef::new(DATA_VARCHAR as u16, 0, 8000, true);
    let root = index.root_page_id();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut noise =
        |len| -> Vec<u8> { (0..len).map(|_| rng.random()).collect() };
    let longest = noise(zip_size / 4);
    let mut model = BTreeMap::from([(KEY, vec![])]);
    let row = kv_tuple(&index, KEY, Some(&[]));
    block(insert(&mut io, &index, row, None)).unwrap();
    let mut words = Vec::new();
    for i in 0.. {
        block(io.latch_page(root, PageLatch::S)).unwrap();
        let (p, z) = io.page_zip(root).unwrap();
        assert!(page_is_leaf(p));
        // Whether the longest version fits after a recompression.
        let mut z = z.unwrap().clone();
        let is_free = page_zip_compress(&mut z, p, &index, None)
            && page_zip_available(&z, true, longest.len(), true);
        block(io.commit()).unwrap();
        if !is_free {
            break;
        }
        if i % 8 == 0 {
            words = noise(8 * 6);
        }
        let picks = noise(25);
        let words = words.chunks(6).collect::<Vec<_>>();
        let mut v: Vec<u8> = picks
            .iter()
            .flat_map(|&w| words[w as usize % 8])
            .copied()
            .collect();
        v.extend(noise((zip_size - 4096) / 64));
        let k = i % 8 * 100 + i / 8;
        let row = kv_tuple(&index, k, Some(&v));
        block(insert(&mut io, &index, row, None)).unwrap();
        model.insert(k, v);
    }
    let mut gone = Vec::new();
    loop {
        block(io.latch_page(root, PageLatch::S)).unwrap();
        let p = io.page_zip(root).unwrap().0;
        let (is_leaf, room) =
            (page_is_leaf(p), page_get_max_insert_size(p, 1));
        block(io.commit()).unwrap();
        assert!(is_leaf);
        if !garbage || room < longest.len() / 2 {
            break;
        }
        // Not in order, as the page would then keep a reserve.
        let k = gone.len() as u32 * 100 + 50;
        let row = kv_tuple(&index, k, Some(&vec![0; 1500.min(room - 100)]));
        block(insert(&mut io, &index, row, None)).unwrap();
        gone.push(k);
    }
    for k in gone {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
    }
    let f = kv_val_field(&index);
    for len in (1..=longest.len()).rev() {
        let v = &longest[..len];
        let upd = Upd {
            info_bits: 0,
            fields: vec![UpdField {
                field_no: f,
                new_val: kv_tuple(&index, KEY, Some(v)).fields[f].clone(),
                orig_len: 0,
            }],
        };
        let mut cur = BtrCur::for_index(&index);
        assert!(block(find(&mut io, &index, KEY, BTR_MODIFY_LEAF, &mut cur)));
        let r = block(waiting(&mut io, |io| {
            let trx = &mut None;
            btr_cur_optimistic_update(
                io, NO_LOG, &mut cur, &index, &upd, 0, trx,
            )
        }));
        block(io.commit()).unwrap();
        let r = r.unwrap();
        if r == UpdateResult::ZipOverflow {
            continue;
        }
        assert!(len < longest.len());
        if garbage {
            assert_eq!(r, UpdateResult::Overflow);
            block(update(&mut io, &index, KEY, Some(v), None)).unwrap();
        } else {
            assert_eq!(r, UpdateResult::Success);
        }
        model.insert(KEY, v.to_vec());
        break;
    }
    let rows = block(rows(&mut io, &index));
    let rows: BTreeMap<_, _> =
        rows.into_iter().map(|(k, r)| (k, r.0.unwrap())).collect();
    assert!(rows == model);
}

/// The longest value of a [`kv_index_sys`] record that is stored locally
/// on a page of `zip_size` (`page_zip_rec_needs_ext`).
fn longest_local(index: &IndexDef, zip_size: usize) -> usize {
    (0..2000)
        .rev()
        .find(|&len| {
            let t = kv_tuple(index, 0, Some(&vec![0; len]));
            let size =
                crate::rem::rem0rec::rec_get_converted_size(index, &t, 0)
                    .unwrap();
            !page_zip_rec_needs_ext(size, true, index.n_fields(), zip_size)
        })
        .unwrap()
}

/// Incompressible records of the longest local size: two hardly fit on
/// an empty compressed page, so a split may leave no room for the new
/// record, which then goes alone to the new upper half after another
/// split.
#[rstest]
fn longest_records(#[values(1024, 2048, 4096)] zip_size: usize) {
    let (mut io, mut index) = new_zip_tree(zip_size, 2048);
    index.fields[3] = FieldDef::new(DATA_VARCHAR as u16, 0, 8000, true);
    let len = longest_local(&index, zip_size);
    let mut rng = ChaCha8Rng::seed_from_u64(zip_size as u64 * 3);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    for i in 0..150u32 {
        let k = match i % 3 {
            0 => rng.random_range(0..100_000),
            1 => 200_000 + i,
            _ => 1_000_000 - i,
        };
        if model.contains_key(&k) {
            continue;
        }
        let l = len - rng.random_range(0..len.min(40));
        let v: Vec<u8> = (0..l).map(|_| rng.random()).collect();
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), None))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    let keys: Vec<u32> = model.keys().copied().collect();
    for k in keys {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
    }
    block(check(&mut io, &index));
    replay_matches(&mut io, zip_size);
}

/// Columns too long for a compressed page go to compressed BLOB pages
/// (`dtuple_convert_big_rec_zip`, `btr_store_big_rec_extern_fields`):
/// inserts, updates to other lengths (in and out of external storage)
/// and deletes, which free the BLOBs; every page of the space is freed
/// again but the tree's.
#[rstest]
fn externally_stored_columns(#[values(1024, 4096, 16384)] zip_size: usize) {
    let (mut io, mut index) = new_zip_tree(zip_size, 2048);
    index.fields[3] = FieldDef::new(DATA_BLOB as u16, 0, 0, true);
    let mut rng = ChaCha8Rng::seed_from_u64(zip_size as u64 + 5);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    let len = |rng: &mut ChaCha8Rng| match rng.random_range(0..4) {
        0 => rng.random_range(0..60),
        1 => rng.random_range(zip_size / 2..zip_size * 2),
        _ => rng.random_range(2000..20_000),
    };
    for k in 0..60u32 {
        let l = len(&mut rng);
        let v = val(k, l, 9);
        block(insert(&mut io, &index, kv_tuple(&index, k, Some(&v)), None))
            .unwrap();
        model.insert(k, (Some(v), false, 0));
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    for i in 0..80u32 {
        let k = rng.random_range(0..60);
        let l = len(&mut rng);
        let v = val(k, l, i as u8);
        block(update(&mut io, &index, k, Some(&v), None)).unwrap();
        model.get_mut(&k).unwrap().0 = Some(v);
    }
    block(check(&mut io, &index));
    assert_rows(&block(rows(&mut io, &index)), &model);
    for k in 0..60u32 {
        block(delete(&mut io, &index, &kv_key(&index, k))).unwrap();
        model.remove(&k);
    }
    block(check(&mut io, &index));
    assert!(block(rows(&mut io, &index)).is_empty());
    assert!(fsp_validate(&mut io, SPACE).is_ok());
    replay_matches(&mut io, zip_size);
}

/// The old `btr_create` (no index definition) cannot create the root of
/// a compressed tree.
#[test]
fn btr_create_needs_the_index_in_a_compressed_space() {
    let mut io = MemBtr::new();
    io.spaces.create_space_zip(SPACE, 64, 4096);
    fsp_header_init(&mut io, SPACE, 64, zflags(4096)).unwrap();
    block(io.commit()).unwrap();
    assert!(
        block(waiting(&mut io, |io| crate::btr::btr0btr::btr_create(
            io,
            DICT_CLUSTERED,
            SPACE,
            7,
            true
        )))
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Random DML against an uncompressed tree and a model.

#[derive(Clone, Debug)]
enum Op {
    Insert(u32, usize),
    Update(u32, Option<usize>),
    Delete(u32),
    DelMark(u32),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..400u32, 0..400usize).prop_map(|(k, l)| Op::Insert(k, l)),
        2 => (0..400u32, prop::option::weighted(0.9, 0..400usize))
            .prop_map(|(k, l)| Op::Update(k, l)),
        2 => (0..400u32).prop_map(Op::Delete),
        1 => (0..400u32).prop_map(Op::DelMark),
    ]
}

/// Applies `op` to one tree; `cap` limits the value lengths.
fn apply(
    io: &mut MemBtr,
    index: &IndexDef,
    zip: bool,
    op: &Op,
    model: &BTreeMap<u32, Row>,
    cap: usize,
    salt: u8,
) {
    match *op {
        Op::Insert(k, l) if !model.contains_key(&k) => {
            let v = val(k, l % cap, salt);
            if zip {
                block(insert(io, index, kv_tuple(index, k, Some(&v)), None))
                    .unwrap();
            } else {
                tree_insert(io, index, k, Some(&v)).unwrap();
            }
        }
        Op::Update(k, l) if model.contains_key(&k) => {
            let v = l.map(|l| val(k, l % cap, salt));
            if zip {
                block(update(io, index, k, v.as_deref(), None)).unwrap();
            } else {
                tree_update(io, index, k, v.as_deref()).unwrap();
            }
        }
        Op::Delete(k) if model.contains_key(&k) => {
            if zip {
                block(delete(io, index, &kv_key(index, k))).unwrap();
            } else {
                assert!(tree_delete(io, index, k).unwrap());
            }
        }
        Op::DelMark(k) if model.contains_key(&k) => {
            block(del_mark(io, index, &kv_key(index, k), !model[&k].1, None))
                .unwrap();
        }
        _ => {}
    }
}

fn model_apply(model: &mut BTreeMap<u32, Row>, op: &Op, cap: usize, salt: u8) {
    match *op {
        Op::Insert(k, l) if !model.contains_key(&k) => {
            model.insert(k, (Some(val(k, l % cap, salt)), false, 0));
        }
        Op::Update(k, l) if model.contains_key(&k) => {
            // The update vector's info bits (0) clear the delete mark.
            let r = model.get_mut(&k).unwrap();
            r.0 = l.map(|l| val(k, l % cap, salt));
            r.1 = false;
        }
        Op::Delete(k) => {
            model.remove(&k);
        }
        Op::DelMark(k) => {
            if let Some(r) = model.get_mut(&k) {
                r.1 = !r.1;
            }
        }
        _ => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Random DML on a compressed tree, the same on an uncompressed tree
    /// and on a model: the three agree, both trees validate, and the
    /// compressed tree's redo rebuilds it.
    #[test]
    fn random_dml_matches_uncompressed(
        zip_i in 0..ZIP_SIZES.len(),
        ops in prop::collection::vec(op(), 1..400),
    ) {
        let zip_size = ZIP_SIZES[zip_i];
        let cap = max_val(zip_size);
        let (mut zio, zindex) = new_zip_tree(zip_size, 1024);
        let (mut uio, uindex) = new_tree(true);
        let mut model = BTreeMap::new();
        for (i, op) in ops.iter().enumerate() {
            let salt = i as u8;
            apply(&mut zio, &zindex, true, op, &model, cap, salt);
            apply(&mut uio, &uindex, false, op, &model, cap, salt);
            model_apply(&mut model, op, cap, salt);
        }
        block(check(&mut zio, &zindex));
        validate(&mut uio, &uindex);
        let zrows = block(rows(&mut zio, &zindex));
        assert_rows(&zrows, &model);
        let urows: BTreeMap<u32, Option<Vec<u8>>> =
            scan(&mut uio, &uindex).into_iter().collect();
        let mrows: BTreeMap<u32, Option<Vec<u8>>> =
            model.iter().map(|(k, r)| (*k, r.0.clone())).collect();
        prop_assert_eq!(urows, mrows);
        replay_matches(&mut zio, zip_size);
    }
}

// ---------------------------------------------------------------------------
// The buffer pool: redo self-check, crash and recovery.

/// A workload on a compressed space of the buffer pool (a pool small
/// enough to evict and write compressed pages), then a crash with the
/// log written: recovery rebuilds a tree equal to the model, which then
/// takes more changes.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_recovery_of_a_compressed_tree(
    #[values(1024, 4096, 16384)] zip_size: usize,
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    imp: PoolImpl,
) {
    const ZSP: u32 = 3;
    let n_pages = 512;
    let opts = PoolOpts::new(imp, 48);
    let fx = PoolFixture::create_zip(
        &opts,
        &[(0, 64, 0), (ZSP, n_pages, zip_size)],
    )
    .await;
    let mut index = kv_index_sys(true);
    {
        let mut mtr = fx.stack.mtr().await.unwrap();
        create_zip_tree(&mut mtr, ZSP, n_pages, zip_size, &mut index).await;
    }
    let mut rng = ChaCha8Rng::seed_from_u64(zip_size as u64 + 1);
    let mut model: BTreeMap<u32, Row> = BTreeMap::new();
    let mut trx = TestTrx { id: 9, roll: 0 };
    let cap = max_val(zip_size);
    for i in 0..700u32 {
        let k = rng.random_range(0..500u32);
        let mut mtr = fx.stack.mtr().await.unwrap();
        match (model.contains_key(&k), i % 5) {
            (false, _) => {
                let v = val(k, rng.random_range(0..cap), 3);
                insert(&mut mtr, &index, kv_tuple(&index, k, Some(&v)), None)
                    .await
                    .unwrap();
                model.insert(k, (Some(v), false, 0));
            }
            (true, 0) => {
                delete(&mut mtr, &index, &kv_key(&index, k)).await.unwrap();
                model.remove(&k);
            }
            (true, 1) => {
                let on = !model[&k].1;
                del_mark(
                    &mut mtr,
                    &index,
                    &kv_key(&index, k),
                    on,
                    Some(&mut trx),
                )
                .await
                .unwrap();
                let r = model.get_mut(&k).unwrap();
                r.1 = on;
                r.2 = 9;
            }
            (true, _) => {
                let v = val(k, rng.random_range(0..cap), i as u8);
                update(&mut mtr, &index, k, Some(&v), Some(&mut trx))
                    .await
                    .unwrap();
                let r = model.get_mut(&k).unwrap();
                r.0 = Some(v);
                r.1 = false;
                r.2 = 9;
            }
        }
    }
    {
        let mut mtr = fx.stack.mtr().await.unwrap();
        check(&mut mtr, &index).await;
        assert_rows(&rows(&mut mtr, &index).await, &model);
    }
    // Crash with the log written.
    fx.log.flush_up_to(fx.log.get_lsn()).await.unwrap();
    let PoolFixture { dir, stack, .. } = fx;
    drop(stack);
    let (fx, report) =
        PoolFixture::open_zip(dir, &[(0, 0), (ZSP, zip_size)], &opts)
            .await
            .unwrap();
    let _ = report;
    {
        let mut mtr = fx.stack.mtr().await.unwrap();
        check(&mut mtr, &index).await;
        assert_rows(&rows(&mut mtr, &index).await, &model);
        // And it takes more changes.
        for k in 500..560u32 {
            let v = val(k, cap / 2, 4);
            insert(&mut mtr, &index, kv_tuple(&index, k, Some(&v)), None)
                .await
                .unwrap();
            model.insert(k, (Some(v), false, 0));
        }
        check(&mut mtr, &index).await;
        assert_rows(&rows(&mut mtr, &index).await, &model);
        assert!(waiting(&mut mtr, |io| fsp_validate(io, ZSP)).await.is_ok());
        mtr.commit().await.unwrap();
    }
    fx.shutdown().await;
}
