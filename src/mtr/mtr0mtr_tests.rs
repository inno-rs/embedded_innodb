//! Tests of [`Mtr`](super::mtr0mtr::Mtr): memo semantics, byte-exact
//! record groups, the WAL rule with the real redo log, crash replay and
//! cancellation.

use std::{
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use parking_lot::Mutex;

use crate::{
    btr::btr0io::PageLatch,
    buf::pool::{
        BufPoolConfig, BufferPool, GetMode, HashPool, LatchMode,
        tests::conformance::{Env, SPACE, initial_page, pid},
        wal::{LsnSource, RedoWal},
    },
    fil::fil0types::{FIL_PAGE_NEXT, FIL_PAGE_TYPE, FilHeader, FilPageType},
    fsp::{
        fsp0fsp::{
            ExtentDescr, FSEG_FULL, FSP_FREE_FRAG, FSP_HEADER_OFFSET,
            SegInode, SpacePage, XDES_FLST_NODE,
        },
        fsp0types::FSEG_HDR_PAGE_NO,
    },
    fut::fut0fut::{FilePages, waiting},
    fut::fut0lst::{
        FLST_FIRST, FLST_LAST, FLST_NEXT, FLST_PREV, FilAddr, ListBase,
        ListNode,
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    log::{
        log0apply::{RecvRecord, recv_recover_page},
        log0group::LogGroupGeometry,
        log0log::Log,
        log0recv::{
            MlogBody, MlogRecord, encode_mtr_group, recv_calc_lsn_on_data_add,
            recv_parse_log_rec, recv_scan_log,
        },
        log0room::LogRoom,
        log0types::{LOG_BLOCK_HDR_SIZE, LOG_FILE_HDR_SIZE, LOG_START_LSN},
    },
    mach::mach0data::mach_get_compressed_size,
    mtr::mtr0stop::Stop,
    mtr::{
        mtr0mtr::{Mtr, MtrEnv, MtrLogSink, MtrPage, N_SPINS},
        mtr0types::{MlogType, MtrLogMode},
    },
    page::{
        page0page::{
            IndexPage, PAGE_BTR_SEG_TOP, PAGE_HEADER, PAGE_INDEX_ID,
            PAGE_LEVEL, PAGE_N_RECS,
        },
        page0types::{PageWrite, Unlogged, set},
    },
    tests::test0rules::{Plant, finds},
};

/// Records every group; LSNs from the MockWal's source so the pool's WAL
/// hook sees them.
pub(crate) struct Recorder {
    lsn: Arc<LsnSource>,
    pub(crate) groups: Mutex<Vec<(Lsn, Lsn, Vec<u8>)>>,
    free_checks: AtomicUsize,
    refuses: AtomicBool,
}

impl Recorder {
    pub(crate) fn new(env: &Env) -> Self {
        Self {
            lsn: env.wal.lsn.clone(),
            groups: Mutex::default(),
            free_checks: AtomicUsize::new(0),
            refuses: AtomicBool::new(false),
        }
    }

    fn last(&self) -> Vec<u8> {
        self.groups.lock().last().unwrap().2.clone()
    }
}

impl MtrLogSink for Recorder {
    fn append_group(
        &self,
        group: &[u8],
        f: impl FnOnce(Lsn, Lsn),
    ) -> Result<(Lsn, Lsn), DbErr> {
        if self.refuses.load(Ordering::SeqCst) {
            return Err(DbErr::IoError);
        }
        let mut groups = self.groups.lock();
        let (s, e) = if group.is_empty() {
            let c = self.lsn.current();
            (c, c)
        } else {
            self.lsn.alloc(group.len() as u64)
        };
        groups.push((s, e, group.to_vec()));
        f(s, e);
        Ok((s, e))
    }

    fn try_log_room(&self, _bytes: u64) -> Option<LogRoom> {
        self.free_checks.fetch_add(1, Ordering::SeqCst);
        Some(LogRoom::unlimited())
    }
}

fn pool(env: &Env) -> HashPool {
    HashPool::new(BufPoolConfig::with_frames(16), env.deps()).unwrap()
}

async fn redo_log(dir: &std::path::Path) -> Arc<Log> {
    Arc::new(
        Log::create_in_dir(
            dir,
            LogGroupGeometry::new(2, 1024 * 1024),
            64 * 1024,
        )
        .await
        .unwrap(),
    )
}

/// Can every page in `ids` be X-latched again right now?
fn all_free(p: &HashPool, ids: &[u32]) -> bool {
    ids.iter()
        .all(|&n| p.try_get(pid(n), LatchMode::Exclusive).map(drop).is_ok())
}

// ---------------------------------------------------------------------
// Memo semantics
// ---------------------------------------------------------------------

#[tokio::test]
async fn get_s_reuses_slot_and_never_latches_twice() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let a = m.get_s(pid(3)).await.unwrap();
    let b = m.get_s(pid(3)).await.unwrap();
    assert_eq!(a, b);
    let x = m.get_x(pid(4)).await.unwrap();
    assert_eq!(m.get_s(pid(4)).await.unwrap(), x, "S on an X-held page");
    assert_eq!(m.get_x(pid(4)).await.unwrap(), x);
    assert_eq!(m.slot_of(pid(3)), Some(a));
    assert_eq!(m.page_id(x), pid(4));
    assert_eq!(m.page(a).as_bytes(), &initial_page(3)[..]);
    // Not modified: commit writes no log.
    assert_eq!(m.commit().await.unwrap(), None);
    assert!(log.groups.lock().is_empty());
    assert!(all_free(&p, &[3, 4]));
}

#[tokio::test]
async fn adopt_and_release_s() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let g = p
        .get(pid(5), LatchMode::Exclusive, GetMode::Always)
        .await
        .unwrap()
        .unwrap();
    let mut m = Mtr::new(&p, &log);
    let s = m.adopt(g);
    let s6 = m.get_s(pid(6)).await.unwrap();
    m.release_s(s6);
    assert!(all_free(&p, &[6]));
    m.page_mut(s).write_u8(100, 9);
    m.commit().await.unwrap().unwrap();
    assert!(all_free(&p, &[5]));
}

