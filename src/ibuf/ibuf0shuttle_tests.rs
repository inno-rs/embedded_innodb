//! Shuttle tests of the insert buffer: inserts are buffered for leaves that
//! are not in the pool, while others read, evict, merge and free the same
//! pages. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The trees and the insert buffer are on a real buffer pool, which is too
//! small for them, and on the disk in memory of `tests::test0shuttle_disk`.
//! The pool only counts LSNs. In the end the index has to have exactly the
//! rows that were inserted: a lost entry shows nowhere else.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
};

use shuttle::{
    Config, Runner,
    future::block_on,
    rand::{Rng, thread_rng},
    scheduler::RandomScheduler,
    sync::atomic::{AtomicBool, Ordering},
};
use shuttle_tokio::task::{JoinHandle, spawn};

use crate::{
    btr::{
        btr0btr::{
            btr_create_index, btr_free_but_not_root, btr_free_root, frame,
        },
        btr0cur::{
            BtrCur, btr_cur_optimistic_delete, btr_cur_pessimistic_delete,
            btr_cur_try_search,
        },
        btr0pcur::BtrPcur,
        btr0types::*,
    },
    buf::pool::BufferPool,
    data::data0types::{
        DATA_BLOB, DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR,
        DTuple,
    },
    dict::dict0mem::{
        DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictTable,
    },
    fil::fil0types::{FilHeader, FilPageType},
    fsp::{
        fsp0fsp::{
            FsegHeaderRef, fseg_create, fseg_free_step, fsp_header_init,
            fsp_validate,
        },
        fsp0sys::ibuf_tree_create,
        fsp0types::FSP_IBUF_BITMAP_OFFSET,
    },
    fut::fut0fut::{FilePages, waiting},
    ibuf::{
        Ibuf,
        ibuf0bitmap::ibuf_index_page_calc_free,
        ibuf0ibuf_tests::{SP, bits, ibuf_contents, insert_entry, sec_index},
        ibuf0merge_tests::{check_merged, scan},
        ibuf0types::*,
        ibuf0zip_tests::check_merged_zip,
    },
    innodb::innodb0types::{DbErr, PageId, SpaceId},
    lock::{
        lock0lock::LockSys, lock0trx::IsolationLevel, lock0types::LockMode,
    },
    log::log0group::LogGroupGeometry,
    mtr::{
        mtr0env::{PageEnv, PoolStack},
        mtr0mtr::set_redo_verify,
    },
    page::{
        page0cur::PAGE_CUR_LE,
        page0key::page_rec_prefix_to_dtuple,
        page0page::{page_is_leaf, page_rec_is_user_rec},
    },
    rem::rem0types::{DICT_NORMALIZED, FieldDef, IndexDef},
    row::{
        row0env::RowEnv,
        row0ins::{InsNode, row_insert_for_client},
        row0sel::{
            CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
        },
        row0shuttle_tests::GAP_LEFT_OPEN,
        row0test::{
            Env, Formats, IndexSpec, PREFIX, SPACE, TRUNCATED, TYPED, key1,
            t1_row,
        },
        row0trx::trx_handle,
        row0types::RowTable,
    },
    srv::{PageFormat, PageSplit},
    tests::{
        test0pool::zip_space_flags,
        test0shuttle::{assert_bug_shows, check_n},
        test0shuttle_disk::{ShuttleDisk, disk_env, pause},
        test0utils::kv_tuple,
    },
    trx::{trx0sys::trx_sysf_create, trx0trx::Trx},
};

/// A schedule takes some ten milliseconds.
const SCHEDULES: usize = 75;

/// Pages of each tablespace.
const PAGES: u32 = 640;
/// A tablespace that is dropped.
const DROPPED: SpaceId = 6;
/// Enough for all pages that the tasks latch at the same time: a split and
/// the merges have about eight each. Without [`Db::evict`], few pages would
/// leave the pool.
const FRAMES: usize = 32;
/// Transactions need more pages.
const LOCK_FRAMES: usize = 48;

/// Row `i` has the key `i * STEP`. Others are inserted in between.
const STEP: u32 = 100;
/// The length of these rows: six to ten of them are on a leaf.
const ROW_LEN: usize = 1_500;

const NOT_THERE: &str = "a row is not in its leaf";
const WRONG_ROWS: &str = "the index has the wrong rows";
const NOT_REPEATED: &str = "locked rows have changed";
const UNCOMMITTED: &str = "a locked row isn't committed";
const ENTRIES_LEFT: &str = "entries of a dropped tablespace are left";
const TOO_MUCH: &str = "the free bits promise too much";
/// How a lost entry shows.
const LOST: [&str; 3] = [NOT_THERE, WRONG_ROWS, "is lost: no room"];

/// An insert buffers its entry although the page has come into the pool since
/// it looked.
pub(crate) const ONE_LOOK: &str = "one_look";
/// An insert buffers its entry for a page with record locks.
pub(crate) const LOCKS_IGNORED: &str = "locks_ignored";
/// A merge doesn't raise the largest transaction id of the page.
pub(crate) const TRX_ID_LOST: &str = "trx_id_lost";
/// An insert sets the bit of the page while it has no latch in the insert
/// buffer.
pub(crate) const BITMAP_FIRST: &str = "bitmap_first";
/// Others can use a page before its entries are merged.
pub(crate) const MERGED_TOO_LATE: &str = "merged_too_late";
/// The background merge deletes the entries of a page that is in the pool, as
/// if whoever has read it had merged them all.
pub(crate) const IN_POOL_IS_MERGED: &str = "in_pool_is_merged";
/// A page is used again with the entries of the dropped index.
pub(crate) const OLD_ENTRIES_KEPT: &str = "old_entries_kept";
/// Whoever uses a page again deletes its entries while others merge them.
pub(crate) const MERGED_BY_TWO: &str = "merged_by_two";

/// A drop doesn't wait for merges in its tablespace.
pub(crate) const DROP_DOESNT_WAIT: &str = "drop_doesnt_wait";
/// A drop only deletes the entries on one page of the insert buffer.
pub(crate) const DROP_STOPS_EARLY: &str = "drop_stops_early";
/// A read deletes the entries of a tablespace that is being dropped, as the
/// drop does.
pub(crate) const DELETED_TWICE: &str = "deleted_twice";
/// An insert merges the entries of others while it has its own page of the
/// insert buffer.
pub(crate) const MERGE_IN_INSERT: &str = "merge_in_insert";
/// Inserts don't keep enough free pages for the insert buffer.
pub(crate) const FREE_LIST_EMPTY: &str = "free_list_empty";

