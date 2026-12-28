//! Shuttle tests of the log: group commit, appends during a write, waiting
//! for an LSN, and checkpoints. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The log is the real one, on a disk in memory that knows what is durable.
//! No test has a timeout, so a lost wake-up leaves a task suspended for
//! ever, which Shuttle reports as a deadlock.

use std::sync::Mutex as StdMutex;

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};

use super::*;
use crate::tests::{
    test0event::Recorder,
    test0rules,
    test0shuttle::{assert_bug_is_found, assert_bug_shows, check_n},
    test0shuttle_disk::{LOG_LOST, ShuttleDisk, pause},
    test0utils::on_own_thread,
};

/// A schedule takes less than a millisecond.
const SCHEDULES: usize = 2_000;

const BACK: &str = "the checkpoint went back";

/// Smaller than any database can have, so that it is often full. After
/// every write the rest is moved to its start.
const BUFFER: usize = 8 * LOG_BLOCK_SIZE;

/// A group that was appended.
struct Group {
    start: Lsn,
    end: Lsn,
    bytes: Vec<u8>,
}

struct TestLog {
    log: Log,
    disk: ShuttleDisk,
    /// The groups in the order of their LSNs.
    groups: StdMutex<Vec<Group>>,
}

impl TestLog {
    /// A new log of two files with `blocks` blocks each.
    async fn new(blocks: usize) -> Arc<Self> {
        Self::with_buffer(blocks, BUFFER).await
    }

    async fn with_buffer(blocks: usize, buffer: usize) -> Arc<Self> {
        let size = LOG_FILE_HDR_SIZE + blocks * LOG_BLOCK_SIZE;
        let geometry = LogGroupGeometry::new(2, size as u64);
        let disk = ShuttleDisk::new(geometry, None, |_| ());
        let backend = disk.backend();
        let log = Log::create(&*backend, Path::new(""), geometry, buffer);
        let log = log.await.unwrap();
        Arc::new(TestLog { log, disk, groups: StdMutex::default() })
    }

    /// Appends a group of up to `max` bytes, and returns its end.
    async fn append(&self, max: usize) -> Lsn {
        let bytes = any_group(max);
        let note = |r| self.note(&bytes, r);
        self.log.append_with(&bytes, note).await.unwrap()
    }

    /// Remembers a group that was appended, and returns its end.
    fn note(&self, bytes: &[u8], r: LogWriteResult) -> Lsn {
        let mut groups = self.groups.lock().unwrap();
        if let Some(last) = groups.last() {
            assert_eq!(last.end, r.start_lsn, "not in the order of LSNs");
        }
        let bytes = bytes.to_vec();
        groups.push(Group { start: r.start_lsn, end: r.end_lsn, bytes });
        r.end_lsn
    }

    /// The end of the last group.
    fn end(&self) -> Lsn {
        self.groups.lock().unwrap().last().unwrap().end
    }

    /// All groups that end in `lsns` are on the disk as they were appended.
    fn assert_durable(&self, lsns: std::ops::RangeInclusive<Lsn>) {
        for g in self.groups.lock().unwrap().iter() {
            if lsns.contains(&g.end) {
                let found = self.disk.durable_log(g.start, g.end);
                assert!(
                    found == g.bytes,
                    "{LOG_LOST}: {}..{}",
                    g.start,
                    g.end
                );
            }
        }
    }
}

/// A group of up to `max` bytes.
fn any_group(max: usize) -> Vec<u8> {
    let len = thread_rng().gen_range(1..=max);
    let first: u8 = thread_rng().r#gen();
    (0..len).map(|i| first.wrapping_add(i as u8)).collect()
}

/// Runs `test` in many schedules, and checks the rules of the log in what
/// the engine and the disk reported.
fn check<F: Future<Output = ()> + 'static>(test: fn() -> F) {
    let run = move || {
        let events = Recorder::default();
        {
            let _listening = events.listen();
            block_on(test());
        }
        test0rules::check(&events.trace());
    };
    check_n(SCHEDULES, run);
}