/// The latches taken before the savepoint are kept, also on the modified
/// pages, and each commit logs only its own changes.
#[tokio::test]
async fn commit_to_savepoint_keeps_the_older_latches() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s3 = m.get_s(pid(3)).await.unwrap();
    let x4 = m.get_x(pid(4)).await.unwrap();
    let savepoint = m.savepoint();
    for n in 5..8 {
        m.page_mut(x4).write_u8(100, n);
        let x = m.get_x(pid(u32::from(n))).await.unwrap();
        m.page_mut(x).write_u8(100, n);
        m.commit_to_savepoint(savepoint).await.unwrap();
        assert!(all_free(&p, &[u32::from(n)]));
        for held in [3, 4] {
            assert!(p.try_get(pid(held), LatchMode::Exclusive).is_err());
        }
        assert!(!m.has_modifications());
    }
    assert_eq!((m.page_id(s3), m.page_id(x4)), (pid(3), pid(4)));
    let sizes: Vec<_> = log.groups.lock().iter().map(|g| g.2.len()).collect();
    assert_eq!(sizes, [sizes[0]; 3]);
    let end = log.groups.lock()[2].1;
    assert_eq!(FilHeader::of(m.bytes(x4)).lsn.get(), end);
    // Nothing changed since: the last commit writes no log.
    assert_eq!(m.commit().await.unwrap(), None);
    assert!(all_free(&p, &[3, 4]));
}

#[tokio::test]
#[should_panic(expected = "page_mut on an S-latched slot")]
async fn page_mut_requires_x() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s = m.get_s(pid(3)).await.unwrap();
    m.page_mut(s).write_u8(100, 1);
}

#[tokio::test]
async fn start_runs_log_free_check() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let m = Mtr::start(&p, &log).await.unwrap();
    drop(m);
    let _ = Mtr::new(&p, &log);
    assert_eq!(log.free_checks.load(Ordering::SeqCst), 1);
}

/// An mtr that is used again after a commit reserves room in the log again,
/// but not while it keeps a latch.
#[tokio::test]
async fn each_first_latch_reserves_room() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let n = || log.free_checks.load(Ordering::SeqCst);
    let mut m = Mtr::new(&p, &log).with_room();
    assert_eq!(n(), 0);
    m.get_x(pid(3)).await.unwrap();
    let savepoint = m.savepoint();
    m.get_x(pid(4)).await.unwrap();
    m.commit_to_savepoint(savepoint).await.unwrap();
    m.get_x(pid(4)).await.unwrap();
    assert_eq!(n(), 1);
    m.commit().await.unwrap();
    m.get_x(pid(3)).await.unwrap();
    assert_eq!(n(), 2);
    m.commit().await.unwrap();
}

/// A read that changes a page has no room in the log for it.
#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "a read has changed a page")]
async fn a_read_must_not_change_a_page() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log).read_only();
    let mut other = Mtr::new(&p, &log).read_only();
    m.get_x(pid(3)).await.unwrap();
    m.commit().await.unwrap();
    let s = other.get_x(pid(3)).await.unwrap();
    other.page_mut(s).write_u32(300, 1);
    let _ = other.commit().await;
}

// ---------------------------------------------------------------------
// Byte-exact record groups
// ---------------------------------------------------------------------

/// One record: `MLOG_SINGLE_REC_FLAG` on its type byte, no end marker.
/// Hand-derived from mtr0log.c `mlog_write_ulint` +
/// `mlog_write_initial_log_record_fast` + `mach_write_compressed`.
#[tokio::test]
async fn single_record_group_is_byte_exact() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u32(300, 0xDEAD_BEEF);
    let (start, end) = m.commit().await.unwrap().unwrap();
    let golden = [
        0x84, // MLOG_4BYTES | MLOG_SINGLE_REC_FLAG
        0x01, 0x03, // space 1, page 3 (compressed)
        0x01, 0x2C, // offset 300
        0xF0, 0xDE, 0xAD, 0xBE, 0xEF, // compressed 0xDEADBEEF
    ];
    assert_eq!(log.last(), golden);
    assert_eq!(end - start, golden.len() as Lsn);
    // The frame holds the value and the page LSN = end (noted).
    let g = p.try_get(pid(3), LatchMode::Shared).unwrap();
    assert_eq!(&g.as_ref()[300..304], &0xDEAD_BEEFu32.to_be_bytes());
    assert_eq!(g.page_id(), pid(3));
    assert_eq!(BufferPool::oldest_modification(&p), Some(start));
}

#[tokio::test]
async fn multi_record_group_is_byte_exact() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let a = m.get_x(pid(3)).await.unwrap();
    let b = m.get_x(pid(200)).await.unwrap();
    {
        let mut w = m.page_mut(a);
        w.write_u8(100, 0x7F);
        w.write_u16(200, 0x1234);
        w.write_u64(400, 0x0000_0001_0000_0002);
        w.write_bytes(500, b"abc");
    }
    m.page_mut(b).write_u32(38, 5);
    assert_eq!(m.n_log_recs(), 5);
    m.commit().await.unwrap().unwrap();
    #[rustfmt::skip]
    let golden: Vec<u8> = vec![
        0x01, 0x01, 0x03, 0x00, 0x64, 0x7F,                   // MLOG_1BYTE
        0x02, 0x01, 0x03, 0x00, 0xC8, 0x92, 0x34,             // MLOG_2BYTES
        0x08, 0x01, 0x03, 0x01, 0x90, 0x01, 0, 0, 0, 0x02,    // MLOG_8BYTES
        0x1E, 0x01, 0x03, 0x01, 0xF4, 0x00, 0x03, b'a', b'b', b'c', // WRITE_STRING
        0x04, 0x01, 0x80, 0xC8, 0x00, 0x26, 0x05,             // MLOG_4BYTES, page 200
        0x1F,                                                 // MLOG_MULTI_REC_END
    ];
    assert_eq!(log.last(), golden);
    // Same bytes as the reference encoder.
    let n = |off, value| MlogBody::NBytes { offset: off, value };
    let recs = [
        MlogRecord::new(MlogType::MLog1Byte, SPACE, 3, n(100, 0x7F)),
        MlogRecord::new(MlogType::MLog2Bytes, SPACE, 3, n(200, 0x1234)),
        MlogRecord::new(
            MlogType::MLog8Bytes,
            SPACE,
            3,
            MlogBody::EightBytes { offset: 400, value: 1 << 32 | 2 },
        ),
        MlogRecord::new(
            MlogType::MLogWriteString,
            SPACE,
            3,
            MlogBody::WriteString { offset: 500, data: b"abc".to_vec() },
        ),
        MlogRecord::new(MlogType::MLog4Bytes, SPACE, 200, n(38, 5)),
    ];
    assert_eq!(encode_mtr_group(&recs), golden);
}

