//! Shuttle tests of the buffer pool: page latches, the flush list, the
//! doublewrite buffer, eviction and dropped tablespaces, together with the
//! real log. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The disk is in memory and knows what is durable. It checks the order of
//! the writes itself (`tests::test0shuttle_disk`), and the rules of
//! `tests::test0rules` are checked in what the pool, the log and the disk
//! reported. No timer ends a wait, so a lost wake-up is a deadlock.

use std::{
    collections::BTreeMap,
    future::{Future, poll_fn},
    ops::RangeInclusive,
    pin::{Pin, pin},
    sync::{Arc, Mutex as StdMutex, OnceLock},
    task::Poll,
    time::Duration,
};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::{JoinHandle, spawn, yield_now};

use super::{
    backend::PoolBackend,
    dblwr::{DblwrArea, DoubleWrite},
    park::ParkingLot,
    runtime::{BoxFuture, PoolRuntime, Sleeper, Spawner},
    wal::RedoWal,
    word::{LockState, PageWord, TryLock},
    *,
};
use crate::{
    buf::buf0checksum::buf_flush_init_for_writing,
    fil::{
        fil0fil::Fil,
        fil0types::{FilHeader, FilType},
    },
    fut::fut0fut::waiting,
    innodb::innodb0types::{DbErr, Lsn, PageId, SpaceId, UNIV_PAGE_SIZE},
    log::{log0group::LogGroupGeometry, log0log::Log},
    mtr::mtr0mtr::{Mtr, set_redo_verify},
    page::page0types::{PageWrite, Unlogged, set},
    tests::{
        test0event::Recorder,
        test0rules::{self, Plant, plant},
        test0shuttle::{
            assert_bug_is_found, assert_bug_shows, bug_is_planted, check_n,
        },
        test0shuttle_disk::{
            COPY_REPLACED, NO_COPY, ShuttleDisk, ShuttleRuntime, TWO_WRITES,
            data_file, pause,
        },
    },
    ut::ut0sync::{block_thread_on, select},
};

/// A schedule with a pool takes a few milliseconds.
const SCHEDULES: usize = 1_000;

const AREA: DblwrArea = DblwrArea { block1: 64, block2: 128 };
/// The first page the tests use, after the doublewrite buffer.
const FIRST: u32 = 200;
/// The pages in the file of a tablespace.
const FILE_PAGES: u32 = 212;

/// Every change writes the same new value to both places of a page.
const VALUES: [usize; 2] = [100, 16_000];

const NOT_ITS_TURN: &str = "a reader passed a writer out of turn";
const STARVES: &str = "readers pass a writer again and again";
const TORN: &str = "half of a change";
const LOST: &str = "a change is lost";
const GIVEN_UP: &str = "a read ended with its reader";
const PIN_IGNORED: &str = "a pinned page was evicted";
const OTHER: &str = "another page was read";
const LEFT_OVER: &str = "a page of the dropped tablespace is in the pool";

fn pid(no: u32) -> PageId {
    PageId { space_id: 0, page_no: FIRST + no }
}

fn value(page: &[u8]) -> u32 {
    let [a, b] = VALUES
        .map(|at| u32::from_be_bytes(page[at..at + 4].try_into().unwrap()));
    assert_eq!(a, b, "{TORN}");
    a
}

type Pages = StdMutex<BTreeMap<(u32, u32), Arc<[u8]>>>;

/// A page with value 0. The images never change, so all schedules can use
/// the same.
fn new_page(id: PageId) -> Arc<[u8]> {
    static PAGES: OnceLock<Pages> = OnceLock::new();
    let mut pages = PAGES.get_or_init(Default::default).lock().unwrap();
    let page = pages
        .entry((id.space_id, id.page_no))
        .or_insert_with(|| image(id, 1, 0).into());
    page.clone()
}

/// The image of a page with value `v`, as it is written.
fn image(id: PageId, lsn: Lsn, v: u32) -> Vec<u8> {
    let mut page = vec![0; UNIV_PAGE_SIZE];
    let mut w = Unlogged(&mut page);
    set!(w, FilHeader, space_id, id.space_id);
    set!(w, FilHeader, page_no, id.page_no);
    for at in VALUES {
        w.write_u32(at, v);
    }
    let bytes = (&mut page[..]).try_into().unwrap();
    buf_flush_init_for_writing(bytes, lsn, false);
    page
}

/// A disk with `n_pages` pages in each of the tablespaces `spaces`, and
/// the files on it.
fn new_disk(
    geometry: LogGroupGeometry,
    n_pages: u32,
    spaces: std::ops::Range<SpaceId>,
) -> (ShuttleDisk, Arc<Fil>) {
    let disk = ShuttleDisk::new(geometry, Some(AREA), |page| {
        value(page);
    });
    let fil = Fil::with_backend(10, Default::default(), disk.backend());
    for space_id in spaces {
        let pages = (FIRST..FIRST + n_pages)
            .map(|page_no| (page_no, new_page(PageId { space_id, page_no })));
        disk.format(space_id, FILE_PAGES, pages);
        let file = data_file(space_id);
        assert!(fil.space_create(&file, space_id, 0, FilType::FilTablespace));
        assert!(fil.node_create(&file, FILE_PAGES as usize, space_id, false));
    }
    (disk, Arc::new(fil))
}

struct Db {
    disk: ShuttleDisk,
    fil: Arc<Fil>,
    log: Arc<Log>,
    pool: HashPool,
    /// How often each page was changed.
    changes: StdMutex<BTreeMap<u32, u32>>,
}

impl Db {
    async fn new(
        n_frames: usize,
        n_pages: u32,
        spaces: std::ops::Range<SpaceId>,
    ) -> Arc<Self> {
        let runtime = Arc::new(ShuttleRuntime);
        Self::with_runtime(n_frames, n_pages, spaces, runtime).await
    }

    async fn with_runtime(
        n_frames: usize,
        n_pages: u32,
        spaces: std::ops::Range<SpaceId>,
        runtime: Arc<dyn PoolRuntime>,
    ) -> Arc<Self> {
        Self::with_config(n_frames, n_pages, spaces, runtime, |_| {}).await
    }

