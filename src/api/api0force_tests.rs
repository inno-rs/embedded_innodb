//! `force_recovery`: what each level is for can be opened with it and not
//! with the one below, and a normal start of undamaged files afterwards finds
//! everything.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use rstest::rstest;

use super::{
    api0ahead_tests::{self, leaves, table},
    api0eng::{EngineInner, srv_startup},
    api0lsn_tests::config_in,
    *,
};
use crate::{
    buf::{buf0checksum::buf_flush_init_for_writing, pool::api::BufferPool},
    fil::fil0types::{FILL_NULL, FilHeader, FilPageType},
    fsp::fsp0sys::DICT_IBUF_ID_MIN,
    fut::{
        fut0fut::{FilePages, PageLatch},
        fut0lst::FIL_ADDR_SIZE,
    },
    innodb::innodb0types::{PageId, PageNo, UNIV_PAGE_SIZE},
    page::page0page::{
        page_get_index_id, page_get_user_recs, page_is_leaf, page_rec_set_next,
    },
    rem::rem0types::IndexDef,
    srv::{Srv, srv0dict::SrvDdl},
    tests::{test0crash::CrashIo, test0pool::pool_from_env},
    trx::trx0undo::{
        TRX_UNDO_PAGE_HDR, TRX_UNDO_PAGE_NODE, TRX_UNDO_PAGE_START,
        TRX_UNDO_SEG_HDR, Xid,
    },
};

/// `id` and `v`.
pub(super) type Rows = BTreeMap<u32, String>;

const N: u32 = 600;

pub(super) const POOL: u64 = 8 << 20;

pub(super) struct Db {
    pub(super) engine: Engine,
    pub(super) io: CrashIo,
}

pub(super) fn value(id: u32, version: u32) -> String {
    format!(
        "{:05}-{version}{}",
        id.wrapping_mul(7919) % 100_000,
        "x".repeat(300)
    )
}

fn rows(version: u32) -> Rows {
    (0..N).map(|id| (id, value(id, version))).collect()
}

/// The engine on the files in `dir`, with an empty insert buffer or a pool
/// that is too small for the table.
pub(super) async fn start_with(
    dir: &Path,
    level: u32,
    pool: u64,
    redo_log: bool,
) -> Result<Db> {
    start_config(config_in(dir), level, pool, redo_log).await
}

/// [`start_with`] with the page format and the pool of the environment, as a
/// start through the API. Not for tests that damage bytes at fixed places.
pub(super) async fn start_as_asked(
    dir: &Path,
    pool: u64,
    redo_log: bool,
) -> Result<Db> {
    let mut c = config_in(dir);
    super::api0eng::settings_from_env(&mut c).unwrap();
    start_config(c, 0, pool, redo_log).await
}

async fn start_config(
    mut c: Config,
    level: u32,
    pool: u64,
    redo_log: bool,
) -> Result<Db> {
    c.set_int("lock_wait_timeout", 1).unwrap();
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.pool_impl = pool_from_env();
    s.cfg.buf_pool_size = pool;
    s.cfg.print_verbose_log = false;
    s.cfg.force_recovery = level;
    s.cfg.redo_log = redo_log;
    let io = CrashIo::new();
    let srv = Srv::startup_with_backend(s, io.backend()).await?;
    c.mark_started();
    let inner = EngineInner {
        config: parking_lot::Mutex::new(c).into(),
        srv: Some(srv),
    };
    Ok(Db { engine: Engine { inner: Arc::new(inner) }, io })
}

pub(super) async fn start(dir: &Path, level: u32) -> Result<Db> {
    start_with(dir, level, POOL, true).await
}

impl Db {
    pub(super) async fn begin(&self, level: TrxLevel) -> Trx {
        self.engine.trx_begin(level).await.unwrap()
    }

    async fn insert(&self, trx: &Trx, id: u32, v: &str) -> Result<()> {
        self.insert_into("db/t", trx, id, v).await
    }

    pub(super) async fn insert_into(
        &self,
        table: &str,
        trx: &Trx,
        id: u32,
        v: &str,
    ) -> Result<()> {
        let mut c = self.engine.open_table(table, Some(trx)).await?;
        let mut t = c.clust_read_tuple_create();
        t.write_u32(0, id)?;
        t.col_set_value(1, Some(v.as_bytes()))?;
        c.insert_row(&t).await
    }

    /// `UPDATE db/t SET v = <v> WHERE id = <id>`.
    async fn update(&self, trx: &Trx, id: u32, v: &str) -> Result<()> {
        let mut c = self.engine.open_table("db/t", Some(trx)).await?;
        c.set_lock_mode(LckMode::X).await?;
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, id)?;
        c.moveto(&key, SrchMode::Ge).await.into_result()?;
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await?;
        assert_eq!(old.read_u32(0)?, Some(id));
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, id)?;
        new.col_set_value(1, Some(v.as_bytes()))?;
        c.update_row(&old, &new).await
    }

    async fn update_all(&self, trx: &Trx, version: u32) {
        for id in 0..N {
            self.update(trx, id, &value(id, version)).await.unwrap();
        }
    }

    /// What a scan of `index` finds in both directions, and how it ends.
    async fn scan(&self, index: &str, level: TrxLevel) -> (Rows, DbErr) {
        let up = self.scan_to(index, level, true).await;
        if up.1 == DbErr::EndOfIndex {
            assert!(self.scan_to(index, level, false).await == up);
        }
        up
    }

    async fn scan_to(
        &self,
        index: &str,
        level: TrxLevel,
        up: bool,
    ) -> (Rows, DbErr) {
        let trx = self.begin(level).await;
        let t = self.engine.open_table("db/t", Some(&trx)).await.unwrap();
        let mut c = t.open_index_using_name(index).await.unwrap();
        c.set_cluster_access();
        let mut found = Rows::new();
        let mut r = if up { c.first().await } else { c.last().await };
        while r.is_ok() {
            let mut t = c.clust_read_tuple_create();
            r = c.read_row(&mut t).await;
            if r.is_err() {
                break;
            }
            let v = t.col_get_value(1).unwrap().unwrap().to_vec();
            let id = t.read_u32(0).unwrap().unwrap();
            let v = String::from_utf8_lossy(&v).into_owned();
            assert!(found.insert(id, v).is_none(), "{id} found twice");
            r = if up { c.next().await } else { c.prev().await };
        }
        (found, r.unwrap_err().code())
    }

    /// Reads from row `from` over the next 60 rows, and back again. In between
    /// it turns once more.
    async fn turn(&self, from: u32) {
        let trx = self.begin(TrxLevel::RepeatableRead).await;
        let mut c = self.engine.open_table("db/t", Some(&trx)).await.unwrap();
        c.set_lock_mode(LckMode::S).await.unwrap();
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, from).unwrap();
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        let mut seen = [Vec::new(), Vec::new()];
        for i in 0..60 {
            c.next().await.unwrap();
            if i % 7 == 0 {
                c.prev().await.unwrap();
                c.next().await.unwrap();
            }
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            seen[0].push(t.read_u32(0).unwrap().unwrap());
        }
        for _ in 0..60 {
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            seen[1].insert(0, t.read_u32(0).unwrap().unwrap());
            c.prev().await.unwrap();
        }
        assert_eq!(seen[0], seen[1]);
        drop(c);
        trx.commit().await.unwrap();
    }

    /// The rows of `db/t`, which are the same in both indexes.
    async fn table(&self) -> Rows {
        let (rows, e) = self.scan("PRIMARY", TrxLevel::RepeatableRead).await;
        assert_eq!(e, DbErr::EndOfIndex);
        let (by_v, e) = self.scan("by_v", TrxLevel::RepeatableRead).await;
        assert_eq!(e, DbErr::EndOfIndex);
        assert!(by_v == rows, "the indexes differ");
        rows
    }

    pub(super) async fn recovered(
        &self,
    ) -> std::result::Result<(), impl std::fmt::Debug> {
        self.engine.srv().unwrap().wait_for_recovered_rollback().await
    }

    pub(super) async fn shutdown(self) -> Result<()> {
        self.engine.shutdown(ShutdownMode::Normal).await
    }

    /// Loses everything that is not in the files.
    pub(super) async fn crash(self) {
        self.io.crash_now();
        let _ = self.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
    }
}