/// The page and the record group after `f` wrote to page 3.
async fn written(f: impl FnOnce(&mut MtrPage<'_>)) -> (Vec<u8>, Vec<u8>) {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s = m.get_x(pid(3)).await.unwrap();
    f(&mut m.page_mut(s));
    let page = m.page(s).as_bytes().to_vec();
    m.commit().await.unwrap().unwrap();
    (page, log.last())
}

/// `set!` on an `MtrPage` gives the page and the redo record of the
/// `write_*` call for the width of the field; on an `Unlogged` the page.
#[tokio::test]
async fn set_is_the_write_call_of_the_field_width() {
    macro_rules! check {
        ($header:ty, $($field:ident).+, $v:expr, $write:ident, $off:expr) => {
            let by_set = written(|p| set!(p, $header, $($field).+, $v)).await;
            let by_call = written(|p| p.$write($off, $v)).await;
            assert_eq!(by_set, by_call);
            assert_ne!(by_set.0[..], initial_page(3)[..]);
            let mut page = initial_page(3).to_vec();
            set!(Unlogged(&mut page), $header, $($field).+, $v);
            assert_eq!(page, by_call.0);
        };
    }
    check!(FilHeader, next, 0xDEAD_BEEFu32, write_u32, FIL_PAGE_NEXT);
    check!(IndexPage, fil.next, 0xDEAD_BEEFu32, write_u32, FIL_PAGE_NEXT);
    let n_recs = PAGE_HEADER + PAGE_N_RECS;
    check!(IndexPage, page.n_recs, 0x1234u16, write_u16, n_recs);
    let level = PAGE_HEADER + PAGE_LEVEL;
    check!(IndexPage, page.level, 0x1234u16, write_u16, level);
    let id = PAGE_HEADER + PAGE_INDEX_ID;
    check!(IndexPage, page.index_id, 0x0102_0304_0506_0708u64, write_u64, id);
    let seg = PAGE_HEADER + PAGE_BTR_SEG_TOP + FSEG_HDR_PAGE_NO;
    check!(IndexPage, page.seg_top.page_no, 77u32, write_u32, seg);
}

/// `set!` on the list nodes inside a larger structure. A file address gives
/// the two records of `flst_write_addr`.
#[tokio::test]
async fn set_writes_nested_list_nodes() {
    #[repr(C)]
    struct Outer {
        fil: FilHeader,
        base: ListBase,
        node: ListNode,
    }
    const BASE: usize = 38;
    const NODE: usize = 38 + 16;
    const ADDR: FilAddr = FilAddr::new(0xDEAD_BEEF, 0x1234);

    macro_rules! check_addr {
        ($header:ty, $($field:ident).+, $off:expr) => {
            let by_set =
                written(|p| set!(p, $header, $($field).+, ADDR)).await;
            let by_call = written(|p| {
                p.write_u32($off, 0xDEAD_BEEF);
                p.write_u16($off + 4, 0x1234);
            })
            .await;
            assert_eq!(by_set, by_call);
            assert_ne!(by_set.0[..], initial_page(3)[..]);
        };
    }
    check_addr!(Outer, base.first, BASE + 4);
    check_addr!(Outer, base.last, BASE + 10);
    check_addr!(Outer, node.prev, NODE);
    check_addr!(Outer, node.next, NODE + 6);
    let free_frag = FSP_HEADER_OFFSET + FSP_FREE_FRAG;
    check_addr!(SpacePage, fsp.free_frag.first, free_frag + FLST_FIRST);
    check_addr!(SpacePage, fsp.free_frag.last, free_frag + FLST_LAST);
    check_addr!(SegInode, full.last, FSEG_FULL + FLST_LAST);
    check_addr!(ExtentDescr, node.prev, XDES_FLST_NODE + FLST_PREV);
    check_addr!(ExtentDescr, node.next, XDES_FLST_NODE + FLST_NEXT);

    let by_set = written(|p| {
        set!(p, Outer, base.len, 7u32);
        set!(p, Outer, node.next.page_no, 8u32);
        set!(p, Outer, node.next.byte_off, 9u16);
    })
    .await;
    let by_call = written(|p| {
        p.write_u32(BASE, 7);
        p.write_u32(NODE + 6, 8);
        p.write_u16(NODE + 10, 9);
    })
    .await;
    assert_eq!(by_set, by_call);
}

/// Higher-level records go through `logged` / `log_record` unchanged and
/// the group closes the same way.
#[tokio::test]
async fn logged_records_and_log_mode_none() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s = m.get_x(pid(7)).await.unwrap();
    let undo = MlogRecord::new(
        MlogType::MLogUndoHdrCreate,
        SPACE,
        7,
        MlogBody::UndoHdr { trx_id: 0x1234 },
    );
    // The change does not match the record: exempt the page from the redo
    // self-check (raw access), then log.
    let r = {
        let mut pg = m.page_mut(s);
        pg.raw_mut()[1000] = 1;
        pg.logged(undo.clone(), |_| 42)
    };
    assert_eq!(r, 42);
    let file_op = MlogRecord::new(
        MlogType::MLogFileCreate,
        9,
        0,
        MlogBody::FileOp {
            flags: 0,
            name: b"t/x.ibd\0".to_vec(),
            new_name: None,
        },
    );
    m.log_record(file_op.clone());
    m.commit().await.unwrap().unwrap();
    assert_eq!(log.last(), encode_mtr_group(&[undo, file_op]));

    // MTR_LOG_NONE: the page is changed and noted, nothing is logged.
    let mut m = Mtr::new(&p, &log);
    assert_eq!(
        m.set_log_mode(MtrLogMode::MtrLogNone),
        MtrLogMode::MtrLogModeAll
    );
    let s = m.get_x(pid(8)).await.unwrap();
    m.page_mut(s).write_u32(300, 1);
    assert_eq!(m.n_log_recs(), 0);
    let (a, b) = m.commit().await.unwrap().unwrap();
    assert_eq!(a, b);
    assert!(log.last().is_empty());
    assert!(all_free(&p, &[7, 8]));
}

// ---------------------------------------------------------------------
// With the real redo log
// ---------------------------------------------------------------------

fn files(dir: &std::path::Path) -> Vec<Vec<u8>> {
    (0..2)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect()
}

/// The group the mtr appended is what the scanner reads back, and the page
/// reaches disk only after its log (WAL through `RedoWal`).
#[tokio::test]
async fn wal_rule_end_to_end() {
    let env = Env::new();
    let logdir = tempfile::tempdir().unwrap();
    let log = redo_log(logdir.path()).await;
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    let p = HashPool::new(BufPoolConfig::with_frames(16), deps).unwrap();

    let mut m = Mtr::start(&p, &*log).await.unwrap();
    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u32(300, 0xDEAD_BEEF);
    let (start, end) = m.commit().await.unwrap().unwrap();
    assert_eq!(start, LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn);
    assert!(log.flushed_to_disk_lsn() < end, "commit does not flush");
    assert_eq!(
        &env.disk_page(SPACE, 3).await[300..304],
        &initial_page(3)[300..304]
    );

    let rep = p.flush_list_up_to(u64::MAX, 64).await.unwrap();
    assert_eq!(rep.pages_written, 1);
    assert!(log.flushed_to_disk_lsn() >= end, "WAL rule");
    let disk = env.disk_page(SPACE, 3).await;
    assert_eq!(&disk[300..304], &0xDEAD_BEEFu32.to_be_bytes());
    assert_eq!(&disk[16..24], &end.to_be_bytes(), "FIL_PAGE_LSN");

    let f = files(logdir.path());
    let f: Vec<&[u8]> = f.iter().map(|v| v.as_slice()).collect();
    let scan = recv_scan_log(
        &f,
        &log.geometry(),
        LOG_START_LSN,
        LOG_FILE_HDR_SIZE as u64,
        start,
    )
    .unwrap();
    assert_eq!(scan.groups.len(), 1);
    assert_eq!(
        (scan.groups[0].start_lsn, scan.groups[0].end_lsn),
        (start, end)
    );
    assert_eq!(
        scan.groups[0].bytes,
        [0x84, 0x01, 0x03, 0x01, 0x2C, 0xF0, 0xDE, 0xAD, 0xBE, 0xEF]
    );
}