    async fn with_config(
        n_frames: usize,
        n_pages: u32,
        spaces: std::ops::Range<SpaceId>,
        runtime: Arc<dyn PoolRuntime>,
        change: impl FnOnce(&mut BufPoolConfig),
    ) -> Arc<Self> {
        set_redo_verify(false);
        // Too small for the margins of the log, which have tests of their
        // own.
        let geometry = LogGroupGeometry::new(2, 1 << 17);
        let (disk, fil) = new_disk(geometry, n_pages, spaces);
        let backend = disk.backend();
        let log = Log::create(&*backend, "".as_ref(), geometry, 8192);
        let log = Arc::new(log.await.unwrap());
        let mut config = BufPoolConfig::with_frames(n_frames);
        config.use_checksums = false;
        // The place in the hash table of the latches depends on an address,
        // which a replay doesn't repeat.
        config.lot_buckets = 1;
        config.hash_shards = 1;
        change(&mut config);
        let deps = PoolDeps {
            fil: fil.clone(),
            wal: Arc::new(RedoWal(log.clone())),
            doublewrite: Some([AREA.block1, AREA.block2]),
            runtime,
            background_flusher: false,
        };
        let pool = HashPool::new(config, deps).unwrap();
        Arc::new(Db { disk, fil, log, pool, changes: StdMutex::default() })
    }

    /// Adds one to the value of a page, in a mini-transaction.
    async fn change(&self, no: u32) {
        let mut m = Mtr::start(&self.pool, &*self.log).await.unwrap();
        let s = m.get_x(pid(no)).await.unwrap();
        let v = value(m.bytes(s)) + 1;
        m.page_mut(s).write_u32(VALUES[0], v);
        yield_now().await;
        m.page_mut(s).write_u32(VALUES[1], v);
        {
            let mut changes = self.changes.lock().unwrap();
            let n = changes.entry(no).or_default();
            *n += 1;
            assert_eq!(v, *n, "{LOST}");
        }
        m.commit().await.unwrap();
    }

    /// Reads a page. It has all changes that were committed before.
    async fn read(&self, no: u32) {
        let id = pid(no);
        let page = self.pool.get(id, LatchMode::Shared, GetMode::Always);
        let page = page.await.unwrap().unwrap();
        let header = FilHeader::of(page.as_ref());
        assert_eq!(header.page_no, id.page_no, "{OTHER}");
        let v = value(page.as_ref());
        let changes = self.changes.lock().unwrap();
        assert_eq!(v, changes.get(&no).copied().unwrap_or(0), "{LOST}");
    }

    /// Writes pages, with or without a checkpoint.
    async fn flush(&self) {
        let (log, pool) = (&self.log, &self.pool);
        match thread_rng().gen_range(0..3) {
            0 => drop(pool.flush_list_up_to(Lsn::MAX, 2).await.unwrap()),
            1 => log.make_checkpoint_at(pool, None, false).await.unwrap(),
            _ => {
                log.checkpoint_at_oldest(pool, true, false).await.unwrap();
            }
        }
    }

    async fn finish_tasks(&self, tasks: Vec<JoinHandle<()>>) {
        for t in tasks {
            t.await.unwrap();
        }
    }

    /// Writes all that is left. Then every change must be on the disk.
    async fn finish(&self, tasks: Vec<JoinHandle<()>>) {
        self.finish_tasks(tasks).await;
        self.pool.shutdown(ShutdownFlush::Normal).await.unwrap();
        self.pool.debug_check_quiescent();
        for (&no, &n) in self.changes.lock().unwrap().iter() {
            assert_eq!(value(&self.disk.durable_page(pid(no))), n, "{LOST}");
        }
    }
}

/// Runs `test` in many schedules and checks the rules of the log, the pages
/// and the checkpoints.
fn check_db<F: Future<Output = ()> + 'static>(test: fn() -> F) {
    check_n(SCHEDULES, move || {
        let bugs = [
            (PAGE_BEFORE_LOG, Plant::PageBeforeLog),
            (CHECKPOINT_TOO_FAR, Plant::CheckpointTooFar),
            (OLDEST_TOO_NEW, Plant::OldestTooNew),
            (SECOND_BLOCK_LATE, Plant::SecondBlockLate),
        ];
        plant(bugs.into_iter().find(|b| bug_is_planted(b.0)).map(|b| b.1));
        let events = Recorder::default();
        {
            let _listening = events.listen();
            block_on(test());
        }
        test0rules::check(&events.trace());
    });
}

// -------------------------------------------------------------------
// The flush list and the doublewrite buffer.
// -------------------------------------------------------------------

/// Two tasks change the same pages, while two others flush them and write
/// checkpoints.
async fn changes_meet_flushes() {
    let db = Db::new(8, 2, 0..1).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..3 {
                db.change(thread_rng().gen_range(0..2)).await;
            }
        }));
    }
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..2 {
                pause(20).await;
                db.flush().await;
            }
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn pages_are_written_in_order() {
    check_db(changes_meet_flushes);
}

/// Two batches write the same two pages at once, while one of them is
/// changed again.
async fn batches_meet() {
    let db = Db::new(8, 2, 0..1).await;
    db.change(0).await;
    db.change(1).await;
    let db2 = db.clone();
    let mut tasks = vec![spawn(async move { db2.change(0).await })];
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            db.pool.flush_list_up_to(Lsn::MAX, 2).await.unwrap();
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn two_batches_at_once() {
    check_db(batches_meet);
}

/// Batches of several pages meet a full disk: some of the pages can't be
/// written, and later others. The disk checks that no copy is replaced before
/// its page is durable. Once there is space again, everything is written.
async fn batches_meet_a_full_disk() {
    let db = Db::new(8, 4, 0..1).await;
    for no in 0..4 {
        db.change(no).await;
    }
    let fill = |db: &Db| {
        let full: [bool; 4] = thread_rng().r#gen();
        db.disk.fill(move |page| full[(page.page_no - FIRST) as usize]);
    };
    fill(&db);
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..3 {
                let r = db.pool.flush_list_up_to(Lsn::MAX, usize::MAX).await;
                assert!(matches!(r, Ok(_) | Err(DbErr::OutOfFileSpace)));
                fill(&db);
            }
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        for _ in 0..3 {
            db2.change(thread_rng().gen_range(0..4)).await;
        }
    }));
    db.finish_tasks(tasks).await;
    db.disk.fill(|_| false);
    db.finish(vec![]).await;
}

#[test]
fn a_full_disk_stops_some_pages_of_a_batch() {
    check_db(batches_meet_a_full_disk);
}