/// `CREATE TABLE db/t (id INT UNSIGNED PRIMARY KEY, v VARCHAR(400),
/// KEY by_v (v))`
async fn create(db: &Db) {
    db.engine.database_create("db").await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    create_table(&trx, "db/t").await;
    trx.commit().await.unwrap();
}

async fn create_table(trx: &Trx, name: &str) {
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 400).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    trx.table_create(&s).await.unwrap();
}

/// A database shut down with [`rows`]`(0)` in `db/t`.
async fn files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = start(dir.path(), 0).await.unwrap();
    create(&db).await;
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    for (id, v) in rows(0) {
        db.insert(&trx, id, &v).await.unwrap();
    }
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
    dir
}

/// The files after a crash. A transaction has changed every row to version
/// 1, with several pages of undo log, and all of it is in the data files. It
/// was `committed` or not.
async fn crashed(committed: bool) -> tempfile::TempDir {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update_all(&trx, 1).await;
    if committed {
        // Purge must not take the undo log away.
        let old = db.begin(TrxLevel::RepeatableRead).await;
        let mut c = db.engine.open_table("db/t", Some(&old)).await.unwrap();
        c.first().await.unwrap();
        drop(c);
        trx.commit().await.unwrap();
        checkpoint(&db).await;
        db.crash().await;
        drop(old);
    } else {
        checkpoint(&db).await;
        db.crash().await;
        drop(trx);
    }
    dir
}

async fn checkpoint(db: &Db) {
    let srv = db.engine.srv().unwrap();
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
}