/// A page whose merge has failed can be used as it is.
pub(crate) const FAILURE_HIDDEN: &str = "failure_hidden";
/// A page whose merge has failed leaves the pool with the entries that it has
/// got already.
pub(crate) const HALF_MERGE_LOST: &str = "half_merge_lost";
/// Who has deleted an entry wants the bitmap page only then.
pub(crate) const READ_TOO_LATE: &str = "read_too_late";
/// During a merge, the free bits still promise the room of before.
pub(crate) const BITS_KEPT: &str = "bits_kept";
/// After a merge, the free bits promise room that a compressed page doesn't
/// have.
pub(crate) const ZIP_IS_EMPTY: &str = "zip_is_empty";

/// What the check of the order of latches (`ut::ut0latch`) says, always before
/// anybody waits for the mutex.
const MUTEX_AFTER_TREE: &str = "the mutex IbufMutex is wanted after page";

type Rows = BTreeMap<u32, usize>;
/// The pages of a file that were written.
type Pages = Vec<(u32, Arc<[u8]>)>;

/// What a database is like in the beginning.
#[derive(Clone, Copy, PartialEq)]
struct Kind {
    page_format: PageFormat,
    rows: u32,
    row_len: usize,
    /// So many rows are then inserted into each of the two indexes. Most are
    /// buffered, on several pages.
    buffered: u32,
    /// The length of these rows.
    buffered_len: usize,
    /// The tablespace of the index that is dropped.
    other: SpaceId,
    /// Of compressed pages, or 0.
    zip_size: usize,
}

const KIND: Kind = Kind {
    page_format: PageFormat::Plain,
    rows: 60,
    row_len: ROW_LEN,
    buffered: 12,
    buffered_len: 900,
    other: SP,
    zip_size: 0,
};

/// Truncated pages. Both limits of a leaf need room, too, as much as a row
/// each. So fewer rows are on a leaf, and at most one of the buffered ones: a
/// second one could be refused, and then the first ones are merged at once.
const TRUNCATED_KIND: Kind =
    Kind { page_format: PageFormat::Truncated, row_len: 2_100, ..KIND };

/// Compressed pages.
const ZIP: Kind = Kind { zip_size: 8 << 10, row_len: 2_850, ..KIND };

/// Every leaf has room for one more row. So most of these are buffered, and
/// the insert buffer has about 20 pages on three levels.
const LARGE_IBUF: Kind = Kind {
    rows: 200,
    row_len: 2_700,
    buffered: 40,
    buffered_len: 1_900,
    ..KIND
};

/// The files of a new database.
struct NewDb {
    /// The numbers of the tablespaces and the sizes of their compressed pages,
    /// and what is in them.
    files: Vec<(SpaceId, usize, Pages)>,
    indexes: [IndexDef; 2],
    rows: [Rows; 2],
}

struct Db {
    disk: ShuttleDisk,
    stack: Arc<PoolStack>,
    ibuf: Arc<Ibuf>,
    index: IndexDef,
    /// To be dropped.
    other: IndexDef,
    /// The key and the length of each row whose insert has ended. A `std`
    /// mutex: this is not part of what is tested, and needs no schedules of
    /// its own.
    rows: StdMutex<Rows>,
}

fn value(k: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (k as usize + i) as u8).collect()
}

fn entry(index: &IndexDef, k: u32, len: usize) -> DTuple {
    kv_tuple(index, k, Some(&value(k, len)))
}

fn new_disk() -> ShuttleDisk {
    // There is no log on it.
    ShuttleDisk::new(LogGroupGeometry::new(2, 1 << 17), None, |_| ())
}

fn new_stack(
    disk: &ShuttleDisk,
    spaces: impl Iterator<Item = SpaceId>,
    frames: usize,
) -> Arc<PoolStack> {
    let spaces: Vec<_> = spaces.map(|space| (space, PAGES)).collect();
    let env = disk_env(disk, &spaces, frames, None);
    env.pool_stack().unwrap().clone()
}

/// Creates a database in a Shuttle run of its own. In the first schedule of
/// a test, it would take part in the schedule, which a replay couldn't repeat.
pub(crate) fn in_a_run_of_its_own<
    T: Send + 'static,
    F: Future<Output = T> + 'static,
>(
    create: impl Fn() -> F + Send + Sync + 'static,
) -> &'static T {
    let created = Arc::new(StdMutex::new(None));
    let created2 = created.clone();
    let mut config = Config::new();
    config.silence_warnings = true;
    let scheduler = RandomScheduler::new_from_seed(0, 1);
    Runner::new(scheduler, config).run(move || {
        *created2.lock().unwrap() = Some(block_on(create()));
    });
    let db = created.lock().unwrap().take().unwrap();
    Box::leak(Box::new(db))
}

fn new_db(kind: Kind) -> &'static NewDb {
    // Tests that run at the same time may want the same database.
    static DBS: StdMutex<Vec<(Kind, &NewDb)>> = StdMutex::new(Vec::new());
    let mut dbs = DBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, db)) = dbs.iter().find(|(k, _)| *k == kind) {
        return db;
    }
    let db = in_a_run_of_its_own(move || create_db(kind));
    dbs.push((kind, db));
    db
}

async fn create_db(kind: Kind) -> NewDb {
    set_redo_verify(false);
    let disk = new_disk();
    let mut spaces = vec![0, SP, kind.other];
    spaces.dedup();
    let zip_size = |space| if space == 0 { 0 } else { kind.zip_size };
    for &space in &spaces {
        disk.format_zip(space, PAGES, zip_size(space), std::iter::empty());
    }
    let stack = new_stack(&disk, spaces.iter().copied(), 256);
    for &space in &spaces {
        let flags = zip_space_flags(zip_size(space)) as u32;
        let mut m = stack.mtr().await.unwrap();
        waiting(&mut m, |io| fsp_header_init(io, space, PAGES, flags))
            .await
            .unwrap();
        m.commit().await.unwrap();
    }
    let mut m = stack.mtr().await.unwrap();
    waiting(&mut m, |io| ibuf_tree_create(io)).await.unwrap();
    m.commit().await.unwrap();
    let mut index = sec_index(true);
    index.fields[1] = FieldDef::new(DATA_VARCHAR as u16, 0, 4_000, true);
    if kind.page_format != PageFormat::Plain {
        index.type_ |= DICT_NORMALIZED | kind.page_format.index_type();
    }
    let other = IndexDef { id: 32, space: kind.other, ..index.clone() };
    let mut indexes = [index, other];
    let mut rows = [Rows::new(), Rows::new()];
    for (index, rows) in indexes.iter_mut().zip(&mut rows) {
        let mut m = stack.mtr().await.unwrap();
        let (type_, space) = (index.type_, index.space);
        let root =
            waiting(&mut m, |io| btr_create_index(io, type_, space, index))
                .await;
        index.page = root.unwrap().unwrap();
        m.commit().await.unwrap();
        for i in 0..kind.rows {
            let k = i * 7 % kind.rows * STEP;
            let entry = entry(index, k, kind.row_len);
            insert_entry(&stack, index, entry, false).await;
            rows.insert(k, kind.row_len);
        }
    }
    evict(&stack, 256).await;
    let ibuf = start(&stack).await;
    for (index, rows) in indexes.iter().zip(&mut rows) {
        for i in 0..kind.buffered {
            // One or two on each leaf, so that it doesn't get too full.
            let k = i * kind.rows / kind.buffered * STEP + 90;
            let entry = entry(index, k, kind.buffered_len);
            insert_entry(&stack, index, entry, true).await;
            rows.insert(k, kind.buffered_len);
        }
    }
    let height = ibuf.data().height;
    assert!(kind.buffered == 0 || height > 1, "too little is buffered");
    ibuf.uninstall();
    stack.pool.flush_all().await.unwrap();
    stack.pool.wait_io_idle().await;
    let file = |&space| (space, zip_size(space), disk.new_image(space));
    let files = spaces.iter().map(file).collect();
    NewDb { files, indexes, rows }
}