/// A page is changed several times while batches write it, and checkpoints are
/// made, which don't write anything themselves. In some runs the first writes
/// fail. No checkpoint passes a change that is not in the file.
async fn changes_meet_a_write_and_checkpoints() {
    let db = Db::new(8, 2, 0..1).await;
    db.change(0).await;
    let fails = thread_rng().gen_range(0..4) == 0;
    db.disk.fill(move |_| fails);
    let (db2, db3, db4) = (db.clone(), db.clone(), db.clone());
    let batches = spawn(async move {
        for _ in 0..2 {
            let r = db2.pool.flush_list_up_to(Lsn::MAX, 2).await;
            assert!(r.is_ok() || fails, "{r:?}");
            db2.disk.fill(|_| false);
        }
    });
    let changes = spawn(async move {
        for no in [0, 0, 1, 0] {
            pause(10).await;
            db3.change(no).await;
        }
    });
    let checkpoints = spawn(async move {
        for _ in 0..4 {
            pause(20).await;
            let (log, pool) = (&db4.log, &db4.pool);
            log.checkpoint_at_oldest(pool, true, false).await.unwrap();
        }
    });
    db.finish(vec![batches, changes, checkpoints]).await;
}

#[test]
fn a_page_is_changed_while_it_is_written() {
    check_db(changes_meet_a_write_and_checkpoints);
}

/// Checkpoints are made while a batch writes the only two changed pages.
async fn a_batch_meets_checkpoints() {
    let db = Db::new(8, 2, 0..1).await;
    db.change(0).await;
    db.change(1).await;
    let (db2, db3) = (db.clone(), db.clone());
    let batch = spawn(async move {
        db2.pool.flush_list_up_to(Lsn::MAX, 2).await.unwrap();
    });
    let checkpoints = spawn(async move {
        for _ in 0..3 {
            pause(20).await;
            let (log, pool) = (&db3.log, &db3.pool);
            log.checkpoint_at_oldest(pool, true, false).await.unwrap();
        }
    });
    db.finish(vec![batch, checkpoints]).await;
}

#[test]
fn checkpoints_during_a_batch() {
    check_db(a_batch_meets_checkpoints);
}

/// The log needs room while the pool writes its batch in the background. The
/// end of the batch wakes whoever waits for it.
async fn a_wait_meets_the_end_of_a_preflush() {
    let db = Db::with_runtime(8, 2, 0..1, Arc::new(NoTimer)).await;
    db.change(0).await;
    db.change(1).await;
    db.pool.preflush(Lsn::MAX, false).await.unwrap();
    let db2 = db.clone();
    let wait = spawn(async move {
        pause(200).await;
        db2.pool.preflush(Lsn::MAX, true).await.unwrap();
        assert_eq!(db2.pool.stats().pages_dirty, 0);
    });
    db.finish(vec![wait]).await;
}

#[test]
fn a_wait_for_a_preflush_ends() {
    check_db(a_wait_meets_the_end_of_a_preflush);
}

/// Several tasks need room in the log at the same time, and one of them gives
/// up. Its batch may go on, and the next one passes the pages in it, so each
/// task looks again. Nobody waits for ever.
async fn preflushes_take_turns() {
    let db = Db::new(8, 3, 0..1).await;
    for n in 0..3 {
        db.change(n).await;
    }
    let end = db.log.get_lsn();
    let mut tasks = Vec::new();
    for i in 0..3 {
        let db = db.clone();
        tasks.push(spawn(async move {
            let oldest = || db.pool.oldest_modification();
            let wait = async {
                while oldest().is_some_and(|o| o < end) {
                    db.pool.preflush(end, true).await.unwrap();
                }
            };
            if i == 0 {
                select! {
                    () = wait => (),
                    () = pause(20) => (),
                }
                return;
            }
            wait.await;
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn preflushes_that_take_turns_end() {
    check_db(preflushes_take_turns);
}

/// The pool has room for three of five pages, so the tasks evict each
/// other's pages and read them again.
async fn changes_meet_evictions() {
    let db = Db::new(3, 5, 0..1).await;
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..4 {
                let no = thread_rng().gen_range(0..5);
                match thread_rng().gen_range(0..5) {
                    0 | 1 => db.read(no).await,
                    2 | 3 => db.change(no).await,
                    _ => db.flush().await,
                }
            }
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn evicted_pages_come_back() {
    check_db(changes_meet_evictions);
}

/// A reader finds a page by its hint, without a pin. Before it has the latch,
/// another page can come into the frame. That takes no reads here: a task that
/// waits for the disk would let the reader go on too early.
async fn a_hint_meets_an_eviction() {
    let db = Db::new(2, 2, 0..1).await;
    db.read(0).await;
    let (reader, other) = (db.clone(), db.clone());
    let tasks = vec![
        spawn(async move { reader.read(0).await }),
        spawn(async move {
            let pool = &other.pool;
            pool.inner.evict(pool.inner.find(pid(0)).into_iter());
            // It gets the frame that was freed last.
            drop(pool.create(pid(1)).await.unwrap());
        }),
    ];
    db.finish(tasks).await;
}

#[test]
fn a_frame_gets_another_page_before_its_latch() {
    check_db(a_hint_meets_an_eviction);
}

/// Two steps, like two splits, need more new pages than the pool has frames for
/// at the same time, and each has a page that it only reads. Others read
/// meanwhile. Nobody waits for ever, and nobody fails.
async fn steps_reserve_frames() {
    // With one frame more, one of the two would always get its fourth one.
    let db = Db::new(6, 4, 0..1).await;
    let mut tasks = Vec::new();
    for i in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for round in 0..2 {
                let first = 4 + 4 * i;
                let new: Vec<_> = (first..first + 4).map(pid).collect();
                let mut m = Mtr::start(&db.pool, &*db.log).await.unwrap();
                let step = waiting(&mut m, |m| {
                    m.try_read(pid(i))?;
                    m.try_new_pages(&new)
                });
                step.await.unwrap();
                yield_now().await;
                for (&id, no) in new.iter().zip(first..) {
                    let s = m.create_now(id).unwrap();
                    let mut page = m.page_mut(s);
                    set!(page, FilHeader, page_no, id.page_no);
                    for at in VALUES {
                        page.write_u32(at, round + 1);
                    }
                    db.changes.lock().unwrap().insert(no, round + 1);
                }
                m.commit().await.unwrap();
            }
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        for _ in 0..4 {
            db2.read(thread_rng().gen_range(0..4)).await;
        }
    }));
    db.finish(tasks).await;
}

#[test]
fn two_steps_get_their_frames() {
    check_db(steps_reserve_frames);
}

#[test]
fn planted_hold_and_wait_is_found() {
    finds("two_steps_get_their_frames", HOLD_AND_WAIT, "max_steps");
}

/// Whoever wants to wait for the latch of a page pins it first. It stays in
/// its frame then, while others need room for their pages.
async fn pins_meet_evictions() {
    let db = Db::new(4, 5, 0..1).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let (db, db2) = (db.clone(), db.clone());
        tasks.push(spawn(async move {
            for _ in 0..3 {
                let no = thread_rng().gen_range(0..5);
                db.read(no).await;
                let pool = &db.pool.inner;
                if let Some(found) = pool.lookup_to_wait(pid(no)) {
                    pause(10).await;
                    let frame = pool.find(pid(no));
                    assert_eq!(frame, Some(found.page.b), "{PIN_IGNORED}");
                }
            }
        }));
        tasks.push(spawn(async move {
            for _ in 0..3 {
                db2.read(thread_rng().gen_range(0..5)).await;
            }
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn a_pinned_page_stays() {
    check_db(pins_meet_evictions);
}

/// Some of those who want a page give up while it is read. The others get it,
/// and it is in the pool in the end.
async fn readers_give_up() {
    let db = Db::new(4, 2, 0..1).await;
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for no in 0..2 {
                if thread_rng().gen_bool(0.5) {
                    db.read(no).await;
                    continue;
                }
                let mut read = pin!(db.read(no));
                let mut polls = thread_rng().gen_range(1..4);
                poll_fn(|cx| {
                    polls -= 1;
                    let is_ready = read.as_mut().poll(cx).is_ready();
                    if is_ready || polls == 0 {
                        return Poll::Ready(());
                    }
                    cx.waker().wake_by_ref();
                    Poll::Pending
                })
                .await;
            }
        }));
    }
    db.finish_tasks(tasks).await;
    db.pool.wait_io_idle().await;
    assert!((0..2).all(|no| db.pool.peek(pid(no))), "{GIVEN_UP}");
    assert_eq!(db.pool.stats().reads, 2);
    db.finish(vec![]).await;
}

#[test]
fn a_page_comes_without_its_reader() {
    check_db(readers_give_up);
}

/// A scan gives back its own pages while others read and change the same ones.
/// Nobody loses a change or a page that they have pinned, and no page belongs
/// to a scan that has ended.
async fn a_scan_meets_readers() {
    // Each scan can have four pages.
    let db = Db::with_config(32, 10, 0..1, Arc::new(ShuttleRuntime), |c| {
        c.scan_pages = ScanMode::Counted;
    })
    .await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            let pool = &db.pool.inner;
            let own = scan::begin_always(pool).unwrap();
            for no in 0..10 {
                let id = pid(no);
                let page = db.pool.get(id, LatchMode::Shared, GetMode::Always);
                let page = page.await.unwrap().unwrap();
                own.moves(id, true, pid(no + 1));
                drop(page);
            }
        }));
    }
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..4 {
                let no = thread_rng().gen_range(0..10);
                if thread_rng().r#gen() {
                    db.change(no).await;
                }
                if let Some(found) = db.pool.inner.lookup_to_wait(pid(no)) {
                    pause(10).await;
                    let frame = db.pool.inner.find(pid(no));
                    assert_eq!(frame, Some(found.page.b), "{PIN_IGNORED}");
                }
            }
        }));
    }
    db.finish(tasks).await;
}