/// mtr writes -> commit -> flush only the log -> drop the pool (pages
/// never written) -> replay the scanned log onto the on-disk pages with
/// the recovery apply functions -> the pages equal what the mtrs built.
#[tokio::test]
async fn crash_after_log_flush_replays_to_same_pages() {
    let env = Env::new();
    let logdir = tempfile::tempdir().unwrap();
    let log = redo_log(logdir.path()).await;
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    let p = HashPool::new(BufPoolConfig::with_frames(16), deps).unwrap();

    let pages = [3u32, 4, 9];
    for round in 0..40u32 {
        let mut m = Mtr::start(&p, &*log).await.unwrap();
        for &n in &pages {
            let s = m.get_x(pid(n)).await.unwrap();
            let mut w = m.page_mut(s);
            let off = 100 + (round as usize * 37 + n as usize * 11) % 15000;
            match round % 4 {
                0 => w.write_u8(off, round as u8),
                1 => w.write_u16(off, (round * 1000 + n) as u16),
                2 => w.write_u64(off, u64::from(round) << 40 | u64::from(n)),
                _ => w.write_bytes(off, format!("r{round}p{n}").as_bytes()),
            }
        }
        m.commit().await.unwrap().unwrap();
    }
    // Expected images, then "crash": the log is durable, the pages are not.
    let mut expected = Vec::new();
    for &n in &pages {
        let g = p.try_get(pid(n), LatchMode::Shared).unwrap();
        expected.push(g.as_ref().to_vec());
    }
    log.flush_up_to(log.get_lsn()).await.unwrap();
    drop(p);
    for &n in &pages {
        assert_eq!(env.disk_page(SPACE, n).await, initial_page(n).to_vec());
    }

    let f = files(logdir.path());
    let f: Vec<&[u8]> = f.iter().map(|v| v.as_slice()).collect();
    let scan = recv_scan_log(
        &f,
        &log.geometry(),
        LOG_START_LSN,
        LOG_FILE_HDR_SIZE as u64,
        LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn,
    )
    .unwrap();
    assert_eq!(scan.groups.len(), 40);
    assert_eq!(scan.recovered_lsn, log.get_lsn());
    for (i, &n) in pages.iter().enumerate() {
        let mut recs = Vec::new();
        for g in &scan.groups {
            let mut off = 0;
            while off < g.bytes.len() {
                let (rec, len) = recv_parse_log_rec(&g.bytes[off..]).unwrap();
                if rec.ty != MlogType::MLogMultiRecEnd && rec.page_no == n {
                    let hdr = 1
                        + mach_get_compressed_size(rec.space)
                        + mach_get_compressed_size(rec.page_no);
                    recs.push(RecvRecord {
                        start_lsn: recv_calc_lsn_on_data_add(
                            g.start_lsn,
                            off as u64,
                        ),
                        end_lsn: g.end_lsn,
                        body_len: len - hdr,
                        rec,
                    });
                }
                off += len;
            }
        }
        assert_eq!(recs.len(), 40);
        let mut page = env.disk_page(SPACE, n).await;
        let r = recv_recover_page(&mut page, &recs, 0).unwrap();
        assert!(r.modified.is_some());
        // Everything but the LSN fields (the pool stamps the group end,
        // recovery its per-record LSN, the flush both) is identical.
        let strip = |b: &[u8]| {
            let mut b = b.to_vec();
            b[16..24].fill(0);
            b[UNIV_PAGE_SIZE - 8..].fill(0);
            b
        };
        assert_eq!(strip(&page), strip(&expected[i]), "page {n}");
    }
}

// ---------------------------------------------------------------------
// Drop and cancellation
// ---------------------------------------------------------------------

#[tokio::test]
async fn dropping_unmodified_mtr_releases_everything() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    m.get_x(pid(3)).await.unwrap();
    m.get_s(pid(4)).await.unwrap();
    m.page_mut(m.slot_of(pid(3)).unwrap()); // no write: not modified
    drop(m);
    assert!(all_free(&p, &[3, 4]));
    assert!(log.groups.lock().is_empty());
}

#[tokio::test]
#[cfg(debug_assertions)]
#[should_panic(expected = "mtr dropped without commit")]
async fn dropping_modified_mtr_is_a_debug_error() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u8(100, 1);
    drop(m);
}

/// A task whose mtr holds latches and is parked waiting for another one
/// is aborted: every latch it held is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_mtr_releases_everything() {
    let env = Env::new();
    let p = Arc::new(pool(&env));
    let log = Arc::new(Recorder::new(&env));
    let blocker = p
        .get(pid(5), LatchMode::Exclusive, GetMode::Always)
        .await
        .unwrap()
        .unwrap();
    let held = Arc::new(tokio::sync::Notify::new());
    let task = tokio::spawn({
        let (p, log, held) = (p.clone(), log.clone(), held.clone());
        async move {
            let mut m = Mtr::start(&*p, &*log).await.unwrap();
            m.get_x(pid(3)).await.unwrap();
            m.get_s(pid(4)).await.unwrap();
            held.notify_one();
            m.get_x(pid(5)).await.unwrap(); // parks
            unreachable!("page 5 is held");
        }
    });
    held.notified().await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(!all_free(&p, &[3]));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(all_free(&p, &[3, 4]));
    drop(blocker);
    assert!(all_free(&p, &[5]));
    assert!(log.groups.lock().is_empty());
    p.debug_check_quiescent();
}