async fn start(stack: &Arc<PoolStack>) -> Arc<Ibuf> {
    let ibuf = Ibuf::init_at_db_start(stack, IbufUse::Insert).await.unwrap();
    ibuf.install().unwrap();
    ibuf.set_merge_enabled(true);
    ibuf
}

/// Throws pages out of the pool until `n` frames are free.
async fn evict(stack: &PoolStack, n: usize) {
    stack.pool.wait_io_idle().await;
    stack.pool.ensure_free(n).await.unwrap();
}

impl Db {
    async fn new(new: &NewDb) -> Arc<Self> {
        set_redo_verify(false);
        let disk = new_disk();
        for (space, zip_size, pages) in &new.files {
            let pages = pages.iter().cloned();
            disk.format_zip(*space, PAGES, *zip_size, pages);
        }
        let stack = new_stack(&disk, new.files.iter().map(|f| f.0), FRAMES);
        let ibuf = start(&stack).await;
        let [index, other] = new.indexes.clone();
        let rows = StdMutex::new(new.rows[0].clone());
        Arc::new(Db { disk, stack, ibuf, index, other, rows })
    }

    async fn insert(&self, k: u32, len: usize) {
        let entry = entry(&self.index, k, len);
        insert_entry(&self.stack, &self.index, entry, true).await;
        self.rows.lock().unwrap().insert(k, len);
    }

    /// Deletes a row that nobody else uses.
    async fn delete(&self, k: u32) {
        let len = self.rows.lock().unwrap().remove(&k).unwrap();
        let entry = entry(&self.index, k, len);
        for mode in [BTR_MODIFY_LEAF, BTR_MODIFY_TREE] {
            let mut m = self.stack.mtr().await.unwrap();
            let mut cur = BtrCur::for_index(&self.index);
            let index = &self.index;
            let done = waiting(&mut m, |io| {
                let le = PAGE_CUR_LE;
                btr_cur_try_search(io, index, &entry, le, mode, &mut cur)?;
                assert_eq!(cur.low_match, 2, "{NOT_THERE}: {k}");
                if mode == BTR_MODIFY_LEAF {
                    return btr_cur_optimistic_delete(io, &mut cur, index);
                }
                btr_cur_pessimistic_delete(io, false, &mut cur, index)?;
                Ok(true)
            })
            .await;
            m.commit().await.unwrap();
            if done.unwrap() {
                return;
            }
        }
    }

    /// Reads one of the rows from `near` on whose insert has ended.
    async fn read(&self, near: u32) -> Result<(), DbErr> {
        let row = {
            let rows = self.rows.lock().unwrap();
            let rows: Vec<_> = rows.range(near..near + 5 * STEP).collect();
            let row = rows[thread_rng().gen_range(0..rows.len())];
            (*row.0, *row.1)
        };
        let entry = entry(&self.index, row.0, row.1);
        let mut m = self.stack.mtr().await.unwrap();
        let mut pcur = BtrPcur::new(&self.index);
        let r = pcur
            .open(&mut m, &self.index, &entry, PAGE_CUR_LE, BTR_SEARCH_LEAF)
            .await;
        let mut found = None;
        if r.is_ok() && page_rec_is_user_rec(pcur.rec()) {
            let p = frame(&m, pcur.page()).unwrap();
            let rec = pcur.rec();
            let key =
                page_rec_prefix_to_dtuple(p, rec, &self.index, 1).unwrap();
            let key = key.fields[0].data[..].try_into().unwrap();
            found = Some(u32::from_be_bytes(key));
        }
        m.commit().await.unwrap();
        r?;
        // It may have been deleted meanwhile.
        if self.rows.lock().unwrap().contains_key(&row.0) {
            assert_eq!(found, Some(row.0), "{NOT_THERE}");
        }
        Ok(())
    }

    /// The rows of the index, and its leaves.
    async fn check_rows(&self) -> Vec<PageId> {
        let (rows, leaves) = scan(&self.stack, &self.index).await;
        let want = self.rows.lock().unwrap().clone();
        let found: Vec<_> = rows.iter().map(|r| (r.0, r.1.len())).collect();
        assert!(
            want.into_iter().eq(found.iter().copied()),
            "{WRONG_ROWS}: {found:?}"
        );
        for (k, v) in rows {
            assert_eq!(v, value(k, v.len()), "{WRONG_ROWS}");
        }
        leaves
    }

    /// Whether a failed read has stopped the engine. No read fails any more.
    async fn is_stopped(&self) -> bool {
        self.stack.pool.wait_io_idle().await;
        let mut m = self.stack.mtr().await.unwrap();
        let root = PageId { space_id: SP, page_no: self.index.page };
        let r = m.get_s(root).await.map(drop);
        m.commit().await.unwrap();
        r.is_err()
    }

    /// No leaf on the disk has less room than its free bits promise, also if
    /// its merge has failed.
    async fn check_promises(&self) {
        evict(&self.stack, FRAMES).await;
        for (page_no, p) in self.disk.new_image(SP) {
            let index = FilHeader::of(&p[..]).page_type.get()
                == FilPageType::Index as u16;
            if index && page_is_leaf(&p) {
                let page = PageId { space_id: SP, page_no };
                let bits = bits(&self.stack, page, IBUF_BITMAP_FREE).await;
                let free = ibuf_index_page_calc_free(&p);
                assert!(bits <= free, "{TOO_MUCH}: {page}: {bits} > {free}");
            }
        }
    }