pub(super) fn copy(files: &Path) -> tempfile::TempDir {
    fn copy_dir(from: &Path, to: &Path) {
        for f in std::fs::read_dir(from).unwrap() {
            let f = f.unwrap();
            let to = to.join(f.file_name());
            if f.file_type().unwrap().is_dir() {
                std::fs::create_dir(&to).unwrap();
                copy_dir(&f.path(), &to);
            } else {
                std::fs::copy(f.path(), to).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    copy_dir(files, dir.path());
    dir
}

/// Every file with its contents.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    for f in std::fs::read_dir(dir).unwrap() {
        let path = f.unwrap().path();
        if path.is_dir() {
            all.extend(contents(&path));
        } else {
            all.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    all
}

/// Changes the pages of the two tablespaces that `which` accepts, and
/// returns their files and offsets. The doublewrite buffer is emptied, as if
/// it had been used for other pages since.
fn damage(
    dir: &Path,
    which: impl Fn(u32, FilPageType, &[u8]) -> bool,
    change: impl Fn(&mut [u8]),
) -> Vec<(&'static str, usize)> {
    let mut found = Vec::new();
    for name in ["ibdata1", "db/t.ibd"] {
        let mut data = std::fs::read(dir.join(name)).unwrap();
        if name == "ibdata1" {
            data[64 * UNIV_PAGE_SIZE..192 * UNIV_PAGE_SIZE].fill(0);
        }
        for (i, p) in data.chunks_mut(UNIV_PAGE_SIZE).enumerate() {
            let ty = match FilHeader::of(p).page_type.get() {
                17855 => FilPageType::Index,
                2 => FilPageType::UndoLog,
                _ => continue,
            };
            if which(i as u32, ty, p) {
                change(p);
                found.push((name, i * UNIV_PAGE_SIZE));
            }
        }
        std::fs::write(dir.join(name), data).unwrap();
    }
    assert!(!found.is_empty());
    found
}

/// Not the first page of an undo log: the records begin where the first page
/// has the header of the segment.
fn is_later_undo_page(p: &[u8]) -> bool {
    p[TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START..][..2]
        == (TRX_UNDO_SEG_HDR as u16).to_be_bytes()
}

/// Neither the first page of an undo log nor the last, which the start reads.
fn inner_undo_page(_: u32, ty: FilPageType, p: &[u8]) -> bool {
    let next = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE + FIL_ADDR_SIZE;
    ty == FilPageType::UndoLog
        && is_later_undo_page(p)
        && p[next..][..4] != FILL_NULL.to_be_bytes()
}

fn garbage(p: &mut [u8]) {
    p[1000..2000].fill(0xAB);
}

/// Whether `p` is a clustered leaf page with row `id` of `db/t`.
fn has_row(p: &[u8], id: u32) -> bool {
    // The key, in either format, the transaction id, the roll pointer, `v`.
    let key = (id ^ 1 << 31).to_be_bytes();
    let v = value(id, 0);
    page_is_leaf(p)
        && page_get_user_recs(p).is_ok_and(|recs| {
            recs.iter().any(|&r| {
                (r..r + 2).any(|r| {
                    p[r..].starts_with(&key)
                        && p[r + 17..].starts_with(&v.as_bytes()[..5])
                })
            })
        })
}

/// A table with [`rows`]`(0)` in the leaves `leaves`, to damage the key of a row
/// in the middle one.
struct Keys {
    dir: tempfile::TempDir,
    pool: &'static str,
    format: &'static str,
    def: IndexDef,
    leaves: Vec<PageNo>,
}

impl Keys {
    async fn new(pool: &'static str, format: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Self::start_with(dir.path(), pool, format, 0, "off").await;
        create(&db).await;
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        for (id, v) in rows(0) {
            db.insert(&trx, id, &v).await.unwrap();
        }
        trx.commit().await.unwrap();
        let leaves = leaves(&db.engine).await;
        let def = table(&db.engine, "db/t").await.clust().def.clone();
        db.shutdown().await.unwrap();
        Keys { dir, pool, format, def, leaves }
    }

    async fn start_with(
        dir: &Path,
        pool: &str,
        format: &str,
        level: u64,
        read_ahead: &str,
    ) -> Db {
        let mut c = config_in(dir);
        c.set_text("buffer_pool_impl", pool).unwrap();
        c.set_text("page_format", format).unwrap();
        c.set_text("read_ahead", read_ahead).unwrap();
        c.set_int("buffer_pool_size", POOL).unwrap();
        c.set_int("force_recovery", level).unwrap();
        let engine = Engine::startup(c, Some("barracuda")).await.unwrap();
        Db { engine, io: CrashIo::new() }
    }

    async fn start(&self, dir: &Path, read_ahead: &str) -> Db {
        Self::start_with(dir, self.pool, self.format, 1, read_ahead).await
    }

    fn middle(&self) -> usize {
        self.leaves.len() / 2
    }

    /// A copy of the files in which the first or the `last` row of the middle
    /// leaf has the key that ends with `low_byte`, and the value of this row.
    fn damaged(
        &self,
        last: bool,
        low_byte: u8,
    ) -> (tempfile::TempDir, String) {
        let dir = copy(self.dir.path());
        let wrong = std::cell::RefCell::new(String::new());
        let page_no = self.leaves[self.middle()];
        damage(
            dir.path(),
            |i, ty, p| {
                (i, ty) == (page_no, FilPageType::Index)
                    && page_get_index_id(p) == self.def.id
            },
            |p| {
                let recs = page_get_user_recs(p).unwrap();
                let rec = if last { recs[recs.len() - 1] } else { recs[0] };
                let (at, v) = value_behind(p, rec);
                // Before it are the transaction id and the roll pointer.
                p[at - 14] = low_byte;
                wrong.replace(v);
            },
        );
        (dir, wrong.into_inner())
    }

    /// The ids of the rows of a leaf.
    fn ids_of(&self, leaf: usize) -> Vec<u32> {
        let data = std::fs::read(self.dir.path().join("db/t.ibd")).unwrap();
        let at = self.leaves[leaf] as usize * UNIV_PAGE_SIZE;
        let p = &data[at..][..UNIV_PAGE_SIZE];
        let recs = page_get_user_recs(p).unwrap();
        let values = recs.iter().map(|&r| value_behind(p, r).1);
        let all = rows(0);
        values
            .map(|v| *all.iter().find(|(_, x)| **x == v).unwrap().0)
            .collect()
    }
}

/// The value of the record `rec` of `db/t`, and where it is.
fn value_behind(p: &[u8], rec: usize) -> (usize, String) {
    let mut all = rows(0).into_values();
    let at = |v: &str| {
        (rec..rec + 25).find(|&at| p[at..].starts_with(v.as_bytes()))
    };
    all.find_map(|v| at(&v).map(|at| (at, v))).unwrap()
}

/// The value of the row that the cursor is on.
async fn value_at(c: &mut Cursor<'_>) -> String {
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    let v = t.col_get_value(1).unwrap().unwrap();
    String::from_utf8(v.to_vec()).unwrap()
}

async fn step(c: &mut Cursor<'_>, up: bool) -> Result<()> {
    if up { c.next().await } else { c.prev().await }
}

/// Level 1: the row that a scan is on has a wrong key, because its page is
/// damaged, and the scan can't go on at once. It doesn't look for the key, which
/// would lead it somewhere else: then rows would be missing, or come again.
#[rstest]
#[tokio::test]
async fn a_scan_goes_on_from_a_wrong_key(
    #[values("hash", "vmcache", "array")] pool: &'static str,
    #[values("plain", "prefix", "truncated")] format: &'static str,
) {
    /// Why it can't go on at once.
    #[derive(Clone, Copy, Debug)]
    enum Why {
        /// The next page was never read.
        Cold,
        /// The pool has lost all pages, also the damaged one.
        Evicted,
        /// Somebody has the next page latched.
        Latched,
        /// The search for the next row was dropped.
        Dropped,
        /// The transaction has tried to change the row.
        Changed,
        /// The cursor has got another transaction.
        Reset,
    }
    let keys = Keys::new(pool, format).await;
    // The key is greater or less than all in the page.
    for (up, low_byte) in [(true, 0xFF), (true, 0), (false, 0xFF), (false, 0)]
    {
        let (dir, wrong) = keys.damaged(up, low_byte);
        let mut want: Vec<String> = rows(0).into_values().collect();
        if !up {
            want.reverse();
        }
        let middle = keys.middle();
        let next = keys.leaves[if up { middle + 1 } else { middle - 1 }];
        let next = PageId { space_id: keys.def.space, page_no: next };
        for (read_ahead, why) in
            ["off", "linear", "tree"].into_iter().flat_map(|r| {
                [
                    Why::Cold,
                    Why::Evicted,
                    Why::Latched,
                    Why::Dropped,
                    Why::Changed,
                    Why::Reset,
                ]
                .map(|w| (r, w))
            })
        {
            let what = format!("{up}, {low_byte}, {read_ahead}, {why:?}");
            let db = keys.start(dir.path(), read_ahead).await;
            let e = &db.engine;
            let trx = db.begin(TrxLevel::RepeatableRead).await;
            let other = db.begin(TrxLevel::RepeatableRead).await;
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            let mut r = if up { c.first().await } else { c.last().await };
            let mut found = Vec::new();
            while r.is_ok() {
                let v = value_at(&mut c).await;
                let is_wrong = v == wrong;
                found.push(v);
                assert!(found.len() <= want.len(), "{what}: rows come again");
                if is_wrong {
                    let mut m = e.srv().unwrap().io.mtr().await.unwrap();
                    match why {
                        Why::Cold => {}
                        Why::Evicted => {
                            api0ahead_tests::evict(e, &keys.leaves).await
                        }
                        Why::Latched | Why::Dropped => {
                            m.latch_page(next, PageLatch::X).await.unwrap();
                            let moved =
                                if up { c.try_next() } else { c.try_prev() };
                            assert!(!moved, "{what}");
                        }
                        Why::Changed => {
                            let e = c.delete_row().await.unwrap_err();
                            assert_eq!(e.code(), DbErr::Corruption, "{what}");
                        }
                        Why::Reset => {
                            c.reset().await.unwrap();
                            c.attach_trx(&other).unwrap();
                        }
                    }
                    if let Why::Dropped = why {
                        let short = Duration::from_millis(5);
                        let r = tokio::time::timeout(short, step(&mut c, up));
                        r.await.unwrap_err();
                    }
                    m.commit().await.unwrap();
                    if !matches!(why, Why::Reset) {
                        assert_eq!(value_at(&mut c).await, wrong, "{what}");
                    }
                }
                r = step(&mut c, up).await;
            }
            assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex, "{what}");
            assert_eq!(found.len(), want.len(), "{what}");
            assert!(found == want, "{what}");
            drop(c);
            trx.rollback().await.unwrap();
            other.rollback().await.unwrap();
            db.shutdown().await.unwrap();
        }
    }
}

/// Level 1: a scan is beside a damaged page, whose row next to it has a wrong
/// key, and has to wait for it. The row that the scan is on can be gone by then.
/// It goes on with the whole damaged page.
#[rstest]
#[tokio::test]
async fn a_scan_comes_to_a_wrong_key(
    #[values("plain", "prefix", "truncated")] format: &'static str,
    #[values(true, false)] up: bool,
    #[values(0, 0xFF)] low_byte: u8,
    #[values(true, false)] is_gone: bool,
) {
    let keys = Keys::new("hash", format).await;
    let middle = keys.middle();
    let ids = keys.ids_of(if up { middle - 1 } else { middle + 1 });
    let on = if up { ids[ids.len() - 1] } else { ids[0] };
    for is_dropped in [false, true] {
        let (dir, _) = keys.damaged(!up, low_byte);
        let db = keys.start(dir.path(), "off").await;
        let e = &db.engine;
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        let later = db.begin(TrxLevel::RepeatableRead).await;
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        if up { c.first().await } else { c.last().await }.unwrap();
        while value_at(&mut c).await != value(on, 0) {
            step(&mut c, up).await.unwrap();
        }
        c.reset().await.unwrap();
        trx.hand_over().await.commit().await.unwrap();
        if is_gone {
            let trx = db.begin(TrxLevel::RepeatableRead).await;
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
            let mut key = c.clust_search_tuple_create();
            key.write_u32(0, on).unwrap();
            c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
            c.delete_row().await.unwrap();
            drop((key, c));
            trx.commit().await.unwrap();
            let sys = &e.srv().unwrap().trx_sys;
            let purged = async {
                while sys.history_len() > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(60), purged)
                .await
                .unwrap();
        }
        c.attach_trx(&later).unwrap();
        api0ahead_tests::evict(e, &keys.leaves).await;
        assert!(!if up { c.try_next() } else { c.try_prev() });
        let first = step(&mut c, up);
        let mut r = if is_dropped {
            // It is asked once, which begins to read.
            match tokio::time::timeout(Duration::ZERO, first).await {
                Ok(r) => r,
                Err(_) => step(&mut c, up).await,
            }
        } else {
            first.await
        };
        let mut found = Vec::new();
        while r.is_ok() {
            found.push(value_at(&mut c).await);
            assert!(found.len() < N as usize, "rows come again");
            r = step(&mut c, up).await;
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        let want: Vec<String> = match up {
            true => (on + 1..N).map(|id| value(id, 0)).collect(),
            false => (0..on).rev().map(|id| value(id, 0)).collect(),
        };
        assert_eq!(found.len(), want.len(), "{is_dropped}");
        assert!(found == want, "{is_dropped}");
        drop(c);
        later.commit().await.unwrap();
        db.shutdown().await.unwrap();
    }
}

/// Level 1: a page of the table is damaged. The rows on the others are read,
/// and those before the damage. Nothing writes the page.
#[rstest]
#[tokio::test]
async fn a_damaged_table_page(
    #[values("list", "record", "first", "key", "last key", "body")] what: &str,
) {
    let sound = files().await;
    let dir = copy(sound.path());
    let pages = damage(
        dir.path(),
        |_, ty, p| ty == FilPageType::Index && has_row(p, N / 2),
        |p| {
            let recs = page_get_user_recs(p).unwrap();
            match what {
                "list" => page_rec_set_next(p, recs[9], 5),
                // The lengths of its fields.
                "record" => p[recs[9] - 8..recs[9] - 6].fill(0xFF),
                "first" => p[recs[0] - 8..recs[0] - 6].fill(0xFF),
                // The record is sound, but not in its place.
                "key" => p[recs[0] + 1..recs[0] + 3].fill(0xFF),
                "last key" => {
                    let last = recs[recs.len() - 1];
                    p[last + 1..last + 3].fill(0xFF);
                }
                _ => p[60..16000].fill(0xAB),
            }
        },
    );
    assert_eq!(pages.len(), 1);
    let (file, at) = pages[0];
    let page = |dir: &Path| {
        std::fs::read(dir.join(file)).unwrap()[at..][..UNIV_PAGE_SIZE].to_vec()
    };
    let before = page(dir.path());

    let db = start(dir.path(), 0).await.unwrap();
    let (found, e) = db.scan("PRIMARY", TrxLevel::RepeatableRead).await;
    assert_eq!(e, DbErr::Corruption);
    assert!(found.len() < N as usize / 2 + 1);
    let first_lost = found.len() as u32;
    db.shutdown().await.unwrap();

    let db = start(dir.path(), 1).await.unwrap();
    let (mut found, e) = db.scan("PRIMARY", TrxLevel::RepeatableRead).await;
    if what == "body" {
        // Nothing is left of the page, not even the next one's number.
        assert_eq!(e, DbErr::Corruption);
        assert_eq!(found.len(), first_lost as usize);
        // The rows behind it are found from the other end.
        let (behind, e) =
            db.scan_to("PRIMARY", TrxLevel::RepeatableRead, false).await;
        assert_eq!(e, DbErr::Corruption);
        assert!(found.len() + behind.len() > N as usize - 60);
        assert!(behind.contains_key(&(N - 1)));
    } else {
        assert_eq!(e, DbErr::EndOfIndex);
        let lost: Vec<_> = (0..N).filter(|i| !found.contains_key(i)).collect();
        let bad = match what {
            "list" => 10,
            "record" => 9,
            "last key" => lost[0] - first_lost,
            _ => 0,
        };
        assert_eq!(lost[0], first_lost + bad);
        assert!(lost.len() < 60 && (what == "list") == (lost.len() > 1));
        let mut wrong = found.clone();
        wrong.retain(|id, v| *v != value(*id, 0));
        assert_eq!(wrong.len(), usize::from(what.ends_with("key")));
        // The rows of the other index lead to the damaged page.
        let (by_v, e) = db.scan("by_v", TrxLevel::RepeatableRead).await;
        assert_eq!(e, DbErr::EndOfIndex);
        found.retain(|id, v| *v == value(*id, 0));
        assert!(by_v == found);
        // Back and forth over the page.
        for from in [first_lost - 1, first_lost + 80] {
            db.turn(from).await;
        }
    }
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let e = db.update(&trx, first_lost + 1, "new").await.unwrap_err();
    assert_eq!(e.code(), DbErr::Corruption);
    db.update(&trx, 0, &value(0, 1)).await.unwrap();
    trx.commit().await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let e = trx.table_rename("db/t", "db/u").await.unwrap_err();
    assert_eq!(e.code(), DbErr::Error);
    trx.rollback().await.unwrap();
    db.shutdown().await.unwrap();
    assert!(page(dir.path()) == before, "the page was written");

    let db = start(sound.path(), 1).await.unwrap();
    assert!(db.table().await == rows(0));
    db.shutdown().await.unwrap();
    let db = start(sound.path(), 0).await.unwrap();
    assert!(db.table().await == rows(0));
    db.shutdown().await.unwrap();
}

/// Level 1: the log has changes of a damaged page, and an `.ibd` file can't
/// be opened. The other pages get their changes.
#[rstest]
#[tokio::test]
async fn recovery_with_damage(#[values("page", "ibd")] what: &str) {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update_all(&trx, 1).await;
    trx.commit().await.unwrap();
    db.crash().await;
    if what == "page" {
        damage(
            dir.path(),
            |_, ty, p| ty == FilPageType::Index && has_row(p, N / 2),
            |p| p[UNIV_PAGE_SIZE - 8..].fill(0xAB),
        );
    } else {
        std::os::unix::fs::symlink("none", dir.path().join("db/x.ibd"))
            .unwrap();
    }
    start(dir.path(), 0).await.err().unwrap();
    let db = start(dir.path(), 1).await.unwrap();
    let (found, e) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
    assert_eq!(e, DbErr::EndOfIndex);
    let new = found.iter().filter(|(id, v)| **v == value(**id, 1)).count();
    if what == "page" {
        assert!(new > N as usize / 2 && new < N as usize, "{new}");
        let old = found.values().filter(|v| v[6..].starts_with('0'));
        assert_eq!(new + old.count(), N as usize);
    } else {
        assert_eq!(new, N as usize);
    }
    let _ = db.shutdown().await;
}

/// Level 2: purge can't read an undo log. Without purge, a shutdown works,
/// and the history stays for the next normal start.
#[tokio::test]
async fn a_damaged_undo_log_in_the_history() {
    let sound = crashed(true).await;
    let dir = copy(sound.path());
    damage(dir.path(), inner_undo_page, garbage);
    let db = start(dir.path(), 1).await.unwrap();
    db.shutdown().await.unwrap_err();

    for dir in [&dir, &sound] {
        let db = start(dir.path(), 2).await.unwrap();
        db.recovered().await.unwrap();
        assert!(db.table().await == rows(1));
        let srv = db.engine.srv().unwrap().clone();
        let history = srv.trx_sys.history_len();
        assert!(history > 0);
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        db.insert(&trx, N, "new").await.unwrap();
        trx.commit().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(srv.trx_sys.history_len() >= history);
        drop(srv);
        db.shutdown().await.unwrap();
    }

    let db = start(sound.path(), 0).await.unwrap();
    let mut all = rows(1);
    all.insert(N, "new".into());
    assert!(db.table().await == all);
    db.shutdown().await.unwrap();
    let db = start(sound.path(), 0).await.unwrap();
    assert_eq!(db.engine.srv().unwrap().trx_sys.history_len(), 0);
    db.shutdown().await.unwrap();
}

/// Level 3: the undo log of an open transaction is damaged, so that it can't
/// be rolled back. It stays open.
#[tokio::test]
async fn a_transaction_that_cannot_be_rolled_back() {
    let sound = crashed(false).await;
    let dir = copy(sound.path());
    damage(dir.path(), inner_undo_page, garbage);
    let db = start(dir.path(), 2).await.unwrap();
    db.recovered().await.unwrap_err();
    // The rollback has undone what stands behind the damaged pages, and that
    // is in the log.
    let (left, _) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
    let first = (0..N).find(|id| left[id] == value(*id, 0)).unwrap();
    assert!(first > N / 2, "{first}");
    let mut wanted = rows(1);
    wanted.extend(rows(0).split_off(&first));
    assert!(left == wanted);
    let log = &db.engine.srv().unwrap().log;
    log.write_to(log.get_lsn(), true).await.unwrap();
    db.crash().await;
    let db = start(dir.path(), 3).await.unwrap();
    db.recovered().await.unwrap();
    let (found, e) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
    assert_eq!((found, e), (wanted, DbErr::EndOfIndex));
    db.shutdown().await.unwrap();
}

/// Level 3: an open transaction keeps its changes and its locks, others go
/// on, and the next normal start rolls it back.
#[tokio::test]
async fn an_open_transaction_stays_open() {
    let dir = crashed(false).await;
    for i in 0..2 {
        let db = start(dir.path(), 3).await.unwrap();
        db.recovered().await.unwrap();
        // Nobody takes it for committed.
        let mut all = rows(0);
        all.extend((0..i).map(|i| (N + i, "new".into())));
        assert!(db.table().await == all);
        let (found, _) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
        assert_eq!(found[&3], value(3, 1));
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        let e = db.update(&trx, 3, "new").await.unwrap_err();
        assert_eq!(e.code(), DbErr::LockWaitTimeout);
        trx.rollback().await.unwrap();
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        db.insert(&trx, N + i, "new").await.unwrap();
        trx.commit().await.unwrap();
        db.shutdown().await.unwrap();
    }
    let db = start(dir.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    let mut all = rows(0);
    all.extend([(N, "new".into()), (N + 1, "new".into())]);
    assert!(db.table().await == all);
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update(&trx, 3, &value(3, 2)).await.unwrap();
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
}

/// Level 3: the roll pointers of two rows are damaged, so their old versions
/// can't be read. A reader gets the other rows.
#[rstest]
#[tokio::test]
async fn a_damaged_roll_pointer(
    // Out of the tablespace, and to a page that has no undo log.
    #[values([0, 0x7F, 0xFF, 0xFF, 0xFF, 0, 60], [0, 0, 0, 0, 3, 0, 60])]
    pointer: [u8; 7],
) {
    let dir = crashed(false).await;
    damage(
        dir.path(),
        |_, ty, p| ty == FilPageType::Index && has_row(p, N / 2),
        |p| {
            for rec in &page_get_user_recs(p).unwrap()[3..5] {
                // After the key, in either format, and the transaction id.
                let v = p[*rec..].windows(3).position(|w| w == b"xxx");
                let at = rec + v.unwrap() - "00000-1".len() - 7;
                p[at..at + 7].copy_from_slice(&pointer);
            }
        },
    );
    let db = start(dir.path(), 3).await.unwrap();
    let (all, e) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
    assert_eq!((all.len(), e), (N as usize, DbErr::EndOfIndex));
    for index in ["PRIMARY", "by_v"] {
        let (found, e) = db.scan(index, TrxLevel::RepeatableRead).await;
        assert_eq!((found.len(), e), (N as usize - 2, DbErr::EndOfIndex));
        assert!(found.iter().all(|(id, v)| *v == value(*id, 0)));
    }
    db.shutdown().await.unwrap();
}

/// Level 1 rolls a prepared transaction back. Without it, the transaction
/// waits for a decision.
#[tokio::test]
async fn a_prepared_transaction() {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.itrx().unwrap().set_support_xa(true);
    db.update(&trx, 3, &value(3, 1)).await.unwrap();
    let xid = Xid { format_id: 1, gtrid_length: 1, ..Xid::NULL };
    trx.itrx().unwrap().prepare(xid).await.unwrap();
    db.crash().await;
    drop(trx);
    for level in [0, 1] {
        let db = start(dir.path(), level).await.unwrap();
        db.recovered().await.unwrap();
        let left = db.engine.srv().unwrap().trx_sys.trx_list();
        assert_eq!(left.is_empty(), level == 1, "{level}");
        assert!(db.table().await == rows(0));
        db.crash().await;
    }
}

/// Every change that a user can make is refused.
async fn assert_read_only(db: &Db, has_rows: bool) {
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let e = &db.engine;
    let mut refused = vec![
        db.insert(&trx, 1_000_000, "new").await,
        e.database_create("db2").await.map(drop),
        e.database_drop("db").await,
        e.table_truncate("db/t").await.map(drop),
    ];
    if has_rows {
        refused.push(db.update(&trx, 3, "new").await);
    }
    trx.schema_lock_exclusive().await.unwrap();
    refused.push(trx.table_drop("db/t").await);
    let mut s = trx.index_schema_create("by_x", "db/t").await.unwrap();
    s.add_col("v", 0).unwrap();
    refused.push(trx.index_create(&s).await.map(drop));
    let mut s = TableSchema::new("db/new", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    refused.push(trx.table_create(&s).await.map(drop));
    for (i, r) in refused.into_iter().enumerate() {
        let r = r.map_err(|e| e.code());
        assert!(matches!(r, Err(DbErr::Readonly)), "{i}");
    }
    trx.commit().await.unwrap();
}

/// Level 4: the root of the insert buffer is damaged. The rows can be read by
/// the clustered index, and no change is allowed. What is buffered comes into
/// the index at the next normal start.
#[tokio::test]
async fn a_damaged_insert_buffer() {
    const ROWS: u32 = 12_000;
    let sound = tempfile::tempdir().unwrap();
    let small = 5 << 20;
    let db = start_with(sound.path(), 0, small, true).await.unwrap();
    create(&db).await;
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    for id in 0..ROWS {
        db.insert(&trx, id, &value(id, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    assert!(!db.engine.srv().unwrap().ibuf.data().empty);
    let mode = ShutdownMode::NoIbufmergePurge;
    db.engine.shutdown(mode).await.unwrap();
    let dir = copy(sound.path());
    let root = |no, ty, p: &[u8]| {
        no == 4
            && ty == FilPageType::Index
            && page_get_index_id(p) >= DICT_IBUF_ID_MIN
    };
    // Only the checksum: a page of a table would be read at level 1.
    damage(dir.path(), root, |p| p[UNIV_PAGE_SIZE - 8..].fill(0xAB));

    let e = start(dir.path(), 3).await.err().unwrap();
    assert_eq!(e.code(), DbErr::Corruption);
    for dir in [&dir, &sound] {
        let db = start(dir.path(), 4).await.unwrap();
        let (found, e) = db.scan("PRIMARY", TrxLevel::RepeatableRead).await;
        assert_eq!((found.len(), e), (ROWS as usize, DbErr::EndOfIndex));
        // The buffered entries are missing.
        let (found, e) = db.scan("by_v", TrxLevel::RepeatableRead).await;
        assert!(found.len() < ROWS as usize);
        assert_eq!(e, DbErr::EndOfIndex);
        assert_read_only(&db, true).await;
        db.shutdown().await.unwrap();
    }
    let db = start(sound.path(), 0).await.unwrap();
    assert_eq!(db.table().await.len(), ROWS as usize);
    db.shutdown().await.unwrap();
}

/// Level 5: a page that the start needs to find the transactions is damaged.
/// Without a look at the undo logs, everybody sees all changes. The next
/// normal start of sound files rolls the open transaction back.
#[tokio::test]
async fn a_damaged_first_page_of_an_undo_log() {
    let sound = crashed(false).await;
    let dir = copy(sound.path());
    let first =
        |_, ty, p: &[u8]| ty == FilPageType::UndoLog && !is_later_undo_page(p);
    damage(dir.path(), first, garbage);
    let e = start(dir.path(), 4).await.err().unwrap();
    assert_eq!(e.code(), DbErr::Corruption);
    for dir in [&dir, &sound] {
        let db = start(dir.path(), 5).await.unwrap();
        assert!(db.table().await == rows(1));
        assert_read_only(&db, true).await;
        db.shutdown().await.unwrap();
    }
    let db = start(sound.path(), 0).await.unwrap();
    db.recovered().await.unwrap();
    assert!(db.table().await == rows(0));
    db.shutdown().await.unwrap();
}

/// Level 6: the log at the checkpoint is gone. The data files are read as
/// they are, and no file is written, so that a normal start of sound files
/// still finds what is only in the log.
#[rstest]
#[tokio::test]
async fn a_damaged_log(
    #[values(true, false)] redo_log: bool,
    #[values(true, false)] missing: bool,
) {
    let sound = files().await;
    let db = start(sound.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update(&trx, 3, &value(3, 1)).await.unwrap();
    trx.commit().await.unwrap();
    db.crash().await;
    let dir = copy(sound.path());
    for i in 0..2 {
        let file = dir.path().join(format!("ib_logfile{i}"));
        if missing {
            std::fs::remove_file(&file).unwrap();
            continue;
        }
        let mut log = std::fs::read(&file).unwrap();
        log[2048..].fill(0);
        std::fs::write(&file, log).unwrap();
    }

    if !missing {
        // (Without any log file, the start would make new ones.)
        let e = start(dir.path(), 5).await.err().unwrap();
        assert_eq!(e.code(), DbErr::Corruption);
    }
    for dir in [&dir, &sound] {
        let before = contents(dir.path());
        let db = start_with(dir.path(), 6, POOL, redo_log).await.unwrap();
        assert!(db.table().await == rows(0));
        assert_read_only(&db, true).await;
        // Not even the counter of transaction ids, which could be evicted.
        for _ in 0..1000 {
            db.begin(TrxLevel::RepeatableRead).await.commit().await.unwrap();
        }
        let pool = &db.engine.srv().unwrap().stack.pool;
        assert_eq!(pool.stats().pages_dirty, 0);
        db.shutdown().await.unwrap();
        assert!(contents(dir.path()) == before, "a file was written");
    }
    let db = start(sound.path(), 0).await.unwrap();
    let mut all = rows(0);
    all.insert(3, value(3, 1));
    assert!(db.table().await == all);
    db.shutdown().await.unwrap();
}

/// A new database has nothing to recover, so the level means nothing.
#[tokio::test]
async fn a_new_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = start(dir.path(), 6).await.unwrap();
    create(&db).await;
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.insert(&trx, 1, "new").await.unwrap();
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
    let db = start(dir.path(), 0).await.unwrap();
    assert_eq!(db.table().await.len(), 1);
    db.shutdown().await.unwrap();
}

/// `CREATE TABLE db/b (id INT UNSIGNED PRIMARY KEY, b BLOB)`, with 20 rows.
async fn files_with_blobs() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = start(dir.path(), 0).await.unwrap();
    db.engine.database_create("db").await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/b", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let mut c = db.engine.open_table("db/b", Some(&trx)).await.unwrap();
    for id in 0..20 {
        let mut t = c.clust_read_tuple_create();
        t.write_u32(0, id).unwrap();
        t.col_set_value(1, Some(&[id as u8; BLOB])).unwrap();
        c.insert_row(&t).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
    dir
}

/// The size of a value on three pages.
const BLOB: usize = 40_000;

/// Level 1: a BLOB page is damaged. Its value is read as it is, and the
/// others are right. If the page has lost its type, only its row can't be
/// read.
#[rstest]
#[tokio::test]
async fn a_damaged_blob_page(#[values("body", "header")] what: &str) {
    let dir = files_with_blobs().await;
    let file = dir.path().join("db/b.ibd");
    let mut data = std::fs::read(&file).unwrap();
    let is_blob = |p: &&mut [u8]| {
        FilHeader::of(p).page_type.get() == FilPageType::Blob as u16
    };
    let page = data.chunks_mut(UNIV_PAGE_SIZE).filter(is_blob).nth(7).unwrap();
    match what {
        "body" => page[3000..3010].fill(0xAB),
        _ => page[..38].fill(0xAB),
    }
    std::fs::write(&file, data).unwrap();

    for level in [0, 1] {
        let db = start(dir.path(), level).await.unwrap();
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        let mut c = db.engine.open_table("db/b", Some(&trx)).await.unwrap();
        let (mut good, mut bad) = (0, Vec::new());
        let mut r = c.first().await;
        while r.is_ok() {
            let mut t = c.clust_read_tuple_create();
            match c.read_row(&mut t).await {
                Ok(()) => {
                    let id = t.read_u32(0).unwrap().unwrap() as u8;
                    let b = t.col_get_value(1).unwrap().unwrap();
                    assert_eq!(b.len(), BLOB);
                    match b.iter().filter(|&&b| b != id).count() {
                        0 => good += 1,
                        n => bad.push(Ok(n)),
                    }
                }
                Err(e) => bad.push(Err(e.code())),
            }
            r = c.next().await;
        }
        assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
        let read = level == 1 && what == "body";
        let want = if read { Ok(10) } else { Err(DbErr::Corruption) };
        assert_eq!((good, bad), (19, vec![want]), "{level}");
        drop(c);
        trx.commit().await.unwrap();
        db.shutdown().await.unwrap();
    }
}

/// Level 3: a transaction that was creating a table at the crash is rolled
/// back all the same. If its undo log is damaged, it stays open, and nothing
/// can be changed.
#[rstest]
#[tokio::test]
async fn an_unfinished_create_table(#[values(false, true)] damaged: bool) {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    trx.table_create(&s).await.unwrap();
    checkpoint(&db).await;
    db.crash().await;
    drop(trx);
    if damaged {
        let sys = |_, ty, p: &[u8]| {
            // The state of the segment: active.
            ty == FilPageType::UndoLog && p[TRX_UNDO_SEG_HDR..][..2] == [0, 1]
        };
        damage(dir.path(), sys, |p| {
            // The type of the last record. The page itself is sound.
            let free = TRX_UNDO_PAGE_HDR + 4;
            let free = u16::from_be_bytes([p[free], p[free + 1]]) as usize;
            let last = u16::from_be_bytes([p[free - 2], p[free - 1]]) as usize;
            p[last + 2] = 0x0F;
            let lsn = FilHeader::of(p).lsn.get();
            buf_flush_init_for_writing(p.try_into().unwrap(), lsn, true);
        });
        start(dir.path(), 2).await.err().unwrap();
    }
    let db = start(dir.path(), 3).await.unwrap();
    let left = db.engine.srv().unwrap().trx_sys.trx_list();
    assert_eq!(left.is_empty(), !damaged);
    assert!(db.table().await == rows(0));
    if damaged {
        assert_read_only(&db, true).await;
    } else {
        assert!(db.engine.open_table("db/n", None).await.is_err());
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        db.insert(&trx, N, "new").await.unwrap();
        trx.rollback().await.unwrap();
    }
    db.shutdown().await.unwrap();
}

/// Level 1: a page of SYS_TABLES is damaged. The log says once which one.
#[rstest]
#[tokio::test]
async fn a_damaged_system_table(
    #[values(Some(0), Some(1), None)] last: Option<usize>,
) {
    let dir = files().await;
    let pages = damage(
        dir.path(),
        |_, ty, p| ty == FilPageType::Index && page_get_index_id(p) == 1,
        |p| {
            // The record of SYS_FOREIGN stays, or that of SYS_FOREIGN_COLS too.
            let recs = page_get_user_recs(p).unwrap();
            match last {
                Some(i) => page_rec_set_next(p, recs[i], 5),
                // The offsets of the fields of db/t.
                None => p[recs[2] - 14..recs[2] - 6].fill(0x55),
            }
        },
    );
    let log = tempfile::NamedTempFile::new().unwrap();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _g = tracing::subscriber::set_default(sub);
    let db = start(dir.path(), 1).await.unwrap();
    let e = db.engine.open_table("db/t", None).await.err().unwrap();
    assert_eq!(e.code(), DbErr::TableNotFound);
    db.shutdown().await.unwrap();
    let no = pages[0].1 / UNIV_PAGE_SIZE;
    let warning = format!("page {no} of SYS_TABLES is damaged");
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(text.matches(&warning).count(), 1);
}

/// Level 1: a transaction was open at the crash after DDL, and it isn't
/// rolled back because of an `.ibd` file that can't be read. The tables are
/// there as the transaction left them and can be read. But a new row would be
/// missing in an index that the next start brings back, or be lost with a
/// table whose creation it undoes. So no change is allowed until then.
#[rstest]
#[tokio::test]
async fn an_unfinished_ddl_and_an_unread_file(
    #[values(
        "drop index",
        "create index",
        "rename",
        "create table",
        "drop table",
        "truncate"
    )]
    ddl: &str,
) {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    match ddl {
        "drop index" => {
            let id = db.engine.index_get_id("db/t", "by_v").await.unwrap();
            trx.index_drop(id).await.unwrap();
        }
        "create index" => {
            let mut s = trx.index_schema_create("by_w", "db/t").await.unwrap();
            s.add_col("v", 0).unwrap();
            trx.index_create(&s).await.unwrap();
        }
        "rename" => trx.table_rename("db/t", "db/n").await.unwrap(),
        "drop table" => trx.table_drop("db/t").await.unwrap(),
        // The call without its commit.
        "truncate" => {
            let srv = db.engine.srv().unwrap();
            let ops = SrvDdl::new(srv, trx.itrx().unwrap()).await.unwrap();
            trx.mark_ddl().unwrap();
            let taken = trx.take_latch();
            let ddl = ops.ddl();
            let latch = taken.get().unwrap();
            ddl.truncate_table(latch, &ops.dtrx, b"db/t").await.unwrap();
        }
        _ => {
            let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
            s.add_u32_col("id").unwrap();
            s.add_varchar_col("v", 400).unwrap();
            trx.table_create(&s).await.unwrap();
        }
    }
    checkpoint(&db).await;
    db.crash().await;
    drop(trx);
    let unread = dir.path().join("db/x.ibd");
    std::os::unix::fs::symlink("none", &unread).unwrap();
    start(dir.path(), 0).await.err().unwrap();

    let db = start(dir.path(), 1).await.unwrap();
    if matches!(ddl, "rename" | "create table") {
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        let e = db.insert_into("db/n", &trx, N, "new").await.unwrap_err();
        assert_eq!(e.code(), DbErr::Readonly);
        let mut c = db.engine.open_table("db/n", Some(&trx)).await.unwrap();
        assert_eq!(c.first().await.is_ok(), ddl == "rename");
        drop(c);
        trx.commit().await.unwrap();
    }
    if ddl == "drop table" {
        let e = db.engine.open_table("db/t", None).await.err().unwrap();
        assert_eq!(e.code(), DbErr::TableNotFound);
    } else if ddl != "rename" {
        assert_read_only(&db, ddl != "truncate").await;
        let found = db.scan("PRIMARY", TrxLevel::RepeatableRead).await;
        let left = if ddl == "truncate" { Rows::new() } else { rows(0) };
        assert!(found == (left, DbErr::EndOfIndex));
    }
    db.shutdown().await.unwrap();

    std::fs::remove_file(&unread).unwrap();
    let db = start(dir.path(), 0).await.unwrap();
    assert!(db.table().await == rows(0));
    assert!(db.engine.open_table("db/n", None).await.is_err());
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.insert(&trx, N, "new").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(db.table().await.len(), N as usize + 1);
    db.shutdown().await.unwrap();
}

/// The files after a crash in the middle of `CREATE TABLE db/u`, which is in
/// the data files.
async fn unfinished_ddl() -> tempfile::TempDir {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/u", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    trx.table_create(&s).await.unwrap();
    checkpoint(&db).await;
    db.crash().await;
    drop(trx);
    dir
}

/// A start without a redo log.
async fn start_without_log(dir: PathBuf, io: &CrashIo) -> Result<Arc<Srv>> {
    let mut c = config_in(&dir);
    c.set_int("lock_wait_timeout", 1).unwrap();
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.pool_impl = pool_from_env();
    s.cfg.print_verbose_log = false;
    s.cfg.redo_log = false;
    Ok(Srv::startup_with_backend(s, io.backend()).await?)
}

/// The reads of a start without a redo log fail, each in its own run. It has
/// not changed the files yet, so the next start works, with and without a log.
#[rstest]
#[tokio::test]
async fn a_failed_start_without_a_redo_log(
    #[values("shut down", "open", "unfinished DDL")] before: &str,
) {
    let files = match before {
        "open" => crashed(false).await,
        "unfinished DDL" => unfinished_ddl().await,
        _ => {
            let dir = files().await;
            let db = start_with(dir.path(), 0, POOL, false).await.unwrap();
            db.shutdown().await.unwrap();
            dir
        }
    };
    let mut failed = 0;
    for n in (0..).step_by(if before == "open" { 7 } else { 1 }) {
        let dir = copy(files.path());
        let io = CrashIo::new();
        io.fail_read(n);
        let r = start_without_log(dir.path().into(), &io).await;
        if let Ok(srv) = r {
            let _ = srv.shutdown(crate::srv::SrvShutdown::Normal).await;
            if !io.read_failed() {
                break;
            }
            continue;
        }
        failed += 1;
        let r = start_with(dir.path(), 0, POOL, n % 2 == 0).await;
        let db = r.unwrap_or_else(|e| panic!("after read {n}: {e:?}"));
        db.recovered().await.unwrap();
        if n % 7 == 0 {
            assert!(db.table().await == rows(0), "after read {n}");
        }
        db.crash().await;
    }
    assert!(failed > 10);
}

/// A write of page 0 from the pool keeps the mark.
#[tokio::test]
async fn page_0_keeps_its_mark_without_a_redo_log() {
    let dir = files().await;
    let db = start_with(dir.path(), 0, POOL, false).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/u", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    checkpoint(&db).await;
    db.crash().await;
    let r = start_with(dir.path(), 0, POOL, true).await;
    assert_eq!(r.err().unwrap().code(), DbErr::Corruption);
}

/// A commit that no file has seen is lost with the process, so the files have
/// the mark when the start ends.
#[tokio::test]
async fn a_lost_commit_without_a_redo_log_is_noticed() {
    let dir = files().await;
    let db = start_with(dir.path(), 0, POOL, false).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update(&trx, 5, &value(5, 1)).await.unwrap();
    trx.commit().await.unwrap();
    db.crash().await;
    let r = start_with(dir.path(), 0, POOL, true).await;
    assert_eq!(r.err().unwrap().code(), DbErr::Corruption);
}

/// After a failed write of the log, transactions with changes can't be
/// committed. But their rollback works and says so, because it doesn't have to
/// be durable. A deadlock is still reported as one.
#[rstest]
#[tokio::test]
async fn a_rollback_after_a_failed_log(#[values(false, true)] deadlock: bool) {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let [a, b, other] = [
        db.begin(TrxLevel::RepeatableRead).await,
        db.begin(TrxLevel::RepeatableRead).await,
        db.begin(TrxLevel::RepeatableRead).await,
    ];
    db.update(&a, 5, &value(5, 1)).await.unwrap();
    db.update(&b, 6, &value(6, 1)).await.unwrap();
    db.update(&other, 7, &value(7, 1)).await.unwrap();
    db.io.fail_log(true);
    other.commit().await.unwrap_err();
    if deadlock {
        let (v5, v6) = (value(5, 2), value(6, 2));
        let r = tokio::join!(db.update(&a, 6, &v6), db.update(&b, 5, &v5));
        let mut codes = [r.0, r.1].map(|r| r.err().map(|e| e.code()));
        codes.sort_by_key(|c| c.is_some());
        assert_eq!(codes, [None, Some(DbErr::Deadlock)]);
    }
    a.rollback().await.unwrap();
    b.rollback().await.unwrap();
    let srv = db.engine.srv().unwrap();
    assert!(srv.trx_sys.trx_list().is_empty());
    assert_eq!(srv.lock_sys.n_locks(), 0);
}

/// A transaction that has only read may have seen what is lost with a failed
/// log, so its commit reports that. An engine that only has stopped changing
/// pages takes nothing away. The transaction ends in both cases.
#[rstest]
#[tokio::test]
async fn a_commit_without_changes_after_a_failure(
    #[values(false, true)] locks: bool,
    #[values(false, true)] log_fails: bool,
) {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let mut c = db.engine.open_table("db/t", Some(&trx)).await.unwrap();
    if locks {
        c.lock(LckMode::Is).await.unwrap();
        c.set_lock_mode(LckMode::S).await.unwrap();
    }
    c.first().await.unwrap();
    drop(c);
    let srv = db.engine.srv().unwrap();
    if log_fails {
        let other = db.begin(TrxLevel::RepeatableRead).await;
        db.insert(&other, 1_000_000, &value(7, 1)).await.unwrap();
        db.io.fail_log(true);
        other.commit().await.unwrap_err();
    } else {
        srv.stack.env.stop("on purpose");
    }
    let r = trx.commit().await;
    assert_eq!(r.is_err(), log_fails, "{r:?}");
    assert!(srv.trx_sys.trx_list().is_empty());
    assert_eq!(srv.lock_sys.n_locks(), 0);
}

/// As [`files`], with a table `db/big` that doesn't fit into
/// [`SMALL_POOL`].
async fn files_and_big() -> tempfile::TempDir {
    let dir = files().await;
    let db = start(dir.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    create_table(&trx, "db/big").await;
    trx.commit().await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    for id in 0..3000 {
        db.insert_into("db/big", &trx, id, &value(id, 0)).await.unwrap();
    }
    trx.commit().await.unwrap();
    db.shutdown().await.unwrap();
    dir
}

const SMALL_POOL: u64 = 64 << 14;

/// Reads both indexes of `db/big` in `trx`, so that no other pages stay in a
/// small pool.
async fn evict(db: &Db, trx: &Trx) {
    let t = db.engine.open_table("db/big", Some(trx)).await.unwrap();
    let mut c = t.open_index_using_name("by_v").await.unwrap();
    c.set_cluster_access();
    let mut row = c.clust_read_tuple_create();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut row).await.unwrap();
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err().code(), DbErr::EndOfIndex);
}

/// Whether `done` holds within 20 seconds, twice in a row.
async fn soon(done: impl Fn() -> bool) -> bool {
    let mut n = 0;
    for _ in 0..200 {
        n = if done() { n + 1 } else { 0 };
        if n == 2 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    false
}

/// The engine frees the tree of a dropped index in a transaction of its own,
/// and one read fails, also one of its commit. Nobody else can end this
/// transaction. It is undone, the index is freed later, and purge goes on.
#[tokio::test]
async fn a_freed_index_and_one_failed_read() {
    let files = files_and_big().await;
    for n in 0.. {
        let dir = copy(files.path());
        let db = start_with(dir.path(), 0, SMALL_POOL, true).await.unwrap();
        let srv = db.engine.srv().unwrap().clone();
        // Its view keeps purge from the undo logs, and its cursor the tree of
        // the dropped index.
        let old = db.begin(TrxLevel::RepeatableRead).await;
        let t = db.engine.open_table("db/t", Some(&old)).await.unwrap();
        let mut c = t.open_index_using_name("by_v").await.unwrap();
        c.first().await.unwrap();
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        trx.schema_lock_exclusive().await.unwrap();
        let id = db.engine.index_get_id("db/t", "by_v").await.unwrap();
        trx.index_drop(id).await.unwrap();
        trx.commit().await.unwrap();
        // One for each rollback segment, and so large that nobody uses the
        // first page of its undo log again. It is the newest in the history,
        // and the next commit in the segment reads it.
        for i in 1..=srv.trx_sys.rseg_ids().len() as u32 {
            let trx = db.begin(TrxLevel::RepeatableRead).await;
            for id in 0..45 {
                db.update(&trx, id, &value(id, i)).await.unwrap();
            }
            trx.commit().await.unwrap();
        }
        evict(&db, &old).await;
        db.io.fail_read(n);
        drop((c, t));
        let freed = || {
            let open = srv.trx_sys.trx_list().len();
            open == 0 && !srv.dict.has_dropped_indexes()
        };
        assert!(soon(|| db.io.read_failed() || freed()).await);
        let failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        old.rollback().await.unwrap();
        let history = || srv.trx_sys.history_len();
        let done = soon(|| {
            let open = srv.trx_sys.trx_list().len();
            open == 0 && !srv.dict.has_dropped_indexes() && history() == 0
        });
        let open = || srv.trx_sys.trx_list();
        assert!(done.await, "read {n}: {:?}, history {}", open(), history());
        drop(srv);
        db.shutdown().await.unwrap();
        if !failed {
            assert!(n > 5);
            break;
        }
    }
}

/// The creation of a table is undone, and one read fails while its file is
/// deleted. The file goes a bit later.
#[tokio::test]
async fn an_undone_table_and_one_failed_read() {
    let files = files_and_big().await;
    let mut later = 0;
    for n in 0.. {
        let dir = copy(files.path());
        let db = start_with(dir.path(), 0, SMALL_POOL, true).await.unwrap();
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        create_table(&trx, "db/n").await;
        evict(&db, &trx).await;
        db.io.fail_read(n);
        let r = trx.rollback().await;
        let failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        let left = || {
            let mut names = std::fs::read_dir(dir.path().join("db")).unwrap();
            names.any(|f| {
                let name = f.unwrap().file_name();
                name.to_str().unwrap().starts_with("#ddl")
            })
        };
        later += u32::from(r.is_ok() && left());
        assert!(soon(|| !left()).await, "read {n}: {r:?}");
        db.shutdown().await.unwrap();
        if !failed {
            break;
        }
    }
    assert!(later > 0);
}