/// A reader that has waited for a page passes the writer that waits for it now,
/// but only once, and only at this page. An exclusive latch still stops it.
#[tokio::test]
async fn a_reader_that_has_waited_passes_a_writer() {
    fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    m.get_s(pid(3)).await.unwrap();
    m.commit_now().unwrap();
    let x = LatchMode::Exclusive;
    // The reader waits for the first writer, and the second one behind it.
    let first = p.try_get(pid(3), x).unwrap();
    let stop = m.try_read(pid(3)).unwrap_err();
    assert_eq!(stop, Stop::PageLatch(pid(3), LatchMode::Shared));
    {
        let mut wait = Box::pin(m.wait_for(stop.clone()));
        assert!(poll_once(wait.as_mut()).is_pending());
        let mut second = pin!(p.get(pid(3), x, GetMode::Always));
        assert!(poll_once(second.as_mut()).is_pending());
        // So long that the second writer keeps new readers out.
        std::thread::sleep(Duration::from_millis(1));
        drop(first);
        assert!(matches!(poll_once(wait.as_mut()), Poll::Ready(Ok(()))));
        drop(wait);
        assert_eq!(p.try_read(pid(3), false).err(), Some(stop.clone()));
        m.try_read(pid(3)).unwrap();
        m.commit_now().unwrap();
        assert_eq!(m.try_read(pid(3)).err(), Some(stop.clone()));
        let Poll::Ready(got) = poll_once(second.as_mut()) else {
            panic!("the writer still waits");
        };
        let _second = got.unwrap().unwrap();
        assert_eq!(p.try_read(pid(3), true).err(), Some(stop));
    }
    // It keeps the page that it has waited for.
    drop(m);
    assert!(all_free(&p, &[3]));
    p.debug_check_quiescent();
}

/// Somebody else has a page, but not for long. An mtr that wants it waits for
/// that without sleeping, in both modes.
#[tokio::test]
async fn a_short_latch_is_waited_for_without_sleeping() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    drop(p.get(pid(3), LatchMode::Shared, GetMode::Always).await);
    for latch in [PageLatch::S, PageLatch::X] {
        let mut tries = 0;
        loop {
            let is_held = AtomicBool::new(false);
            let is_over = AtomicBool::new(false);
            let n_spins = N_SPINS.with(Arc::clone);
            let before = n_spins.load(Ordering::Acquire);
            let got = std::thread::scope(|s| {
                s.spawn(|| {
                    let x = LatchMode::Exclusive;
                    let _held = p.try_get(pid(3), x).unwrap();
                    is_held.store(true, Ordering::Release);
                    // Until the first try has failed, and a little longer.
                    while n_spins.load(Ordering::Acquire) == before
                        && !is_over.load(Ordering::Acquire)
                    {
                        std::hint::spin_loop();
                    }
                    let since = std::time::Instant::now();
                    while since.elapsed() < Duration::from_micros(2) {}
                });
                while !is_held.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                let r = Mtr::new(&p, &log).try_latch(pid(3), latch);
                is_over.store(true, Ordering::Release);
                r.is_ok()
            });
            if got {
                break;
            }
            // The holder may lose its processor.
            tries += 1;
            assert!(tries < 1000, "never without sleeping");
        }
    }
    p.debug_check_quiescent();
}

/// The latch looks free each time, but somebody else always gets it first.
#[tokio::test]
async fn a_spin_ends_although_the_latch_looks_free() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    drop(p.get(pid(3), LatchMode::Shared, GetMode::Always).await);
    let m = Mtr::new(&p, &log);
    let (id, latch) = (pid(3), LatchMode::Shared);
    let since = std::time::Instant::now();
    let f = || match since.elapsed() > Duration::from_secs(5) {
        true => Ok(()),
        false => Err(Stop::PageLatch(id, latch)),
    };
    let stop = m.spin(id, latch, false, f);
    assert!(matches!(stop, Err(Stop::PageLatch(..))), "tried for 5 s");
}

/// An mtr that has an exclusive latch, of a page or of a tree, doesn't spin for
/// another one: those who wait for it would wait longer. A shared one is no
/// reason, because a search has that of the parent when it comes to a leaf.
async fn no_spin_with_an_exclusive_latch() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    for n in 3..6 {
        drop(p.get(pid(n), LatchMode::Shared, GetMode::Always).await);
    }
    let x = LatchMode::Exclusive;
    let _held = p.try_get(pid(3), x).unwrap();
    let spins = |m: &mut Mtr<'_, _, _>| {
        [PageLatch::S, PageLatch::X].map(|latch| {
            let n_spins = || N_SPINS.with(|n| n.load(Ordering::Acquire));
            let before = n_spins();
            let stop = m.try_latch(pid(3), latch).unwrap_err();
            assert!(matches!(stop, Stop::PageLatch(id, _) if id == pid(3)));
            n_spins() - before
        })
    };
    let mut m = Mtr::new(&p, &log);
    assert_eq!(spins(&mut m), [1, 1]);
    m.try_latch(pid(4), PageLatch::S).unwrap();
    assert_eq!(spins(&mut m), [1, 1]);
    m.try_latch(pid(5), PageLatch::X).unwrap();
    assert_eq!(spins(&mut m), [0, 0]);
    m.commit_now().unwrap();
    m.try_new_page(pid(6)).unwrap();
    assert_eq!(spins(&mut m), [0, 0]);
}

#[test]
fn a_spinner_has_no_exclusive_latch() {
    finds(Plant::SpinsWithLatch, no_spin_with_an_exclusive_latch);
}

/// A page that is created in two steps is the same as one that is created in one,
/// and the latch of a page that isn't created after all changes nothing.
#[tokio::test]
async fn a_page_is_latched_before_it_is_created() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    m.try_new_page(pid(3)).unwrap();
    m.try_new_page(pid(3)).unwrap();
    m.try_new_page(pid(4)).unwrap();
    assert!(!m.has_modifications());
    assert_eq!(m.slot_of(pid(3)), None);
    assert!(p.try_read(pid(3), false).is_err());
    let s = m.create_now(pid(3)).unwrap();
    assert_eq!(m.slot_of(pid(3)), Some(s));
    m.page_mut(s).write_u8(100, 1);
    // Also without the first step, and once more.
    m.create_now(pid(5)).unwrap();
    let s = m.create_now(pid(3)).unwrap();
    assert_eq!(m.bytes(s)[100], 0);
    m.page_mut(s).write_u8(100, 2);
    m.commit_now().unwrap().unwrap();
    assert!(all_free(&p, &[3, 5]));
    assert!(p.peek(pid(5)) && !p.peek(pid(4)));
    let s = m.get_s(pid(3)).await.unwrap();
    assert_eq!(m.bytes(s)[100], 2);
    m.commit_now().unwrap();
    p.debug_check_quiescent();
}