    /// Waits for `tasks`. Then all rows are in the index, those that are
    /// still buffered, too, and nothing is left over.
    async fn finish(&self, tasks: Vec<JoinHandle<()>>) {
        for t in tasks {
            t.await.unwrap();
        }
        self.stack.pool.wait_io_idle().await;
        self.disk.fail_reads(|_| false);
        // The pages as they are in the pool, or as they are read.
        if thread_rng().gen_bool(0.5) {
            evict(&self.stack, FRAMES).await;
        }
        self.check_rows().await;
        while self.ibuf.contract_ext(true).await.unwrap().0 > 0 {}
        self.stack.pool.wait_io_idle().await;
        let left = ibuf_contents(&self.stack, &self.ibuf).await.0;
        assert_eq!(left, [], "entries are left in the insert buffer");
        let leaves = self.check_rows().await;
        let (stack, ibuf, index) = (&self.stack, &self.ibuf, &self.index);
        if ibuf.space_zip_size(SP) == 0 {
            check_merged(stack, ibuf, index, &leaves).await;
        } else {
            let none = HashSet::new();
            check_merged_zip(stack, ibuf, index, &leaves, &none).await;
        }
        for space in [0, SP] {
            let mut m = self.stack.mtr().await.unwrap();
            waiting(&mut m, |io| fsp_validate(io, space)).await.unwrap();
            m.commit().await.unwrap();
        }
        self.stack.pool.wait_io_idle().await;
        self.stack.pool.debug_check_quiescent();
    }

    /// Throws a part of the pages out of the pool, now and then.
    async fn evict(self: Arc<Self>) {
        for _ in 0..6 {
            pause(50).await;
            let n = thread_rng().gen_range(FRAMES / 2..FRAMES - 8);
            match self.stack.pool.ensure_free(n).await {
                Ok(_) | Err(DbErr::IoError) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// Reads pages that have entries, as the background merge does.
    async fn contract(self: Arc<Self>) {
        for _ in 0..3 {
            pause(100).await;
            match self.ibuf.contract_ext(true).await {
                Ok(_) | Err(DbErr::TablespaceDeleted | DbErr::IoError) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// Merges entries each time an insert finds the insert buffer too large, as
    /// the background merge does, until `stop`.
    async fn contract_if_too_large(self: Arc<Self>, stop: Arc<AtomicBool>) {
        loop {
            self.ibuf.too_large.notified().await;
            if stop.load(Ordering::Acquire) {
                return;
            }
            match self.ibuf.contract_ext(true).await {
                Ok(_) | Err(DbErr::TablespaceDeleted | DbErr::IoError) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// [`Self::finish`] of a database with a full insert buffer.
    async fn finish_full(self: Arc<Self>, tasks: Vec<JoinHandle<()>>) {
        let stop = Arc::new(AtomicBool::new(false));
        let merges = spawn(self.clone().contract_if_too_large(stop.clone()));
        for t in tasks {
            t.await.unwrap();
        }
        stop.store(true, Ordering::Release);
        self.ibuf.too_large.notify_one();
        merges.await.unwrap();
        self.finish(vec![]).await;
    }

    /// Reads some rows from `near` on.
    async fn reads(self: Arc<Self>, near: u32) {
        for _ in 0..4 {
            pause(50).await;
            match self.read(near).await {
                Ok(()) | Err(DbErr::IoError) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// Inserts rows that only task `id` inserts.
    async fn inserts(self: Arc<Self>, near: u32, id: u32) {
        for i in 0..5 {
            let k = near + thread_rng().gen_range(0..5) * STEP;
            let len = [30, 300, 700][thread_rng().gen_range(0..3)];
            self.insert(k + 1 + 10 * id + i, len).await;
        }
    }

    /// Deletes rows from `near` on, so that leaves become empty and are freed.
    async fn deletes(self: Arc<Self>, near: u32) {
        let keys: Vec<_> = {
            let rows = self.rows.lock().unwrap();
            // Not those that are being inserted.
            let old =
                rows.range(near..).filter(|r| matches!(r.0 % STEP, 0 | 90..));
            old.map(|r| *r.0).take(8).collect()
        };
        for k in keys {
            self.delete(k).await;
            pause(10).await;
        }
    }

    /// Drops the other index, and inserts rows into this one until it needs
    /// more pages.
    async fn drop_other_and_split(self: Arc<Self>) {
        pause(100).await;
        for but_not_root in [true, false] {
            let mut m = self.stack.mtr().await.unwrap();
            let free = if but_not_root {
                btr_free_but_not_root(&mut m, SP, self.other.page).await
            } else {
                waiting(&mut m, |io| btr_free_root(io, SP, self.other.page))
                    .await
            };
            free.unwrap();
            m.commit().await.unwrap();
        }
        let near = thread_rng().gen_range(0..18) * STEP;
        for i in 0..10 {
            self.insert(near + 1 + i, ROW_LEN).await;
        }
    }

    /// Creates a segment in the system tablespace and frees it, as an undo
    /// log does. That gives back pages of the insert buffer, too.
    async fn system_segment(self: Arc<Self>) {
        let offsets = [100, 200];
        for _ in 0..2 {
            pause(50).await;
            let mut m = self.stack.mtr().await.unwrap();
            let page =
                waiting(&mut m, |io| fseg_create(io, 0, 0, offsets[0])).await;
            let page_no = page.unwrap().unwrap();
            m.commit().await.unwrap();
            let mut m = self.stack.mtr().await.unwrap();
            let r = waiting(&mut m, |io| {
                io.try_page(0, page_no)?;
                fseg_create(io, 0, page_no, offsets[1])
            });
            r.await.unwrap().unwrap();
            m.commit().await.unwrap();
            // The first one ends with its header, which has the other.
            for off in [offsets[1], offsets[0]] {
                loop {
                    let mut m = self.stack.mtr().await.unwrap();
                    let hdr = FsegHeaderRef { page_no, off };
                    let done = waiting(&mut m, |io| {
                        // The header page of an undo log comes before page 0.
                        io.try_page(0, page_no)?;
                        fseg_free_step(io, 0, hdr)
                    });
                    let done = done.await.unwrap();
                    m.commit().await.unwrap();
                    if done {
                        break;
                    }
                }
            }
        }
    }

    /// Gives pages to the insert buffer, as an insert does that needs them.
    async fn free_pages(self: Arc<Self>) {
        for _ in 0..4 {
            pause(50).await;
            assert!(self.ibuf.add_free_page().await.unwrap());
        }
    }

    /// Drops the tablespace of the other index, as `DROP TABLE` does it.
    async fn drop_space(self: Arc<Self>) {
        pause(100).await;
        let (stack, fil) = (&self.stack, &self.stack.env.fil);
        let buffered = ibuf_contents(stack, &self.ibuf).await.0;
        let mut pages: Vec<_> = buffered.iter().map(|e| e.0).collect();
        pages.retain(|p| p.space_id == DROPPED);
        pages.dedup();
        pages.truncate(8);
        // Merges that have just begun.
        self.ibuf.read_merge_pages(false, &pages).await.unwrap();
        pause(5).await;
        fil.start_delete(DROPPED);
        self.ibuf.drop_space(DROPPED).await.unwrap();
        stack.pool.drop_space(DROPPED).await.unwrap();
        fil.delete_tablespace(DROPPED).await.unwrap();
        // The next tablespace with this number must not get them.
        let left = ibuf_contents(stack, &self.ibuf).await.0;
        let left = left.iter().filter(|e| e.0.space_id == DROPPED).count();
        assert_eq!(left, 0, "{ENTRIES_LEFT}");
    }
}

// -------------------------------------------------------------------
// Inserts meet reads of the same pages.
// -------------------------------------------------------------------

fn inserts_meet_reads(page_format: PageFormat) {
    inserts_meet(Kind { page_format, rows: 24, buffered: 0, ..KIND });
}

fn inserts_meet(kind: Kind) {
    let new = new_db(kind);
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let near = thread_rng().gen_range(0..18) * STEP;
            let mut tasks = Vec::new();
            for id in 0..2 {
                tasks.push(spawn(db.clone().inserts(near, id)));
            }
            for _ in 0..2 {
                tasks.push(spawn(db.clone().reads(near)));
            }
            tasks.push(spawn(db.clone().evict()));
            db.finish(tasks).await;
        })
    });
}

/// Rows are inserted into leaves that others are reading into the pool or
/// throwing out of it. Whoever reads a leaf finds the rows that were buffered
/// for it.
#[test]
fn inserts_meet_reads_of_their_leaves() {
    inserts_meet_reads(PageFormat::Plain);
}

#[test]
fn inserts_meet_reads_of_prefix_leaves() {
    inserts_meet_reads(PageFormat::Prefix);
}

#[test]
fn inserts_meet_reads_of_truncated_leaves() {
    inserts_meet_reads(PageFormat::Truncated);
}

#[test]
fn a_second_look_is_missing() {
    let test = concat!(module_path!(), "::inserts_meet_reads_of_their_leaves");
    assert_bug_shows(test, ONE_LOOK, &LOST);
}

#[test]
fn the_bitmap_is_changed_without_latches() {
    let test = concat!(module_path!(), "::inserts_meet_reads_of_their_leaves");
    assert_bug_shows(test, BITMAP_FIRST, &LOST);
}

#[test]
fn a_page_is_visible_before_the_merge() {
    let test = concat!(module_path!(), "::inserts_meet_reads_of_their_leaves");
    assert_bug_shows(test, MERGED_TOO_LATE, &LOST);
}

#[test]
fn a_truncated_page_is_visible_before_the_merge() {
    let test =
        concat!(module_path!(), "::inserts_meet_reads_of_truncated_leaves");
    assert_bug_shows(test, MERGED_TOO_LATE, &LOST);
}

/// The same with compressed pages, where a merge also has to fit into the
/// compressed image.
#[test]
fn inserts_meet_reads_of_compressed_leaves() {
    inserts_meet(Kind { rows: 24, buffered: 0, ..ZIP });
}

// -------------------------------------------------------------------
// Several merges of the same pages.
// -------------------------------------------------------------------

fn merges_meet(kind: Kind) {
    let new = new_db(kind);
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let near = thread_rng().gen_range(0..18) * STEP;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(db.clone().contract()));
            }
            tasks.push(spawn(db.clone().inserts(near, 0)));
            tasks.push(spawn(db.clone().deletes(near)));
            tasks.push(spawn(db.clone().evict()));
            db.finish(tasks).await;
        })
    });
}

/// The background merge meets pages that are read or thrown out at the same
/// time. The insert buffer has several pages, so it becomes smaller meanwhile.
#[test]
fn merges_meet_reads() {
    merges_meet(KIND);
}

#[test]
fn merges_meet_reads_of_prefix_leaves() {
    merges_meet(Kind { page_format: PageFormat::Prefix, ..KIND });
}

#[test]
fn merges_meet_reads_of_truncated_leaves() {
    merges_meet(TRUNCATED_KIND);
}

#[test]
fn merges_meet_reads_of_compressed_leaves() {
    merges_meet(ZIP);
}

#[test]
fn entries_are_deleted_during_a_merge() {
    let test = concat!(module_path!(), "::merges_meet_reads");
    // A merge can't find the entry again that it wants to delete.
    let shows = [NOT_THERE, WRONG_ROWS, "Corruption"];
    assert_bug_shows(test, IN_POOL_IS_MERGED, &shows);
}

#[test]
fn entries_of_truncated_leaves_are_deleted_during_a_merge() {
    let test =
        concat!(module_path!(), "::merges_meet_reads_of_truncated_leaves");
    let shows = [NOT_THERE, WRONG_ROWS, "Corruption"];
    assert_bug_shows(test, IN_POOL_IS_MERGED, &shows);
}

#[test]
fn compressed_leaves_promise_too_much() {
    let test =
        concat!(module_path!(), "::merges_meet_reads_of_compressed_leaves");
    assert_bug_shows(test, ZIP_IS_EMPTY, &["bits 3 > free"]);
}

// -------------------------------------------------------------------
// Pages are freed and used again.
// -------------------------------------------------------------------

fn an_index_is_dropped(kind: Kind) {
    let new = new_db(kind);
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Db::new(new).await;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(db.clone().contract()));
            }
            tasks.push(spawn(db.clone().drop_other_and_split()));
            tasks.push(spawn(db.clone().evict()));
            db.finish(tasks).await;
        })
    });
}