#[test]
fn a_scan_gives_back_pages_in_use() {
    check_db(a_scan_meets_readers);
}

/// Four batches want one of the two blocks of the doublewrite buffer. Every
/// one gets a block, and keeps it for itself until its page is durable.
#[test]
fn batches_share_two_blocks() {
    check_n(SCHEDULES, || {
        block_on(async {
            let geometry = LogGroupGeometry::new(2, 1 << 17);
            let (disk, fil) = new_disk(geometry, 4, 0..1);
            let dblwr = Arc::new(DoubleWrite::from_area(AREA));
            let mut tasks = Vec::new();
            for no in 0..4 {
                let (dblwr, fil) = (dblwr.clone(), fil.clone());
                tasks.push(spawn(async move {
                    for n in 1..=2 {
                        let page = image(pid(no), 10 + Lsn::from(n), n);
                        let slot =
                            dblwr.write_blocks(&fil, &page).await.unwrap();
                        let page_no = pid(no).page_no;
                        fil.write(0, page_no, 0, &page).await.unwrap();
                        fil.flush(0).await.unwrap();
                        drop(slot);
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
            for no in 0..4 {
                assert_eq!(value(&disk.durable_page(pid(no))), 2);
            }
        })
    });
}

/// Both blocks are busy, and of two batches that wait for them one is
/// cancelled, maybe when it has just got a block. The other one still gets
/// the first block that is free.
#[test]
fn a_cancelled_batch_leaves_no_block_locked() {
    check_n(SCHEDULES, || {
        block_on(async {
            let geometry = LogGroupGeometry::new(2, 1 << 17);
            let (_, fil) = new_disk(geometry, 4, 0..1);
            let dblwr = Arc::new(DoubleWrite::from_area(AREA));
            // Empty batches, so that the blocks can be used again at once.
            let one = dblwr.write_blocks(&fil, &[]).await.unwrap();
            let two = dblwr.write_blocks(&fil, &[]).await.unwrap();
            assert_ne!(one[0].first_page, two[0].first_page);
            let [cancelled, waiting] = [(); 2].map(|()| {
                let (dblwr, fil) = (dblwr.clone(), fil.clone());
                spawn(async move {
                    drop(dblwr.write_blocks(&fil, &[]).await.unwrap());
                })
            });
            pause(3).await;
            cancelled.abort();
            // One of the blocks stays busy.
            let _busy = if thread_rng().r#gen() {
                drop(one);
                two
            } else {
                drop(two);
                one
            };
            waiting.await.unwrap();
        })
    });
}

// -------------------------------------------------------------------
// Pages that come and go.
// -------------------------------------------------------------------

/// A page is created while others read the old one from the disk. After
/// `create` has returned, nobody sees what was on the disk.
async fn create_meets_reads() {
    let db = Db::new(3, 3, 0..1).await;
    let mut tasks = Vec::new();
    // The old page has value 0, the new one 7.
    let created = Arc::new(StdMutex::new(false));
    for _ in 0..2 {
        let (db, created) = (db.clone(), created.clone());
        tasks.push(spawn(async move {
            for _ in 0..2 {
                let is_new = *created.lock().unwrap();
                let id = pid(0);
                let page = db.pool.get(id, LatchMode::Shared, GetMode::Always);
                let page = page.await.unwrap().unwrap();
                let v = value(page.as_ref());
                assert!(v == 7 || v == 0 && !is_new, "{LOST}");
            }
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        pause(10).await;
        let mut m = Mtr::start(&db2.pool, &*db2.log).await.unwrap();
        let s = m.create(pid(0)).await.unwrap();
        *created.lock().unwrap() = true;
        yield_now().await;
        let old = FilHeader::of(m.bytes(s)).page_no.get();
        assert_eq!((value(m.bytes(s)), old), (0, 0));
        let mut page = m.page_mut(s);
        set!(page, FilHeader, page_no, pid(0).page_no);
        for at in VALUES {
            page.write_u32(at, 7);
        }
        db2.changes.lock().unwrap().insert(0, 7);
        m.commit().await.unwrap();
    }));
    let db2 = db.clone();
    tasks.push(spawn(async move {
        for no in [1, 2] {
            db2.change(no).await;
        }
    }));
    db.finish(tasks).await;
}

#[test]
fn a_created_page_is_not_read() {
    check_db(create_meets_reads);
}

/// A tablespace is dropped, as `DROP TABLE` does it, while its pages are
/// flushed together with those of another one, and while a late reader comes.
/// The other tablespace isn't disturbed, and nothing is left of the dropped
/// one.
async fn drop_meets_flushes() {
    const DROPPED: SpaceId = 1;
    let id = |no| PageId { space_id: DROPPED, ..pid(no) };
    let db = Db::new(6, 2, 0..2).await;
    for no in 0..2 {
        let mut m = Mtr::start(&db.pool, &*db.log).await.unwrap();
        let s = m.get_x(id(no)).await.unwrap();
        for at in VALUES {
            m.page_mut(s).write_u32(at, 1);
        }
        m.commit().await.unwrap();
    }
    let mut tasks = Vec::new();
    let db2 = db.clone();
    tasks.push(spawn(async move {
        for no in 0..2 {
            db2.change(no).await;
        }
    }));
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            pause(10).await;
            let r = db.pool.flush_list_up_to(Lsn::MAX, usize::MAX).await;
            r.unwrap();
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        pause(30).await;
        db2.pool.prefetch(&[id(0), id(1)]);
        let r = db2.pool.get(id(0), LatchMode::Shared, GetMode::Always).await;
        assert!(matches!(r, Ok(Some(_)) | Err(DbErr::TablespaceDeleted)));
    }));
    pause(30).await;
    if !bug_is_planted(READ_DROPPED) {
        db.fil.start_delete(DROPPED);
    }
    db.pool.drop_space(DROPPED).await.unwrap();
    // The disk refuses writes to a file that is gone.
    db.fil.delete_tablespace(DROPPED).await.unwrap();
    db.pool.wait_io_idle().await;
    for no in 0..2 {
        let left = db.pool.try_get(id(no), LatchMode::Shared).is_ok();
        assert!(!left, "{LEFT_OVER}");
    }
    db.finish(tasks).await;
}

#[test]
fn a_tablespace_is_dropped_during_flushes() {
    check_db(drop_meets_flushes);
}

// -------------------------------------------------------------------
// Pools that grow and shrink. `HashPool` doesn't offer it, because it can't
// return memory, but it has the same free list as `VmPool`, which can't run
// under Shuttle.
// -------------------------------------------------------------------

/// Begins a shrink that has to wait. It has taken what was free.
async fn begin_shrink(
    db: &Arc<Db>,
    n: usize,
    limits: RangeInclusive<usize>,
) -> Pin<Box<impl Future<Output = Result<(), ResizeError>> + use<>>> {
    let db = db.clone();
    let mut shrink =
        Box::pin(async move { db.pool.resize_within(n, limits).await });
    poll_fn(|cx| {
        assert!(shrink.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    shrink
}

/// The size changes between 3 and 6 pages, and some shrinks are dropped,
/// while tasks change and read pages and need frames for them.
async fn resizes_meet_misses() {
    let db = Db::new(6, 8, 0..1).await;
    for no in 0..5 {
        db.change(no).await;
    }
    // This one has taken the last free frame, and is dropped while the tasks
    // want frames. At a random step a shrink often has none, or it is done.
    let first = begin_shrink(&db, 3, 3..=6).await;
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let db = db.clone();
        tasks.push(spawn(async move {
            for _ in 0..4 {
                let no = thread_rng().gen_range(0..8);
                if thread_rng().r#gen() {
                    db.read(no).await;
                } else {
                    db.change(no).await;
                }
            }
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        pause(10).await;
        drop(first);
        let mut size = 6;
        for _ in 0..4 {
            let n = thread_rng().gen_range(3..=6);
            let mut resize = pin!(db2.pool.resize_within(n, 3..=6));
            let mut polls = thread_rng().gen_range(1..10);
            let done = poll_fn(|cx| {
                polls -= 1;
                match resize.as_mut().poll(cx) {
                    Poll::Ready(r) => Poll::Ready(Some(r)),
                    Poll::Pending if polls == 0 => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            });
            if let Some(r) = done.await {
                r.unwrap();
                size = n;
            }
            assert_eq!(db2.pool.stats().pages_total, size);
        }
    }));
    db.finish(tasks).await;
}

#[test]
fn a_pool_is_resized_while_it_is_used() {
    check_db(resizes_meet_misses);
}

/// A shutdown begins during a shrink. The shrink has succeeded, or the pool
/// has its old size, and nothing is written afterwards.
async fn shutdown_meets_a_shrink() {
    let db = Db::new(5, 5, 0..1).await;
    for no in 0..5 {
        db.change(no).await;
    }
    let db2 = db.clone();
    let shrink = spawn(async move { db2.pool.resize_within(2, 2..=5).await });
    pause(30).await;
    db.pool.shutdown(ShutdownFlush::NoFlush).await.unwrap();
    let written = db.pool.stats().pages_written;
    let size = match shrink.await.unwrap() {
        Ok(()) => 2,
        Err(e) => {
            assert_eq!(e, ResizeError::ShuttingDown);
            5
        }
    };
    let st = db.pool.stats();
    assert_eq!((st.pages_total, st.pages_written), (size, written));
    db.finish(vec![]).await;
}

#[test]
fn a_shutdown_ends_a_shrink() {
    check_db(shutdown_meets_a_shrink);
}

/// Timers that never fire.
#[derive(Debug)]
struct NoTimer;

impl Spawner for NoTimer {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        ShuttleRuntime.spawn(f);
    }
}

impl Sleeper for NoTimer {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// A shrink has taken the only free frame and waits for another one, and so
/// does a reader. When the shrink is dropped, the reader gets the frame.
async fn a_dropped_shrink_meets_a_reader() {
    let db = Db::with_runtime(3, 3, 0..1, Arc::new(NoTimer)).await;
    let get = |no| db.pool.get(pid(no), LatchMode::Shared, GetMode::Always);
    let held = [get(0).await.unwrap(), get(1).await.unwrap()];
    let mut shrink = begin_shrink(&db, 1, 1..=3).await;
    let db2 = db.clone();
    let shrink = spawn(async move {
        // Or it would find the frame without being woken.
        while db2.pool.stats().waited_for_free == 0 {
            yield_now().await;
        }
        let mut polls = thread_rng().gen_range(1..5);
        poll_fn(|cx| {
            polls -= 1;
            assert!(shrink.as_mut().poll(cx).is_pending());
            // The task is there again to give up.
            cx.waker().wake_by_ref();
            if polls == 0 { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    });
    let db2 = db.clone();
    let reader = spawn(async move { db2.read(2).await });
    db.finish_tasks(vec![shrink, reader]).await;
    drop(held);
    db.finish(vec![]).await;
}

#[test]
fn a_dropped_shrink_wakes_a_reader() {
    check_db(a_dropped_shrink_meets_a_reader);
}

// -------------------------------------------------------------------
// The page latch.
// -------------------------------------------------------------------

struct Latches {
    /// With one bucket, so all waiters are in one queue.
    lot: ParkingLot,
    words: [PageWord; 2],
    /// For each word the number of readers, or -1 for a writer.
    holders: StdMutex<[i32; 2]>,
}

impl Latches {
    fn enter(&self, w: usize, mode: LatchMode) {
        let n = &mut self.holders.lock().unwrap()[w];
        assert!(*n == 0 || *n > 0 && !mode.is_x(), "{mode:?} beside {n}");
        *n += if mode.is_x() { -1 } else { 1 };
    }

    fn leave(&self, w: usize, mode: LatchMode) {
        self.holders.lock().unwrap()[w] -= if mode.is_x() { -1 } else { 1 };
        self.lot.release(&self.words[w], mode);
    }

    /// Waits for a latch, and gives up after `polls` attempts.
    async fn latch(&self, w: usize, mode: LatchMode, mut polls: u32) {
        let mut latch = pin!(self.lot.latch(&self.words[w], mode));
        let got = poll_fn(|cx| {
            if polls == 0 {
                return Poll::Ready(None);
            }
            polls -= 1;
            let r = latch.as_mut().poll(cx).map(Some);
            if r.is_pending() && polls == 0 {
                // The task is there again to give up.
                cx.waker().wake_by_ref();
            }
            r
        });
        if let Some(Ok(())) = got.await {
            self.enter(w, mode);
            yield_now().await;
            self.leave(w, mode);
        }
    }

    /// Evicts the page of `w` if nobody holds it. If there is none, reads
    /// one in.
    async fn evict_or_read(&self, w: usize) {
        let word = &self.words[w];
        match word.try_lock_x() {
            TryLock::Acquired => {
                self.enter(w, LatchMode::Exclusive);
                yield_now().await;
                self.holders.lock().unwrap()[w] = 0;
                if word.evict().waiters() {
                    self.lot.unpark_all(word);
                }
            }
            TryLock::Evicted if word.claim() => {
                self.enter(w, LatchMode::Exclusive);
                yield_now().await;
                self.leave(w, LatchMode::Exclusive);
            }
            _ => {}
        }
    }
}

/// Readers and writers of two pages wait in one queue. Some give up, and
/// pages are evicted under them. Nobody waits for ever, and no latch is held
/// by a writer and somebody else.
#[test]
fn latches() {
    check_n(10 * SCHEDULES, || {
        block_on(async {
            let l = Arc::new(Latches {
                lot: ParkingLot::new(1),
                words: Default::default(),
                holders: StdMutex::default(),
            });
            for word in &l.words {
                assert!(word.claim());
                word.unlock_x();
            }
            let tasks: Vec<_> = (0..4)
                .map(|_| {
                    let l = l.clone();
                    spawn(async move {
                        for _ in 0..2 {
                            // Mostly the first one.
                            let w = thread_rng().gen_range(0..4) / 3;
                            let mode = if thread_rng().r#gen() {
                                LatchMode::Shared
                            } else {
                                LatchMode::Exclusive
                            };
                            match thread_rng().gen_range(0..8) {
                                0 | 1 => l.evict_or_read(w).await,
                                2 | 3 => l.latch(w, mode, 1).await,
                                _ => l.latch(w, mode, u32::MAX).await,
                            }
                        }
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
            for word in &l.words {
                let w = word.load();
                assert!(w.is_evicted() || w.state() == LockState::Unlocked);
                assert!(!w.waiters() && !w.x_waiting(), "{w:?}");
            }
            assert_eq!(l.lot.waiter_count(), 0);
        })
    });
}

/// Some of those who wait block their thread, as plain functions will.
#[test]
fn blocking_latches() {
    check_n(10 * SCHEDULES, || {
        let l = Arc::new(Latches {
            lot: ParkingLot::new(1),
            words: Default::default(),
            holders: StdMutex::default(),
        });
        for word in &l.words {
            assert!(word.claim());
            word.unlock_x();
        }
        let modes = [LatchMode::Shared, LatchMode::Exclusive];
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let l = l.clone();
                shuttle::thread::spawn(move || {
                    for _ in 0..2 {
                        // Mostly the first one.
                        let w = thread_rng().gen_range(0..4) / 3;
                        let mode = modes[thread_rng().gen_range(0..2)];
                        let latch = l.lot.latch(&l.words[w], mode);
                        block_thread_on(latch).unwrap();
                        l.enter(w, mode);
                        shuttle::thread::yield_now();
                        l.leave(w, mode);
                    }
                })
            })
            .collect();
        block_on(async {
            for mode in modes {
                l.latch(0, mode, u32::MAX).await;
            }
        });
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(l.lot.waiter_count(), 0);
    });
}

/// Readers latch a page again and again while a writer waits for it. Some of them
/// pass it while it sleeps, but only a few.
fn readers_beside_a_writer() {
    const READERS: u32 = 2;
    // When the third one leaves, the writer has waited for long. The others may
    // have come in before that.
    const MOST: u32 = 3 + READERS;
    let l = Arc::new(Latches {
        lot: ParkingLot::new(1),
        words: Default::default(),
        holders: StdMutex::default(),
    });
    assert!(l.words[0].claim());
    l.words[0].unlock_x();
    // How many have passed the writer since it sleeps.
    let passed = Arc::new(StdMutex::new(None));
    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let (l, passed) = (l.clone(), passed.clone());
            shuttle::thread::spawn(move || {
                for _ in 0..2 * MOST {
                    let latch = l.lot.latch(&l.words[0], LatchMode::Shared);
                    block_thread_on(latch).unwrap();
                    if let Some(n) = &mut *passed.lock().unwrap() {
                        *n += 1;
                        assert!(*n <= MOST, "{STARVES}");
                    }
                    l.enter(0, LatchMode::Shared);
                    shuttle::thread::yield_now();
                    l.leave(0, LatchMode::Shared);
                }
            })
        })
        .collect();
    let mut latch = pin!(l.lot.latch(&l.words[0], LatchMode::Exclusive));
    block_thread_on(poll_fn(|cx| {
        let r = latch.as_mut().poll(cx);
        let mut passed = passed.lock().unwrap();
        match r.is_pending() {
            true => _ = passed.get_or_insert(0),
            false => *passed = None,
        }
        r
    }))
    .unwrap();
    l.enter(0, LatchMode::Exclusive);
    l.leave(0, LatchMode::Exclusive);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(l.lot.waiter_count(), 0);
}

#[test]
fn readers_cannot_starve_a_writer() {
    check_n(SCHEDULES, readers_beside_a_writer);
}

/// Two readers search the same page again and again, as steps do, while a writer
/// changes it. A reader passes a waiting writer only after a wait of its own, and
/// the same one only once. So the writer gets its turn, and nobody waits for
/// ever.
async fn readers_pass_a_writer() {
    let db = Db::new(6, 1, 0..1).await;
    db.change(0).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        tasks.push(spawn(async move {
            let id = pid(0);
            let mut passed = None;
            for _ in 0..4 {
                let mut m = Mtr::new(&db.pool, &*db.log);
                let mut has_waited = false;
                let search = waiting(&mut m, |m| {
                    let before = db.pool.latch_state(id);
                    let r = m.try_read(id);
                    let after = db.pool.latch_state(id);
                    // It is the same writer, because each one raises the
                    // version at its end.
                    let version = after.version();
                    if r.is_ok()
                        && before.x_waiting()
                        && after.x_waiting()
                        && before.version() == version
                    {
                        assert!(has_waited, "{NOT_ITS_TURN}");
                        assert_ne!(passed, Some(version), "{NOT_ITS_TURN}");
                        passed = Some(version);
                    }
                    has_waited = true;
                    r
                });
                let s = search.await.unwrap();
                value(m.bytes(s));
                yield_now().await;
                m.commit().await.unwrap();
            }
        }));
    }
    let db2 = db.clone();
    tasks.push(spawn(async move {
        for _ in 0..3 {
            db2.change(0).await;
        }
    }));
    db.finish(tasks).await;
}

#[test]
fn a_writer_is_passed_only_once() {
    check_db(readers_pass_a_writer);
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// [`Plant::PageBeforeLog`].
const PAGE_BEFORE_LOG: &str = "page_before_log";
/// [`Plant::CheckpointTooFar`].
const CHECKPOINT_TOO_FAR: &str = "checkpoint_too_far";
/// [`Plant::OldestTooNew`].
const OLDEST_TOO_NEW: &str = "oldest_too_new";
/// A page that was changed while it was written is on no flush list for a
/// moment.
pub(super) const MOVED_IN_TWO: &str = "moved_in_two";
/// A page leaves the flush list before the data file is synced.
pub(super) const CLEAN_EARLY: &str = "clean_early";
/// A page leaves the flush list although it was changed again.
pub(super) const CLEAN_CHANGED: &str = "clean_changed";
/// Two batches write the same page at once.
pub(super) const WRITTEN_TWICE: &str = "written_twice";
/// A batch gives back its doublewrite block before the pages are home.
pub(super) const SLOT_EARLY: &str = "slot_early";
/// Of the pages that a batch couldn't write, only the first keeps its copy.
pub(super) const KEEP_ONE: &str = "keep_one";
/// [`Plant::SecondBlockLate`].
const SECOND_BLOCK_LATE: &str = "second_block_late";
/// The pages that a batch couldn't write are kept with the block that doesn't
/// have their copies.
pub(super) const KEPT_ELSEWHERE: &str = "kept_elsewhere";
/// A batch waits for the first doublewrite block only.
pub(super) const ONE_BLOCK: &str = "one_block";
/// A page is evicted without another look whether it is still clean.
pub(super) const EVICT_DIRTY: &str = "evict_dirty";
/// A page is evicted without another look whether it is pinned.
pub(super) const EVICT_PINNED: &str = "evict_pinned";
/// A page that was found without a pin is not compared with the one that is
/// latched.
pub(super) const OTHER_PAGE: &str = "other_page";
/// A page that is created is not cleared if it was in the pool.
pub(super) const KEEP_OLD: &str = "keep_old";
/// The task of a read waits to be woken by what its first poll, which was
/// somewhere else, has started.
pub(super) const NOT_POLLED_AGAIN: &str = "not_polled_again";
/// A tablespace is dropped although its pages are being written.
pub(super) const DROP_WRITTEN: &str = "drop_written";
/// Pages of a tablespace can be read while it is dropped.
const READ_DROPPED: &str = "read_dropped";
/// A writer that gives up doesn't wake the readers behind it.
pub(super) const NO_HAND_OVER: &str = "no_hand_over";
/// A writer that waits never keeps new readers out.
pub(super) const NEVER_STOPS_READERS: &str = "never_stops_readers";
/// The last reader that has passed a sleeping writer doesn't wake it.
pub(super) const LAST_ONE_IS_SILENT: &str = "last_one_is_silent";
/// A reader that is the last one doesn't wake the writer.
pub(crate) const SILENT_RELEASE: &str = "silent_release";
/// A reader passes a waiting writer although it hasn't waited itself.
pub(crate) const PASSES_ALWAYS: &str = "passes_always";
/// A reader that tries again for a moment passes a waiting writer.
pub(crate) const SPINNER_PASSES: &str = "spinner_passes";
/// An eviction doesn't wake the waiters.
pub(super) const SILENT_EVICTION: &str = "silent_eviction";
/// Several can reserve frames at the same time, and keep those that they have
/// while they wait for more.
pub(super) const HOLD_AND_WAIT: &str = "hold_and_wait";
/// The waiter bits are cleared for another page in the same bucket.
pub(super) const WRONG_PAGE: &str = "wrong_page";

/// A shrink that fails keeps the descriptors that it has taken.
pub(super) const SHRINK_KEEPS: &str = "shrink_keeps";
/// A shrink that fails gives them back and wakes nobody.
pub(super) const SILENT_RETURN: &str = "silent_return";
/// A shutdown doesn't end a shrink, and doesn't wait for its writes.
pub(super) const SHRINK_GOES_ON: &str = "shrink_goes_on";
/// The end of the log's batch in the background wakes the waiters before it
/// says that the batch has ended.
pub(super) const PREFLUSH_WAKES_EARLY: &str = "preflush_wakes_early";

/// Who has written a batch for the log doesn't let the next one go on.
pub(super) const TURN_KEPT: &str = "turn_kept";

fn finds(test: &str, bug: &str, message: &str) {
    assert_bug_is_found(&format!("{}::{test}", module_path!()), bug, message);
}

#[test]
fn planted_page_before_log_is_found() {
    let message = "but the log is only synced up to";
    finds("pages_are_written_in_order", PAGE_BEFORE_LOG, message);
}

#[test]
fn planted_checkpoint_too_far_is_found() {
    let message = "which is not synced";
    finds("pages_are_written_in_order", CHECKPOINT_TOO_FAR, message);
}

#[test]
fn planted_oldest_lsn_that_is_too_new_is_found() {
    let message = "which is not synced";
    finds("a_page_is_changed_while_it_is_written", OLDEST_TOO_NEW, message);
}

#[test]
fn planted_move_in_two_steps_is_found() {
    let message = "which is not synced";
    finds("a_page_is_changed_while_it_is_written", MOVED_IN_TWO, message);
}

#[test]
fn planted_clean_before_sync_is_found() {
    let message = "which is not synced";
    finds("checkpoints_during_a_batch", CLEAN_EARLY, message);
}

#[test]
fn planted_clean_although_changed_is_found() {
    // Now and then a checkpoint passes the change before it is lost.
    let test = concat!(module_path!(), "::pages_are_written_in_order");
    assert_bug_shows(test, CLEAN_CHANGED, &[LOST, "which is not synced"]);
}

#[test]
fn planted_reader_out_of_turn_is_found() {
    finds("a_writer_is_passed_only_once", PASSES_ALWAYS, NOT_ITS_TURN);
}

#[test]
fn planted_spinner_out_of_turn_is_found() {
    finds("a_writer_is_passed_only_once", SPINNER_PASSES, NOT_ITS_TURN);
}

#[test]
fn planted_starving_writer_is_found() {
    let test = "readers_cannot_starve_a_writer";
    finds(test, NEVER_STOPS_READERS, STARVES);
}

#[test]
fn planted_silence_of_the_last_reader_is_found() {
    finds("readers_cannot_starve_a_writer", LAST_ONE_IS_SILENT, "deadlock");
}

#[test]
fn planted_silent_release_of_a_reader_is_found() {
    finds("a_writer_is_passed_only_once", SILENT_RELEASE, "deadlock");
}

#[test]
fn planted_page_written_twice_is_found() {
    finds("two_batches_at_once", WRITTEN_TWICE, TWO_WRITES);
}

#[test]
fn planted_early_slot_is_found() {
    finds("pages_are_written_in_order", SLOT_EARLY, COPY_REPLACED);
}

#[test]
fn planted_loss_of_a_copy_is_found() {
    let test = "a_full_disk_stops_some_pages_of_a_batch";
    finds(test, KEEP_ONE, COPY_REPLACED);
}

#[test]
fn planted_late_write_of_the_second_block_is_found() {
    let test = "a_full_disk_stops_some_pages_of_a_batch";
    finds(test, SECOND_BLOCK_LATE, NO_COPY);
}

#[test]
fn planted_copy_kept_with_the_other_block_is_found() {
    let test = "a_full_disk_stops_some_pages_of_a_batch";
    finds(test, KEPT_ELSEWHERE, COPY_REPLACED);
}

#[test]
fn planted_wait_for_one_block_is_found() {
    let test = "a_cancelled_batch_leaves_no_block_locked";
    finds(test, ONE_BLOCK, "deadlock");
}

#[test]
fn planted_eviction_of_a_dirty_page_is_found() {
    finds("evicted_pages_come_back", EVICT_DIRTY, LOST);
}

#[test]
fn planted_latch_of_another_page_is_found() {
    let test = "a_frame_gets_another_page_before_its_latch";
    finds(test, OTHER_PAGE, OTHER);
}

#[test]
fn planted_wait_after_the_first_poll_is_found() {
    finds("a_page_comes_without_its_reader", NOT_POLLED_AGAIN, "deadlock");
}

#[test]
fn planted_eviction_of_a_pinned_page_is_found() {
    finds("a_pinned_page_stays", EVICT_PINNED, PIN_IGNORED);
}

#[test]
fn planted_give_back_of_a_pinned_page_is_found() {
    finds("a_scan_gives_back_pages_in_use", EVICT_PINNED, PIN_IGNORED);
}

#[test]
fn planted_give_back_of_a_dirty_page_is_found() {
    finds("a_scan_gives_back_pages_in_use", EVICT_DIRTY, LOST);
}

#[test]
fn planted_old_page_is_found() {
    finds("a_created_page_is_not_read", KEEP_OLD, "panicked at");
}

#[test]
fn planted_drop_during_a_write_is_found() {
    let test = "a_tablespace_is_dropped_during_flushes";
    finds(test, DROP_WRITTEN, "panicked at");
}

#[test]
fn planted_read_during_a_drop_is_found() {
    let test = "a_tablespace_is_dropped_during_flushes";
    finds(test, READ_DROPPED, LEFT_OVER);
}

#[test]
fn planted_loss_of_descriptors_is_found() {
    let test = "a_pool_is_resized_while_it_is_used";
    finds(test, SHRINK_KEEPS, "panicked at");
}

#[test]
fn planted_early_wake_of_a_preflush_is_found() {
    finds("a_wait_for_a_preflush_ends", PREFLUSH_WAKES_EARLY, "deadlock");
}

#[test]
fn planted_turn_that_is_kept_is_found() {
    finds("preflushes_that_take_turns_end", TURN_KEPT, "deadlock");
}

#[test]
fn planted_silent_return_is_found() {
    finds("a_dropped_shrink_wakes_a_reader", SILENT_RETURN, "deadlock");
}

#[test]
fn planted_shrink_during_a_shutdown_is_found() {
    finds("a_shutdown_ends_a_shrink", SHRINK_GOES_ON, "panicked at");
}

#[test]
fn planted_missing_hand_over_is_found() {
    finds("latches", NO_HAND_OVER, "deadlock");
}

#[test]
fn planted_silent_release_is_found() {
    finds("latches", SILENT_RELEASE, "deadlock");
}

#[test]
fn planted_silent_release_is_found_by_blocked_threads() {
    finds("blocking_latches", SILENT_RELEASE, "deadlock");
}

#[test]
fn planted_silent_eviction_is_found() {
    finds("latches", SILENT_EVICTION, "deadlock");
}

#[test]
fn planted_bits_of_another_page_are_found() {
    finds("latches", WRONG_PAGE, "deadlock");
}