/// Of several pages, those in the pool are latched first. The others need all
/// their frames at once.
#[tokio::test]
async fn new_pages_that_are_there_come_first() {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let mut m = Mtr::new(&p, &log);
    m.get_s(pid(3)).await.unwrap();
    m.commit_now().unwrap();
    let free = p.stats().pages_free as u32;
    let reader = p.try_get(pid(3), LatchMode::Shared).unwrap();
    let ids: Vec<_> = (10..11 + free).chain([3]).map(pid).collect();
    let busy = Stop::NewPage(pid(3));
    assert_eq!(m.try_new_pages(&ids), Err(busy));
    assert_eq!(p.stats().pages_free, free as usize, "no frame is taken yet");
    drop(reader);
    let all = Stop::Frames(free as usize + 1);
    assert_eq!(m.try_new_pages(&ids), Err(all));
    assert_eq!(p.stats().pages_free, free as usize, "it has kept frames");
    m.commit_now().unwrap();
    m.try_new_pages(&ids[1..]).unwrap();
    // One more needs a frame for each of them, too: they are free again before
    // the next try.
    let more = Stop::Frames(free as usize + 1);
    assert_eq!(m.try_new_pages(&ids[..1]), Err(more));
    m.commit_now().unwrap();
    p.debug_check_quiescent();
}