/// An index is dropped while merges have entries for its pages, and another
/// index gets these pages.
#[test]
fn pages_are_used_again_during_merges() {
    an_index_is_dropped(KIND);
}

#[test]
fn prefix_pages_are_used_again_during_merges() {
    an_index_is_dropped(Kind { page_format: PageFormat::Prefix, ..KIND });
}

#[test]
fn truncated_pages_are_used_again_during_merges() {
    an_index_is_dropped(TRUNCATED_KIND);
}

#[test]
fn entries_of_a_dropped_index_are_left() {
    let test = concat!(module_path!(), "::pages_are_used_again_during_merges");
    assert_bug_shows(test, OLD_ENTRIES_KEPT, &LOST);
}

#[test]
fn entries_of_a_page_are_deleted_by_two() {
    let test =
        concat!(module_path!(), "::prefix_pages_are_used_again_during_merges");
    // One of the two can't find the entry again that it wants to delete.
    assert_bug_shows(test, MERGED_BY_TWO, &["Corruption"]);
}

// -------------------------------------------------------------------
// A tablespace is dropped.
// -------------------------------------------------------------------

fn a_space_is_dropped(page_format: PageFormat) {
    let new = new_db(Kind { page_format, other: DROPPED, ..LARGE_IBUF });
    check_n(SCHEDULES / 2, move || {
        block_on(async {
            let db = Db::new(new).await;
            let near = thread_rng().gen_range(0..18) * STEP;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(db.clone().contract()));
            }
            tasks.push(spawn(db.clone().inserts(near, 0)));
            tasks.push(spawn(db.clone().drop_space()));
            tasks.push(spawn(db.clone().evict()));
            db.finish(tasks).await;
        })
    });
}