/// Three tasks commit, some with an fsync and some without. When a commit
/// with an fsync returns, its group and all before it are durable, also in
/// the block that others append to meanwhile.
async fn commits() {
    commits_on(false).await;
}

/// The same if some of them begin to write themselves, as C calls do.
async fn commits_of_c_calls() {
    commits_on(true).await;
}

async fn commits_on(own_threads: bool) {
    let t = TestLog::new(200).await;
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let t = t.clone();
            spawn(async move {
                for _ in 0..3 {
                    let end = t.append(700).await;
                    let flush = thread_rng().gen_bool(0.7);
                    let is_own = own_threads && thread_rng().gen_bool(0.5);
                    let write = t.log.write_to(end, flush);
                    on_own_thread(is_own, write).await.unwrap();
                    if flush {
                        assert!(t.log.flushed_to_disk_lsn() >= end);
                        t.assert_durable(0..=end);
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let end = t.end();
    t.log.flush_up_to(end).await.unwrap();
    t.assert_durable(0..=end);
    assert_eq!(t.groups.lock().unwrap().len(), 9);
}

#[test]
fn commits_are_durable() {
    check(commits);
}

#[test]
fn commits_of_c_calls_are_durable() {
    check(commits_of_c_calls);
}

/// A task that waits for an LSN through `subscribe_flushed` wakes up when
/// the log is durable up to there, whether it began to wait before or after
/// the write.
async fn waits() {
    let t = TestLog::new(200).await;
    // The writers write it with their own groups.
    let end = t.append(300).await;
    let writers: Vec<_> = (0..2)
        .map(|_| {
            let t = t.clone();
            spawn(async move {
                let end = t.append(300).await;
                t.log.commit_flush_up_to(end).await.unwrap();
            })
        })
        .collect();
    pause(5).await;
    let mut flushed = t.log.subscribe_flushed();
    while *flushed.borrow_and_update() < end {
        flushed.changed().await.unwrap();
    }
    t.assert_durable(0..=end);
    for w in writers {
        w.await.unwrap();
    }
}

#[test]
fn waiters_wake_up() {
    check(waits);
}

/// The log goes round in two small files, while checkpoints are written to
/// the first one. Neither write takes the fsync of the other for its own,
/// and the checkpoint on the disk never goes back.
async fn wraps() {
    const BLOCKS: usize = 5;
    let t = TestLog::new(BLOCKS).await;
    t.log.checkpoint(None, true).await.unwrap();
    let newest = Arc::new(StdMutex::new(0));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let t = t.clone();
        tasks.push(spawn(async move {
            for _ in 0..4 {
                // They reserve no room in the log, so all of them must fit
                // into it even if the checkpoints come late.
                let end = t.append(600).await;
                t.log.commit_flush_up_to(end).await.unwrap();
                assert!(t.disk.synced_log() >= end);
            }
        }));
    }
    for _ in 0..2 {
        let (t, newest) = (t.clone(), newest.clone());
        tasks.push(spawn(async move {
            for _ in 0..2 {
                pause(5).await;
                // The caller has chosen the LSN before it waits.
                let lsn = t.log.flushed_to_disk_lsn().max(LOG_START_LSN);
                pause(80).await;
                let always = thread_rng().gen_bool(0.8);
                t.log.checkpoint(Some(lsn), always).await.unwrap();
                let after = t.disk.durable_checkpoint().unwrap().lsn;
                let mut newest = newest.lock().unwrap();
                *newest = lsn.max(*newest);
                assert!(after >= *newest, "{BACK}: {after}, {newest}");
                *newest = after;
                assert!(after <= t.disk.synced_log());
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    // What is still there.
    let end = t.end();
    let room = (BLOCKS * LOG_BLOCK_SIZE) as Lsn;
    t.assert_durable(end - room..=end);
}

#[test]
fn log_wraps_during_checkpoints() {
    check(wraps);
}

const TOO_FULL: &str = "the buffer is too full";

/// Groups with a reservation are appended to a buffer that others fill. They
/// always fit, and the others never wait for a reservation.
async fn reserves() {
    let t = TestLog::with_buffer(400, MIN_BUF_TO_RESERVE).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let (other, t) = (t.clone(), t.clone());
        tasks.push(spawn(async move {
            for _ in 0..12 {
                let large = thread_rng().gen_bool(0.2);
                other.append(if large { 16_000 } else { 3_000 }).await;
            }
        }));
        tasks.push(spawn(async move {
            for _ in 0..3 {
                let group = any_group(3_000);
                let bytes = room_for_group(group.len());
                let room = t.log.try_buffer_room(bytes);
                pause(20).await;
                let Some(room) = room else { continue };
                if thread_rng().gen_bool(0.8) {
                    room.append(&group, |r| t.note(&group, r)).unwrap();
                }
                t.log.with_state_locked(|st| {
                    assert!(st.buf_free <= st.buf_size, "{TOO_FULL}");
                });
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(t.log.reserved().1, 0);
    let end = t.end();
    t.log.flush_up_to(end).await.unwrap();
    t.assert_durable(0..=end);
}

#[test]
fn reserved_groups_always_fit() {
    check(reserves);
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// A commit whose LSN is being flushed by somebody else doesn't wait.
pub(super) const NO_WAIT: &str = "log_no_wait";
/// The flushed LSN is what was appended when the write ended, not when it
/// began.
pub(super) const LATE_LSN: &str = "log_late_lsn";
/// What was appended during a write is not moved with its block.
pub(super) const TAIL_LOST: &str = "log_tail_lost";
/// The flushed LSN is only stored for those who wait already.
pub(super) const LOST_WAKE_UP: &str = "log_lost_wake_up";
/// A group that had to wait for room in the buffer is not appended.
pub(super) const NO_RETRY: &str = "log_no_retry";
/// A checkpoint that had to wait is written with the LSN it came with.
pub(super) const OLD_CHECKPOINT: &str = "log_old_checkpoint";
/// A group is appended where room is reserved for others.
pub(super) const ROOM_TAKEN: &str = "log_room_taken";

fn finds(test: &str, bug: &str, message: &str) {
    assert_bug_is_found(&format!("{}::{test}", module_path!()), bug, message);
}

const COMMITS: [&str; 2] =
    ["commits_are_durable", "commits_of_c_calls_are_durable"];

#[test]
fn planted_no_wait_is_found() {
    for test in COMMITS {
        finds(test, NO_WAIT, "flushed_to_disk_lsn() >= end");
    }
}

#[test]
fn planted_late_lsn_is_found() {
    for test in COMMITS {
        finds(test, LATE_LSN, LOG_LOST);
    }
}

#[test]
fn planted_lost_tail_is_found() {
    for test in COMMITS {
        finds(test, TAIL_LOST, LOG_LOST);
    }
}

#[test]
fn planted_no_retry_is_found() {
    // The order of the LSNs is wrong, or the group is not on the disk.
    finds("commits_are_durable", NO_RETRY, "panicked at");
}

#[test]
fn planted_lost_wake_up_is_found() {
    finds("waiters_wake_up", LOST_WAKE_UP, "deadlock");
}

#[test]
fn planted_old_checkpoint_is_found() {
    let test = concat!(module_path!(), "::log_wraps_during_checkpoints");
    // Or a commit fails, because the log doesn't write over what recovery
    // needs from the old checkpoint on.
    assert_bug_shows(test, OLD_CHECKPOINT, &[BACK, "IoError"]);
}

#[test]
fn planted_taken_room_is_found() {
    let test = concat!(module_path!(), "::reserved_groups_always_fit");
    // Or the group is copied beyond the end of the buffer, or up to the end,
    // where no next block begins.
    let messages = [TOO_FULL, "out of range", "0 bytes are no log block"];
    assert_bug_shows(test, ROOM_TAKEN, &messages);
}
