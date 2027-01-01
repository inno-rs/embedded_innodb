//! Read-ahead for scans (`read_ahead=tree`): the rows are the same as without
//! it, it reads the right pages, and it stays out of the way of the others.

use std::{
    collections::HashMap, future::poll_fn, path::Path, sync::Arc, task::Poll,
    time::Duration,
};

use rstest::rstest;
use tokio::time::timeout;

use super::{api0eng::srv_startup, api0lsn_tests::config_in, *};
use crate::{
    btr::{
        btr0btr::{
            btr_node_ptr_get_child_page_no, btr_page_get_next,
            btr_validate_index,
        },
        btr0rea::btr_leaves_from,
    },
    buf::pool::{BufPool, BufferPool, PoolImpl, ReadAhead, ScanMode},
    fil::fil0types::FILL_NULL,
    fut::fut0fut::{FilePages, PageLatch, waiting},
    innodb::innodb0types::{PageId, PageNo},
    log::log0room::LOG_ROOM_PER_TASK,
    mtr::{mtr0mtr::MtrLogSink, mtr0stop::Stop},
    page::page0key::{page_rec_get_offsets, page_rec_prefix_to_dtuple},
    page::page0page::{
        page_get_infimum_rec, page_get_level, page_get_n_recs,
        page_rec_get_next, page_rec_is_user_rec,
    },
    row::row0types::RowTable,
    srv::{KeyFormat, PageFormat, Srv},
    tests::{
        test0event::{
            Recorder, RowsAheadBegins, RowsReadAhead, ScanAheadBegins,
            ScanReadsAhead, SearchStops,
        },
        test0fsync::FsyncCounter,
        test0pool::pool_from_env,
        test0rules::{Plant, plant},
    },
};

const PAGE: u64 = 16 << 10;
const LIMIT: Duration = Duration::from_secs(120);
/// The rows of the table. It has about 400 leaves, on three levels.
const ROWS: u32 = 2000;

pub(super) struct Setup {
    pub(super) way: ReadAhead,
    pub(super) pool: PoolImpl,
    pub(super) format: PageFormat,
    pub(super) keys: KeyFormat,
    pub(super) frames: u64,
    pub(super) scan_pages: ScanMode,
}

impl Setup {
    /// A pool that is smaller than the table.
    pub(super) fn new(way: ReadAhead) -> Self {
        let (pool, format) = (pool_from_env(), PageFormat::from_env());
        Setup {
            way,
            pool,
            format,
            keys: KeyFormat::Normalized,
            frames: 320,
            scan_pages: ScanMode::default(),
        }
    }

    pub(super) async fn start(&self, dir: &Path) -> (Engine, FsyncCounter) {
        let io = FsyncCounter::default();
        let mut c = config_in(dir);
        c.set_int("buffer_pool_size", self.frames * PAGE).unwrap();
        let mut s = srv_startup(&c, 1).unwrap();
        s.cfg.read_ahead = self.way;
        s.cfg.scan_pages = self.scan_pages;
        s.cfg.pool_impl = self.pool;
        s.cfg.page_format = self.format;
        s.cfg.key_format = self.keys;
        let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
        c.mark_started();
        let config = parking_lot::Mutex::new(c).into();
        let inner = super::api0eng::EngineInner { config, srv: Some(srv) };
        (Engine { inner: Arc::new(inner) }, io)
    }
}

/// The key of row `i`, longer than 600 bytes. Many neighbours differ only at
/// the end, so that a node pointer is long in the prefix format, too.
pub(super) fn key(i: u32) -> Vec<u8> {
    let group = i / 40;
    let mut k = group.to_be_bytes().to_vec();
    let mut x = group.wrapping_mul(2_654_435_761) | 1;
    for _ in 0..150 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        k.extend(x.to_be_bytes());
    }
    k.extend(i.to_be_bytes());
    k
}

/// The value of row `i`. The order of the values has nothing to do with that of
/// the keys, and each first byte belongs to about 50 rows.
pub(super) fn value(i: u32) -> Vec<u8> {
    let x = i.wrapping_mul(2_654_435_761).to_be_bytes();
    let mut v = vec![i as u8; 1500];
    v[0] = x[0] % 40;
    v[1..5].copy_from_slice(&x);
    v
}