/// A tablespace is dropped while merges read its pages. The merges of other
/// tablespaces go on, and nothing is left of this one.
#[test]
fn a_space_is_dropped_during_merges() {
    a_space_is_dropped(PageFormat::Plain);
}

#[test]
fn a_space_with_prefix_pages_is_dropped_during_merges() {
    a_space_is_dropped(PageFormat::Prefix);
}

#[test]
fn a_space_with_truncated_pages_is_dropped_during_merges() {
    a_space_is_dropped(PageFormat::Truncated);
}

#[test]
fn a_drop_overlooks_merges() {
    let test = concat!(module_path!(), "::a_space_is_dropped_during_merges");
    assert_bug_shows(test, DROP_DOESNT_WAIT, &["Corruption"]);
}

#[test]
fn a_drop_leaves_entries() {
    let test = concat!(module_path!(), "::a_space_is_dropped_during_merges");
    assert_bug_shows(test, DROP_STOPS_EARLY, &[ENTRIES_LEFT]);
}

#[test]
fn entries_are_deleted_by_a_drop_and_a_read() {
    let test = concat!(module_path!(), "::a_space_is_dropped_during_merges");
    assert_bug_shows(test, DELETED_TWICE, &["Corruption"]);
}

// -------------------------------------------------------------------
// The insert buffer is full.
// -------------------------------------------------------------------

fn the_insert_buffer_is_full(page_format: PageFormat, other: SpaceId) {
    let new = new_db(Kind { page_format, other, ..LARGE_IBUF });
    check_n(SCHEDULES / 2, move || {
        block_on(async {
            let db = Db::new(new).await;
            let size = db.ibuf.data().size;
            assert!(size > 15, "{size}");
            // It takes nothing more, or it still does.
            db.ibuf.set_max_size(thread_rng().gen_range(size - 15..size));
            let near = thread_rng().gen_range(0..180) * STEP;
            let mut tasks = Vec::new();
            for id in 0..3 {
                tasks.push(spawn(db.clone().inserts(near, id)));
            }
            if other == DROPPED {
                tasks.push(spawn(db.clone().drop_space()));
            } else {
                tasks.push(spawn(db.clone().deletes(near)));
            }
            tasks.push(spawn(db.clone().evict()));
            db.finish_full(tasks).await;
        })
    });
}

/// The insert buffer is over its size. Everybody who inserts wakes the background
/// merge, and goes on.
#[test]
fn inserts_meet_a_full_insert_buffer() {
    the_insert_buffer_is_full(PageFormat::Plain, SP);
}

#[test]
fn inserts_meet_a_full_insert_buffer_of_prefix_leaves() {
    the_insert_buffer_is_full(PageFormat::Prefix, SP);
}

#[test]
fn inserts_meet_a_full_insert_buffer_of_truncated_leaves() {
    the_insert_buffer_is_full(PageFormat::Truncated, SP);
}

/// The entries that are merged then can belong to a table that is being dropped.
#[test]
fn a_space_is_dropped_while_the_insert_buffer_is_full() {
    the_insert_buffer_is_full(PageFormat::Plain, DROPPED);
}

#[test]
fn an_insert_fails_with_the_merges_of_others() {
    let test = concat!(
        module_path!(),
        "::a_space_is_dropped_while_the_insert_buffer_is_full"
    );
    assert_bug_shows(test, MERGE_IN_INSERT, &[MUTEX_AFTER_TREE]);
}

#[test]
fn an_insert_merges_too_early() {
    let test = concat!(module_path!(), "::inserts_meet_a_full_insert_buffer");
    assert_bug_shows(test, MERGE_IN_INSERT, &[MUTEX_AFTER_TREE]);
}

#[test]
fn the_free_list_becomes_empty() {
    let test = concat!(module_path!(), "::inserts_meet_a_full_insert_buffer");
    assert_bug_shows(test, FREE_LIST_EMPTY, &["Corruption"]);
}

/// The insert buffer gets pages and gives them back, while others create
/// segments in the system tablespace, insert and merge. They all need page 0,
/// the root of the insert buffer and its mutexes.
#[test]
fn segments_meet_the_insert_buffer() {
    let new = new_db(LARGE_IBUF);
    check_n(SCHEDULES / 2, move || {
        block_on(async {
            let db = Db::new(new).await;
            let near = thread_rng().gen_range(0..180) * STEP;
            let tasks = vec![
                spawn(db.clone().system_segment()),
                spawn(db.clone().system_segment()),
                spawn(db.clone().free_pages()),
                spawn(db.clone().inserts(near, 0)),
                spawn(db.clone().contract()),
                spawn(db.clone().evict()),
            ];
            db.finish(tasks).await;
        })
    });
}

// -------------------------------------------------------------------
// Reads fail.
// -------------------------------------------------------------------

/// Reads of all pages fail now and then, also in the middle of a merge or while
/// pages of the insert buffer are merged. Whoever reads a leaf gets an error or
/// all its rows, and the engine never stops, because everything is read before
/// the first change. Then the disk is well again, and the insert buffer takes
/// more entries for the same leaves.
#[test]
fn reads_fail_during_merges() {
    let new = new_db(LARGE_IBUF);
    check_n(SCHEDULES / 2, move || {
        block_on(async {
            let db = Db::new(new).await;
            db.disk.fail_reads(|_| thread_rng().gen_bool(0.1));
            let near = thread_rng().gen_range(0..180) * STEP;
            let mut tasks = Vec::new();
            for _ in 0..2 {
                tasks.push(spawn(db.clone().contract()));
                tasks.push(spawn(db.clone().reads(near)));
            }
            tasks.push(spawn(db.clone().evict()));
            for t in tasks {
                t.await.unwrap();
            }
            db.disk.fail_reads(|_| false);
            assert!(!db.is_stopped().await, "the engine has stopped");
            db.check_promises().await;
            let mut tasks = Vec::new();
            for id in 0..2 {
                tasks.push(spawn(db.clone().inserts(near, id)));
            }
            tasks.push(spawn(db.clone().evict()));
            db.finish(tasks).await;
        })
    });
}

#[test]
fn a_page_is_read_after_a_change() {
    let test = concat!(module_path!(), "::reads_fail_during_merges");
    assert_bug_shows(test, READ_TOO_LATE, &["after a change"]);
}

#[test]
fn a_failed_merge_is_hidden() {
    let test = concat!(module_path!(), "::reads_fail_during_merges");
    assert_bug_shows(test, FAILURE_HIDDEN, &LOST);
}

#[test]
fn a_page_that_was_merged_in_part_is_not_written() {
    let test = concat!(module_path!(), "::reads_fail_during_merges");
    assert_bug_shows(test, HALF_MERGE_LOST, &LOST);
}