/// A freed page of an undo log is used again, while somebody still reads it.
/// Whoever wants it has page 0 already, which comes after undo pages, but the
/// page isn't one any more. Page 0 is free while they wait.
#[tokio::test]
async fn a_new_page_is_waited_for_as_a_new_one() {
    let env = Env::new();
    let p = Arc::new(pool(&env));
    let log = Arc::new(Recorder::new(&env));
    let mut m = Mtr::new(&*p, &*log);
    let types = [(5, FilPageType::UndoLog), (0, FilPageType::FspHdr)];
    for (no, page_type) in types {
        let s = m.get_x(pid(no)).await.unwrap();
        m.page_mut(s).write_u16(FIL_PAGE_TYPE, page_type as u16);
    }
    m.commit_now().unwrap().unwrap();

    m.get_s(pid(5)).await.unwrap();
    let (p2, log) = (p.clone(), log.clone());
    let n_tries = Arc::new(AtomicUsize::new(0));
    let n = n_tries.clone();
    let write = tokio::spawn(async move {
        let mut m = Mtr::new(&*p2, &*log);
        waiting(&mut m, |m| {
            n.fetch_add(1, Ordering::SeqCst);
            m.try_latch(pid(0), PageLatch::X)?;
            m.try_new_pages(&[pid(5)])
        })
        .await
        .unwrap();
        m.create_now(pid(5)).unwrap();
        m.commit_now().unwrap();
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(n_tries.load(Ordering::SeqCst), 1);
    assert!(!write.is_finished());
    assert!(p.try_get(pid(0), LatchMode::Shared).is_ok());
    m.commit_now().unwrap();
    write.await.unwrap();
    p.debug_check_quiescent();
}

/// How a change can be left in a page without log.
#[derive(Debug, Clone, Copy)]
enum Left {
    FailedRead,
    RefusedByTheLog,
    Dropped,
}

/// After that, no page can be read, changed or written. A read that fails
/// before the first change doesn't matter.
#[rstest::rstest]
#[tokio::test]
async fn an_unlogged_change_stops_the_engine(
    #[values(Left::FailedRead, Left::RefusedByTheLog, Left::Dropped)]
    left: Left,
) {
    let env = Env::new();
    let p = Arc::new(pool(&env));
    let log = Arc::new(Recorder::new(&env));
    let menv = MtrEnv::new(env.fil.clone(), None, None);
    let damaged = [0xAB; UNIV_PAGE_SIZE];
    env.fil.write_page(pid(7), &damaged).await.unwrap();
    env.fil.write_page(pid(1), &damaged).await.unwrap();
    let missing = PageId { space_id: 99, page_no: 1 };

    let mut m = Mtr::with_env(&*p, &*log, &menv);
    m.get_x(pid(7)).await.unwrap_err();
    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u8(100, 1);
    // The page of a dropped table.
    assert_eq!(m.get_s(missing).await.err(), Some(DbErr::TablespaceDeleted));
    m.commit().await.unwrap().unwrap();
    let mut other = Mtr::with_env(&*p, &*log, &menv);
    let s5 = other.get_x(pid(5)).await.unwrap();
    other.page_mut(s5).write_u8(100, 1);

    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u8(100, 2);
    match left {
        Left::FailedRead => {
            m.get_x(pid(7)).await.unwrap_err();
            m.commit().await.unwrap_err();
        }
        Left::RefusedByTheLog => {
            log.refuses.store(true, Ordering::SeqCst);
            m.commit().await.unwrap_err();
            log.refuses.store(false, Ordering::SeqCst);
        }
        Left::Dropped => {
            let drop_it = std::panic::AssertUnwindSafe(|| drop(m));
            let r = std::panic::catch_unwind(drop_it);
            assert_eq!(r.is_err(), cfg!(debug_assertions));
            m = Mtr::with_env(&*p, &*log, &menv);
        }
    }

    let n = log.groups.lock().len();
    assert_eq!(other.commit().await, Err(DbErr::IoError), "one that runs");
    assert_eq!(m.get_s(pid(3)).await.err(), Some(DbErr::IoError));
    assert_eq!(m.get_x(pid(4)).await.err(), Some(DbErr::IoError));
    assert!(m.try_get(pid(4), LatchMode::Shared).is_err());
    assert_eq!(m.create(pid(8)).await.err(), Some(DbErr::IoError));
    assert_eq!(log.groups.lock().len(), n);
    let r = env.fil.write_page(pid(9), &damaged).await;
    assert_eq!(r, Err(DbErr::IoError));
    assert!(all_free(&p, &[3, 4, 5]));
}

/// What a mini-transaction needs a frame for.
#[derive(Debug, Clone, Copy)]
enum For {
    NewPage,
    Page,
}

/// Without a free frame, a mini-transaction that has changed a page waits until
/// there is one, or until a shutdown begins. Another one gives up. To lower the
/// free bits of the page, it needs the bitmap page.
#[rstest::rstest]
#[tokio::test(start_paused = true)]
async fn half_a_change_waits_for_a_frame(
    #[values(For::NewPage, For::Page)] what: For,
    #[values(true, false)] shutdown: bool,
) {
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let menv = MtrEnv::new(env.fil.clone(), None, None);
    let mut m = Mtr::with_env(&p, &log, &menv);
    let s = m.get_x(pid(3)).await.unwrap();
    m.page_mut(s).write_u8(100, 1);
    let mut held = Vec::new();
    for n in 4..19 {
        let get = p.get(pid(n), LatchMode::Shared, GetMode::Always);
        held.push(get.await.unwrap());
    }
    let mut other = Mtr::with_env(&p, &log, &menv);
    assert_eq!(other.get_s(pid(20)).await.err(), Some(DbErr::OutOfMemory));

    let mut wait = Box::pin(async {
        match what {
            For::NewPage => m.create(pid(20)).await.map(drop),
            For::Page => m.get_x(pid(20)).await.map(drop),
        }
    });
    let hour = Duration::from_secs(3600);
    tokio::time::timeout(hour, &mut wait).await.unwrap_err();
    if shutdown {
        menv.shutdown_has_begun();
    } else {
        held.pop();
    }
    let r = tokio::time::timeout(Duration::from_secs(11), &mut wait).await;
    drop(wait);
    if shutdown {
        assert_eq!(r.unwrap(), Err(DbErr::OutOfMemory));
        // Half a change is left.
        assert_eq!(m.commit().await, Err(DbErr::IoError));
    } else {
        assert_eq!(r.unwrap(), Ok(()));
        m.commit().await.unwrap().unwrap();
    }
}

/// The redo self-check catches an unlogged write and a record that does
/// not describe the change.
#[tokio::test]
async fn redo_self_check_catches_unlogged_writes() {
    use crate::mtr::mtr0mtr::{Before, PageState, verify_redo_group};
    let id = pid(3);
    let mut frame = vec![0u8; UNIV_PAGE_SIZE];
    let mut st = PageState::default();
    let mut log = crate::mtr::mtr0mtr::MtrLog::new();
    let before = Before { frame: frame.clone().into(), zip: None };
    st.before = Some(Box::new(before));
    {
        let mut p = crate::mtr::mtr0mtr::MtrPage::new(
            &mut frame, &mut log, &mut st, id,
        );
        p.write_u32(100, 0xdead_beef);
        p.write_u64(200, 7);
        p.write_bytes(300, b"abc");
    }
    let group = log.take_group();
    verify_redo_group(&group, [(id, &st, &frame[..], None)]);
    // An unlogged byte.
    frame[5000] = 1;
    let r = std::panic::catch_unwind(|| {
        verify_redo_group(&group, [(id, &st, &frame[..], None)])
    });
    assert!(r.is_err());
}

/// The redo self-check of a compressed index page compares the
/// compressed page too: a change made to it without a record is caught.
#[test]
fn redo_self_check_covers_compressed_pages() {
    use crate::{
        fil::fil0types::{FIL_PAGE_TYPE, FilPageType},
        mtr::mtr0mtr::{Before, PageState, verify_redo_group},
        page::{
            page0cur::page_cur_insert_rec_zip,
            page0page::{PAGE_NEW_INFIMUM, page_create_zip},
            page0zip::PageZipDes,
            page0zip_tests::Kind,
        },
        rem::rem0rec::rec_get_offsets,
    };
    let id = pid(3);
    let kind = Kind::Clust;
    let index = kind.index();
    let mut frame = vec![0u8; UNIV_PAGE_SIZE];
    frame[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&(FilPageType::Index as u16).to_be_bytes());
    let mut zip = PageZipDes::new(4096);
    let before =
        Before { frame: frame.clone().into(), zip: Some(zip.clone()) };
    let st = PageState {
        modified: true,
        zip_size: 4096,
        before: Some(Box::new(before)),
        ..Default::default()
    };
    let mut recs = Vec::new();
    page_create_zip(&mut frame, &mut zip, &index, 0, &mut recs).unwrap();
    let mut cur = PAGE_NEW_INFIMUM;
    for key in [5u32, 9, 7] {
        let (buf, origin) = kind.rec(&index, key);
        let offsets =
            rec_get_offsets(&buf, origin, &index, usize::MAX).unwrap();
        page_cur_insert_rec_zip(
            &mut frame, &mut zip, &mut cur, &index, &buf, origin, &offsets,
            &mut recs,
        )
        .unwrap()
        .unwrap();
    }
    let group = encode_mtr_group(
        &recs
            .into_iter()
            .map(|(ty, body)| {
                MlogRecord::new(ty, id.space_id, id.page_no, body)
            })
            .collect::<Vec<_>>(),
    );
    verify_redo_group(&group, [(id, &st, &frame[..], Some(&zip))]);
    // An unlogged change of the compressed page.
    let mut bad = zip.clone();
    let n = bad.data.len();
    bad.data[n - 100] ^= 1;
    let r = std::panic::catch_unwind(|| {
        verify_redo_group(&group, [(id, &st, &frame[..], Some(&bad))])
    });
    assert!(r.is_err());
}

/// An mtr with an environment takes index latches: S is shared, X waits
/// for S holders, and both are released at commit.
#[tokio::test]
async fn index_latches_in_the_memo() {
    use crate::{mtr::mtr0mtr::MtrEnv, rem::rem0types::IndexDef};
    let env = Env::new();
    let p = pool(&env);
    let log = Recorder::new(&env);
    let menv = MtrEnv::new(env.fil.clone(), None, None);
    let root = pid(3);
    let index = IndexDef {
        space: root.space_id,
        page: root.page_no,
        ..IndexDef::dummy(true)
    };
    let mut a = Mtr::with_env(&p, &log, &menv);
    let mut b = Mtr::with_env(&p, &log, &menv);
    a.lock_index(&index, false).await.unwrap();
    b.lock_index(&index, false).await.unwrap();
    assert_eq!(a.index_latch(root), Some(false));
    let mut c = Mtr::with_env(&p, &log, &menv);
    let x = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        c.lock_index(&index, true),
    )
    .await;
    assert!(x.is_err(), "X must wait for the S holders");
    a.commit().await.unwrap();
    b.commit().await.unwrap();
    c.lock_index(&index, true).await.unwrap();
    assert_eq!(c.index_latch(root), Some(true));
    c.commit().await.unwrap();
    assert_eq!(c.index_latch(root), None);
}

/// The pages of a list were evicted since they were last used, and two of its
/// nodes are in one page. The list and the log are the same as otherwise.
#[tokio::test]
async fn a_node_comes_first_in_a_list_of_evicted_pages() {
    use crate::fut::fut0lst::{flst_add_first, flst_collect, flst_init};
    let added = async |evict: bool| {
        let env = Env::new();
        let p = pool(&env);
        let log = Recorder::new(&env);
        let mut m = Mtr::new(&p, &log);
        let base = FilAddr::new(1, 100);
        waiting(&mut m, |io| flst_init(io, SPACE, base)).await.unwrap();
        m.commit().await.unwrap();
        let nodes = [(2, 200), (2, 300), (1, 400), (3, 200), (2, 400)];
        let nodes = nodes.map(|(page, off)| FilAddr::new(page, off));
        for &node in &nodes {
            if evict {
                p.flush_all().await.unwrap();
                for n in 20..60 {
                    m.get_s(pid(n)).await.unwrap();
                    m.commit().await.unwrap();
                }
                assert!((1..4).all(|n| !p.peek(pid(n))));
            }
            waiting(&mut m, |io| flst_add_first(io, SPACE, base, node))
                .await
                .unwrap();
            m.commit().await.unwrap();
        }
        let list = waiting(&mut m, |io| flst_collect(io, SPACE, base)).await;
        assert!(list.unwrap().iter().eq(nodes.iter().rev()));
        let groups = log.groups.lock().clone();
        groups.into_iter().map(|g| g.2).collect::<Vec<_>>()
    };
    assert_eq!(added(true).await, added(false).await);
}

/// fsp and fut over the buffer pool: every mtr passes the redo self-check
/// at commit, and replaying all committed groups from the initial (zero)
/// file reproduces the page bodies in the pool (encode -> apply for
/// MLOG_1BYTE/2BYTES/4BYTES/8BYTES, MLOG_INIT_FILE_PAGE and
/// MLOG_IBUF_BITMAP_INIT).
#[tokio::test]
async fn fsp_and_flst_on_the_pool_replay_from_redo() {
    use std::collections::HashMap;

    use crate::{
        fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_DATA_END},
        fsp::{
            fsp0fsp::{
                FsegHeaderRef, fseg_alloc_free_page, fseg_create,
                fseg_free_page, fsp_header_init, fsp_validate,
            },
            fsp0sys::PAGE_BTR_SEG_TOP,
            fsp0types::Direction,
        },
        fut::fut0lst::{
            FilAddr, flst_add_first, flst_add_last, flst_get_len, flst_init,
            flst_insert_after, flst_remove, flst_validate,
        },
        innodb::innodb0types::PageId,
        log::log0apply::recv_apply_log_rec_body,
        mtr::mtr0mtr::{MtrEnv, redo_verified_pages},
        mtr::mtr0types::MlogType,
        page::page0page::PAGE_HEADER,
    };

    let env = Env::new();
    let p =
        HashPool::new(BufPoolConfig::with_frames(128), env.deps()).unwrap();
    let log = Recorder::new(&env);
    // Space 0 auto-extends (256 pages leave too few free extents for
    // segment reservations).
    let menv = MtrEnv::new(
        env.fil.clone(),
        Some(crate::fsp::fsp0io::SysAutoExtend::default_for(256)),
        None,
    );
    let verified = redo_verified_pages();
    let sp = 0;

    let mut m = Mtr::with_env(&p, &log, &menv);
    waiting(&mut m, |io| fsp_header_init(io, sp, 256, 0)).await.unwrap();
    m.commit().await.unwrap();

    let off = PAGE_HEADER + PAGE_BTR_SEG_TOP;
    let seg_page = waiting(&mut m, |io| fseg_create(io, sp, 0, off))
        .await
        .unwrap()
        .unwrap();
    m.commit().await.unwrap();
    let hdr = FsegHeaderRef { page_no: seg_page, off };
    let mut pages = Vec::new();
    let mut hint = seg_page + 1;
    for i in 0..80 {
        let pg = waiting(&mut m, |io| {
            fseg_alloc_free_page(io, sp, hdr, hint, Direction::FspUp)
        })
        .await
        .unwrap();
        pages.push(pg);
        hint = pg + 1;
        if i % 7 == 0 {
            m.commit().await.unwrap();
        }
    }
    m.commit().await.unwrap();

    // A list on the allocated pages.
    let base = FilAddr::new(pages[0], 100);
    waiting(&mut m, |io| flst_init(io, sp, base)).await.unwrap();
    let nodes: Vec<FilAddr> =
        pages[1..9].iter().map(|&pg| FilAddr::new(pg, 200)).collect();
    for n in &nodes[..4] {
        waiting(&mut m, |io| flst_add_last(io, sp, base, *n)).await.unwrap();
    }
    m.commit().await.unwrap();
    waiting(&mut m, |io| flst_add_first(io, sp, base, nodes[4]))
        .await
        .unwrap();
    m.commit().await.unwrap();
    // Its records are those of 1.0.6, in the same order: both addresses of the
    // new node, the first one of the list, the one in the node after it, and
    // the length.
    let number = |ty, page: FilAddr, off, value| {
        let body = MlogBody::NBytes { offset: off, value };
        MlogRecord::new(ty, sp, page.page_no, body)
    };
    let addr = |at: FilAddr, off, to: FilAddr| {
        [
            number(MlogType::MLog4Bytes, at, off, to.page_no),
            number(MlogType::MLog2Bytes, at, off + 4, to.byte_off.into()),
        ]
    };
    let (new, next) = (nodes[4], nodes[0]);
    let mut want = Vec::new();
    want.extend(addr(new, 200, FilAddr::NULL));
    want.extend(addr(new, 206, next));
    want.extend(addr(base, 104, new));
    want.extend(addr(next, 200, new));
    want.push(number(MlogType::MLog4Bytes, base, 100, 5));
    assert_eq!(
        log.groups.lock().last().unwrap().2,
        crate::log::log0recv::encode_mtr_group(&want)
    );
    waiting(&mut m, |io| flst_insert_after(io, sp, base, nodes[0], nodes[5]))
        .await
        .unwrap();
    m.commit().await.unwrap();
    waiting(&mut m, |io| flst_remove(io, sp, base, nodes[2])).await.unwrap();
    waiting(&mut m, |io| flst_add_last(io, sp, base, nodes[6])).await.unwrap();
    m.commit().await.unwrap();
    assert_eq!(
        waiting(&mut m, |io| flst_get_len(io, sp, base)).await.unwrap(),
        6
    );
    waiting(&mut m, |io| flst_validate(io, sp, base)).await.unwrap();
    m.commit().await.unwrap();

    // Free some pages (nothing is allocated afterwards, so no page is
    // re-created with stale contents the pool zeroes and redo does not).
    for &pg in pages[40..].iter() {
        waiting(&mut m, |io| fseg_free_page(io, sp, hdr, pg)).await.unwrap();
    }
    m.commit().await.unwrap();
    waiting(&mut m, |io| fsp_validate(io, sp)).await.unwrap();
    m.commit().await.unwrap();
    assert!(
        redo_verified_pages() > verified,
        "the redo self-check did not run"
    );

    // Replay every committed group on zero pages.
    let mut imgs: HashMap<PageId, Vec<u8>> = HashMap::new();
    let mut types = std::collections::BTreeSet::new();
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
            recv_apply_log_rec_body(&r, img).unwrap();
        }
    }
    for t in [
        "MLog1Byte",
        "MLog2Bytes",
        "MLog4Bytes",
        "MLog8Bytes",
        "MLogInitFilePage",
        "MLogIbufBitmapInit",
    ] {
        assert!(types.contains(t), "{t} not emitted: {types:?}");
    }
    assert!(imgs.len() > 80);
    for (id, img) in &imgs {
        let s = m.get_s(*id).await.unwrap();
        let frame = m.bytes(s);
        assert_eq!(
            &img[FIL_PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END],
            &frame[FIL_PAGE_DATA..UNIV_PAGE_SIZE - FIL_PAGE_DATA_END],
            "page {id} differs from its redo"
        );
    }
    m.commit().await.unwrap();
}