pub(super) async fn create(e: &Engine, table: &str) {
    let _ = e.database_create("db").await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(table, TblFmt::Compact, 0).unwrap();
    s.add_col("k", ColType::Varbinary, ColAttr::NOT_NULL, 0, 700).unwrap();
    s.add_col("v", ColType::Varbinary, ColAttr::NOT_NULL, 0, 2000).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("k", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

pub(super) async fn insert(
    e: &Engine,
    table: &str,
    rows: impl Iterator<Item = u32>,
) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    for i in rows {
        let mut row = c.clust_read_tuple_create();
        row.col_set_value(0, Some(&key(i))).unwrap();
        row.col_set_value(1, Some(&value(i))).unwrap();
        c.insert_row(&row).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

pub(super) async fn delete(
    e: &Engine,
    table: &str,
    rows: impl Iterator<Item = u32>,
) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    for i in rows {
        find(&mut c, i, SrchMode::Ge).await.unwrap();
        c.delete_row().await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// The even numbers of `0..2 * n` in an order that scatters the leaves.
fn scattered(n: u32) -> impl Iterator<Item = u32> {
    (0..n).map(move |i| i * 1237 % n * 2)
}

/// An engine with the table `db/t` that has the rows `scattered(ROWS)`, and
/// nothing of it in the pool.
async fn with_table(s: &Setup, dir: &Path) -> (Engine, FsyncCounter) {
    let (e, _) = s.start(dir).await;
    create(&e, "db/t").await;
    insert(&e, "db/t", scattered(ROWS)).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let (e, io) = s.start(dir).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    drop(e.open_table("db/t", Some(&trx)).await.unwrap());
    trx.commit().await.unwrap();
    io.page_reads();
    (e, io)
}

pub(super) async fn find(
    c: &mut Cursor<'_>,
    i: u32,
    mode: SrchMode,
) -> Result<i32> {
    let mut k = c.clust_search_tuple_create();
    k.col_set_value(0, Some(&key(i))).unwrap();
    c.moveto(&k, mode).await.into_result()
}

/// The number of the row that the cursor is on.
pub(super) async fn number(c: &mut Cursor<'_>) -> u32 {
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    let k = row.col_get_value(0).unwrap().unwrap().to_vec();
    let i = u32::from_be_bytes(k[k.len() - 4..].try_into().unwrap());
    assert_eq!(k, key(i));
    assert_eq!(row.col_get_value(1).unwrap().unwrap(), value(i));
    i
}

async fn step(c: &mut Cursor<'_>, up: bool) -> bool {
    let r = if up { c.next().await } else { c.prev().await };
    match r {
        Ok(()) => true,
        Err(e) => {
            assert_eq!(e, DbErr::EndOfIndex);
            false
        }
    }
}

/// [`step`], but the scan drops each move that has to wait, and tries it again
/// once the page is there.
async fn step_in_tries(e: &Engine, c: &mut Cursor<'_>, up: bool) -> bool {
    loop {
        let polled = {
            let mut step = std::pin::pin!(step(c, up));
            poll_fn(|cx| Poll::Ready(step.as_mut().poll(cx))).await
        };
        if let Poll::Ready(moved) = polled {
            return moved;
        }
        // Or Tokio lets nothing in this task go on, because it has run so long.
        tokio::task::yield_now().await;
        idle(e).await;
    }
}

/// The rows of `table` that a scan finds.
async fn scan(e: &Engine, trx: &Trx, table: &str, up: bool) -> Vec<u32> {
    let mut c = e.open_table(table, Some(trx)).await.unwrap();
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut rows = vec![number(&mut c).await];
    while step(&mut c, up).await {
        rows.push(number(&mut c).await);
    }
    rows
}

/// [`scan`] of `db/t` in a transaction of its own.
async fn scan_all(e: &Engine, up: bool) -> Vec<u32> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let rows = scan(e, &trx, "db/t", up).await;
    trx.commit().await.unwrap();
    rows
}

/// [`scan_all`] that never comes to a leaf before its read-ahead. A move that is
/// tried again must not count twice.
async fn slow_scan(e: &Engine, up: bool) -> Vec<u32> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut rows = vec![number(&mut c).await];
    while step_in_tries(e, &mut c, up).await {
        rows.push(number(&mut c).await);
        idle(e).await;
    }
    drop(c);
    trx.commit().await.unwrap();
    rows
}

/// The rows of `db/t` in the order of a scan.
fn all(up: bool) -> Vec<u32> {
    let rows = (0..ROWS).map(|i| 2 * i);
    if up { rows.collect() } else { rows.rev().collect() }
}

pub(super) async fn table(e: &Engine, name: &str) -> Arc<RowTable> {
    let id = e.table_get_id(name).await.unwrap().0;
    e.srv().unwrap().row_table(id).unwrap()
}

/// The leaves of `db/t` in order.
pub(super) async fn leaves(e: &Engine) -> Vec<PageNo> {
    let t = table(e, "db/t").await;
    let def = &t.clust().def;
    let id = |page_no| PageId { space_id: def.space, page_no };
    let mut io = e.srv().unwrap().io.mtr().await.unwrap();
    let mut page_no = def.page;
    loop {
        io.latch_page(id(page_no), PageLatch::S).await.unwrap();
        let p = io.page(def.space, page_no).await.unwrap();
        if page_get_level(p) == 0 {
            break;
        }
        let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        let offsets = page_rec_get_offsets(p, rec, def, usize::MAX).unwrap();
        page_no = btr_node_ptr_get_child_page_no(p, rec, &offsets).unwrap();
    }
    let mut all = Vec::new();
    while page_no != FILL_NULL {
        all.push(page_no);
        io.commit().await.unwrap();
        io.latch_page(id(page_no), PageLatch::S).await.unwrap();
        page_no =
            btr_page_get_next(io.page(def.space, page_no).await.unwrap());
    }
    io.commit().await.unwrap();
    all
}

/// Waits for the tasks of the scans and for their reads.
async fn idle(e: &Engine) {
    let srv = e.srv().unwrap();
    while srv.trx_sys.has_unfinished() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    srv.stack.pool.wait_io_idle().await;
}

/// Evicts all of `db/t`.
pub(super) async fn evict(e: &Engine, leaves: &[PageNo]) {
    idle(e).await;
    let pool = &e.srv().unwrap().stack.pool;
    let space_id = table(e, "db/t").await.clust().def.space;
    let id = |&page_no: &PageNo| PageId { space_id, page_no };
    // A few pages of the system may be in use.
    let n = pool.stats().pages_total;
    for n in n - 16..=n {
        pool.ensure_free(n).await.unwrap();
        if !leaves.iter().any(|p| pool.peek(id(p))) {
            return;
        }
    }
    panic!("the table can't be evicted");
}

/// What the tasks of the scans have done.
fn requests(events: &Recorder) -> Vec<ScanReadsAhead> {
    events.trace().all().cloned().collect()
}

/// Each way gives the same rows, in both directions. With `tree`, almost all
/// leaves are read ahead, hardly any twice or for nothing.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_way_gives_the_same_rows(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(PageFormat::Plain, PageFormat::Prefix)] format: PageFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let ways = [ReadAhead::Tree, ReadAhead::Off, ReadAhead::Linear];
    for (i, way) in ways.into_iter().enumerate() {
        let s = Setup { pool, format, ..Setup::new(way) };
        let (e, io) = match i {
            0 => with_table(&s, dir.path()).await,
            _ => s.start(dir.path()).await,
        };
        let of_table = leaves_after_open(&e).await;
        let n = of_table.len();
        assert!(n > 320, "{n} leaves fit into the pool");
        for up in [true, false] {
            evict(&e, &of_table).await;
            io.page_reads();
            let before = e.srv().unwrap().stack.pool.stats();
            assert_eq!(scan_all(&e, up).await, all(up), "{way:?}");
            idle(&e).await;
            let after = e.srv().unwrap().stack.pool.stats();
            let ahead = after.read_ahead_pages - before.read_ahead_pages;
            let mut reads = HashMap::new();
            for p in io.page_reads() {
                *reads.entry(p).or_insert(0) += 1;
            }
            // A leaf can be evicted between two steps of the scan, but that
            // is rare. The clock looks at a fifth of this pool at once, and can
            // meet a page that was read ahead before the scan does.
            let twice = of_table.iter().filter(|p| reads[p] > 1).count();
            let is_clock = pool == PoolImpl::VmCache;
            let few = if is_clock && way == ReadAhead::Tree { 8 } else { 20 };
            assert!(twice < n / few, "{way:?}: {twice} of {n} read twice");
            match way {
                ReadAhead::Tree => {
                    assert!(ahead as usize > n * 9 / 10, "{ahead} of {n}");
                    let lost = after.read_ahead_evicted as usize;
                    let few = if is_clock { n / 8 } else { 0 };
                    assert!(lost <= few, "{lost} of {n} for nothing");
                }
                ReadAhead::Off => assert_eq!(ahead, 0),
                ReadAhead::Linear => {}
            }
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// [`leaves`], once the table is open.
async fn leaves_after_open(e: &Engine) -> Vec<PageNo> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    drop(e.open_table("db/t", Some(&trx)).await.unwrap());
    trx.commit().await.unwrap();
    leaves(e).await
}

/// `btr_leaves_from` finds the neighbours of each leaf, across the pages of
/// level 1, and nothing in an index with another id.
#[rstest]
#[tokio::test]
async fn the_leaves_from_a_key(
    #[values(PageFormat::Plain, PageFormat::Prefix)] format: PageFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { format, frames: 1024, ..Setup::new(ReadAhead::Off) };
    let (e, _) = with_table(&s, dir.path()).await;
    let of_table = leaves(&e).await;
    let t = table(&e, "db/t").await;
    let def = &t.clust().def;
    let srv = e.srv().unwrap();
    for (i, &page_no) in of_table.iter().enumerate() {
        let mut io = srv.io.read().await.unwrap();
        let page = PageId { space_id: def.space, page_no };
        io.latch_page(page, PageLatch::S).await.unwrap();
        let p = io.page(def.space, page_no).await.unwrap();
        let first = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        assert!(page_rec_is_user_rec(first));
        let n = def.n_unique_in_tree();
        let key = page_rec_prefix_to_dtuple(p, first, def, n).unwrap();
        io.commit().await.unwrap();
        for (up, n) in [(true, 60), (false, 60), (true, 1), (false, 1)] {
            let got =
                waiting(&mut io, |io| btr_leaves_from(io, def, &key, up, n))
                    .await;
            io.commit().await.unwrap();
            let want: Vec<_> = if up {
                of_table[i + 1..].iter().take(n).copied().collect()
            } else {
                of_table[..i].iter().rev().take(n).copied().collect()
            };
            assert_eq!(got.unwrap(), want, "leaf {i}, up: {up}");
        }
        let mut other = def.clone();
        other.id += 1;
        let r =
            waiting(&mut io, |io| btr_leaves_from(io, &other, &key, true, 9))
                .await;
        assert_eq!(r, Err(crate::innodb::innodb0types::DbErr::Corruption));
        io.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Reads of single rows and short scans ask for nothing. A scan does, from
/// the third leaf on, but not after it has turned.
#[tokio::test]
async fn only_scans_read_ahead() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for i in (0..ROWS).step_by(37) {
        find(&mut c, 2 * i, SrchMode::Ge).await.unwrap();
        for _ in 0..5 {
            step(&mut c, i % 2 == 0).await;
        }
    }
    // To and fro.
    find(&mut c, ROWS, SrchMode::Ge).await.unwrap();
    for i in 0..10 {
        for _ in 0..6 {
            step(&mut c, i % 2 == 0).await;
        }
    }
    idle(&e).await;
    assert_eq!(e.srv().unwrap().stack.pool.stats().read_ahead_pages, 0);
    assert!(requests(&events).is_empty());

    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    c.first().await.unwrap();
    for _ in 0..100 {
        step(&mut c, true).await;
    }
    idle(&e).await;
    let all = requests(&events);
    assert_eq!((all[0].from, all[0].window), (2, 8));
    // Leaf 3 is the one that the scan missed.
    assert_eq!(all[0].pages, of_table[4..=11]);
    drop(c);
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The window doubles up to a 16th of the pool. Each request begins where the
/// last one ended.
#[tokio::test]
async fn the_window_grows() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    assert_eq!(slow_scan(&e, true).await, all(true));
    let all = requests(&events);
    let windows: Vec<_> = all.iter().map(|r| r.window).take(4).collect();
    assert_eq!(windows, [8, 16, 20, 20]);
    let pages: Vec<_> = all.iter().flat_map(|r| r.pages.clone()).collect();
    assert_eq!(pages, of_table[4..]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A table that is in the pool costs no task. If a part of it is, one task
/// finds that out, and the next one waits until the scan misses a leaf.
#[tokio::test]
async fn a_cached_table_costs_nothing() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames: 2048, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_table(&s, dir.path()).await;
    let of_table = leaves(&e).await;
    let n = of_table.len();
    // In the pool since `leaves`.
    for up in [true, false] {
        assert_eq!(scan_all(&e, up).await, all(up));
    }
    assert!(requests(&events).is_empty());

    evict(&e, &of_table).await;
    let space_id = table(&e, "db/t").await.clust().def.space;
    let pool = &e.srv().unwrap().stack.pool;
    let ids: Vec<_> = of_table[40..n - 20]
        .iter()
        .map(|&page_no| PageId { space_id, page_no })
        .collect();
    for ids in ids.chunks(16) {
        pool.prefetch(ids);
        pool.wait_io_idle().await;
    }
    assert!(ids.iter().all(|&id| pool.peek(id)));
    assert_eq!(slow_scan(&e, true).await, all(true));
    let all = requests(&events);
    let useless = all.iter().filter(|r| r.started == 0).count();
    assert!(useless <= 2, "{useless} requests found nothing to read");
    let last = all.iter().rfind(|r| r.started > 0).unwrap();
    assert!(last.from as usize >= n - 22, "{last:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// How often the moves of cursors have only let others run.
fn turns(events: &Recorder) -> usize {
    let trace = events.trace();
    trace.all::<SearchStops>().filter(|e| e.stop == Stop::Turn).count()
}

/// The pages that the moves of cursors have waited for, each once, and whether
/// somebody else had begun to read them.
fn waited_for(events: &Recorder) -> Vec<(PageNo, bool)> {
    let trace = events.trace();
    let stops = trace.all::<SearchStops>().filter_map(|e| match e.stop {
        Stop::Turn => None,
        Stop::Page(id) => Some((id.page_no, false)),
        Stop::PageInIo(id) => Some((id.page_no, true)),
        ref stop => panic!("a scan alone stops for {stop:?}"),
    });
    let mut pages: Vec<(PageNo, bool)> = Vec::new();
    for (page_no, in_io) in stops {
        if pages.last().is_none_or(|last| last.0 != page_no) {
            pages.push((page_no, in_io));
        }
    }
    pages
}

/// Evicts the table, but not the pages above its leaves.
async fn evict_leaves(e: &Engine, of_table: &[PageNo]) {
    let t = table(e, "db/t").await;
    let def = &t.clust().def;
    let mut io = e.srv().unwrap().io.read().await.unwrap();
    let page = PageId { space_id: def.space, page_no: of_table[0] };
    io.latch_page(page, PageLatch::S).await.unwrap();
    let p = io.page(def.space, page.page_no).await.unwrap();
    let first = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
    let n = def.n_unique_in_tree();
    let key = page_rec_prefix_to_dtuple(p, first, def, n).unwrap();
    io.commit().await.unwrap();
    evict(e, of_table).await;
    for up in [true, false] {
        waiting(&mut io, |io| btr_leaves_from(io, def, &key, up, usize::MAX))
            .await
            .unwrap();
        io.commit().await.unwrap();
    }
}

/// A scan at full speed whose leaves are on the disk: how many pages it has
/// waited for that nobody had begun to read. The pages above the leaves are in
/// the pool. Otherwise the read-ahead has to read them, one after the other, and
/// a scan can be faster than that.
///
/// The disk is as fast as it has to be, however busy the machine is: when the
/// scan has let its tasks run, the test waits until they have read everything.
async fn reads_of_its_own(
    e: &Engine,
    io: &FsyncCounter,
    of_table: &[PageNo],
    up: bool,
) -> usize {
    evict_leaves(e, of_table).await;
    io.page_reads();
    let events = Recorder::default();
    let listening = events.listen();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut rows = vec![number(&mut c).await];
    let mut n_turns = 0;
    while step(&mut c, up).await {
        rows.push(number(&mut c).await);
        let now = turns(&events);
        if now > n_turns {
            n_turns = now;
            idle(e).await;
        }
    }
    assert_eq!(rows, all(up));
    drop(c);
    trx.commit().await.unwrap();
    drop(listening);
    let mut reads = io.page_reads();
    reads.retain(|page_no| of_table.contains(page_no));
    reads.sort();
    assert_eq!(reads, of_table, "each leaf is read once");
    let waited = waited_for(&events);
    let (turns, n_tasks) = (turns(&events), requests(&events).len());
    assert!(turns <= 2 * n_tasks, "{turns} turns for {n_tasks} tasks");
    waited.iter().filter(|w| !w.1).count()
}

/// A scan runs without waiting. Not once if the table is in the pool, whatever
/// page borders it passes, and otherwise only for its first pages, until the
/// read-ahead is in front of it. If the disk is slower than the scan, it waits
/// for the read that has begun. Besides, it lets each task run once that it
/// starts for its read-ahead.
#[rstest]
#[tokio::test]
async fn scans_hardly_stop(#[values(true, false)] up: bool) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames: 2048, ..Setup::new(ReadAhead::Tree) };
    let (e, io) = with_table(&s, dir.path()).await;
    let mut of_table = leaves(&e).await;
    // Also the pages above the leaves.
    scan_all(&e, up).await;
    let events = Recorder::default();
    let listening = events.listen();
    assert_eq!(scan_all(&e, up).await, all(up));
    assert_eq!(waited_for(&events), [], "the table is in the pool");
    assert_eq!(turns(&events), 0);
    drop(listening);

    evict(&e, &of_table).await;
    let events = Recorder::default();
    let listening = events.listen();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut rows = vec![number(&mut c).await];
    while step(&mut c, up).await {
        rows.push(number(&mut c).await);
        idle(&e).await;
    }
    assert_eq!(rows, all(up));
    drop(c);
    trx.commit().await.unwrap();
    drop(listening);
    if !up {
        of_table.reverse();
    }
    let waited = waited_for(&events);
    let late = waited.iter().find(|w| of_table[4..].contains(&w.0));
    assert_eq!(late, None, "all of {waited:?}");

    of_table.sort();
    let own = reads_of_its_own(&e, &io, &of_table, up).await;
    assert!(own <= 6, "it begins {own} reads itself");
    // On this one thread, the tasks of the read-ahead wait for the scan.
    plant(Some(Plant::ScanGoesOnAtOnce));
    let more = reads_of_its_own(&e, &io, &of_table, up).await;
    plant(None);
    assert!(more > own, "the scan needn't let its tasks run: {more}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// No kind of scan waits at the page borders. Not once if the pages are in the
/// pool, and else only until its read-ahead is in front of it. With whole rows,
/// that is after some misses.
#[rstest]
#[tokio::test]
async fn no_kind_of_scan_stops_at_page_borders(
    #[values("rows", "entries", "whole rows")] what: &str,
    #[values(true, false)] up: bool,
) {
    let scan = async |e: &Engine, ahead: bool| {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        if what != "rows" {
            c = c.open_index_using_name("short").await.unwrap();
        }
        if what == "whole rows" {
            c.set_cluster_access();
        }
        if up { c.first().await } else { c.last().await }.unwrap();
        let mut n = 1;
        while step(&mut c, up).await {
            n += 1;
            if ahead {
                idle(e).await;
            }
        }
        assert_eq!(n, ROWS);
        drop(c);
        trx.commit().await.unwrap();
    };
    for frames in [2048, 320] {
        let dir = tempfile::tempdir().unwrap();
        let s = Setup { frames, ..Setup::new(ReadAhead::Tree) };
        let (e, _) = with_index(&s, dir.path()).await;
        let is_in_pool = frames == 2048;
        if is_in_pool {
            scan(&e, false).await;
        } else {
            let of_table = leaves(&e).await;
            evict(&e, &of_table).await;
        }
        let events = Recorder::default();
        let listening = events.listen();
        scan(&e, !is_in_pool).await;
        drop(listening);
        let waited = waited_for(&events);
        if is_in_pool {
            assert_eq!((waited, turns(&events)), (vec![], 0));
        } else {
            let most = match what {
                "whole rows" => 80,
                // When the pool is full for the first time, the clock gives all
                // used pages one more turn. It takes the leaves that are read
                // ahead and not used yet, up to one window of them.
                "rows" if s.pool == PoolImpl::VmCache => {
                    10 + frames as usize / 16
                }
                _ => 10,
            };
            let n = waited.len();
            assert!(n <= most, "it waits for {n} pages: {waited:?}");
            // `try_next` and then the ordinary way both see that a task begins.
            assert!(turns(&events) <= 2 * requests(&events).len());
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// If the log has only room for the read-ahead of a few leaves at a time, the
/// scan reads the ones behind them ahead later. It doesn't leave them out.
#[tokio::test]
async fn a_scan_with_little_room_in_the_log() {
    let events = Recorder::default();
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames: 2048, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_table(&s, dir.path()).await;
    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    let srv = e.srv().unwrap();
    let room = || srv.stack.log.try_log_room(LOG_ROOM_PER_TASK);
    let mut taken: Vec<_> = std::iter::from_fn(room).collect();
    assert!(taken.len() > 24);
    taken.truncate(taken.len() - 24);
    let listening = events.listen();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    while step(&mut c, true).await {
        idle(&e).await;
    }
    drop(c);
    trx.commit().await.unwrap();
    drop((listening, taken));
    // One after each 24, and the first ones.
    let (waited, n) = (waited_for(&events), of_table.len());
    assert!(waited.len() < n / 24 + 10, "{waited:?} of {n}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Many scans at once in a small pool all come to their end, and reads of
/// single rows get their frames.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_scans_in_a_small_pool(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(ScanMode::Off, ScanMode::Counted)] scan_pages: ScanMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { pool, scan_pages, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_table(&s, dir.path()).await;
    let mut tasks = Vec::new();
    for i in 0..32 {
        let e = e.clone();
        tasks.push(tokio::spawn(async move {
            assert_eq!(scan_all(&e, i % 2 == 0).await, all(i % 2 == 0));
        }));
    }
    let mut longest = Duration::ZERO;
    let mut i = 0;
    while !tasks.iter().all(|t| t.is_finished()) {
        i = (i + 997) % ROWS;
        let begin = std::time::Instant::now();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        find(&mut c, 2 * i, SrchMode::Ge).await.unwrap();
        assert_eq!(number(&mut c).await, 2 * i);
        drop(c);
        trx.commit().await.unwrap();
        longest = longest.max(begin.elapsed());
    }
    for t in tasks {
        timeout(LIMIT, t).await.unwrap().unwrap();
    }
    // After 10 seconds, a read without a frame fails.
    assert!(longest < Duration::from_secs(5), "{longest:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Others have read a quarter of the pool ahead, and it has no free frame. The
/// tasks of a scan stop early then. The next one comes when the scan has passed
/// what was read, but not more often than every fourth leaf.
#[tokio::test]
async fn a_full_pool_stops_a_task() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let of_table = leaves(&e).await;
    let space_id = table(&e, "db/t").await.clust().def.space;
    let id = |&page_no: &PageNo| PageId { space_id, page_no };
    evict(&e, &of_table).await;
    let pool = &e.srv().unwrap().stack.pool;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut fill = true;
    let mut rows = 1;
    while step(&mut c, true).await {
        rows += 1;
        idle(&e).await;
        if requests(&events).len() == 1 && std::mem::take(&mut fill) {
            for ids in of_table[300..380].chunks(8) {
                pool.read_ahead(ids.iter().map(id).collect(), None).await;
                pool.wait_io_idle().await;
            }
            // Take the last free frames.
            for page in of_table[100..300].iter().map(id) {
                if pool.stats().pages_free > 0 {
                    pool.prefetch(&[page]);
                    pool.wait_io_idle().await;
                }
            }
        }
    }
    assert_eq!(rows, ROWS);
    drop(c);
    trx.commit().await.unwrap();
    let all = requests(&events);
    let mut n_early = 0;
    for r in all.windows(2) {
        let [r, next] = r else { unreachable!() };
        assert!(next.from >= r.from + 4, "{r:?}, {next:?}");
        if r.until == r.pages.len() {
            continue;
        }
        n_early += 1;
        let first = of_table.iter().position(|p| *p == r.pages[0]).unwrap();
        let last_read = (first + r.until - 1) as u32;
        let half = r.from + r.window / 2;
        let want = half.min(last_read.max(r.from + 4));
        assert_eq!(next.from, want, "{r:?}, {next:?}");
    }
    assert!(n_early > 0, "{all:?}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The reads of `f` from the disk.
async fn reads_of(e: &Engine, f: impl Future<Output = ()>) -> u64 {
    idle(e).await;
    let reads = || e.srv().unwrap().stack.pool.stats().reads;
    let before = reads();
    f.await;
    idle(e).await;
    reads() - before
}

/// An engine with `db/t` and `db/large`, which has at least `n_leaves` leaves.
/// The pool is full of pages of `db/large`.
async fn full_pool(s: &Setup, dir: &Path, n_leaves: u32) -> Engine {
    let (e, _) = with_table(s, dir).await;
    create(&e, "db/large").await;
    insert(&e, "db/large", scattered(5 * n_leaves)).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    scan(&e, &trx, "db/large", true).await;
    trx.commit().await.unwrap();
    e
}

/// The reads of 400 searches in a table of 100 leaves, while `n_scans` scans at
/// different places go through a table of three times the pool. Between two searches in the same leaf, the scans need more pages than
/// the pool has.
async fn misses_beside_scans(
    pool: PoolImpl,
    n_scans: u32,
    scan_pages: ScanMode,
) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (frames, leaves) = if n_scans == 1 { (320, 5) } else { (1024, 12) };
    let s = Setup { pool, frames, scan_pages, ..Setup::new(ReadAhead::Tree) };
    let n_leaves = 3 * frames as u32;
    let e = full_pool(&s, dir.path(), n_leaves).await;
    create(&e, "db/hot").await;
    insert(&e, "db/hot", scattered(500)).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut hot = e.open_table("db/hot", Some(&trx)).await.unwrap();
    let mut scans = Vec::new();
    for i in 0..n_scans {
        let mut c = e.open_table("db/large", Some(&trx)).await.unwrap();
        find(&mut c, 2 * (5 * n_leaves * i / n_scans), SrchMode::Ge)
            .await
            .unwrap();
        scans.push(c);
    }
    let mut misses = 0;
    for i in 0..500 {
        let row = i * 5 % 500 + i % 5;
        let n = reads_of(&e, async {
            find(&mut hot, 2 * row, SrchMode::Ge).await.unwrap();
        });
        let n = n.await;
        // The first round fills the pool.
        if i >= 100 {
            misses += n;
        }
        let c = &mut scans[(i % n_scans) as usize];
        for _ in 0..5 * leaves {
            if !step(c, true).await {
                c.first().await.unwrap();
            }
        }
    }
    drop((hot, scans));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    misses
}

/// Pages that are searched again and again stay in the pool beside scans of a
/// table that is larger than the pool, also beside many of them at once.
#[rstest]
#[tokio::test]
async fn searches_beside_scans(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(1, 4, 16)] n_scans: u32,
    #[values(ScanMode::Own, ScanMode::Counted)] mode: ScanMode,
) {
    let without = misses_beside_scans(pool, n_scans, ScanMode::Off).await;
    let with = misses_beside_scans(pool, n_scans, mode).await;
    println!("{pool:?}, {mode:?}, {n_scans} scans: {with}, off {without}");
    // With the counts, some pages of the scans push out others. In a pool as
    // small as this one that is worse than in larger ones.
    let most = if mode == ScanMode::Own { 100 } else { 200 };
    assert!(with < most, "{with}, without {without}");
}

/// How a cursor that stays open stops to be a scan.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Reset,
    Search,
    Commit,
    Rollback,
}

/// Waits until no scan has a budget. A task that still reads ahead keeps it a
/// little longer than its scan.
async fn no_budgets(pool: &BufPool) {
    let wait = async {
        while pool.n_budgets() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let r = tokio::time::timeout(Duration::from_secs(10), wait).await;
    r.expect("a scan keeps its pages");
}

/// A cursor that stays open doesn't keep its pages, or a few forgotten ones
/// would take them from all others.
#[rstest]
#[tokio::test]
async fn an_open_cursor_gives_its_pages_back(
    #[values(End::Reset, End::Search, End::Commit, End::Rollback)] end: End,
) {
    let dir = tempfile::tempdir().unwrap();
    let scan_pages = ScanMode::Own;
    let s = Setup { scan_pages, ..Setup::new(ReadAhead::Tree) };
    let e = full_pool(&s, dir.path(), 960).await;
    let pool = &e.srv().unwrap().stack.pool;
    // That of the scan which has filled the pool.
    no_budgets(pool).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/large", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let mut n_rows = 0;
    while pool.n_budgets() == 0 {
        assert!(step(&mut c, true).await, "the scan has no pages of its own");
        n_rows += 1;
    }
    for _ in 0..200 {
        assert!(step(&mut c, true).await);
    }
    assert_eq!(pool.n_budgets(), 1, "after {n_rows} rows");
    match end {
        End::Reset => c.reset().await.unwrap(),
        End::Search => c.first().await.unwrap(),
        // As in C, where a cursor doesn't borrow the transaction.
        End::Commit => trx.hand_over().await.commit().await.unwrap(),
        End::Rollback => trx.hand_over().await.rollback().await.unwrap(),
    }
    no_budgets(pool).await;
    drop(c);
    drop(trx);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The reads of `n_scans` scans of `db/t` in a pool of `frames` pages that is
/// full of other pages before.
async fn reads_of_repeated_scans(
    pool: PoolImpl,
    frames: u64,
    scan_pages: ScanMode,
    n_scans: u32,
) -> Vec<u64> {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { pool, frames, scan_pages, ..Setup::new(ReadAhead::Tree) };
    let e = full_pool(&s, dir.path(), 1000.max(frames as u32)).await;
    let mut reads = Vec::new();
    for _ in 0..n_scans {
        let n = reads_of(&e, async {
            assert_eq!(scan_all(&e, true).await, all(true));
        });
        reads.push(n.await);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    reads
}

/// A table that fits in the pool has no budget, whatever part of the pool it
/// is. After one scan it is there, although the pool was full of other pages.
/// (With the clock it can take a few scans, also without `scan_pages`.)
#[rstest]
#[tokio::test]
async fn a_table_that_fits_is_scanned_again(
    #[values(PoolImpl::Hash, PoolImpl::Array)] pool: PoolImpl,
    #[values(1200, 800, 550)] frames: u64,
    #[values(ScanMode::Own, ScanMode::Counted)] mode: ScanMode,
) {
    let reads = reads_of_repeated_scans(pool, frames, mode, 8).await;
    assert!(reads[1..].iter().sum::<u64>() < 40, "{reads:?}");
}

/// How many leaves `db/t` has, in the page format of the tests.
async fn n_leaves() -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let n = leaves(&e).await.len() as u64;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    n
}

/// The pool is hardly larger than the table, and full of other pages. Many of
/// them have changes, and nobody uses them. They have to go sooner or later,
/// although there are always enough clean pages, those of the table.
///
/// If the disk is slow, only one batch of them is written during a scan. With
/// the clock, it can take seven scans then until all are gone.
#[rstest]
#[tokio::test]
async fn unused_changed_pages_make_room(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(ScanMode::Off, ScanMode::Own, ScanMode::Counted)] mode: ScanMode,
) {
    // How many there are depends on the page format. The inner pages of the
    // table need room, too.
    let n = n_leaves().await;
    let frames = n + n / 8;
    let reads = reads_of_repeated_scans(pool, frames, mode, 12).await;
    let last = |reads: &[u64]| reads[8..].iter().sum::<u64>();
    assert!(last(&reads) < 40, "{n} leaves: {reads:?}");
    // Now and then the pages go without the writes, and with the other pools
    // often.
    if pool == PoolImpl::VmCache {
        let mut is_found = false;
        for _ in 0..3 {
            plant(Some(Plant::PassedNotWritten));
            let reads = reads_of_repeated_scans(pool, frames, mode, 12).await;
            plant(None);
            is_found = last(&reads) >= 4 * n;
            if is_found {
                break;
            }
        }
        assert!(is_found, "the pages go without the writes");
    }
}

/// A table that is a bit too large for the pool. Today no page of it is there
/// when the next scan comes.
#[rstest]
#[tokio::test]
async fn a_large_table_is_scanned_again(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(ScanMode::Own, ScanMode::Counted)] mode: ScanMode,
) {
    let without = reads_of_repeated_scans(pool, 320, ScanMode::Off, 8).await;
    let with = reads_of_repeated_scans(pool, 320, mode, 8).await;
    println!("{pool:?}, {mode:?}: {with:?}, without {without:?}");
    let sum = |reads: &[u64]| reads.iter().sum::<u64>();
    assert!(sum(&with) < sum(&without), "{with:?}, without {without:?}");
}

/// A read-ahead that fails doesn't fail the scan, which reads the page again.
#[tokio::test]
async fn a_failed_read_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let (e, io) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let of_table = leaves(&e).await;
    for up in [true, false] {
        evict(&e, &of_table).await;
        let fail = of_table[10..of_table.len() - 10].iter().step_by(3);
        io.fail_reads(fail.copied());
        assert_eq!(slow_scan(&e, up).await, all(up));
        assert_eq!(io.n_fail_reads(), 0);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Scans read their snapshot while others insert rows between theirs, delete
/// them again, and so split and merge the leaves.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scans_meet_splits_and_merges(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(PageFormat::Plain, PageFormat::Prefix)] format: PageFormat,
    #[values(ScanMode::Off, ScanMode::Counted)] scan_pages: ScanMode,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { pool, format, scan_pages, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_table(&s, dir.path()).await;
    let writer = {
        let e = e.clone();
        tokio::spawn(async move {
            for part in 0..4 {
                let odd = move || {
                    (0..ROWS).filter(move |i| i % 4 == part).map(|i| 2 * i + 1)
                };
                insert(&e, "db/t", odd()).await;
                e.srv().unwrap().wake_purge();
                delete(&e, "db/t", odd()).await;
                e.srv().unwrap().wake_purge();
            }
        })
    };
    let mut scans = Vec::new();
    for i in 0..4 {
        let (e, done) = (e.clone(), writer.abort_handle());
        scans.push(tokio::spawn(async move {
            let mut up = i % 2 == 0;
            let mut n = 0;
            while !done.is_finished() || n < 2 {
                let rows = scan_all(&e, up).await;
                let even: Vec<_> =
                    rows.iter().copied().filter(|i| i % 2 == 0).collect();
                assert_eq!(even, all(up));
                assert!(rows.is_sorted_by(|a, b| if up {
                    a < b
                } else {
                    a > b
                }));
                // All or none of what one transaction inserts.
                let odd = rows.len() - even.len();
                assert!(odd == 0 || odd == ROWS as usize / 4, "{odd}");
                up = !up;
                n += 1;
            }
        }));
    }
    timeout(LIMIT, writer).await.unwrap().unwrap();
    for t in scans {
        timeout(LIMIT, t).await.unwrap().unwrap();
    }
    idle(&e).await;
    assert!(e.srv().unwrap().stack.pool.stats().read_ahead_pages > 100);
    let t = table(&e, "db/t").await;
    let mut io = e.srv().unwrap().io.mtr().await.unwrap();
    btr_validate_index(&mut io, &t.clust().def).await.unwrap();
    io.commit().await.unwrap();
    drop(io);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Creates index `name` of `db/t` on the column `v`.
async fn add_index(e: &Engine, name: &str) -> IndexId {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = trx.index_schema_create(name, "db/t").await.unwrap();
    // Long entries of another shape for each of them.
    let n = match name {
        "a" => 700,
        "short" => 5,
        "first" => 1,
        _ => 300,
    };
    s.add_col("v", n).unwrap();
    let id = trx.index_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    id
}

/// The creation of an index reads the whole table, and most of it ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_index_build_reads_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let of_table = leaves_after_open(&e).await;
    evict(&e, &of_table).await;
    let ahead = || e.srv().unwrap().stack.pool.stats().read_ahead_pages;
    let before = ahead();
    add_index(&e, "a").await;
    idle(&e).await;
    let (ahead, n) = (ahead() - before, of_table.len());
    assert!(ahead as usize > n / 2, "{ahead} of {n}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Whoever goes through the leaves in the order of the file without a scan gets
/// them read ahead, too: searches for one row after the other, and a scan of an
/// index that reads whole rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookups_in_order_read_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = Setup::new(ReadAhead::Tree).start(dir.path()).await;
    create(&e, "db/t").await;
    insert(&e, "db/t", 0..ROWS).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = trx.index_schema_create("k", "db/t").await.unwrap();
    s.add_col("k", 0).unwrap();
    trx.index_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let of_table = leaves(&e).await;
    let ahead = || e.srv().unwrap().stack.pool.stats().read_ahead_pages;

    for by_index in [false, true] {
        evict(&e, &of_table).await;
        let before = ahead();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        if by_index {
            c = c.open_index_using_name("k").await.unwrap();
            c.set_cluster_access();
            c.first().await.unwrap();
        }
        for i in 0..ROWS {
            if !by_index {
                find(&mut c, i, SrchMode::Ge).await.unwrap();
            }
            assert_eq!(number(&mut c).await, i);
            if by_index {
                assert_eq!(step(&mut c, true).await, i + 1 < ROWS);
            }
        }
        drop(c);
        trx.commit().await.unwrap();
        idle(&e).await;
        // The leaves of the index are fewer.
        let (ahead, n) = (ahead() - before, of_table.len());
        assert!(ahead as usize > n / 2, "{by_index}: {ahead} of {n}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A scan of a secondary index reads its leaves ahead, but not if it looks up
/// the whole row for each entry.
#[tokio::test]
async fn a_scan_with_whole_rows_reads_no_index_ahead() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    add_index(&e, "a").await;
    let index = table(&e, "db/t").await.indexes[1].def.id;
    let of_table = leaves(&e).await;
    for whole_rows in [true, false] {
        evict(&e, &of_table).await;
        let before = requests(&events).len();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let t = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut c = t.open_index_using_name("a").await.unwrap();
        if whole_rows {
            c.set_cluster_access();
        }
        c.first().await.unwrap();
        let mut n = 1;
        while step(&mut c, true).await {
            n += 1;
        }
        assert_eq!(n, ROWS);
        drop((c, t));
        trx.commit().await.unwrap();
        idle(&e).await;
        let new = requests(&events).split_off(before);
        assert_eq!(new.is_empty(), whole_rows, "{new:?}");
        assert!(new.iter().all(|r| r.index == index));
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The table or the index of a scan is gone when its read-ahead goes on.
#[rstest]
#[tokio::test]
async fn the_table_is_gone(#[values("drop", "truncate", "index")] what: &str) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let index = match what {
        "index" => Some(add_index(&e, "a").await),
        _ => None,
    };
    // The table's only index, or the one just created.
    let scanned = table(&e, "db/t").await.indexes.last().unwrap().def.id;
    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    let pause = events.pause_at(|_: &ScanAheadBegins| true);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    if index.is_some() {
        c = c.open_index_using_name("a").await.unwrap();
    }
    c.first().await.unwrap();
    let stopped = timeout(LIMIT, async {
        let mut reached = std::pin::pin!(pause.reached());
        loop {
            tokio::select! {
                biased;
                s = &mut reached => break s,
                r = c.next() => r.unwrap(),
            }
        }
    });
    let stopped = stopped.await.unwrap();
    drop(c);
    trx.commit().await.unwrap();

    if what == "truncate" {
        e.table_truncate("db/t").await.unwrap();
    } else {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        match index {
            None => trx.table_drop("db/t").await.unwrap(),
            Some(id) => trx.index_drop(id).await.unwrap(),
        }
        trx.commit().await.unwrap();
    }
    if what == "index" {
        // It gets the pages of the other one.
        add_index(&e, "b").await;
    }
    drop(stopped);
    idle(&e).await;
    // The creation of an index reads the table ahead, too.
    let mut found = requests(&events);
    found.retain(|r| r.index == scanned);
    assert!(found.is_empty(), "{found:?}");
    if what == "drop" {
        create(&e, "db/t").await;
    }
    if what != "index" {
        insert(&e, "db/t", scattered(ROWS)).await;
    }
    assert_eq!(scan_all(&e, true).await, all(true));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// [`with_table`] with the index `short`.
async fn with_index(s: &Setup, dir: &Path) -> (Engine, FsyncCounter) {
    let (e, io) = with_table(s, dir).await;
    add_index(&e, "short").await;
    (e, io)
}

/// The reads of 1,000 searches in a table of 100 leaves, while a scan looks up
/// whole rows in a table of one and a half times the pool. Between two searches
/// in the same leaf, the scan needs more pages than the pool has.
async fn misses_beside_rows(pool: PoolImpl, scan_pages: ScanMode) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    // A smaller pool would have no old pages.
    let s =
        Setup { pool, frames: 600, scan_pages, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = s.start(dir.path()).await;
    create(&e, "db/t").await;
    insert(&e, "db/t", scattered(4500)).await;
    add_index(&e, "short").await;
    create(&e, "db/hot").await;
    insert(&e, "db/hot", scattered(500)).await;
    // Pages that still have to be written may stay in the pool for that reason.
    e.srv().unwrap().stack.pool.flush_all().await.unwrap();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut hot = e.open_table("db/hot", Some(&trx)).await.unwrap();
    let mut rows = by_index(&e, &trx, true).await;
    rows.first().await.unwrap();
    let mut misses = 0;
    for i in 0..1200 {
        let row = i * 5 % 500 + i / 100 % 5;
        let n = reads_of(&e, async {
            find(&mut hot, 2 * row, SrchMode::Ge).await.unwrap();
        });
        let n = n.await;
        // The first rounds fill the pool.
        if i >= 200 {
            misses += n;
        }
        for _ in 0..8 {
            if !step(&mut rows, true).await {
                rows.first().await.unwrap();
            }
        }
    }
    drop((hot, rows));
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    misses
}

/// Pages that are searched again and again stay in the pool beside a scan that
/// looks up whole rows in a table that is larger than the pool.
#[rstest]
#[tokio::test]
async fn searches_beside_whole_rows(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
) {
    let without = misses_beside_rows(pool, ScanMode::Off).await;
    let with = misses_beside_rows(pool, ScanMode::Own).await;
    assert!(without > 200 && 3 * with < without, "{with}, without {without}");
}

/// The rows of `db/t` in the order of the index `short`.
fn all_by_value(up: bool) -> Vec<u32> {
    let mut rows = all(true);
    rows.sort_by_key(|&i| (value(i), i));
    if !up {
        rows.reverse();
    }
    rows
}

async fn by_index<'a>(e: &'a Engine, trx: &'a Trx, lock: bool) -> Cursor<'a> {
    let t = e.open_table("db/t", Some(trx)).await.unwrap();
    let mut c = t.open_index_using_name("short").await.unwrap();
    c.set_cluster_access();
    if lock {
        c.lock(LckMode::Is).await.unwrap();
        c.set_lock_mode(LckMode::S).await.unwrap();
    }
    c
}

/// The whole rows that a scan of the index `short` finds. `slow`: none of them
/// is looked up before its read-ahead, and a lookup that has to wait is tried
/// again. That needs `lock`, because a scan without locks looks up a few rows
/// at once.
async fn scan_index(e: &Engine, up: bool, lock: bool, slow: bool) -> Vec<u32> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = by_index(e, &trx, lock).await;
    if up { c.first().await } else { c.last().await }.unwrap();
    let mut rows = vec![number(&mut c).await];
    loop {
        let moved = if slow {
            idle(e).await;
            step_in_tries(e, &mut c, up).await
        } else {
            step(&mut c, up).await
        };
        if !moved {
            break;
        }
        rows.push(number(&mut c).await);
    }
    drop(c);
    trx.commit().await.unwrap();
    rows
}

/// What the tasks for the rows of index scans have done.
fn row_requests(events: &Recorder) -> Vec<RowsReadAhead> {
    events.trace().all().cloned().collect()
}

/// The leaf of `db/t` with each row.
async fn leaf_of_rows(e: &Engine) -> HashMap<u32, PageNo> {
    let def = table(e, "db/t").await.clust().def.clone();
    let mut rows = all(true).into_iter();
    let mut leaf_of = HashMap::new();
    for page_no in leaves(e).await {
        let mut io = e.srv().unwrap().io.mtr().await.unwrap();
        let id = PageId { space_id: def.space, page_no };
        io.latch_page(id, PageLatch::S).await.unwrap();
        let p = io.page(def.space, page_no).await.unwrap();
        let n = page_get_n_recs(p);
        leaf_of.extend(rows.by_ref().take(n).map(|i| (i, page_no)));
        io.commit().await.unwrap();
    }
    assert_eq!(leaf_of.len(), ROWS as usize);
    leaf_of
}

/// Scans of an index find the same rows with each way. Only `tree` reads their
/// leaves ahead, and it does so with most of them.
#[rstest]
#[tokio::test]
async fn rows_by_index_are_read_ahead(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
    #[values(PageFormat::Plain, PageFormat::Prefix)] format: PageFormat,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let ways = [ReadAhead::Tree, ReadAhead::Off, ReadAhead::Linear];
    for (i, way) in ways.into_iter().enumerate() {
        let s = Setup { pool, format, ..Setup::new(way) };
        let (e, io) = match i {
            0 => with_index(&s, dir.path()).await,
            _ => s.start(dir.path()).await,
        };
        let of_table = leaves_after_open(&e).await;
        for (up, lock) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            evict(&e, &of_table).await;
            io.page_reads();
            let before = row_requests(&events).len();
            let rows = scan_index(&e, up, lock, false).await;
            assert_eq!(rows, all_by_value(up), "{way:?}");
            idle(&e).await;
            let new = row_requests(&events).split_off(before);
            if way != ReadAhead::Tree {
                assert!(new.is_empty(), "{way:?}: {new:?}");
                continue;
            }
            let ahead: usize = new.iter().map(|r| r.started).sum();
            let reads = io.page_reads();
            let n = reads.iter().filter(|p| of_table.contains(p)).count();
            assert!(ahead > n / 2, "{up}, {lock}: {ahead} of {n}");
        }
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// The tasks go through the entries of the index from leaf to leaf, each for
/// up to twice as many rows as the one before, and find the leaves of
/// these rows. They leave out deleted ones, which the scan doesn't look up. They
/// miss no leaf of the index going backward, although a split in the prefix
/// format leaves links to the left that lead too far.
#[rstest]
#[tokio::test]
async fn the_batches_of_rows_grow(
    #[values(true, false)] up: bool,
    #[values(true, false)] deletes: bool,
    #[values(PageFormat::Plain, PageFormat::Prefix, PageFormat::Truncated)]
    format: PageFormat,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { format, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_index(&s, dir.path()).await;
    let leaf_of = leaf_of_rows(&e).await;
    let of_table = leaves(&e).await;
    let mut rows = all_by_value(up);
    // Purge has to keep the rows for this one.
    let old = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    if deletes {
        scan(&e, &old, "db/t", true).await;
        delete(&e, "db/t", (0..2 * ROWS).step_by(6)).await;
        rows.retain(|i| i % 6 != 0);
    }
    evict(&e, &of_table).await;
    assert_eq!(scan_index(&e, up, true, true).await, rows);
    let all = row_requests(&events);
    // The first two lookups only begin the count of the misses.
    assert!((7..12).contains(&all[0].first), "{:?}", all[0]);
    let mut window = 8;
    for (i, r) in all.iter().enumerate() {
        assert_eq!(r.to - r.first + 1, window, "{r:?}");
        window = (2 * window).min(20);
        // Also behind the end of the leaf of the index.
        let is_last = i + 1 == all.len();
        assert!(r.last == r.to || is_last && r.last < r.to, "{r:?}");
        let mut want = Vec::new();
        for row in &rows[r.first as usize - 1..r.last as usize] {
            if !want.contains(&leaf_of[row]) {
                want.push(leaf_of[row]);
            }
        }
        // The next leaf of the index can lead to the same ones again.
        let mut pages = Vec::new();
        for page_no in &r.pages {
            if !pages.contains(page_no) {
                pages.push(*page_no);
            }
        }
        assert_eq!(pages, want, "{r:?}");
        if let Some(next) = all.get(i + 1) {
            assert_eq!(next.first, r.last + 1, "{r:?}, {next:?}");
        }
    }
    let last = all.last().unwrap();
    assert!(last.last as usize + 1 >= rows.len(), "{last:?}");
    old.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A scan has no task if the table is in the pool, and gives up soon if it
/// only seems to miss leaves. Short scans have none either, and neither has a
/// search for all rows with one value.
#[tokio::test]
async fn rows_in_the_pool_cost_nothing() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames: 2048, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_index(&s, dir.path()).await;
    add_index(&e, "first").await;
    let space_id = table(&e, "db/t").await.clust().def.space;
    let pool = &e.srv().unwrap().stack.pool;
    let begun = || events.trace().all::<RowsAheadBegins>().count();
    let leaf_of = leaf_of_rows(&e).await;
    let of_table = leaves(&e).await;
    for up in [true, false] {
        let rows = scan_index(&e, up, false, false).await;
        assert_eq!(rows, all_by_value(up));
    }
    assert_eq!(begun(), 0);

    evict(&e, &of_table).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = by_index(&e, &trx, false).await;
    for up in [true, false].repeat(20) {
        if up { c.first().await } else { c.last().await }.unwrap();
        for _ in 0..3 {
            step(&mut c, up).await;
        }
    }
    drop(c);
    let t = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut c = t.open_index_using_name("first").await.unwrap();
    c.set_cluster_access();
    c.set_match_mode(MatchMode::Exact);
    let mut k = c.sec_search_tuple_create();
    for first in 0..40 {
        evict(&e, &of_table).await;
        k.col_set_value(0, Some(&[first])).unwrap();
        c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
        // It has all found rows in its cache.
        let used = of_table
            .iter()
            .filter(|&&page_no| pool.peek(PageId { space_id, page_no }));
        assert!(used.count() > 8);
    }
    drop((c, t));
    trx.commit().await.unwrap();
    assert_eq!(begun(), 0);

    // All leaves are in the pool, but nobody has used them yet. So they look
    // like misses.
    evict(&e, &of_table).await;
    for &page_no in &of_table {
        pool.prefetch(&[PageId { space_id, page_no }]);
        pool.wait_io_idle().await;
    }
    assert_eq!(scan_index(&e, true, true, true).await, all_by_value(true));
    assert!((1..=45).contains(&begun()), "{}", begun());
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// While all leaves are in the pool, a scan waits longer and longer for the next
/// task, but not for more than 64 misses. So it soon has one when it comes to
/// rows on the disk. After that, it begins with short waits again.
#[tokio::test]
async fn a_scan_from_the_pool_to_the_disk() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { frames: 2048, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_index(&s, dir.path()).await;
    let of_table = leaves(&e).await;
    let space_id = table(&e, "db/t").await.clust().def.space;
    let pool = &e.srv().unwrap().stack.pool;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = by_index(&e, &trx, true).await;
    c.first().await.unwrap();
    let mut parts = Vec::new();
    for (in_pool, rows) in [(true, 1200), (false, 300), (true, 300)] {
        let before = row_requests(&events).len();
        for i in 0..rows {
            if i % 100 == 0 {
                evict(&e, &of_table).await;
                // In the pool, but not used yet, so that they look like misses.
                for &page_no in of_table.iter().filter(|_| in_pool) {
                    pool.prefetch(&[PageId { space_id, page_no }]);
                    pool.wait_io_idle().await;
                }
            }
            assert!(step(&mut c, true).await);
            idle(&e).await;
        }
        parts.push(row_requests(&events).split_off(before));
    }
    drop(c);
    trx.commit().await.unwrap();
    // For how many rows there was no task, if there was one before. Some of them
    // are on a leaf that the scan already knows, or were left over by the task.
    let waits = |part: &[RowsReadAhead]| -> Vec<u32> {
        let gaps = part.windows(2).map(|r| r[1].row.saturating_sub(r[0].last));
        gaps.filter(|&n| n > 3).collect()
    };
    let [pool_1, disk, pool_2] = &parts[..] else { unreachable!() };
    assert!(pool_1.iter().all(|r| r.started == 0), "{pool_1:?}");
    let longest = waits(pool_1).into_iter().max().unwrap();
    assert!((40..100).contains(&longest), "{:?}", waits(pool_1));
    let ahead: usize = disk.iter().map(|r| r.started).sum();
    assert!(ahead > 100, "{ahead}");
    assert!(pool_2.len() > 2, "{pool_2:?}");
    let short = waits(pool_2).first().is_none_or(|&n| n < 25);
    assert!(short, "{:?}", waits(pool_2));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Many scans of an index at once come to their end in a small pool.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_scans_of_rows_in_a_small_pool(
    #[values(PoolImpl::Hash, PoolImpl::VmCache, PoolImpl::Array)]
    pool: PoolImpl,
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup { pool, ..Setup::new(ReadAhead::Tree) };
    let (e, _) = with_index(&s, dir.path()).await;
    let mut tasks = Vec::new();
    for i in 0..24 {
        let e = e.clone();
        tasks.push(tokio::spawn(async move {
            let up = i % 2 == 0;
            let rows = scan_index(&e, up, i % 3 == 0, false).await;
            assert_eq!(rows, all_by_value(up));
        }));
    }
    for t in tasks {
        timeout(LIMIT, t).await.unwrap().unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The read-ahead for rows fails, and the scan reads these leaves itself.
#[tokio::test]
async fn a_failed_read_ahead_of_rows() {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, io) = with_index(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let leaf_of = leaf_of_rows(&e).await;
    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    let rows = all_by_value(true);
    assert_eq!(scan_index(&e, true, true, true).await, rows);
    // The scan reads those of the first rows itself.
    let mut own: Vec<_> = rows.iter().map(|i| leaf_of[i]).collect();
    let mut read_ahead = Vec::new();
    let requests = row_requests(&events);
    for r in requests.iter().rev() {
        own.drain(r.first as usize - 1..r.last as usize);
        read_ahead.extend(&r.pages);
    }
    let mut fail = read_ahead;
    fail.retain(|p| !own.contains(p));
    fail.sort();
    fail.dedup();
    assert!(fail.len() > 10, "{}", fail.len());
    evict(&e, &of_table).await;
    io.fail_reads(fail.into_iter());
    assert_eq!(scan_index(&e, true, true, true).await, rows);
    assert_eq!(io.n_fail_reads(), 0);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The table, the index or only the scan is gone when a read-ahead for rows
/// goes on.
#[rstest]
#[tokio::test]
async fn the_rows_are_gone(
    #[values("drop", "truncate", "index", "scan")] what: &str,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let dir = tempfile::tempdir().unwrap();
    let (e, _) = with_table(&Setup::new(ReadAhead::Tree), dir.path()).await;
    let index = add_index(&e, "short").await;
    let of_table = leaves(&e).await;
    evict(&e, &of_table).await;
    let pause = events.pause_at(|_: &RowsAheadBegins| true);
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = by_index(&e, &trx, false).await;
    c.first().await.unwrap();
    let stopped = timeout(LIMIT, async {
        let mut reached = std::pin::pin!(pause.reached());
        loop {
            tokio::select! {
                biased;
                s = &mut reached => break s,
                r = c.next() => r.unwrap(),
            }
        }
    });
    let stopped = stopped.await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    if what == "truncate" {
        e.table_truncate("db/t").await.unwrap();
    } else if what != "scan" {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        match what {
            "drop" => trx.table_drop("db/t").await.unwrap(),
            _ => trx.index_drop(index).await.unwrap(),
        }
        trx.commit().await.unwrap();
    }
    drop(stopped);
    idle(&e).await;
    // Nobody needs the rows any more, so it hasn't searched for one.
    let found = row_requests(&events);
    assert!(found.iter().all(|r| r.pages.is_empty()), "{found:?}");
    if what == "drop" {
        create(&e, "db/t").await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