#[test]
fn a_page_that_was_merged_in_part_promises_too_much() {
    let test = concat!(module_path!(), "::reads_fail_during_merges");
    assert_bug_shows(test, BITS_KEPT, &[TOO_MUCH]);
}

/// The full insert buffer has entries of a table that can't be read well.
/// Inserts into another one don't fail for that.
#[test]
fn inserts_meet_the_entries_of_a_damaged_table() {
    let new = new_db(Kind { other: DROPPED, ..LARGE_IBUF });
    check_n(SCHEDULES / 2, move || {
        block_on(async {
            let db = Db::new(new).await;
            db.ibuf.set_max_size(db.ibuf.data().size - 12);
            db.disk.fail_reads(|page| {
                // Without its bitmap page, a merge would stop the engine.
                let bitmap = page.page_no == FSP_IBUF_BITMAP_OFFSET;
                let damaged = page.space_id == DROPPED && !bitmap;
                damaged && thread_rng().gen_bool(0.5)
            });
            let near = thread_rng().gen_range(0..180) * STEP;
            let mut tasks = Vec::new();
            for id in 0..3 {
                tasks.push(spawn(db.clone().inserts(near, id)));
            }
            tasks.push(spawn(db.clone().evict()));
            db.finish_full(tasks).await;
        })
    });
}

#[test]
fn an_insert_fails_with_a_damaged_table() {
    let test = concat!(
        module_path!(),
        "::inserts_meet_the_entries_of_a_damaged_table"
    );
    assert_bug_shows(test, MERGE_IN_INSERT, &[MUTEX_AFTER_TREE]);
}

// -------------------------------------------------------------------
// Record locks on pages that are not in the pool.
// -------------------------------------------------------------------

/// A table with a secondary index on its second column, whose pages leave the
/// pool.
struct Locks {
    e: Env,
    env: RowEnv,
    table: Arc<RowTable>,
    ibuf: Arc<Ibuf>,
    /// The rows of which transactions with the lock on them say that they are
    /// committed, by the number in the second column, with the key.
    committed: StdMutex<BTreeMap<u32, u32>>,
}

/// The files of a new database with the table.
struct NewLocks {
    files: [Pages; 2],
    table: Arc<RowTable>,
}

/// The number of rows in the beginning. Eight entries of [`ROW_LEN`] are on a
/// leaf of the secondary index.
const LOCK_ROWS: u32 = 24;

fn lock_stack(disk: &ShuttleDisk, frames: usize) -> (PageEnv, LockSys) {
    let lock_sys = LockSys::with_lock_wait_timeout(None);
    let spaces = [(0, PAGES), (SPACE, PAGES)];
    (disk_env(disk, &spaces, frames, Some(lock_sys.clone())), lock_sys)
}

/// As [`new_db`].
fn new_locks(formats: Formats) -> &'static NewLocks {
    static DBS: StdMutex<Vec<(Formats, &NewLocks)>> =
        StdMutex::new(Vec::new());
    let mut dbs = DBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, db)) = dbs.iter().find(|(f, _)| *f == formats) {
        return db;
    }
    let db = in_a_run_of_its_own(move || create_locks(formats));
    dbs.push((formats, db));
    db
}

async fn create_locks(formats: Formats) -> NewLocks {
    set_redo_verify(false);
    let disk = new_disk();
    for space in [0, SPACE] {
        disk.format(space, PAGES, std::iter::empty());
    }
    let (io, lock_sys) = lock_stack(&disk, 256);
    for space in [0, SPACE] {
        let mut m = io.mtr().await.unwrap();
        waiting(&mut m, |io| fsp_header_init(io, space, PAGES, 0))
            .await
            .unwrap();
        m.commit().await.unwrap();
    }
    let mut m = io.mtr().await.unwrap();
    waiting(&mut m, |io| ibuf_tree_create(io)).await.unwrap();
    m.commit().await.unwrap();
    waiting(&mut m, |io| trx_sysf_create(io)).await.unwrap();
    m.commit().await.unwrap();
    drop(m);
    let mut e = Env::over(io.clone(), io.clone(), lock_sys).await;
    (e.key_format, e.page_format) = formats;
    let mut t = DictTable::new("db/t1", SPACE, 3, DICT_TF_COMPACT);
    t.id = 21;
    let not_null = (DATA_NOT_NULL | DATA_UNSIGNED) as u32;
    t.add_col("c1", DATA_INT as u32, not_null, 4);
    t.add_col("c2", DATA_VARCHAR as u32, 0, 4_000);
    t.add_col("c3", DATA_BLOB as u32, 0, 0);
    let indexes: [IndexSpec<'_>; 2] = [
        ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]),
        ("c2", 0, &[("c2", 0)]),
    ];
    let table = Arc::new(e.create_table(t, &indexes).await);
    let env = e.row_env(&[&table]);
    let trx = e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
    for i in 0..LOCK_ROWS {
        let i = i * 7 % LOCK_ROWS;
        insert_row(&env, &trx, &table, i, i * STEP, ROW_LEN).await.unwrap();
    }
    trx.commit().await.unwrap();
    let pool = &io.pool_stack().unwrap().pool;
    pool.flush_all().await.unwrap();
    pool.wait_io_idle().await;
    let files = [disk.new_image(0), disk.new_image(SPACE)];
    NewLocks { files, table }
}

async fn insert_row(
    env: &RowEnv,
    trx: &Arc<Trx>,
    table: &Arc<RowTable>,
    key: u32,
    c2: u32,
    len: usize,
) -> Result<(), DbErr> {
    let mut c2 = c2.to_be_bytes().to_vec();
    // Above the spaces that a shorter key is compared with.
    c2.resize(len, b'a');
    let mut node = InsNode::new(table.clone());
    node.row = t1_row(table, key, Some(&c2), None);
    let r = row_insert_for_client(env, trx, &mut node).await;
    trx.mark_sql_stat_end();
    r
}

impl Locks {
    async fn new(new: &NewLocks) -> Arc<Self> {
        set_redo_verify(false);
        let disk = new_disk();
        for (space, pages) in [0, SPACE].into_iter().zip(&new.files) {
            disk.format(space, PAGES, pages.iter().cloned());
        }
        let (io, lock_sys) = lock_stack(&disk, LOCK_FRAMES);
        let ibuf = start(io.pool_stack().unwrap()).await;
        let e = Env::over(io.clone(), io, lock_sys).await;
        let mut env = e.row_env(&[&new.table]);
        // Only pages in the prefix format can be split in steps.
        env.page_split = if thread_rng().gen_bool(0.5) {
            PageSplit::New
        } else {
            PageSplit::Old
        };
        let table = new.table.clone();
        let committed = (0..LOCK_ROWS).map(|i| (i * STEP, i)).collect();
        let committed = StdMutex::new(committed);
        Arc::new(Locks { e, env, table, ibuf, committed })
    }

    fn stack(&self) -> &Arc<PoolStack> {
        self.e.io.pool_stack().unwrap()
    }

    /// Up to `n` rows from `c2` on, read through the secondary index and
    /// locked with the gaps before them.
    async fn read(
        &self,
        trx: &Arc<Trx>,
        c2: u32,
        n: usize,
        mode: LockMode,
    ) -> Result<Vec<u32>, DbErr> {
        if mode != LockMode::None {
            let (trx, table) = (trx_handle(trx), self.table.id());
            self.e.lock_sys.lock_table_wait(&trx, table, LockMode::IX).await?;
        }
        let mut pb = Prebuilt::new(self.table.clone(), 1);
        pb.select_lock_type = mode;
        let key = key1(&self.table, 1, Some(&c2.to_be_bytes()));
        pb.search_tuple = key.into();
        let (mut rows, mut op) = (Vec::new(), CurOp::MoveTo);
        while rows.len() < n {
            let (search, exact) = (SrchMode::Ge, MatchMode::Default);
            let r = row_search_for_client(
                &self.env, trx, &mut pb, search, exact, op,
            );
            match r.await {
                Ok(()) => {}
                Err(DbErr::EndOfIndex | DbErr::RecordNotFound) => break,
                Err(e) => return Err(e),
            }
            let v = self.table.indexes[1].values(pb.current().unwrap());
            let v = v.unwrap();
            let c2 = v.get(0).unwrap().unwrap().first_chunk().unwrap();
            rows.push(u32::from_be_bytes(*c2));
            pb.leave_row();
            op = CurOp::Next;
        }
        trx.mark_sql_stat_end();
        Ok(rows)
    }

    /// Locks a range, and reads it again after its pages may have left the
    /// pool.
    async fn lock_twice(self: Arc<Self>, near: u32) {
        for _ in 0..2 {
            pause(100).await;
            let rr = IsolationLevel::RepeatableRead;
            let trx = self.e.sys.trx_begin(rr).await.unwrap();
            let c2 = near + thread_rng().gen_range(0..3) * STEP + 50;
            let n = thread_rng().gen_range(1..4);
            let r = async {
                let first = self.read(&trx, c2, n, LockMode::X).await?;
                for row in &first {
                    let committed = self.committed.lock().unwrap();
                    assert!(committed.contains_key(row), "{UNCOMMITTED}");
                }
                evict(self.stack(), LOCK_FRAMES - 8).await;
                pause(500).await;
                let again = self.read(&trx, c2, n, LockMode::X).await?;
                assert_eq!(first, again, "{NOT_REPEATED}");
                Ok(())
            };
            match r.await {
                // After a deadlock the rollback has been done.
                Ok(()) | Err(DbErr::Deadlock) => {}
                Err(e) => panic!("{e:?}"),
            }
            trx.commit().await.unwrap();
        }
    }

    /// Inserts rows near `near`, and commits or rolls back.
    async fn inserts(self: Arc<Self>, near: u32, id: u32) {
        for round in 0..2 {
            pause(200).await;
            let rr = IsolationLevel::RepeatableRead;
            let trx = self.e.sys.trx_begin(rr).await.unwrap();
            let mut rows = Vec::new();
            for i in 0..2 {
                let no = 1 + 4 * id + 2 * round + i;
                let gap = thread_rng().gen_range(0..5) * STEP;
                let (key, c2) = (100 + no, near + gap + no * 10);
                let len = [30, 700][thread_rng().gen_range(0..2)];
                let (env, table) = (&self.env, &self.table);
                match insert_row(env, &trx, table, key, c2, len).await {
                    Ok(()) => rows.push((c2, key)),
                    Err(DbErr::Deadlock) => break,
                    Err(e) => panic!("{e:?}"),
                }
            }
            if rows.len() == 2 && thread_rng().gen_bool(0.3) {
                pause(30).await;
                trx.rollback(&mut self.env.undoer()).await.unwrap();
                continue;
            }
            if rows.len() == 2 {
                self.committed.lock().unwrap().extend(rows);
            }
            trx.commit().await.unwrap();
        }
    }

    /// As [`Db::finish`].
    async fn finish(&self, tasks: Vec<JoinHandle<()>>) {
        for t in tasks {
            t.await.unwrap();
        }
        while self.ibuf.contract_ext(true).await.unwrap().0 > 0 {}
        let pool = &self.stack().pool;
        pool.wait_io_idle().await;
        let rr = IsolationLevel::RepeatableRead;
        let trx = self.e.sys.trx_begin(rr).await.unwrap();
        let rows = self.read(&trx, 0, 1_000, LockMode::None).await.unwrap();
        trx.commit().await.unwrap();
        let committed = self.committed.lock().unwrap().clone();
        assert!(committed.keys().eq(&rows), "{WRONG_ROWS}: {rows:?}");
        self.e.validate(&self.table).await;
        let locks = &self.e.lock_sys;
        assert_eq!((locks.n_locks(), locks.n_trxs()), (0, 0));
        pool.wait_io_idle().await;
        pool.debug_check_quiescent();
    }
}

fn locks_meet_buffered_inserts(formats: Formats) {
    let new = new_locks(formats);
    check_n(SCHEDULES, move || {
        block_on(async {
            let db = Locks::new(new).await;
            let near = thread_rng().gen_range(0..LOCK_ROWS - 6) * STEP;
            let mut tasks = Vec::new();
            for id in 0..2 {
                tasks.push(spawn(db.clone().lock_twice(near)));
                tasks.push(spawn(db.clone().inserts(near, id)));
            }
            db.finish(tasks).await;
        })
    });
}

/// A transaction has locked a gap, and its page has left the pool. An insert
/// into the gap has to wait, so it can't be buffered.
#[test]
fn gaps_stay_locked_without_their_page() {
    locks_meet_buffered_inserts(TYPED);
}

#[test]
fn gaps_stay_locked_without_their_prefix_page() {
    locks_meet_buffered_inserts(PREFIX);
}

#[test]
fn gaps_stay_locked_without_their_truncated_page() {
    locks_meet_buffered_inserts(TRUNCATED);
}

#[test]
fn an_insert_overlooks_locks() {
    let test =
        concat!(module_path!(), "::gaps_stay_locked_without_their_page");
    assert_bug_shows(test, LOCKS_IGNORED, &[NOT_REPEATED]);
}

#[test]
fn a_waiting_search_leaves_a_gap_open() {
    let test =
        concat!(module_path!(), "::gaps_stay_locked_without_their_page");
    assert_bug_shows(test, GAP_LEFT_OPEN, &[NOT_REPEATED]);
}

/// The merge doesn't tell the page which transactions may have changed it.
#[test]
fn a_merge_hides_the_transaction() {
    let test =
        concat!(module_path!(), "::gaps_stay_locked_without_their_page");
    assert_bug_shows(test, TRX_ID_LOST, &[UNCOMMITTED]);
}
