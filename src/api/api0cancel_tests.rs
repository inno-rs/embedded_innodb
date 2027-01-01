//! Dropped futures of the public API: whatever the await at which an
//! operation is dropped, the engine must be as if it had never started or
//! had completed.

use std::{
    collections::BTreeMap, future::poll_fn, path::Path, pin::pin,
    sync::atomic::Ordering, task::Poll, time::Duration,
};

use rstest::rstest;
use tracing::Level;

use super::{
    api0ddl::check_is_there, api0eng::srv_startup, api0lsn_tests::config_in,
    api0meet_tests as meet, *,
};
use crate::{
    btr::{
        btr0btr::{btr_page_get_next, btr_validate_index},
        btr0pcur::BtrPcur,
        btr0types::{BTR_CUR_PAGE_COMPRESS_LIMIT, BTR_SEARCH_LEAF},
    },
    buf::pool::{GetMode, LatchMode, PageGuard, ReadAhead, api::BufferPool},
    dict::dict0crea::ForeignKeySpec,
    fil::fil0types::{FILL_NULL, FilHeader},
    fsp::fsp0fsp::{
        FSEG_NOT_FULL_N_USED, FsegList, FspList, XDES_FREE_BIT, fsp_validate,
        xdes_at, xdes_get_descriptor,
    },
    fut::{
        fut0fut::{FilePages, PageLatch, waiting},
        fut0lst::{FLST_FIRST, FLST_LAST, FilAddr},
    },
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
    lock::lock0types::LockMode,
    mach::mach0data::mach_read_from_4,
    page::{
        page0page::{
            page_get_data_size, page_get_infimum_rec,
            page_get_max_insert_size_after_reorganize, page_get_n_recs,
            page_rec_get_next,
        },
        page0types::{PageWrite, set},
    },
    row::row0test::scan,
    srv::{PageFormat, Srv, srv0dict::SrvDdl},
    tests::test0event::{CommitBegins, Recorder, TrxCommitted},
    tests::{
        test0cancel::{Cut, drop_at},
        test0crash::CrashIo,
        test0fsync::FsyncCounter,
        test0logged::Logged,
        test0rules::{Plant, finds, plant},
        test0utils::full_tests,
    },
    trx::{
        trx0rseg::{TRX_RSEG, TRX_RSEG_HISTORY},
        trx0types::{TrxDictOp, TrxState as ITrxState},
        trx0undo::{page_list_addr, undo_page},
    },
};

/// `k`, `v`, and the length and the bytes of `b`.
type Row = (u32, u32, usize, u8);

/// The names of the indexes and the rows by `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Table {
    indexes: Vec<String>,
    rows: BTreeMap<u32, Row>,
}

/// `v` is a wide key, so that a page of its index has few entries.
fn wide(v: u32) -> Vec<u8> {
    format!("{v:0700}").into_bytes()
}

fn row(id: u32) -> Row {
    (id + 1000, id * 7 % 100, 900, id as u8)
}

struct Db {
    engine: Engine,
    io: CrashIo,
    dir: tempfile::TempDir,
}

/// `CREATE TABLE <name> (id INT UNSIGNED PRIMARY KEY, k INT UNSIGNED,
/// v VARBINARY(700), b BLOB, UNIQUE KEY by_k (k), KEY by_v (v))`.
fn schema(name: &str) -> TableSchema {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_u32_col("k").unwrap();
    s.add_col("v", ColType::Varbinary, ColAttr::NONE, 0, 700).unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    let mut by_k = s.add_index("by_k").unwrap();
    by_k.add_col("k", 0).unwrap();
    by_k.set_unique();
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    s
}

fn write(t: &mut Tuple, id: u32, (k, v, len, fill): Row) {
    t.write_u32(0, id).unwrap();
    t.write_u32(1, k).unwrap();
    t.col_set_value(2, Some(&wide(v))).unwrap();
    t.col_set_value(3, Some(&vec![fill; len])).unwrap();
}

async fn read(c: &mut Cursor<'_>) -> Result<(u32, Row)> {
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await?;
    let v = std::str::from_utf8(t.col_get_value(2)?.unwrap()).unwrap();
    let b = t.col_get_value(3)?.unwrap();
    assert!(b.iter().all(|x| *x == b[0]), "mixed bytes in b");
    let k = t.read_u32(1)?.unwrap();
    let row = (k, v.parse().unwrap(), b.len(), b[0]);
    Ok((t.read_u32(0)?.unwrap(), row))
}

/// Copies the files in `from`.
fn copy(from: &Path, to: &Path) {
    // Only the `cp` of Linux can keep the holes of the files.
    let sparse = cfg!(target_os = "linux").then_some("--sparse=always");
    let r = std::process::Command::new("cp")
        .arg("-R")
        .args(sparse)
        .arg(from.join("."))
        .arg(to)
        .status();
    assert!(r.unwrap().success());
}

/// A cursor for changes on row `id` of `db/t`.
async fn at<'t>(e: &Engine, trx: &'t Trx, id: u32) -> Cursor<'t> {
    let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    c
}

async fn insert(e: &Engine, trx: &Trx, id: u32, r: Row) -> Result<()> {
    let mut c = e.open_table("db/t", Some(trx)).await?;
    c.lock(LckMode::Ix).await?;
    let mut t = c.clust_read_tuple_create();
    write(&mut t, id, r);
    c.insert_row(&t).await
}

async fn update(c: &mut Cursor<'_>, new: Row) -> Result<()> {
    let (id, old) = read(c).await?;
    let mut o = c.clust_read_tuple_create();
    let mut n = c.clust_read_tuple_create();
    write(&mut o, id, old);
    write(&mut n, id, new);
    c.update_row(&o, &n).await
}

impl Db {
    /// The engine on the files in `dir`, with every I/O a `Pending`.
    async fn open(dir: tempfile::TempDir, frames: u64) -> Db {
        let db = Db::start(dir, frames, CrashIo::new(), 0).await;
        let srv = db.engine.srv().unwrap();
        srv.wait_for_recovered_rollback().await.unwrap();
        db.io.suspend();
        db
    }

    async fn start(
        dir: tempfile::TempDir,
        frames: u64,
        io: CrashIo,
        force_recovery: u32,
    ) -> Db {
        Db::start_with(dir, frames, io, force_recovery, None).await
    }

    /// [`start`](Self::start), with another `read_ahead` than the setting.
    async fn start_with(
        dir: tempfile::TempDir,
        frames: u64,
        io: CrashIo,
        force_recovery: u32,
        read_ahead: Option<ReadAhead>,
    ) -> Db {
        let mut c = config_in(dir.path());
        c.set_int("lock_wait_timeout", 5).unwrap();
        c.set_text("file_format", "Barracuda").unwrap();
        super::api0eng::settings_from_env(&mut c).unwrap();
        let mut s = srv_startup(&c, 1).unwrap();
        s.cfg.buf_pool_size = frames * 16384;
        s.cfg.print_verbose_log = false;
        s.cfg.force_recovery = force_recovery;
        s.cfg.read_ahead = read_ahead.unwrap_or(s.cfg.read_ahead);
        let srv = Srv::startup_with_backend(s, io.backend()).await.unwrap();
        c.mark_started();
        let inner = super::api0eng::EngineInner {
            config: parking_lot::Mutex::new(c).into(),
            srv: Some(srv),
        };
        Db { engine: Engine { inner: std::sync::Arc::new(inner) }, io, dir }
    }

    /// The files of a database with `db/t`, which has rows with the `ids`.
    async fn files(t: &Table) -> tempfile::TempDir {
        let db = Db::open(tempfile::tempdir().unwrap(), 512).await;
        let e = &db.engine;
        e.database_create("db").await.unwrap();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&schema("db/t")).await.unwrap();
        trx.commit().await.unwrap();
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        for (id, row) in &t.rows {
            insert(e, &trx, *id, *row).await.unwrap();
        }
        trx.commit().await.unwrap();
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        db.dir
    }

    async fn on_copy(files: &Path, frames: u64) -> Db {
        let dir = tempfile::tempdir().unwrap();
        copy(files, dir.path());
        Db::open(dir, frames).await
    }

    async fn begin(&self) -> Trx {
        self.engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
    }

    /// What is in table `name`, by every index.
    async fn table(&self, name: &str) -> Option<Table> {
        let e = &self.engine;
        let trx = self.begin().await;
        let id = match e.table_get_id(name).await {
            Ok(id) => id,
            Err(e) if e.code() == DbErr::TableNotFound => return None,
            Err(e) => panic!("{e}"),
        };
        drop(e.open_table(name, Some(&trx)).await.unwrap());
        let rt = e.srv().unwrap().row_table(id.0).unwrap();
        let mut found: Option<Table> = None;
        for i in &rt.indexes {
            let ix = i.dict.name.to_string();
            let t = e.open_table(name, Some(&trx)).await.unwrap();
            let mut c = t.open_index_using_name(&ix).await.unwrap();
            c.set_cluster_access();
            let mut rows = BTreeMap::new();
            let mut r = c.first().await;
            while r.is_ok() {
                let (id, row) = read(&mut c).await.unwrap();
                assert_eq!(rows.insert(id, row), None, "{ix}: {id} twice");
                r = c.next().await;
            }
            // A scan follows the leaves, a search the node pointers.
            // Of a large table some rows are enough, with all new ones,
            // unless this is a full run.
            let full = full_tests();
            let searched = |id: &u32| {
                full || *id <= 120 || id.is_multiple_of(10) || id % 2 == 1
            };
            for (id, (k, v, ..)) in rows.iter().filter(|r| searched(r.0)) {
                let mut key = c.sec_search_tuple_create();
                match &*ix {
                    "PRIMARY" => {
                        key = c.clust_search_tuple_create();
                        key.write_u32(0, *id).unwrap();
                    }
                    "by_k" => key.write_u32(0, *k).unwrap(),
                    _ => key.col_set_value(0, Some(&wide(*v))).unwrap(),
                }
                let found = c.moveto(&key, SrchMode::Ge).await;
                found.into_result().unwrap();
                let (_, (k2, v2, ..)) = read(&mut c).await.unwrap();
                let same = if ix == "by_k" { k2 == *k } else { v2 == *v };
                assert!(same, "{ix}: a search doesn't find {id}");
            }
            let e = r.unwrap_err().code();
            let end = matches!(e, DbErr::EndOfIndex | DbErr::RecordNotFound);
            assert!(end, "{ix}: {e:?} after {} rows", rows.len());
            match &mut found {
                None => found = Some(Table { indexes: vec![ix], rows }),
                Some(t) => {
                    let missing = differing(&t.rows, &rows);
                    assert!(missing.is_empty(), "{ix} lacks {missing:?}");
                    t.indexes.push(ix);
                }
            }
        }
        trx.commit().await.unwrap();
        found
    }

    /// Every file belongs to a table of its name.
    async fn files_have_tables(&self) {
        let Ok(dir) = std::fs::read_dir(self.dir.path().join("db")) else {
            return;
        };
        for f in dir {
            let f = f.unwrap().file_name().into_string().unwrap();
            let name = format!("db/{}", f.strip_suffix(".ibd").unwrap());
            let id = self.engine.table_get_id(&name).await;
            assert!(id.is_ok(), "{f} has no table");
        }
    }

    async fn validate(&self, name: &str) {
        let srv = self.engine.srv().unwrap();
        let Ok(id) = self.engine.table_get_id(name).await else { return };
        let rt = srv.row_table(id.0).unwrap();
        let mut io = srv.io.mtr().await.unwrap();
        for i in &rt.indexes {
            btr_validate_index(&mut io, &i.def).await.unwrap();
        }
        for space in [0, rt.clust().def.space] {
            waiting(&mut io, |io| fsp_validate(io, space)).await.unwrap();
            io.commit().await.unwrap();
        }
    }

    /// Changes every row, and takes it back.
    async fn write_all(&self, name: &str) {
        let trx = self.begin().await;
        let mut c = self.engine.open_table(name, Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        let mut r = c.first().await;
        while r.is_ok() {
            let (id, (k, v, len, fill)) = read(&mut c).await.unwrap();
            if id <= 120 || id % 10 == 0 {
                let new = (k + 10_000, v + 1, len, fill);
                update(&mut c, new).await.unwrap();
            }
            r = c.next().await;
        }
        let e = r.unwrap_err().code();
        assert!(matches!(e, DbErr::EndOfIndex | DbErr::RecordNotFound), "{e}");
        drop(c);
        trx.schema_lock_exclusive().await.unwrap();
        trx.rollback().await.unwrap();
    }

    /// After a normal restart, which purges: every index has a record for
    /// each row and no others.
    async fn count_records(&self, name: &str) {
        let srv = self.engine.srv().unwrap();
        let Ok(id) = self.engine.table_get_id(name).await else { return };
        let rt = srv.row_table(id.0).unwrap();
        let mut io = srv.io.mtr().await.unwrap();
        let mut counts = Vec::new();
        for i in &rt.indexes {
            let recs = scan(&mut io, i).await;
            assert!(recs.iter().all(|r| !r.is_deleted()), "not purged");
            counts.push(recs.len());
        }
        assert!(counts.iter().all(|n| *n == counts[0]), "{counts:?} records");
        assert!(!srv.dict.has_dropped_indexes(), "a dropped index is left");
    }

    /// Commits `trx` after an operation with a failed read. If a page had been
    /// changed before in the same mini-transaction, the engine has stopped.
    /// Then this starts it again, and `trx` is undone. Returns whether it is
    /// committed.
    async fn commit_or_restart(self, trx: Trx) -> (Db, bool) {
        if trx.commit().await.is_ok() {
            return (self, true);
        }
        let r = self.engine.shutdown(ShutdownMode::Normal).await;
        r.unwrap_err();
        (Db::open(self.dir, 512).await, false)
    }

    /// Everything that is wrong with the database, in which table `name`
    /// must be one of `allowed`.
    async fn check(
        self,
        name: &str,
        allowed: &[Option<Table>],
        crash: bool,
    ) -> Vec<String> {
        let mut bad = Vec::new();
        let srv = self.engine.srv().unwrap().clone();
        // The rollback of a dropped transaction runs in the background.
        let ended = async {
            while !srv.trx_sys.state().trx_list.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        if tokio::time::timeout(LIMIT, ended).await.is_err() {
            let n = srv.trx_sys.state().trx_list.len();
            bad.push(format!("{n} transactions left"));
        }
        let n = srv.lock_sys.n_locks();
        if n > 0 {
            bad.push(format!("{n} locks left"));
        }
        for t in srv.dict.tables_lru() {
            let n = t.shared.n_handles_opened();
            if n > 0 {
                bad.push(format!("{n} handles of {} left", t.name));
            }
        }
        for space in 0..4 {
            let n = srv.stack.env.n_reserved_extents(space);
            if n > 0 {
                bad.push(format!("{n} extents of space {space} reserved"));
            }
        }
        // A crash can leave the file of a table that didn't get finished.
        if !crash {
            part(&mut bad, "files", self.files_have_tables()).await;
        }
        let live = part(&mut bad, "read", self.table(name)).await;
        if let Some(live) = &live {
            compare(&mut bad, "", live, allowed);
        }
        part(&mut bad, "validate", self.validate(name)).await;
        if matches!(live, Some(Some(_))) {
            part(&mut bad, "write", self.write_all(name)).await;
        }
        let Db { engine, io, dir } = self;
        if crash {
            io.crash_now();
        }
        let down = async {
            let r = engine.shutdown(ShutdownMode::Normal).await;
            assert!(crash || r.is_ok(), "{r:?}");
        };
        let what = if crash { "crash" } else { "shutdown" };
        if part(&mut bad, what, down).await.is_none() {
            return bad;
        }
        drop(srv);
        let Some(db) = part(&mut bad, "restart", Db::open(dir, 512)).await
        else {
            return bad;
        };
        if let Some(t) = part(&mut bad, "reread", db.table(name)).await {
            match &live {
                Some(live) if !crash => {
                    let live = std::slice::from_ref(live);
                    compare(&mut bad, "after the restart ", &t, live)
                }
                _ => compare(&mut bad, "after the restart ", &t, allowed),
            }
        }
        part(&mut bad, "revalidate", db.validate(name)).await;
        if !crash {
            part(&mut bad, "count", db.count_records(name)).await;
        }
        let r = db.engine.shutdown(ShutdownMode::NoBufpoolFlush);
        part(&mut bad, "end", async { r.await.unwrap() }).await;
        bad
    }
}

/// More than any wait in the engine. The clock is Tokio's paused one, so
/// that it costs no time.
const LIMIT: Duration = Duration::from_secs(60);

/// Runs a part of the check, noting a panic or a timeout.
async fn part<T>(
    bad: &mut Vec<String>,
    what: &str,
    f: impl Future<Output = T>,
) -> Option<T> {
    match tokio::time::timeout(LIMIT, drop_at(f, usize::MAX)).await {
        Ok(Cut::Done(t)) => return Some(t),
        Ok(Cut::Panicked(p)) => {
            let line = p.lines().collect::<Vec<_>>().join(" ");
            bad.push(format!("{what}: {line}"));
        }
        _ => bad.push(format!("{what}: hangs")),
    }
    None
}

fn differing(a: &BTreeMap<u32, Row>, b: &BTreeMap<u32, Row>) -> Vec<u32> {
    let ids = a.keys().chain(b.keys()).filter(|id| a.get(id) != b.get(id));
    ids.copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn compare(
    bad: &mut Vec<String>,
    when: &str,
    t: &Option<Table>,
    allowed: &[Option<Table>],
) {
    if allowed.contains(t) {
        return;
    }
    let what = allowed.iter().map(|a| match (a, t) {
        (Some(a), Some(t)) if a.indexes == t.indexes => {
            format!("rows {:?}", differing(&a.rows, &t.rows))
        }
        (Some(a), Some(t)) => format!("{:?} not {:?}", t.indexes, a.indexes),
        (a, _) => format!("existence, not {}", a.is_some()),
    });
    bad.push(format!(
        "{when}differs: {}",
        what.collect::<Vec<_>>().join(" / ")
    ));
}

/// Runs one operation of a scenario up to its `n`-th `Pending`.
struct Knife {
    n: usize,
    completed: bool,
    panic: Option<String>,
}

impl Knife {
    /// The result of `f`, if it completed.
    async fn run<T>(&mut self, f: impl Future<Output = T>) -> Option<T> {
        match drop_at(f, self.n).await {
            Cut::Done(t) => {
                self.completed = true;
                return Some(t);
            }
            Cut::Dropped => {}
            // Debug builds panic if a mini-transaction is dropped after it
            // has changed a page.
            Cut::Panicked(p) => self.panic = Some(p),
        }
        None
    }
}

/// What a sweep runs on.
struct Setup {
    files: tempfile::TempDir,
    /// The table that the operation may change.
    name: &'static str,
    /// Frames of the pool. It is empty when a scenario starts.
    frames: u64,
    /// End with a crash instead of a shutdown.
    crash: bool,
    /// The first drop point.
    from: usize,
}

impl Setup {
    /// A database with `t`, and a pool that is too small for all of it.
    async fn new(t: &Table, crash: bool) -> Setup {
        let files = Db::files(t).await;
        Setup { files, name: "db/t", frames: 64, crash, from: 0 }
    }
}

/// Runs `scenario` on copies of the files, dropping its operation at the
/// first `Pending`, at the second and so on until it completes. The
/// scenario returns what the table may be afterwards. Panics if anything
/// else was found, or if there were fewer than `at_least` drop points.
async fn sweep(
    s: &Setup,
    at_least: usize,
    scenario: impl AsyncFn(&Db, &mut Knife) -> Vec<Option<Table>>,
) {
    let mut found = Vec::new();
    for n in s.from.. {
        let db = Db::on_copy(s.files.path(), s.frames).await;
        let mut knife = Knife { n, completed: false, panic: None };
        let mut bad = Vec::new();
        let r = part(&mut bad, "scenario", scenario(&db, &mut knife)).await;
        bad.extend(knife.panic.take().map(|p| format!("panic: {p}")));
        bad.extend(db.check(s.name, &r.unwrap_or_default(), s.crash).await);
        if !bad.is_empty() {
            found.push(format!("{n}: {bad:#?}"));
        }
        if knife.completed {
            let bad = found.len();
            assert!(bad == 0, "{bad} of {n} bad:\n{}", found.join("\n"));
            assert!(n >= at_least, "only {n} drop points");
            return;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Stmt {
    Insert(u32, Row),
    Update(u32, Row),
    Delete(u32),
}

impl Stmt {
    async fn run(
        self,
        db: &Db,
        trx: &Trx,
        knife: &mut Knife,
    ) -> Option<Result<()>> {
        let e = &db.engine;
        match self {
            Stmt::Insert(id, r) => {
                let mut c = e.open_table("db/t", Some(trx)).await.unwrap();
                c.lock(LckMode::Ix).await.unwrap();
                let mut t = c.clust_read_tuple_create();
                write(&mut t, id, r);
                knife.run(c.insert_row(&t)).await
            }
            Stmt::Update(id, new) => {
                let mut c = at(e, trx, id).await;
                knife.run(update(&mut c, new)).await
            }
            Stmt::Delete(id) => {
                let mut c = at(e, trx, id).await;
                knife.run(c.delete_row()).await
            }
        }
    }

    fn apply(self, t: &Table) -> Table {
        let mut t = t.clone();
        match self {
            Stmt::Insert(id, r) | Stmt::Update(id, r) => t.rows.insert(id, r),
            Stmt::Delete(id) => t.rows.remove(&id),
        };
        t
    }
}

/// Runs the whole of `stmts`, and returns the table after them.
async fn run_all(db: &Db, trx: &Trx, stmts: &[Stmt], t: &Table) -> Table {
    let mut t = t.clone();
    for s in stmts {
        let mut knife = Knife { n: usize::MAX, completed: false, panic: None };
        s.run(db, trx, &mut knife).await.unwrap().unwrap();
        t = s.apply(&t);
    }
    t
}

fn table(rows: impl Iterator<Item = (u32, Row)>) -> Table {
    Table {
        indexes: ["PRIMARY", "by_k", "by_v"].map(String::from).to_vec(),
        rows: rows.collect(),
    }
}

/// 60 rows with even ids.
fn small() -> Table {
    table((1..=60).map(|i| (i * 2, row(i * 2))))
}

/// More pages than [`Setup::new`] has frames, and an index `by_v` with
/// three levels whose pages are full.
fn deep() -> Table {
    let ids = (1..=700).map(|i| i * 2);
    table(ids.map(|id| (id, (id + 1000, id, 100, id as u8))))
}

/// 150 rows. The last page of each index has room for another row.
fn roomy() -> Table {
    let rows = deep().rows.into_iter();
    table(rows.take_while(|(id, _)| *id <= 300))
}

/// Ends `trx` after an operation that would change `old` to `new`, and
/// that was `done` or dropped. Returns what the table may be then.
async fn end(
    trx: Trx,
    commit: bool,
    done: bool,
    old: &Table,
    new: Table,
) -> Vec<Option<Table>> {
    if !commit {
        trx.rollback().await.unwrap();
        return vec![Some(old.clone())];
    }
    trx.commit().await.unwrap();
    if done { vec![Some(new)] } else { vec![Some(old.clone()), Some(new)] }
}

/// Drops `s` in a transaction that has already done `first`, and ends the
/// transaction.
async fn drop_statement(
    setup: &Setup,
    at_least: usize,
    old: &Table,
    first: &[Stmt],
    s: Stmt,
    commit: bool,
) {
    sweep(setup, at_least, async |db, knife| {
        let trx = db.begin().await;
        let some = run_all(db, &trx, first, old).await;
        let r = s.run(db, &trx, knife).await;
        r.unwrap_or(Ok(())).unwrap();
        let new = s.apply(&some);
        if commit {
            end(trx, commit, knife.completed, &some, new).await
        } else {
            end(trx, commit, knife.completed, old, new).await
        }
    })
    .await;
}

/// Changes of every kind. They split pages, and their rollback merges them.
fn many() -> Vec<Stmt> {
    let mut v: Vec<_> =
        (30..45).map(|i| Stmt::Insert(2 * i + 1, row(2 * i + 1))).collect();
    v.push(Stmt::Update(10, (5000, 99, 40_000, 9)));
    v.push(Stmt::Delete(20));
    v
}

/// Changes of [`deep`] on more pages than the pool has, so that their
/// rollback has to read.
fn scattered() -> Vec<Stmt> {
    let ids = (1..=60).map(|i| i * 22);
    ids.map(|id| Stmt::Update(id, (id + 5000, 1400 - id, 100, 9))).collect()
}

/// The first changes of a transaction, which make its undo logs.
const FIRST: [Stmt; 2] =
    [Stmt::Insert(1, (1, 1, 10, 1)), Stmt::Update(2, (2, 2, 10, 2))];

/// A statement that is dropped while it reads or writes a page is done or
/// undone as a whole, in all indexes, and the transaction can be ended
/// either way.
#[rstest]
#[case(Stmt::Insert(999, (3, 999, 20_000, 1)))]
#[case(Stmt::Update(200, (3, 999, 20_000, 1)))]
#[case(Stmt::Delete(200))]
#[tokio::test(start_paused = true)]
async fn statement_dropped_at_an_io(
    #[case] s: Stmt,
    #[values((true, false), (true, true), (false, false))] (commit, crash): (
        bool,
        bool,
    ),
) {
    let old = roomy();
    let setup = Setup::new(&old, crash).await;
    drop_statement(&setup, 2, &old, &FIRST, s, commit).await;
}

/// The statement is dropped in the middle of a mini-transaction: the
/// delete while it makes an undo log segment, the insert while it splits
/// the father of a leaf of `by_v`. The mini-transaction goes on, and no
/// extent stays reserved.
#[rstest]
#[case(small(), Stmt::Delete(60))]
#[case(deep(), Stmt::Insert(711, (1, 711, 100, 1)))]
#[tokio::test(start_paused = true)]
async fn statement_dropped_in_a_mini_transaction(
    #[case] old: Table,
    #[case] s: Stmt,
) {
    let setup = Setup { frames: 512, ..Setup::new(&old, false).await };
    drop_statement(&setup, 2, &old, &[], s, true).await;
}

/// The statement has changed the clustered index, and waits for the
/// uncommitted row 63, which has the same `k`. If it is dropped, it stops
/// at once and is undone, but not what the transaction did before. If it
/// is dropped later, while a timeout rolls back the whole transaction, the
/// commit says so.
#[rstest]
#[case(Stmt::Insert(61, (7000, 5, 900, 1)))]
#[case(Stmt::Update(60, (7000, 5, 900, 1)))]
#[tokio::test(start_paused = true)]
async fn statement_dropped_at_a_lock_wait(#[case] s: Stmt) {
    let old = small();
    let setup = Setup { frames: 512, ..Setup::new(&old, false).await };
    let ends = std::cell::RefCell::new(Vec::new());
    sweep(&setup, 1, async |db, knife| {
        // So that nothing waits for a read.
        db.table("db/t").await;
        let t1 = db.begin().await;
        let other = Stmt::Insert(63, (7000, 50, 900, 1));
        run_all(db, &t1, &[other], &old).await;
        let t2 = db.begin().await;
        let some = run_all(db, &t2, &FIRST, &old).await;
        let r = s.run(db, &t2, knife).await;
        let timeout = DbErr::LockWaitTimeout;
        if let Some(r) = r {
            assert_eq!(r.unwrap_err().code(), timeout);
        }
        let start = tokio::time::Instant::now();
        let r = t2.commit().await.map_err(|e| e.code());
        assert_eq!(start.elapsed(), Duration::ZERO);
        t1.rollback().await.unwrap();
        ends.borrow_mut().push(r);
        match r {
            Ok(()) if !knife.completed => vec![Some(some)],
            Err(e) => {
                assert_eq!((e, knife.completed), (timeout, false));
                vec![Some(old.clone())]
            }
            Ok(()) => vec![Some(old.clone())],
        }
    })
    .await;
    let ends = ends.into_inner();
    let missed = ends.iter().filter(|r| r.is_err()).count();
    assert!(ends[1].is_ok() && missed > 0, "{ends:?}");
}

/// The next statement of the transaction waits until the dropped one is
/// undone, or it would be undone with it.
#[tokio::test(start_paused = true)]
async fn next_statement_after_a_dropped_one() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    sweep(&Setup { from: 1, ..setup }, 2, async |db, knife| {
        let t1 = db.begin().await;
        let other = Stmt::Insert(63, (7000, 50, 900, 1));
        run_all(db, &t1, &[other], &old).await;
        let t2 = db.begin().await;
        let s = Stmt::Insert(61, (7000, 5, 40_000, 1));
        let start = tokio::time::Instant::now();
        s.run(db, &t2, knife).await;
        if start.elapsed() > Duration::from_secs(1) {
            // The lock wait was the drop point before, and this is the
            // rollback after its timeout.
            knife.completed = true;
            return vec![Some(old.clone())];
        }
        let next = [Stmt::Insert(75, row(75)), Stmt::Delete(60)];
        let new = run_all(db, &t2, &next, &old).await;
        t1.rollback().await.unwrap();
        end(t2, true, true, &old, new).await
    })
    .await;
}

/// So does a shutdown, and for the rollback of the transaction.
#[tokio::test(start_paused = true)]
async fn shutdown_after_a_dropped_statement() {
    let old = roomy();
    let setup = Setup::new(&old, false).await;
    let s = Stmt::Update(200, (3, 999, 20_000, 1));
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let srv = db.engine.srv().unwrap().clone();
        let mut knife = Knife { n, completed: false, panic: None };
        let trx = db.begin().await;
        s.run(&db, &trx, &mut knife).await.unwrap_or(Ok(())).unwrap();
        drop(trx);
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        assert!(srv.trx_sys.trx_list().is_empty(), "{n}");
        let db = Db::open(db.dir, 512).await;
        assert_eq!(db.table("db/t").await, Some(old.clone()), "{n}");
        db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        if knife.completed {
            assert!(n > 5, "only {n} drop points");
            return;
        }
    }
}

/// Purge is so late that a statement has to wait for ten hours
/// (transactions T-P18). It can be given up, and then it has done nothing. A
/// shutdown doesn't wait for it.
#[tokio::test(start_paused = true)]
async fn a_statement_that_waits_for_purge() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let delay = || {
        srv.trx_sys.set_max_purge_lag(1);
        let len = &srv.trx_sys.shared.rseg_history_len;
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let was = len.swap(3_600_000, relaxed);
        srv.trx_sys.compute_dml_needed_delay(0);
        len.store(was, relaxed);
        let d = Duration::from_micros(srv.trx_sys.dml_needed_delay());
        assert_eq!(d.as_secs() / 3600, 9);
    };
    let s = Stmt::Insert(61, (7000, 5, 900, 1));
    let hour = Duration::from_secs(3600);

    let trx = db.begin().await;
    delay();
    let mut knife = Knife { n: usize::MAX, completed: false, panic: None };
    let r = tokio::time::timeout(hour, s.run(&db, &trx, &mut knife)).await;
    assert!(r.is_err(), "no delay");
    // Purge has caught up, and says so once a second.
    let now = run_all(&db, &trx, &[s], &old).await;
    trx.commit().await.unwrap();
    assert_eq!(db.table("db/t").await, Some(now.clone()));

    let trx = db.begin().await;
    delay();
    let start = tokio::time::Instant::now();
    let late = Stmt::Delete(61);
    let (r, ()) = tokio::join!(late.run(&db, &trx, &mut knife), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        db.engine.clone().shutdown(ShutdownMode::Normal).await.unwrap();
        assert!(start.elapsed() < hour, "the shutdown waits");
    });
    assert!(start.elapsed() > 9 * hour, "no delay");
    r.unwrap().unwrap_err();
    drop(trx);
    let db = Db::open(db.dir, 512).await;
    assert_eq!(db.table("db/t").await, Some(now));
    db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
}

/// The savepoint rollback runs to its end, whether the transaction is
/// committed or rolled back afterwards.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_savepoint_rollback(#[values(true, false)] commit: bool) {
    let old = small();
    // From the first poll on, it can't be as if it had never been called.
    let setup = Setup { from: 1, ..Setup::new(&old, false).await };
    sweep(&setup, 2, async |db, knife| {
        let trx = db.begin().await;
        let some = run_all(db, &trx, &FIRST, &old).await;
        trx.savepoint_take(b"s").await.unwrap();
        run_all(db, &trx, &many(), &some).await;
        // With all pages in the pool, the rollback waits for nothing.
        let pool = &db.engine.srv().unwrap().stack.pool;
        pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        let r = knife.run(trx.savepoint_rollback(Some(b"s"))).await;
        r.unwrap_or(Ok(())).unwrap();
        end(trx, commit, true, &old, some).await
    })
    .await;
}

/// A savepoint rollback that fails can be repeated. If it isn't, a commit
/// gives the error and rolls back everything.
#[rstest]
#[tokio::test(start_paused = true)]
async fn failed_savepoint_rollback(
    #[values(true, false)] repeat: bool,
    #[values(true, false)] dropped: bool,
) {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let trx = db.begin().await;
    let some = run_all(&db, &trx, &FIRST, &old).await;
    trx.savepoint_take(b"s").await.unwrap();
    run_all(&db, &trx, &scattered(), &some).await;
    db.io.fail_read(0);
    let r = drop_at(
        trx.savepoint_rollback(Some(b"s")),
        if dropped { 1 } else { usize::MAX },
    )
    .await;
    match r {
        Cut::Done(r) => assert_eq!(r.unwrap_err().code(), DbErr::Error),
        r => assert!(dropped, "{r:?}"),
    }
    if repeat {
        trx.savepoint_rollback(Some(b"s")).await.unwrap();
        trx.commit().await.unwrap();
    } else {
        assert_eq!(trx.commit().await.unwrap_err().code(), DbErr::Error);
    }
    assert!(db.io.read_failed());
    let allowed = if repeat { some } else { old };
    let bad = db.check("db/t", &[Some(allowed)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// What follows a rollback that has failed in [`failed_far_back`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Commit,
    /// To the savepoint of the failed rollback, then a commit.
    AsFar,
    /// To an earlier savepoint, then a commit.
    Farther,
}

/// A rollback fails at a change from before savepoint `c`. It is that of the
/// whole transaction after a lock timeout, or one to `b`, which removes `c`.
/// A rollback to `c` has nothing left to undo, but it doesn't repair that: it
/// gives the error again, and so does a commit, which rolls back everything.
/// Only a rollback that goes as far back as the failed one allows a commit.
#[rstest]
#[case(true, After::Commit)]
#[case(false, After::Commit)]
#[case(false, After::AsFar)]
#[case(false, After::Farther)]
#[tokio::test(start_paused = true)]
async fn failed_far_back(#[case] whole: bool, #[case] after: After) {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    // The first read that fails far enough back.
    for n in (5..).step_by(5) {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        if fail_far_back(db, &old, n, whole, after).await {
            return;
        }
    }
}

/// [`failed_far_back`] with the failure of read `n`. `false` if that is too
/// early, after savepoint `c`.
async fn fail_far_back(
    db: Db,
    old: &Table,
    n: u64,
    whole: bool,
    after: After,
) -> bool {
    let t1 = db.begin().await;
    run_all(&db, &t1, &[Stmt::Insert(3, row(3))], old).await;
    let trx = db.begin().await;
    let itrx = trx.itrx().unwrap().clone();
    let at_a = run_all(&db, &trx, &FIRST[..1], old).await;
    trx.savepoint_take(b"a").await.unwrap();
    let at_b = run_all(&db, &trx, &FIRST[1..], &at_a).await;
    trx.savepoint_take(b"b").await.unwrap();
    let at_c = run_all(&db, &trx, &scattered(), &at_b).await;
    trx.savepoint_take(b"c").await.unwrap();
    let c = itrx.get_undo_no();
    run_all(&db, &trx, &[Stmt::Insert(1401, row(1401))], &at_c).await;

    let r = if whole {
        // The insert waits for t1, and the timeout rolls back everything.
        let wait = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            db.io.fail_read(n);
        };
        tokio::join!(insert(&db.engine, &trx, 3, row(3)), wait).0
    } else {
        db.io.fail_read(n);
        trx.savepoint_rollback(Some(b"b")).await
    };
    assert_eq!(r.unwrap_err().code(), DbErr::Error, "read {n}");
    let left = itrx.get_undo_no();
    assert!(left > 0);
    if left >= c {
        return false;
    }
    t1.rollback().await.unwrap();

    let r = trx.savepoint_rollback(Some(b"c")).await;
    let to_c = r.map_err(|e| e.code());
    let allowed = match after {
        After::Commit => old.clone(),
        After::AsFar => {
            trx.savepoint_rollback(Some(b"b")).await.unwrap();
            at_b
        }
        After::Farther => {
            trx.savepoint_rollback(Some(b"a")).await.unwrap();
            at_a
        }
    };
    let commit = trx.commit().await.map_err(|e| e.code());
    // In memory and after a restart.
    let bad = db.check("db/t", &[Some(allowed)], false).await;
    let error = Err(DbErr::Error);
    let c = if whole { error } else { Err(DbErr::NoSavepoint) };
    let expected = if after == After::Commit { error } else { Ok(()) };
    assert_eq!((to_c, commit, bad), (c, expected, vec![]));
    true
}

/// The rollback runs to its end, and no lock stays.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_rollback(#[values(false, true)] release: bool) {
    let old = small();
    let setup = Setup::new(&old, false).await;
    sweep(&setup, 2, async |db, knife| {
        let trx = db.begin().await;
        run_all(db, &trx, &many(), &old).await;
        let r = match release {
            true => knife.run(trx.release()).await,
            false => knife.run(trx.rollback()).await,
        };
        r.unwrap_or(Ok(())).unwrap();
        vec![Some(old.clone())]
    })
    .await;
}

/// A rollback that fails is tried once more, because nobody else can.
#[rstest]
#[tokio::test(start_paused = true)]
async fn failed_rollback(#[values(false, true)] dropped: bool) {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let trx = db.begin().await;
    run_all(&db, &trx, &scattered(), &old).await;
    db.io.fail_read(0);
    let n = if dropped { 1 } else { usize::MAX };
    match drop_at(trx.rollback(), n).await {
        Cut::Done(r) => assert_eq!(r.unwrap_err().code(), DbErr::Error),
        r => assert!(dropped, "{r:?}"),
    }
    let io = db.io.clone();
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(io.read_failed());
}

/// Begins a transaction that changes rows, or one row after it has created an
/// index if `ddl`. Then no page that can be read again is in the pool.
async fn changes_out_of_the_pool(db: &Db, ddl: bool, old: &Table) -> Trx {
    let trx = db.begin().await;
    if ddl {
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = trx.index_schema_create("by_x", "db/t").await.unwrap();
        s.add_col("v", 0).unwrap();
        trx.index_create(&s).await.unwrap();
    }
    let changes = scattered();
    let n = if ddl { 1 } else { changes.len() };
    run_all(db, &trx, &changes[..n], old).await;
    let pool = &db.engine.srv().unwrap().stack.pool;
    pool.ensure_free(508).await.unwrap();
    trx
}

/// The handle of a transaction is dropped, and the `n`-th read of its
/// rollback fails. Nobody else can end it, so it is tried again. Otherwise it
/// would keep its locks, and after a DDL nobody could do another one. If the
/// engine has stopped, the next start does it.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_dropped_transaction_and_a_failed_read(
    #[values(false, true)] ddl: bool,
) {
    let old = deep();
    let files = Db::files(&old).await;
    let (mut failed, mut again) = (0, 0);
    // There are more than a hundred reads without a DDL.
    let step = if ddl || full_tests() { 1 } else { 23 };
    for n in (0..).step_by(step) {
        let db = Db::on_copy(files.path(), 512).await;
        let trx = changes_out_of_the_pool(&db, ddl, &old).await;
        db.io.fail_read(n);
        drop(trx);
        let srv = db.engine.srv().unwrap().clone();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let read_failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        let stopped = srv.stack.env.has_stopped();
        drop(srv);
        let db = if stopped {
            let r = db.engine.shutdown(ShutdownMode::Normal).await;
            r.unwrap_err();
            Db::open(db.dir, 512).await
        } else {
            again += u32::from(read_failed);
            db
        };
        let bad = db.check("db/t", &[Some(old.clone())], false).await;
        assert!(bad.is_empty(), "{n}: {bad:#?}");
        if !read_failed {
            break;
        }
        failed += 1;
    }
    println!("{failed} reads, {again} times again");
    assert!(again > 3, "{again} of {failed}");
}

/// Whether an index of cached table `name` has no tree any more.
async fn has_a_freed_tree(db: &Db, name: &str) -> bool {
    let srv = db.engine.srv().unwrap();
    let t = srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    let mut freed = false;
    for i in &t.indexes {
        let x =
            waiting(&mut io, |io| xdes_get_descriptor(io, i.space, i.page))
                .await
                .unwrap();
        let is_free = waiting(&mut io, |io| {
            let x = xdes_at(io, i.space, x.unwrap())?;
            Ok(x.bit(XDES_FREE_BIT, i.page as usize % 64))
        });
        freed |= is_free.await.unwrap();
    }
    io.commit().await.unwrap();
    freed
}

/// A dropped transaction can't be rolled back at once, because a read fails.
/// Before the second try, others can open tables. They don't see a half undone
/// DDL: a dropped or renamed table isn't found, and purge doesn't use the tree
/// of an index that is already freed. The constraint of the table still holds.
#[rstest]
#[tokio::test(start_paused = true)]
async fn others_go_on_before_the_second_try(
    #[values(
        "rows",
        "create",
        "create index",
        "rename",
        "drop",
        "drop index"
    )]
    what: &str,
    #[values(false, true)] latched: bool,
) {
    let old = deep();
    let db = Db::open(Db::files(&old).await, 512).await;
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/other")).await.unwrap();
    trx.commit().await.unwrap();
    let trx = db.begin().await;
    let mut c = db.engine.open_table("db/other", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut t = c.clust_read_tuple_create();
    write(&mut t, 2, row(2));
    c.insert_row(&t).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
    // `db/t.id` refers to `db/other.id`. Of its rows, only 2 has a parent.
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    {
        let srv = db.engine.srv().unwrap();
        let ops = SrvDdl::new(srv, trx.itrx().unwrap()).await.unwrap();
        let latch = trx.take_latch();
        let latch = latch.get().unwrap();
        let specs = [ForeignKeySpec::new(&["id"], "other", &["id"])];
        let ddl = ops.ddl();
        ddl.add_foreign_constraints(latch, &ops.dtrx, b"db/t", &specs)
            .await
            .unwrap();
    }
    trx.commit().await.unwrap();
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    let files = db.dir;

    let mut pauses = 0;
    let step = if what == "rows" && !full_tests() { 23 } else { 1 };
    for n in (0..).step_by(step) {
        let db = Db::on_copy(files.path(), 512).await;
        let e = &db.engine;
        // Keeps the next changes from being purged.
        let reader = db.begin().await;
        let mut c = e.open_table("db/t", Some(&reader)).await.unwrap();
        c.first().await.unwrap();
        drop(c);
        let trx = db.begin().await;
        let changes = [Stmt::Update(200, (3, 999, 100, 1)), Stmt::Delete(300)];
        let now = run_all(&db, &trx, &changes, &old).await;
        trx.commit().await.unwrap();

        let trx = db.begin().await;
        if latched || what != "rows" {
            trx.schema_lock_exclusive().await.unwrap();
        }
        match what {
            "rows" => drop(run_all(&db, &trx, &scattered(), &now).await),
            _ => ddl(&trx, what).await.unwrap(),
        }
        if !latched && what != "rows" {
            trx.schema_unlock().await.unwrap();
        }
        let srv = e.srv().unwrap().clone();
        srv.stack.pool.ensure_free(508).await.unwrap();
        let id = trx.itrx().unwrap().id();
        db.io.fail_read(n);
        drop(trx);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let read_failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        if srv.stack.env.has_stopped() {
            drop((reader, srv));
            db.engine.shutdown(ShutdownMode::Normal).await.unwrap_err();
            continue;
        }
        if srv.trx_sys.trx_is_active(id) {
            assert!(read_failed);
            pauses += 1;
            let open = async |name| {
                let open = e.open_table(name, None);
                let r = tokio::time::timeout(LIMIT / 600, open).await;
                r.expect("waits for the rollback").map(drop)
            };
            open("db/other").await.unwrap();
            let r = open("db/t").await.map_err(|e| e.code());
            match what {
                "rename" | "drop" => assert!(
                    matches!(r, Ok(()) | Err(DbErr::TableNotFound)),
                    "{n}: {r:?}"
                ),
                _ => assert_eq!(r, Ok(()), "{n}"),
            }
            let r = open("db/n").await.map_err(|e| e.code());
            assert_eq!(r, Err(DbErr::TableNotFound), "{n}");
            if what == "create index" {
                assert!(!has_a_freed_tree(&db, "db/t").await, "{n}");
            }
            // A DROP has a lock on the parent, and a DROP INDEX on `db/t`.
            let delete = async {
                let trx = db.begin().await;
                let mut c = e.open_table("db/other", Some(&trx)).await?;
                c.lock(LckMode::Ix).await?;
                c.set_lock_mode(LckMode::X).await?;
                c.first().await?;
                c.delete_row().await
            };
            match tokio::time::timeout(LIMIT / 600, delete).await {
                Err(_) => assert!(what.starts_with("drop"), "{n}: waits"),
                Ok(r) => {
                    let e = r.unwrap_err().code();
                    assert_eq!(e, DbErr::RowIsReferenced, "{n}");
                }
            }
            reader.commit().await.unwrap();
            let mut purger = srv.row_env().purger();
            let purge = srv.purge.run_until_idle(&mut purger);
            let r = tokio::time::timeout(LIMIT / 600, purge).await;
            r.expect("waits for the rollback").unwrap();
            assert!(srv.trx_sys.trx_is_active(id), "{n}: too late");
        } else {
            reader.commit().await.unwrap();
        }
        drop(srv);
        if what == "create" {
            // If its deletion fails, the file is deleted a second later.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let bad = db.check("db/t", &[Some(now)], false).await;
        assert!(bad.is_empty(), "{n}: {bad:#?}");
        if !read_failed {
            break;
        }
    }
    println!("{pauses} pauses");
    assert!(pauses > 1, "{pauses}");
}

/// The rollback of a dropped transaction needs a page that is damaged for
/// good. It isn't tried for ever: it stays open, also when the page is whole
/// again, until the next start.
#[tokio::test(start_paused = true)]
async fn a_dropped_transaction_and_a_damaged_page() {
    let old = deep();
    let db = Db::on_copy(Db::files(&old).await.path(), 512).await;
    let trx = changes_out_of_the_pool(&db, false, &old).await;
    let file = db.dir.path().join("db/t.ibd");
    let whole = std::fs::read(&file).unwrap();
    let mut damaged = whole.clone();
    // Behind the file space pages.
    for page in damaged.chunks_mut(UNIV_PAGE_SIZE).skip(3) {
        page[1000..2000].fill(0xAB);
    }
    std::fs::write(&file, damaged).unwrap();
    drop(trx);
    tokio::time::sleep(LIMIT).await;
    std::fs::write(&file, whole).unwrap();
    tokio::time::sleep(10 * LIMIT).await;
    let srv = db.engine.srv().unwrap().clone();
    assert!(!srv.stack.env.has_stopped());
    assert_eq!(srv.trx_sys.trx_list().len(), 1);
    drop(srv);
    let _ = db.engine.shutdown(ShutdownMode::Normal).await;

    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The rollback of an internal transaction fails, too. It goes on in the
/// background, and only then the work may be tried again.
#[tokio::test(start_paused = true)]
async fn an_internal_transaction_and_a_failed_read() {
    let old = deep();
    let db = Db::on_copy(Db::files(&old).await.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let trx = changes_out_of_the_pool(&db, false, &old).await;
    db.io.fail_read(0);
    let undone =
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (u, order) = (undone.clone(), std::sync::atomic::Ordering::SeqCst);
    let undone_now = move || u.store(true, order);
    assert!(!srv.undo_internal(trx.itrx().unwrap(), undone_now).await);
    assert!(!undone.load(order) && srv.trx_sys.trx_list().len() == 1);
    tokio::time::sleep(LIMIT).await;
    assert!(undone.load(order));
    drop((srv, trx));
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A dropped table is freed, or the directory of its database. The commit of
/// that fails, and so does the rollback. It goes on in the background, and only
/// then the next try may begin, which frees everything.
#[rstest]
#[tokio::test(start_paused = true)]
async fn the_end_of_a_drop_and_its_rollback_fail(
    #[values(false, true)] directory: bool,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let db = Db::open(tempfile::tempdir().unwrap(), 512).await;
    let e = &db.engine;
    meet::create(e, "db/x", false, 10).await;
    let srv = e.srv().unwrap().clone();
    let n_left = async || {
        let g = srv.dict.mutex_enter().await;
        srv.loader().dropped_indexes(&g).await.unwrap().len()
    };
    let open = e.open_table("db/x", None).await.unwrap();
    e.database_drop("db").await.unwrap();
    let n = n_left().await;
    assert!(n > 1);
    drop(open);
    // The directory is the last.
    let mut skip = if directory { n - 1 } else { 0 };
    let pause = events.pause_at(move |c: &CommitBegins| {
        let is_it = !c.has_pages && skip == 0;
        skip = skip.saturating_sub(usize::from(!c.has_pages));
        is_it
    });
    let fail = async {
        let stopped = pause.reached().await;
        srv.stack.pool.ensure_free(508).await.unwrap();
        db.io.fail_all_reads(true);
        drop(stopped);
    };
    let _ = tokio::join!(srv.free_dropped_indexes(true), fail);
    db.io.fail_all_reads(false);
    // It isn't rolled back yet. This would find nothing, and forget it.
    assert_eq!(srv.trx_sys.trx_list().len(), 1);
    srv.free_dropped_indexes(true).await.unwrap();
    assert_eq!(srv.trx_sys.trx_list().len(), 1);
    tokio::time::sleep(LIMIT).await;
    assert_eq!(srv.trx_sys.trx_list().len(), 0);
    assert_eq!(n_left().await, 0);
    assert!(!db.dir.path().join("db").exists());
    meet::create(e, "db/x", false, 5).await;
    drop(srv);
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A DDL on the child table of a foreign key is rolled back, and the `n`-th
/// read of the reload fails, or from there on all reads of SYS_FOREIGN. The
/// parent never loses its constraint. If one read fails, the second try loads
/// the child again; otherwise the transaction stays open until the next start.
/// Both tables are open meanwhile. Returns whether a read failed.
async fn undone_ddl_of_a_child(
    files: &Path,
    rename: bool,
    lasting: bool,
    n: u64,
) -> bool {
    let db = Db::on_copy(files, 64).await;
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    let open = [
        e.open_table("db/p", None).await.unwrap(),
        e.open_table("db/c", None).await.unwrap(),
    ];
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    if rename {
        trx.table_rename("db/c", "db/new").await.unwrap();
    } else {
        let mut s = trx.index_schema_create("new", "db/c").await.unwrap();
        s.add_col("b", 0).unwrap();
        trx.index_create(&s).await.unwrap();
    }
    srv.stack.pool.ensure_free(60).await.unwrap();
    if lasting {
        let t = srv.dict.table_check_if_in_cache(b"SYS_FOREIGN").unwrap();
        db.io.fail_reads_of(Some(t.indexes[n as usize].page));
    } else {
        db.io.fail_read(n);
    }
    let r = trx.rollback().await;
    // The second try runs in the background.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let failed = if lasting { r.is_err() } else { db.io.read_failed() };
    db.io.fail_read(u64::MAX);
    db.io.fail_reads_of(None);

    let delete = async |db: &Db| {
        let trx = db.begin().await;
        let r = meet::delete(&db.engine, &trx, "db/p", 5).await;
        trx.rollback().await.unwrap();
        r.unwrap_err().code()
    };
    let error = delete(&db).await;
    assert_eq!(error, DbErr::RowIsReferenced, "{n}");
    if !lasting || !failed {
        for name in ["db/p", "db/c"] {
            let t = srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
            assert_eq!(t.shared.n_handles_opened(), 1, "{n}: {name}");
            assert_eq!(t.indexes.len(), 2, "{n}: {name}");
        }
        assert!(e.table_get_id("db/new").await.is_err(), "{n}");
    }
    drop(open);
    drop(srv);
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    let db = Db::open(db.dir, 512).await;
    assert_eq!(delete(&db).await, DbErr::RowIsReferenced, "{n}, restarted");
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    failed
}

async fn undone_ddls_of_a_child(rename: bool, lasting: bool) {
    let db = Db::open(tempfile::tempdir().unwrap(), 512).await;
    let e = &db.engine;
    for name in ["db/p", "db/c"] {
        meet::create(e, name, false, 10).await;
    }
    meet::restrict(e, "db/c").await;
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    let mut n_failed = 0;
    // SYS_FOREIGN has three indexes.
    for n in 0..if lasting { 3 } else { u64::MAX } {
        if undone_ddl_of_a_child(db.dir.path(), rename, lasting, n).await {
            n_failed += 1;
        } else if !lasting {
            break;
        }
    }
    assert!(n_failed >= if lasting { 1 } else { 5 }, "{n_failed}");
}

/// The rollback of a CREATE INDEX fails for good when it has freed the tree,
/// and another table gets the pages. Nobody may look into the tree any more:
/// purge, which has older changes of the table left, readers, or writers.
async fn undone_index_whose_reload_fails() {
    let db = Db::open(tempfile::tempdir().unwrap(), 512).await;
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    // All tables share the system tablespace.
    e.cfg_set("file_per_table", CfgValue::Bool(false)).unwrap();
    e.database_create("db").await.unwrap();
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    for name in ["db/t", "db/o"] {
        trx.table_create(&schema(name)).await.unwrap();
    }
    trx.commit().await.unwrap();
    let trx = db.begin().await;
    let old = small();
    for (id, r) in &old.rows {
        insert(e, &trx, *id, *r).await.unwrap();
    }
    trx.commit().await.unwrap();

    // Purge has to wait for the reader.
    let reader = db.begin().await;
    e.open_table("db/t", Some(&reader)).await.unwrap().first().await.unwrap();
    let trx = db.begin().await;
    let new = run_all(&db, &trx, &[Stmt::Delete(20), Stmt::Delete(60)], &old);
    let new = new.await;
    trx.commit().await.unwrap();

    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut i = trx.index_schema_create("new", "db/t").await.unwrap();
    i.add_col("k", 0).unwrap();
    trx.index_create(&i).await.unwrap();
    let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
    let index = t.index_on_name(b"new").unwrap().clone();
    srv.stack.pool.ensure_free(508).await.unwrap();
    let sys = srv.dict.table_check_if_in_cache(b"SYS_FOREIGN").unwrap();
    db.io.fail_reads_of(Some(sys.indexes[1].page));
    // Else the latch stays with the rollback, which is tried again.
    trx.schema_unlock().await.unwrap();
    trx.rollback().await.unwrap_err();

    let root = PageId { space_id: index.space, page_no: index.page };
    let index_at_root = async || {
        let page =
            srv.stack.pool.get(root, LatchMode::Shared, GetMode::Always);
        let page = page.await.unwrap().unwrap();
        u64::from_be_bytes(page.as_ref()[66..74].try_into().unwrap())
    };
    let trx = db.begin().await;
    let mut c = e.open_table("db/o", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    for id in 1..400 {
        let mut t = c.clust_read_tuple_create();
        write(&mut t, id, row(id));
        c.insert_row(&t).await.unwrap();
    }
    drop(c);
    trx.commit().await.unwrap();
    assert_ne!(index_at_root().await, index.id, "the page isn't used again");

    let trx = db.begin().await;
    let r = insert(e, &trx, 999, row(999)).await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    let c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let r = c.open_index_using_name("new").await.map(|_| ());
    assert_eq!(r.unwrap_err().code(), DbErr::TableNotFound);
    drop(c);
    trx.rollback().await.unwrap();

    drop(reader);
    let mut left = 1;
    for _ in 0..60 {
        srv.wake_purge();
        tokio::time::sleep(Duration::from_secs(1)).await;
        left = srv.trx_sys.history_len();
        if left == 0 {
            break;
        }
    }
    db.validate("db/o").await;
    assert_eq!(db.table("db/o").await.unwrap().rows.len(), 399);
    drop(srv);
    let end = db.engine.shutdown(ShutdownMode::Normal).await;
    assert!(left == 0 && end.is_ok(), "{left} logs left, {end:?}");
    db.io.fail_reads_of(None);
    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(new)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn nobody_looks_into_the_tree_of_an_undone_index() {
    finds(Plant::UndoneIndexCached, undone_index_whose_reload_fails);
}

/// The planted mistake only shows if the reads fail for longer: loading the
/// parent loads the child once more. The undo of a RENAME reads SYS_FOREIGN
/// itself, and fails before the reload.
#[rstest]
fn a_failed_reload_loses_no_constraint(
    #[values(false, true)] rename: bool,
    #[values(false, true)] lasting: bool,
) {
    let run = || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().start_paused(true).build().unwrap();
        rt.block_on(undone_ddls_of_a_child(rename, lasting));
    };
    run();
    if lasting && !rename {
        plant(Some(Plant::EveryErrorIsDamage));
        let r = std::panic::catch_unwind(run);
        plant(None);
        assert!(r.is_err());
    }
}

/// Pages that nobody else uses, in all frames that are free.
async fn all_frames(db: &Db) -> Vec<Option<PageGuard<'_>>> {
    let (mut held, pool) = (Vec::new(), &db.engine.srv().unwrap().stack.pool);
    for page_no in 400.. {
        let page = PageId { space_id: 0, page_no };
        match pool.get(page, LatchMode::Shared, GetMode::Always).await {
            Ok(p) => held.push(p),
            Err(e) => {
                assert_eq!(e, crate::innodb::innodb0types::DbErr::OutOfMemory);
                break;
            }
        }
    }
    held
}

/// The pool has no free frame while rollback, purge or a foreign key check
/// needs a table that isn't in the cache. That isn't a missing table, also not
/// with `force_recovery`, which leaves out damaged ones.
async fn table_without_a_free_frame(force: u32) {
    let db = Db::start(Db::files(&deep()).await, 64, CrashIo::new(), force);
    let db = db.await;
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap().0;
    srv.dict.table_remove_from_cache(id).unwrap();
    let dict = srv.row_env().dict.clone().unwrap();
    let trx = srv.trx_sys.trx_allocate();
    let held = all_frames(&db).await;
    let undo = dict.table_of_undo(None, id).await;
    let check = dict.table_get(&trx, b"db/t").await;
    drop(held);
    assert!(undo.is_err() && check.is_err(), "{undo:?}, {check:?}");
    dict.table_of_undo(None, id).await.unwrap().unwrap();
}

#[rstest]
fn a_full_pool_hides_no_table(#[values(0, 1)] force: u32) {
    let run = || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().start_paused(true).build().unwrap();
        rt.block_on(table_without_a_free_frame(force));
    };
    run();
    plant(Some(Plant::EveryErrorIsDamage));
    let r = std::panic::catch_unwind(run);
    plant(None);
    assert!(r.is_err());
}

/// The commit runs to its end, also if it is dropped before it has its pages.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_commit(#[values(false, true)] waits: bool) {
    let events = Recorder::default();
    let _listening = events.listen();
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let trx = db.begin().await;
    let new = run_all(&db, &trx, &[Stmt::Delete(60)], &old).await;
    if waits {
        let pause = events.pause_at(|c: &CommitBegins| !c.has_pages);
        plant(Some(Plant::CommitsWait));
        assert_eq!(drop_at(trx.commit(), 1).await, Cut::Dropped);
        drop(pause.reached().await);
        plant(None);
    } else {
        assert_eq!(drop_at(trx.commit(), 1).await, Cut::Dropped);
    }
    let bad = db.check("db/t", &[Some(new)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A trim whose caller drops it runs to its end, or half of a change stays
/// in the pages (trx T-P10). It has to read, and it frees a large value.
#[tokio::test(start_paused = true)]
async fn dropped_trim() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    sweep(&setup, 3, async |db, knife| {
        let e = &db.engine;
        e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
        let mut now = old.clone();
        for stmts in [many(), vec![Stmt::Delete(10)]] {
            let trx = db.begin().await;
            now = run_all(db, &trx, &stmts, &now).await;
            trx.commit().await.unwrap();
        }
        // Other pages come into the pool, so that the trim has to read.
        for first in [400, 500] {
            let mut io = e.srv().unwrap().io.mtr().await.unwrap();
            for page_no in first..first + 50 {
                let page = PageId { space_id: 0, page_no };
                io.latch_page(page, PageLatch::S).await.unwrap();
            }
            io.commit().await.unwrap();
        }
        let lsn = e.current_lsn().unwrap();
        knife.run(e.trim_history(lsn)).await.unwrap_or(Ok(0)).unwrap();
        // Takes turns with the dropped one.
        e.trim_history(lsn).await.unwrap();
        let left = e.srv().unwrap().trx_sys.history_len();
        assert!(left < 3, "{left} logs left");
        vec![Some(now)]
    })
    .await;
}

/// Every 256th transaction id is written to a page. If the first change or
/// lock is dropped while it waits for another such write, the next one waits
/// for it again. Without a next one the transaction ends.
#[tokio::test(start_paused = true)]
async fn dropped_first_statement() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let sys = &srv.trx_sys;
    let writes = sys.shared.flush_lock.lock().await;
    // Until then an earlier write is enough.
    while sys.is_reserved(sys.max_trx_id()) {
        drop_at(sys.new_trx_id(), 1).await;
    }
    let trx = db.begin().await;
    let t = trx.itrx().unwrap();
    for _ in 0..2 {
        let first = drop_at(t.start_if_not_started(), 1).await;
        assert!(matches!(first, Cut::Dropped));
        assert_eq!(srv.trx_sys.state().trx_list.len(), 1);
    }
    drop(trx);
    drop(writes);
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// *Transactions T-R15:* a transaction in the past never has an id, so its
/// begin doesn't wait for such a write after it has opened its view.
#[tokio::test(start_paused = true)]
async fn a_begin_in_the_past_takes_no_id() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    e.set_history_retention(HistoryRetention::UntilTrimmed).unwrap();
    let lsn = e.current_lsn().unwrap();
    let max = srv.trx_sys.max_trx_id();
    let n_views = srv.trx_sys.n_read_views();
    let past = e.trx_begin_at_lsn(lsn).await.unwrap();
    assert_eq!(srv.trx_sys.n_read_views(), n_views + 1);
    drop(past);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(srv.trx_sys.max_trx_id(), max);
    assert_eq!(srv.trx_sys.n_read_views(), n_views, "a view is left");
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Before a transaction uses its id, the next start must know not to give it
/// out again. If the write for that fails, the next statement repeats it.
#[tokio::test(start_paused = true)]
async fn a_failed_write_of_the_largest_id_is_repeated() {
    let setup = Setup::new(&small(), false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let sys = &srv.trx_sys;
    let page = crate::trx::trx0sys::TRX_SYS_PAGE_NO;
    // Until then an earlier write is enough.
    while sys.is_reserved(sys.max_trx_id()) {
        // Only clean pages leave the pool.
        let pool = &srv.stack.pool;
        srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
        pool.ensure_free(512).await.unwrap();
        db.io.fail_read_of(page);
        let _ = sys.new_trx_id().await;
    }
    let trx = db.begin().await;
    let t = trx.itrx().unwrap();
    db.io.fail_read_of(page);
    t.start_if_not_started().await.unwrap_err();
    let id = t.id();
    assert!(!sys.is_reserved(id));
    t.start_if_not_started().await.unwrap();
    assert!(t.id() == id && sys.is_reserved(id));
    trx.commit().await.unwrap();
}

/// If the next start could give out the number of a commit again, the highest
/// id is written first. The rollback segment is free meanwhile.
#[tokio::test(start_paused = true)]
async fn a_commit_that_writes_the_largest_id_has_no_segment() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let sys = &srv.trx_sys;
    let trx = db.begin().await;
    let mut c = db.engine.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    c.delete_row().await.unwrap();
    drop(c);
    let no = sys.shared.reserved_trx_ids.load(Ordering::SeqCst);
    sys.state().max_trx_id = no;
    let writes = sys.shared.flush_lock.lock().await;
    let mut commit = pin!(trx.commit());
    let wait = tokio::time::timeout(Duration::from_secs(1), &mut commit);
    assert!(wait.await.is_err(), "it doesn't write the id");
    for id in sys.rseg_ids() {
        assert!(sys.rseg(*id).unwrap().try_lock().is_some(), "{id}");
    }
    assert_eq!(sys.max_trx_id(), no);
    drop(writes);
    commit.await.unwrap();
    assert!(sys.max_trx_id() > no && sys.is_reserved(no));
}

/// What the first read fails for in [`undo_segments_after_a_failed_read`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum Segment {
    /// The first change makes an undo segment.
    New,
    /// It takes a cached one.
    Cached,
    /// A later change adds a page.
    Grows,
}

/// *Transactions T-C17 and T-C18, between N11:* a transaction makes an undo
/// segment, takes a cached one, or adds a page, and the `n`-th read of that
/// fails. Afterwards the rollback segment is in memory what it is in its
/// pages, or the engine has stopped.
#[rstest]
#[tokio::test(start_paused = true)]
async fn undo_segments_after_a_failed_read(
    #[values(Segment::New, Segment::Cached, Segment::Grows)] segment: Segment,
) {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let new_row = |id| (id, (id + 100_000, id, 10, 1));
    let (mut failed, mut bad) = (0, Vec::new());
    // That one takes longer.
    let step = if segment == Segment::Grows { 3 } else { 1 };
    for n in (0..).step_by(step) {
        let db = Db::on_copy(setup.files.path(), 512).await;
        let srv = db.engine.srv().unwrap().clone();
        let trx = loop {
            let trx = db.begin().await;
            trx.itrx().unwrap().start_if_not_started().await.unwrap();
            let rseg = srv.trx_sys.rseg(rseg_of(&trx)).unwrap().lock();
            let cached = !rseg.insert_undo_cached.is_empty();
            drop(rseg);
            if cached == (segment == Segment::Cached) {
                break trx;
            }
            if !cached {
                let (id, row) = new_row(1000);
                insert(&db.engine, &trx, id, row).await.unwrap();
            }
            trx.rollback().await.unwrap();
        };
        let mut now = old.clone();
        let mut ids = 1000..;
        if segment == Segment::Grows {
            // Its first page is nearly full.
            for (id, row) in ids.by_ref().take(700).map(new_row) {
                insert(&db.engine, &trx, id, row).await.unwrap();
                now.rows.insert(id, row);
            }
        }
        let n_pages = undo_pages(&trx).await;
        let rseg = rseg_of(&trx);
        srv.stack.pool.ensure_free(508).await.unwrap();
        db.io.fail_read(n);
        let mut r = Ok(());
        for (id, row) in ids.take(700).map(new_row) {
            r = insert(&db.engine, &trx, id, row).await;
            if r.is_err() {
                break;
            }
            now.rows.insert(id, row);
            if undo_pages(&trx).await > n_pages {
                break;
            }
        }
        let read_failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        assert!(r.is_ok() || read_failed, "{n}: {r:?}");
        failed += u32::from(read_failed);
        let (db, committed) = if trx.commit().await.is_ok() {
            (db, true)
        } else {
            let _ = db.engine.shutdown(ShutdownMode::Normal).await;
            (Db::open(db.dir, 512).await, false)
        };
        let now = if committed { now } else { old.clone() };
        let srv = db.engine.srv().unwrap().clone();
        let fits = rseg_fits_its_pages(&srv, rseg).await;
        bad.extend(fits.err().map(|e| format!("{n}: {e}")));
        drop(srv);
        let b = db.check("db/t", &[Some(now)], false).await;
        bad.extend(b.into_iter().map(|b| format!("{n}: {b}")));
        if !read_failed {
            break;
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(failed > 3, "only {failed} reads");
}

/// *Between N11:* a rollback frees pages of the undo log, and the read of one
/// of its pages fails. Usually the
/// rollback has just used them, so this calls what frees them on a cold pool.
/// Nothing has changed then, so the engine goes on. The transaction can be
/// rolled back, and the rollback segment fits its pages.
#[tokio::test(start_paused = true)]
async fn an_undo_log_shrinks_and_a_read_fails() {
    use crate::trx::trx0roll::truncate_undo_to;

    let old = small();
    let setup = Setup::new(&old, false).await;
    let new_row = |id| (id, (id + 100_000, id, 10, 1));
    let mut n_failed = 0;
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), 512).await;
        let srv = db.engine.srv().unwrap().clone();
        let trx = db.begin().await;
        for (id, row) in (1000..4000).map(new_row) {
            insert(&db.engine, &trx, id, row).await.unwrap();
        }
        let pages = pages_of_undo_log(&srv, &trx).await;
        assert!(pages.len() > 2);
        let Some(page_no) = pages.get(n) else { break };
        let id = rseg_of(&trx);
        srv.stack.pool.ensure_free(508).await.unwrap();
        db.io.fail_read_of(*page_no);
        {
            // After a change, an error stops the engine.
            let r = truncate_undo_to(&srv.trx_sys, trx.itrx().unwrap(), 0);
            let r = r.await;
            assert!(r.is_err() && db.io.read_of_failed(), "{n}: {r:?}");
        }
        trx.rollback().await.unwrap();
        n_failed += 1;
        rseg_fits_its_pages(&srv, id).await.unwrap();
        drop(srv);
        let bad = db.check("db/t", &[Some(old.clone())], false).await;
        assert!(bad.is_empty(), "{n}: {bad:#?}");
    }
    assert!(n_failed > 2, "only {n_failed} reads");
}

/// The pages of the log of the inserts, the header page first.
async fn pages_of_undo_log(srv: &Srv, trx: &Trx) -> Vec<u32> {
    use crate::{
        fut::fut0lst::{flst_get_first, flst_get_next_addr},
        trx::trx0undo::page_list_addr,
    };
    let logs = trx.itrx().unwrap().undo_logs();
    let undo = logs.insert_undo.as_ref().unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    let base = page_list_addr(undo.hdr_page_no);
    let mut at = waiting(&mut io, |io| flst_get_first(io, undo.space, base))
        .await
        .unwrap();
    let mut pages = Vec::new();
    while at.page_no != FILL_NULL {
        pages.push(at.page_no);
        at = waiting(&mut io, |io| flst_get_next_addr(io, undo.space, at))
            .await
            .unwrap();
    }
    io.commit().await.unwrap();
    pages
}

/// The size of the log of the inserts.
async fn undo_pages(trx: &Trx) -> u32 {
    let logs = trx.itrx().unwrap().undo_logs();
    logs.insert_undo.as_ref().map_or(0, |u| u.size)
}

fn rseg_of(trx: &Trx) -> usize {
    trx.itrx().unwrap().lock_inner().rseg_id.unwrap()
}

/// The slots of a rollback segment are those of the undo logs in memory, and
/// so is its size.
async fn rseg_fits_its_pages(
    srv: &Srv,
    id: usize,
) -> std::result::Result<(), String> {
    use crate::{
        fut::fut0lst::flst_get_len,
        trx::{
            trx0rseg::{RsegHeader, TRX_RSEG_N_SLOTS},
            trx0undo::page_list_addr,
        },
    };
    let rseg = srv.trx_sys.rseg(id).unwrap().lock();
    let mut io = srv.io.mtr().await.unwrap();
    let p = io.page(rseg.space, rseg.page_no).await.unwrap();
    let h = RsegHeader::new_checked(p).unwrap();
    let mut size = 1 + h.history_size();
    let mut slots: Vec<_> =
        (0..TRX_RSEG_N_SLOTS).map(|i| (i, h.undo_slot(i))).collect();
    slots.retain(|(_, page_no)| *page_no != FILL_NULL);
    for &(_, page_no) in &slots {
        size += waiting(&mut io, |io| {
            flst_get_len(io, rseg.space, page_list_addr(page_no))
        })
        .await
        .unwrap();
    }
    io.commit().await.unwrap();
    let cached =
        rseg.insert_undo_cached.iter().chain(&rseg.update_undo_cached);
    let mut known: Vec<_> = cached.map(|u| u.id).collect();
    known.extend(&rseg.insert_undo_list);
    known.extend(&rseg.update_undo_list);
    known.sort_unstable();
    let slots: Vec<_> = slots.iter().map(|s| s.0).collect();
    let in_memory = (known, rseg.curr_size);
    if (&slots, size) == (&in_memory.0, in_memory.1) {
        return Ok(());
    }
    Err(format!("slots {slots:?}, size {size}, but in memory {in_memory:?}"))
}

/// The lock wait of an insert that has changed nothing yet: another
/// transaction has inserted the same id.
#[rstest]
#[tokio::test(start_paused = true)]
async fn insert_dropped_at_its_first_lock_wait(
    #[values((true, false), (false, false), (true, true))] (commit, crash): (
        bool,
        bool,
    ),
) {
    let old = small();
    let setup = Setup::new(&old, crash).await;
    sweep(&setup, 2, async |db, knife| {
        let t1 = db.begin().await;
        run_all(db, &t1, &[Stmt::Insert(61, row(61))], &old).await;
        let t2 = db.begin().await;
        let s = Stmt::Insert(61, row(63));
        if let Some(r) = s.run(db, &t2, knife).await {
            assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
        }
        // If the lock is granted before the dropped insert gives up, it goes on
        // and inserts its row.
        t2.wait_unfinished().await;
        t1.rollback().await.unwrap();
        end(t2, commit, true, &old, old.clone()).await
    })
    .await;
}

/// A locking read waits for the lock of an update.
#[tokio::test(start_paused = true)]
async fn dropped_locking_read() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    sweep(&setup, 2, async |db, knife| {
        let t1 = db.begin().await;
        let s = Stmt::Update(60, (5000, 99, 900, 9));
        let new = run_all(db, &t1, &[s], &old).await;
        let t2 = db.begin().await;
        let mut c = db.engine.open_table("db/t", Some(&t2)).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, 60).unwrap();
        if let Some(r) = knife.run(c.moveto(&key, SrchMode::Ge)).await {
            let e = r.into_result().unwrap_err().code();
            assert_eq!(e, DbErr::LockWaitTimeout);
        }
        drop(c);
        t1.commit().await.unwrap();
        end(t2, true, true, &old, new).await
    })
    .await;
}

/// A transaction with the schema latch drops a read that waits for a row lock.
/// The wait has given the latch back. The next call of the transaction waits
/// until it is there again, although somebody else has it for a while.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_dropped_read_keeps_the_schema_latch(
    #[values("unlock", "lock", "open", "ddl")] next: &str,
) {
    let old = small();
    let files = Db::files(&old).await;
    let db = Db::on_copy(files.path(), 512).await;
    let t1 = db.begin().await;
    run_all(&db, &t1, &[Stmt::Update(60, (5000, 99, 900, 9))], &old).await;
    let (t2, t3) = (db.begin().await, db.begin().await);
    t2.schema_lock_exclusive().await.unwrap();
    {
        let mut c = db.engine.open_table("db/t", Some(&t2)).await.unwrap();
        c.set_lock_mode(LckMode::X).await.unwrap();
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, 60).unwrap();
        let read = c.moveto(&key, SrchMode::Ge);
        let read = tokio::time::timeout(Duration::from_millis(100), read);
        assert!(read.await.is_err());
        assert!(!t2.schema_lock_is_exclusive());
        t3.schema_lock_shared().await.unwrap();
    }
    let later = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!t2.schema_lock_is_exclusive());
        t3.schema_unlock().await.unwrap();
    };
    let call = async {
        match next {
            "unlock" => t2.schema_unlock().await.unwrap(),
            "lock" => t2.schema_lock_exclusive().await.unwrap(),
            "open" => {
                db.engine.open_table("db/t", Some(&t2)).await.unwrap();
            }
            _ => ddl(&t2, "create").await.unwrap(),
        }
        assert_eq!(t2.schema_lock_is_exclusive(), next != "unlock");
    };
    tokio::time::timeout(LIMIT, async { tokio::join!(call, later) })
        .await
        .expect("they hang");
    t2.rollback().await.unwrap();
    t1.commit().await.unwrap();
    t3.commit().await.unwrap();
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A locking read or a CREATE INDEX waits after other changes, so that a
/// timeout has something to roll back. If the call is dropped in that
/// rollback, the commit says so.
#[rstest]
#[tokio::test(start_paused = true)]
async fn wait_dropped_in_the_rollback(#[values(true, false)] read: bool) {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let missed = std::cell::Cell::new(0);
    sweep(&setup, 4, async |db, knife| {
        let t1 = db.begin().await;
        run_all(db, &t1, &[Stmt::Update(100, row(100))], &old).await;
        let t2 = db.begin().await;
        let new = run_all(db, &t2, &many(), &old).await;
        if read {
            let mut c = db.engine.open_table("db/t", Some(&t2)).await.unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
            let mut key = c.clust_search_tuple_create();
            key.write_u32(0, 100).unwrap();
            knife.run(c.moveto(&key, SrchMode::Ge)).await;
        } else {
            t2.schema_lock_exclusive().await.unwrap();
            knife.run(ddl(&t2, "index")).await;
        }
        let r = t2.commit().await;
        t1.rollback().await.unwrap();
        match r {
            Ok(()) if !knife.completed => vec![Some(new)],
            Ok(()) => vec![Some(old.clone())],
            Err(e) => {
                assert_eq!(e.code(), DbErr::LockWaitTimeout);
                missed.set(missed.get() + 1);
                vec![Some(old.clone())]
            }
        }
    })
    .await;
    assert!(missed.get() > 0);
}

/// If its pages are in the pool, a commit waits for the first time when it
/// writes the log, and by then the transaction has ended.
#[rstest]
#[tokio::test(start_paused = true)]
async fn commit_dropped_at_the_log_write(#[values(false, true)] crash: bool) {
    let old = small();
    let setup = Setup::new(&old, crash).await;
    sweep(&setup, 2, async |db, knife| {
        let trx = db.begin().await;
        let new = run_all(db, &trx, &many(), &old).await;
        match knife.run(trx.commit()).await {
            Some(r) => {
                r.unwrap();
                vec![Some(new)]
            }
            None => vec![Some(old.clone()), Some(new)],
        }
    })
    .await;
}

/// Runs a DDL statement on `db/t`, or creates `db/n`.
async fn ddl(trx: &Trx, what: &str) -> Result<()> {
    match what {
        "drop index" => {
            let e = Engine { inner: trx.engine.clone() };
            trx.index_drop(e.index_get_id("db/t", "by_k").await?).await
        }
        "create" => trx.table_create(&schema("db/n")).await.map(drop),
        "rename" => trx.table_rename("db/t", "db/n").await,
        "drop" => trx.table_drop("db/t").await,
        _ => {
            let s = by_v_k(trx).await;
            trx.index_create(&s).await.map(drop)
        }
    }
}

/// `db/t` and `db/n` after [`ddl`], if `db/t` was `old`.
fn after_ddl(what: &str, old: &Table) -> [Option<Table>; 2] {
    let old = old.clone();
    match what {
        "create" => [Some(old), Some(table(std::iter::empty()))],
        "rename" => [None, Some(old)],
        "drop" => [None, None],
        "drop index" => {
            let mut fewer = old;
            fewer.indexes.retain(|i| i != "by_k");
            [Some(fewer), None]
        }
        _ => {
            let mut more = old;
            more.indexes.push("by_v_k".into());
            [Some(more), None]
        }
    }
}

/// Checks one of `db/t` and `db/n`, and returns what the table that the
/// sweep checks must be.
async fn one_of(
    db: &Db,
    setup: &Setup,
    [t, n]: [Option<Table>; 2],
) -> Vec<Option<Table>> {
    if setup.name == "db/n" {
        assert_eq!(db.table("db/t").await, t);
        vec![n]
    } else {
        assert_eq!(db.table("db/n").await, n);
        vec![t]
    }
}

/// A dropped CREATE TABLE, RENAME, DROP TABLE, CREATE INDEX or DROP INDEX is
/// undone. What the transaction did before stays, and it still has the schema
/// latch.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_ddl_is_undone(
    #[values("create", "rename", "drop", "index", "drop index")] what: &str,
    #[values(true, false)] commit: bool,
    #[values(false, true)] crash: bool,
) {
    let old = if what == "index" { roomy() } else { deep() };
    let mut setup = Setup::new(&old, crash).await;
    if what == "create" {
        setup.name = "db/n";
    }
    let least = if what == "drop index" { 3 } else { 5 };
    sweep(&setup, least, async |db, knife| {
        let trx = db.begin().await;
        let some = run_all(db, &trx, &FIRST, &old).await;
        // The pages of the system tables leave the pool.
        db.table("db/t").await;
        trx.schema_lock_exclusive().await.unwrap();
        let r = knife.run(ddl(&trx, what)).await;
        r.unwrap_or(Ok(())).unwrap();
        // It waits for the undo.
        trx.schema_lock_shared().await.unwrap();
        assert!(trx.schema_lock_is_exclusive());
        let expected = if !commit {
            trx.rollback().await.unwrap();
            [Some(old.clone()), None]
        } else {
            trx.commit().await.unwrap();
            if knife.completed {
                after_ddl(what, &some)
            } else {
                [Some(some), None]
            }
        };
        one_of(db, &setup, expected).await
    })
    .await;
}

/// The same for a statement that has to load the table first, because the
/// start couldn't read its definition (that is only a warning).
#[tokio::test(start_paused = true)]
async fn dropped_ddl_loads_its_table() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let index = by_v_k(&trx).await;
    trx.rollback().await.unwrap();
    sweep(&setup, 5, async |db, knife| {
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        let id = db.engine.table_get_id("db/t").await.unwrap();
        let srv = db.engine.srv().unwrap();
        srv.unregister_table(id.0);
        srv.dict.table_remove_from_cache(id.0).unwrap();
        // Its rows in the system tables leave the pool, too.
        srv.stack.pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        if let Some(r) = knife.run(trx.index_create(&index)).await {
            r.unwrap();
        }
        trx.commit().await.unwrap();
        let [new, _] = after_ddl("index", &old);
        vec![if knife.completed { new } else { Some(old.clone()) }]
    })
    .await;
}

/// A CREATE TABLE, RENAME, DROP TABLE, CREATE INDEX or DROP INDEX in which a
/// read fails is undone, and the changes from before can be committed.
#[rstest]
#[case("create")]
#[case("rename")]
#[case("drop")]
#[case("index")]
#[case("drop index")]
#[tokio::test(start_paused = true)]
async fn failed_ddl_is_undone(#[case] what: &str) {
    let old = if what == "index" { roomy() } else { deep() };
    let mut setup = Setup::new(&old, false).await;
    if what == "create" {
        setup.name = "db/n";
    }
    let mut failed = 0;
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        let some = run_all(&db, &trx, &FIRST, &old).await;
        // The pages of the system tables leave the pool, and the header of
        // the table's space.
        db.table("db/t").await;
        trx.schema_lock_exclusive().await.unwrap();
        let srv = db.engine.srv().unwrap();
        srv.stack.pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        db.io.fail_read(n);
        let r = ddl(&trx, what).await;
        if !db.io.read_failed() {
            r.unwrap();
            break;
        }
        failed += r.is_err() as usize;
        let (db, committed) = db.commit_or_restart(trx).await;
        assert!(committed || r.is_err());
        let expected = match r {
            _ if !committed => [Some(old.clone()), None],
            Ok(()) => after_ddl(what, &some),
            Err(_) => [Some(some), None],
        };
        let allowed = one_of(&db, &setup, expected).await;
        let bad = db.check(setup.name, &allowed, false).await;
        assert!(bad.is_empty(), "read {n}: {bad:#?}");
    }
    assert!(failed > 0, "no read failed");
}

/// The name of a table whose creation was dropped or failed is free again.
#[rstest]
#[tokio::test(start_paused = true)]
async fn name_after_an_undone_create(#[values(false, true)] fail: bool) {
    let old = small();
    let setup = Setup { name: "db/n", ..Setup::new(&old, false).await };
    sweep(&setup, 2, async |db, knife| {
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        if fail {
            db.io.fail_read(knife.n as u64);
            let n = std::mem::replace(&mut knife.n, usize::MAX);
            let r = knife.run(ddl(&trx, "create")).await.unwrap();
            knife.n = n;
            knife.completed = !db.io.read_failed();
            // From here on no read fails.
            db.io.fail_read(u64::MAX);
            if r.is_err() {
                ddl(&trx, "create").await.unwrap();
            }
        } else {
            knife.run(ddl(&trx, "create")).await;
            if !knife.completed {
                ddl(&trx, "create").await.unwrap();
            }
        }
        trx.commit().await.unwrap();
        vec![Some(table(std::iter::empty()))]
    })
    .await;
}

/// A dropped DROP DATABASE has dropped all tables or none.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_database_drop_is_whole(#[values(false, true)] crash: bool) {
    let old = small();
    let setup = Setup::new(&old, crash).await;
    sweep(&setup, 5, async |db, knife| {
        let e = &db.engine;
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&schema("db/a")).await.unwrap();
        trx.commit().await.unwrap();
        let r = knife.run(e.database_drop("db")).await;
        r.unwrap_or(Ok(())).unwrap();
        let sys = &e.srv().unwrap().trx_sys;
        sys.shared.unfinished.wait().await;
        // The rollback of its transaction runs in the background.
        while !sys.state().trx_list.is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let t = db.table("db/t").await;
        assert_eq!(t.is_some(), db.table("db/a").await.is_some());
        vec![if knife.completed { None } else { t.map(|_| old.clone()) }]
    })
    .await;
}

/// A TRUNCATE that is dropped is undone or finished as a whole, and does not
/// make past reads fail that come after it (tables F5).
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_truncate_is_whole(#[values(false, true)] crash: bool) {
    let old = small();
    let setup = Setup::new(&old, crash).await;
    let empty = table(std::iter::empty());
    sweep(&setup, 5, async |db, knife| {
        let e = &db.engine;
        let r = knife.run(e.table_truncate("db/t")).await;
        let done = r.map(|r| r.unwrap()).is_some();
        let srv = e.srv().unwrap();
        srv.trx_sys.shared.unfinished.wait().await;
        // As the background task does, so that the new file gets its name.
        srv.free_dropped_indexes(true).await.unwrap();
        // A read as of now finds the table (tables F5).
        let now = e.current_lsn().unwrap();
        let past = e.trx_begin_at_lsn(now).await.unwrap();
        let mut c = e.open_table("db/t", Some(&past)).await.unwrap();
        let r = c.first().await;
        assert_ne!(r.map_err(|e| e.code()), Err(DbErr::MissingHistory));
        let mut may_be = vec![Some(empty.clone())];
        if !done {
            may_be.push(Some(old.clone()));
        }
        may_be
    })
    .await;
}

/// The caller drops the rollback of a CREATE INDEX to a savepoint, which has the
/// shared schema latch, and then goes on or drops the transaction, too.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_undo_of_a_ddl_with_the_shared_latch(
    #[values("commit", "rollback", "drop")] then: &str,
) {
    let old = small();
    let setup = Setup::new(&old, false).await;
    sweep(&setup, 5, async |db, knife| {
        let trx = db.begin().await;
        trx.savepoint_take(b"s").await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        ddl(&trx, "index").await.unwrap();
        trx.schema_unlock().await.unwrap();
        trx.schema_lock_shared().await.unwrap();
        // The pages of the system tables leave the pool.
        let pool = &db.engine.srv().unwrap().stack.pool;
        pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        knife.run(trx.savepoint_rollback(Some(b"s"))).await;
        match then {
            "drop" => drop(trx),
            "rollback" => trx.rollback().await.unwrap(),
            _ => {
                // It waits for the undo.
                trx.savepoint_take(b"t").await.unwrap();
                assert!(trx.schema_lock_is_shared());
                trx.commit().await.unwrap();
            }
        }
        let next = db.begin().await;
        next.schema_lock_exclusive().await.unwrap();
        next.commit().await.unwrap();
        let mut may_be = vec![Some(old.clone())];
        if then == "commit" && knife.n == 0 {
            // The rollback hasn't begun.
            may_be.extend(after_ddl("index", &old).into_iter().take(1));
        }
        may_be
    })
    .await;
}

/// The commit after some DDL can't read the page of the rollback segment (log
/// I10), once or from then on. No file has changed yet. If the rollback works,
/// the running engine has everything as before, else the next start has.
#[rstest]
#[tokio::test(start_paused = true)]
async fn ddl_that_fails_to_commit(
    #[values("drop", "rename", "create", "truncate")] what: &str,
    #[values(true, false)] once: bool,
    #[values(true, false)] shared: bool,
) {
    if shared && what == "truncate" {
        // It needs the exclusive latch.
        return;
    }
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let e = &db.engine;
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/a")).await.unwrap();
    trx.commit().await.unwrap();
    let as_before = async |db: &Db| {
        assert_eq!(db.table("db/t").await, Some(old.clone()));
        assert_eq!(db.table("db/a").await, Some(table(std::iter::empty())));
        assert_eq!(db.table("db/b").await, None);
        for (file, there) in [("t", true), ("a", true), ("b", false)] {
            let path = db.dir.path().join(format!("db/{file}.ibd"));
            assert_eq!(path.exists(), there, "{file}");
        }
    };
    let srv = e.srv().unwrap().clone();
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    match what {
        "drop" => {
            trx.table_drop("db/a").await.unwrap();
            trx.table_drop("db/t").await.unwrap();
        }
        "rename" => {
            trx.table_rename("db/a", "db/b").await.unwrap();
            trx.table_rename("db/t", "db/a").await.unwrap();
        }
        "truncate" => trx.table_drop("db/a").await.unwrap(),
        _ => {
            trx.table_create(&schema("db/b")).await.unwrap();
            trx.table_drop("db/a").await.unwrap();
            trx.table_create(&schema("db/a")).await.unwrap();
        }
    }
    let c = match what {
        "truncate" => Some(e.open_table("db/t", Some(&trx)).await.unwrap()),
        _ => None,
    };
    if shared {
        trx.schema_unlock().await.unwrap();
        trx.schema_lock_shared().await.unwrap();
    }
    let logs = trx.itrx().unwrap().undo_logs();
    let rseg_id = logs.update_undo.as_ref().unwrap().rseg_id;
    drop(logs);
    let page_no = srv.trx_sys.rseg(rseg_id).unwrap().lock().page_no;
    // Only clean pages leave the pool.
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
    pool.ensure_free(508).await.unwrap();
    assert!(!pool.peek(PageId { space_id: 0, page_no }));
    match once {
        true => db.io.fail_read_of(page_no),
        false => db.io.fail_reads_of(Some(page_no)),
    }
    let truncate = async {
        let c = c;
        if let Some(c) = c {
            // It ends with the commit.
            c.truncate().await.unwrap_err();
        }
    };
    tokio::time::timeout(LIMIT, truncate).await.unwrap();
    let r = tokio::time::timeout(LIMIT, trx.commit()).await.unwrap();
    // After the TRUNCATE nothing is left to commit, or nothing can be.
    assert_eq!(r.is_ok(), what == "truncate" && once);
    if once {
        as_before(&db).await;
    }
    drop(srv);
    let end = db.engine.shutdown(ShutdownMode::Normal);
    tokio::time::timeout(LIMIT, end).await.unwrap().unwrap();
    let db = Db::open(db.dir, 512).await;
    as_before(&db).await;
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A DROP DATABASE in which a read fails has dropped all tables or none.
#[tokio::test(start_paused = true)]
async fn failed_database_drop_is_whole() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let mut failed = 0;
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&schema("db/a")).await.unwrap();
        trx.commit().await.unwrap();
        let pool = &db.engine.srv().unwrap().stack.pool;
        pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        db.io.fail_read(n);
        let r = db.engine.database_drop("db").await;
        let done = !db.io.read_failed();
        db.io.fail_read(u64::MAX);
        failed += r.is_err() as usize;
        let t = db.table("db/t").await;
        assert_eq!(t.is_some(), db.table("db/a").await.is_some());
        assert_eq!(t, r.is_err().then(|| old.clone()), "read {n}");
        if done {
            break;
        }
    }
    assert!(failed > 0, "no read failed");
}

/// The `n`-th read of a TRUNCATE fails. The table is whole then, with the
/// changes that the transaction made before, and the transaction goes on. If it
/// was a read of the commit, all of the transaction is undone. Without an error
/// the table is empty and the transaction is committed. A scan that has begun
/// before it finds all rows after an error.
#[tokio::test(start_paused = true)]
async fn failed_truncate_is_undone() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let (mut failed, mut ended) = (0, 0);
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        let some = run_all(&db, &trx, &FIRST, &old).await;
        let view = db.begin().await;
        let mut reader =
            db.engine.open_table("db/t", Some(&view)).await.unwrap();
        reader.first().await.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let c = db.engine.open_table("db/t", Some(&trx)).await.unwrap();
        let srv = db.engine.srv().unwrap().clone();
        let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
        let pool = &srv.stack.pool;
        pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        db.io.fail_read(n);
        let r = c.truncate().await;
        let last = !db.io.read_failed();
        db.io.fail_read(u64::MAX);
        assert!(r.is_ok() || !last);
        // Who has the table open learns which of the two it is.
        assert_eq!(t.shared.is_gone(), r.is_ok(), "{n}");
        check_is_there(&srv, t.id, &t.shared).unwrap();
        drop((t, srv));
        let want = match r {
            Ok(_) => table(std::iter::empty()),
            Err(_) if trx.itrx().unwrap().state() == ITrxState::NotStarted => {
                ended += 1;
                old.clone()
            }
            Err(_) => {
                failed += 1;
                some
            }
        };
        // Somebody else is in the middle of a scan.
        let mut n_read = 1;
        let end = loop {
            match reader.next().await {
                Ok(()) => n_read += 1,
                Err(e) => break e.code(),
            }
        };
        if r.is_err() {
            assert_eq!((n_read, end), (old.rows.len(), DbErr::EndOfIndex));
        }
        drop(reader);
        view.commit().await.unwrap();
        let (db, committed) = db.commit_or_restart(trx).await;
        let want = if committed { want } else { old.clone() };
        // As the background task does, so that the new file gets its name.
        let srv = db.engine.srv().unwrap().clone();
        srv.free_dropped_indexes(true).await.unwrap();
        drop(srv);
        let bad = db.check("db/t", &[Some(want)], false).await;
        assert!(bad.is_empty(), "read {n}: {bad:#?}");
        if last {
            break;
        }
    }
    assert!(failed > 0 && ended > 0, "{failed} {ended}");
}

/// The commit of a TRUNCATE finds no free frame, so that the rollback can't
/// run, either. The transaction is still open then. It can be rolled back once
/// there are frames, and a commit doesn't make the TRUNCATE permanent. It has
/// the lock on its table again, also if the call then panics.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_truncate_without_a_free_frame(
    #[values(true, false)] commit: bool,
    #[values(true, false)] panics: bool,
) {
    let events = Recorder::default();
    let _listening = events.listen();
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let srv = db.engine.srv().unwrap().clone();
    let trx = db.begin().await;
    run_all(&db, &trx, &FIRST, &old).await;
    let id = db.engine.table_get_id("db/t").await.unwrap().0;
    trx.schema_lock_exclusive().await.unwrap();
    let c = db.engine.open_table("db/t", Some(&trx)).await.unwrap();
    trx.itrx().unwrap().start_if_not_started().await.unwrap();
    let mut call = Box::pin(c.truncate());
    // It stops before the commit. The lock on its table is with the transaction
    // that keeps it during that.
    let me = trx.itrx().unwrap().id();
    let lock_sys = srv.lock_sys.clone();
    let pause = events.pause_at(move |c: &CommitBegins| {
        let locks = lock_sys.table_locks(id);
        let mut others = locks.iter().filter(|l| l.trx_id.0 != me);
        !c.has_pages && others.any(|l| l.mode() == LockMode::X)
    });
    let held = tokio::select! {
        held = pause.reached() => held,
        r = &mut call => panic!("{r:?}"),
    };
    let pages: Vec<u32> = {
        let ids = srv.trx_sys.rseg_ids().iter();
        ids.map(|r| srv.trx_sys.rseg(*r).unwrap().lock().page_no).collect()
    };
    // Only clean pages leave the pool.
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
    pool.ensure_free(setup.frames as usize - 4).await.unwrap();
    for page_no in pages {
        assert!(!pool.peek(PageId { space_id: 0, page_no }));
    }
    let frames = all_frames(&db).await;
    drop(held);
    if panics {
        // The end of the transaction that kept the lock.
        let _ = events.pause_at(|_: &TrxCommitted| panic!("on purpose"));
    }
    let r = std::future::poll_fn(|cx| {
        let poll = || call.as_mut().poll(cx);
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(poll)) {
            Ok(r) => r.map(Some),
            Err(_) => std::task::Poll::Ready(None),
        }
    });
    let r = tokio::time::timeout(LIMIT, r).await.unwrap();
    let r = r.map(|r| r.unwrap_err().code());
    assert_eq!(r, (!panics).then_some(DbErr::OutOfMemory));
    events.end_life();
    let locks = srv.lock_sys.table_locks(id);
    assert!(locks.iter().any(|l| l.mode() == LockMode::X));
    assert!(locks.iter().all(|l| l.trx_id.0 == me), "{locks:?}");
    assert_eq!(trx.itrx().unwrap().state(), ITrxState::Active);
    drop((frames, call));
    match commit {
        true => assert!(trx.commit().await.is_err()),
        false => trx.rollback().await.unwrap(),
    }
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Two cursors of before a TRUNCATE are used at every moment of the next one,
/// also before its commit. The table is there all the time, and it was empty
/// in between.
#[tokio::test(start_paused = true)]
async fn old_cursors_meet_the_next_truncate() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), 512).await;
        let e = &db.engine;
        let trx = db.begin().await;
        let mut now = e.open_table("db/t", Some(&trx)).await.unwrap();
        let lsn = e.current_lsn().unwrap();
        let past = e.trx_begin_at_lsn(lsn).await.unwrap();
        let mut then = e.open_table("db/t", Some(&past)).await.unwrap();
        then.first().await.unwrap();
        e.table_truncate("db/t").await.unwrap();
        let mut call = std::pin::pin!(e.table_truncate("db/t"));
        let mut left = n;
        let r = poll_fn(|cx| {
            if left == 0 {
                return Poll::Ready(None);
            }
            left -= 1;
            call.as_mut().poll(cx).map(Some)
        });
        let r = r.await;
        let read = async { (now.first().await, then.next().await) };
        let (a, b) = tokio::time::timeout(LIMIT, read).await.unwrap();
        let code = |r: Result<()>| r.unwrap_err().code();
        assert_eq!(code(a), DbErr::EndOfIndex, "{n}");
        assert_eq!(code(b), DbErr::MissingHistory, "{n}");
        if let Some(r) = r {
            r.unwrap();
            break;
        }
        call.await.unwrap();
    }
}

/// The `n`-th read fails while the old file of a truncated table is deleted.
/// The new file gets its name in the running engine, also if the old one was
/// gone before the error.
#[tokio::test(start_paused = true)]
async fn a_new_file_gets_its_name_after_a_failed_read() {
    let setup = Setup::new(&small(), false).await;
    let (mut failed, mut gone) = (0, 0);
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        let c = db.engine.open_table("db/t", Some(&trx)).await.unwrap();
        c.truncate().await.unwrap();
        let srv = db.engine.srv().unwrap().clone();
        let file = db.dir.path().join("db/t.ibd");
        assert!(file.exists());
        let pool = &srv.stack.pool;
        srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
        pool.ensure_free(setup.frames as usize - 4).await.unwrap();
        db.io.fail_read(n);
        let r = srv.free_dropped_indexes(true).await;
        let last = !db.io.read_failed();
        db.io.fail_read(u64::MAX);
        failed += r.is_err() as u32;
        gone += (!last && r.is_ok()) as u32;
        srv.free_dropped_indexes(true).await.unwrap();
        assert!(file.exists(), "read {n}");
        let t = srv.dict.table_check_if_in_cache(b"db/t").unwrap();
        let space = srv.fil.loaded(t.space).unwrap();
        assert!(space.name.ends_with("db/t.ibd"), "read {n}: {}", space.name);
        trx.commit().await.unwrap();
        drop(srv);
        let empty = table(std::iter::empty());
        assert_eq!(db.table("db/t").await.as_ref(), Some(&empty));
        // The start does what is left to do for the old file.
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        let db = Db::open(db.dir, setup.frames).await;
        let srv = db.engine.srv().unwrap().clone();
        srv.free_dropped_indexes(true).await.unwrap();
        drop(srv);
        let bad = db.check("db/t", &[Some(empty)], false).await;
        assert!(bad.is_empty(), "read {n}: {bad:#?}");
        if last {
            break;
        }
    }
    assert!(failed > 0 && gone > 0, "{failed} {gone}");
}

/// The background task deletes the file of a dropped table after its last
/// cursor has closed, and the `n`-th read of that fails (tables B-7). A later
/// try or the next start does it.
#[tokio::test(start_paused = true)]
async fn a_failed_drop_in_the_background() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let mut failed = 0;
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), 512).await;
        let srv = db.engine.srv().unwrap().clone();
        let c = db.engine.open_table("db/t", None).await.unwrap();
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_drop("db/t").await.unwrap();
        trx.commit().await.unwrap();
        srv.stack.pool.ensure_free(508).await.unwrap();
        db.io.fail_read(n);
        drop(c);
        failed += srv.free_dropped_indexes(true).await.is_err() as u32;
        let read_failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        let again = srv.free_dropped_indexes(true).await;
        let done = again.is_ok() && !srv.dict.has_dropped_indexes();
        drop(srv);
        let db = if done {
            db
        } else {
            let _ = db.engine.shutdown(ShutdownMode::Normal).await;
            let db = Db::open(db.dir, 512).await;
            let srv = db.engine.srv().unwrap();
            srv.free_dropped_indexes(true).await.unwrap();
            db
        };
        assert!(!db.dir.path().join("db/t.ibd").exists(), "read {n}");
        let bad = db.check("db/t", &[None], false).await;
        assert!(bad.is_empty(), "read {n}: {bad:#?}");
        if !read_failed {
            break;
        }
    }
    assert!(failed > 2, "{failed}");
}

/// A transaction of the engine fails to start, because every 256th id is
/// written to a page that can't be read. It isn't left among the active ones,
/// where it would stop purge, and the background drop is tried again.
#[tokio::test(start_paused = true)]
async fn a_transaction_of_the_engine_fails_to_start() {
    let setup = Setup::new(&small(), false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let c = db.engine.open_table("db/t", None).await.unwrap();
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_drop("db/t").await.unwrap();
    trx.commit().await.unwrap();
    loop {
        let trx = db.begin().await;
        trx.itrx().unwrap().start_if_not_started().await.unwrap();
        let id = trx.itrx().unwrap().id();
        trx.commit().await.unwrap();
        if (id + 1) % 256 == 0 {
            break;
        }
    }
    srv.stack.pool.ensure_free(508).await.unwrap();
    db.io.fail_read_of(crate::trx::trx0sys::TRX_SYS_PAGE_NO);
    drop(c);
    srv.free_dropped_indexes(true).await.unwrap_err();
    assert!(db.io.read_of_failed());
    assert_eq!(srv.trx_sys.trx_list(), []);
    srv.free_dropped_indexes(true).await.unwrap();
    assert!(!db.dir.path().join("db/t.ibd").exists());
    drop(srv);
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// DDL waits for the row lock of another transaction, or for its schema
/// latch. A table lock gives up the schema latch while it waits.
#[rstest]
#[case("table lock")]
#[case("index")]
#[case("drop index")]
#[case("truncate")]
#[case("latch")]
#[tokio::test(start_paused = true)]
async fn ddl_dropped_at_its_first_wait(#[case] what: &str) {
    let old = small();
    let setup = Setup { frames: 512, ..Setup::new(&old, false).await };
    sweep(&setup, 2, async |db, knife| {
        let t1 = db.begin().await;
        let s = Stmt::Update(60, (5000, 99, 900, 9));
        let new = run_all(db, &t1, &[s], &old).await;
        if what == "table lock" {
            let mut c = db.engine.open_table("db/t", Some(&t1)).await.unwrap();
            c.lock(LckMode::X).await.unwrap();
        }
        if what == "latch" {
            t1.schema_lock_shared().await.unwrap();
            // It has no timeout.
            knife.completed = knife.n == 2;
        }
        let t2 = db.begin().await;
        match what {
            "index" | "drop index" | "table lock" => {
                t2.schema_lock_exclusive().await.unwrap();
                let id = db.engine.table_get_id("db/t").await.unwrap();
                let by_v = db.engine.index_get_id("db/t", "by_v").await;
                let r = match what {
                    "index" => knife.run(ddl(&t2, what)).await,
                    "drop index" => {
                        knife.run(t2.index_drop(by_v.unwrap())).await
                    }
                    _ => knife.run(t2.table_lock(id, LckMode::Is)).await,
                };
                if let Some(r) = r {
                    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
                }
                t2.schema_lock_shared().await.unwrap();
                assert!(t2.schema_lock_is_exclusive());
                t2.schema_unlock().await.unwrap();
            }
            "truncate" => {
                let f = db.engine.table_truncate("db/t");
                if let Some(r) = knife.run(f).await {
                    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
                }
            }
            _ => {
                let f = tokio::time::timeout(
                    Duration::from_secs(9),
                    t2.schema_lock_exclusive(),
                );
                assert!(!matches!(knife.run(f).await, Some(Ok(_))));
            }
        }
        t1.commit().await.unwrap();
        let mut allowed = end(t2, true, true, &old, new).await;
        if what == "truncate" && !knife.completed {
            // The task may get the lock before it gives up, and goes on.
            allowed.push(Some(table([].into_iter())));
        }
        allowed
    })
    .await;
}

/// Waits until all tasks of the engine have ended.
async fn no_tasks() {
    let tasks = tokio::runtime::Handle::current().metrics();
    let ended = async {
        while tasks.num_alive_tasks() > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::time::timeout(LIMIT, ended).await.expect("a task runs on");
}

/// A dropped shutdown goes on: all tasks end, and the next start needs no
/// recovery.
#[tokio::test(start_paused = true)]
async fn dropped_shutdown_is_finished() {
    let old = small();
    let setup = Setup::new(&old, false).await;
    for n in 1.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        let new = run_all(&db, &trx, &many(), &old).await;
        trx.commit().await.unwrap();
        let srv = db.engine.srv().unwrap().clone();
        let done = drop_at(db.engine.shutdown(ShutdownMode::Normal), n).await;
        no_tasks().await;
        let end = srv.log.get_lsn();
        assert_eq!(srv.log.last_checkpoint_lsn(), end, "{n}");
        drop(srv);
        let db = Db::open(db.dir, 512).await;
        assert_eq!(db.table("db/t").await, Some(new), "{n}");
        db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        match done {
            Cut::Dropped => {}
            Cut::Done(r) => {
                r.unwrap();
                assert!(n > 5, "only {n} drop points");
                return;
            }
            Cut::Panicked(p) => panic!("{n}: {p}"),
        }
    }
}

/// The files after a crash in a transaction. `db/t` has the rows of `old`.
async fn crashed_in_a_transaction(old: &Table) -> tempfile::TempDir {
    let setup = Setup::new(old, true).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let trx = db.begin().await;
    run_all(&db, &trx, &many(), old).await;
    let srv = db.engine.srv().unwrap().clone();
    srv.log.flush_up_to(srv.log.get_lsn()).await.unwrap();
    drop(srv);
    let files = db.dir;
    db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(trx);
    no_tasks().await;
    files
}

/// A dropped start is finished and then shut down: no task runs on, and the
/// next start works. The first one has to roll back a transaction.
#[tokio::test(start_paused = true)]
async fn dropped_startup_is_finished() {
    let old = small();
    let files = crashed_in_a_transaction(&old).await;
    let step = if full_tests() { 1 } else { 7 };
    for n in (1..).step_by(step) {
        let dir = tempfile::tempdir().unwrap();
        copy(files.path(), dir.path());
        let io = CrashIo::new();
        io.suspend();
        let start = Engine::startup_with_backend(
            config_in(dir.path()),
            Some("Barracuda"),
            None,
            io.backend(),
        );
        let done = match drop_at(start, n).await {
            Cut::Done(e) => {
                let e = e.unwrap();
                e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
                true
            }
            Cut::Dropped => false,
            Cut::Panicked(p) => panic!("{n}: {p}"),
        };
        no_tasks().await;
        let db = Db::open(dir, 512).await;
        assert_eq!(db.table("db/t").await, Some(old.clone()), "{n}");
        db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        if done {
            assert!(n > 20, "only {n} drop points");
            return;
        }
    }
}

/// A start is dropped in recovery, while a write or an fsync of it runs (log
/// E7). Until it has ended, nobody can open the database.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_meets_a_dropped_one(
    #[values("write", "fsync")] held: &'static str,
) {
    let old = small();
    let files = crashed_in_a_transaction(&old).await;
    let io = FsyncCounter::default();
    io.hold(Some(held));
    let start = Engine::startup_with_backend(
        config_in(files.path()),
        Some("Barracuda"),
        None,
        io.backend(),
    );
    let is_held = async {
        while io.n_held() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        _ = start => panic!("the start has ended"),
        () = is_held => {}
    }
    let start = || Engine::startup(config_in(files.path()), Some("Barracuda"));
    assert_eq!(start().await.err().unwrap().code(), DbErr::Error);
    io.hold(None);
    let started = async {
        loop {
            if let Ok(e) = start().await {
                break e;
            }
        }
    };
    let e = tokio::time::timeout(LIMIT, started).await.unwrap();
    assert_eq!(io.n_held(), 0);
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let db = Db::open(files, 512).await;
    assert_eq!(db.table("db/t").await, Some(old));
    db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
}

/// If a start fails, no task of it runs on.
#[tokio::test(start_paused = true)]
async fn failed_startup_leaves_no_task() {
    let setup = Setup::new(&small(), false).await;
    let mut failed = 0;
    for n in 0.. {
        let dir = tempfile::tempdir().unwrap();
        copy(setup.files.path(), dir.path());
        let io = CrashIo::new();
        io.fail_read(n);
        let start = Engine::startup_with_backend(
            config_in(dir.path()),
            Some("Barracuda"),
            None,
            io.backend(),
        );
        let r = start.await;
        let read_failed = io.read_failed();
        failed += r.is_err() as usize;
        if let Ok(e) = r {
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        }
        no_tasks().await;
        if !read_failed {
            break;
        }
    }
    assert!(failed > 5, "only {failed} starts failed");
}

/// The same if the log of a new database fails from some moment on. Its last
/// step, the tables of the foreign keys, comes when all tasks run. They have
/// ended when that start returns, so that the files can be used at once.
#[tokio::test(start_paused = true)]
async fn failed_log_in_a_startup_leaves_no_task() {
    let mut failed = 0;
    let mut left = 0;
    for n in 0.. {
        let dir = tempfile::tempdir().unwrap();
        let io = CrashIo::new();
        io.suspend();
        let start = Engine::startup_with_backend(
            config_in(dir.path()),
            Some("Barracuda"),
            None,
            io.backend(),
        );
        let mut start = std::pin::pin!(start);
        let mut polls = 0;
        let r = std::future::poll_fn(|cx| {
            io.fail_log(polls >= n);
            polls += 1;
            start.as_mut().poll(cx)
        });
        let r = r.await;
        if let Ok(e) = r {
            let _ = e.shutdown(ShutdownMode::NoBufpoolFlush).await;
        } else {
            failed += 1;
            // The flusher of the pool has been told to stop, and may still
            // need its turn to end.
            tokio::task::yield_now().await;
            left =
                tokio::runtime::Handle::current().metrics().num_alive_tasks();
        }
        no_tasks().await;
        if polls <= n {
            break;
        }
    }
    assert!(failed > 10, "only {failed} starts failed");
    assert_eq!(left, 0, "after the last failed start");
}

/// A definition of an index `by_v_k` on `(v, k)`.
async fn by_v_k(trx: &Trx) -> IndexSchema {
    let mut s = trx.index_schema_create("by_v_k", "db/t").await.unwrap();
    s.add_col("v", 0).unwrap();
    s.add_col("k", 0).unwrap();
    s
}

/// Plants an error for every part of [`Db::check`].
#[rstest]
#[case("nothing", &[])]
#[case("another row", &["differs", "after the restart differs"])]
#[case("open transaction", &["1 transactions left", "write: DB_LOCK_WAIT"])]
#[case("empty index", &["read: by_x lacks", "reread: by_x lacks", "count"])]
#[case("tree", &["validate", "revalidate"])]
#[case("latch", &["read: hangs", "validate: hangs"])]
#[case("reserved", &["1 extents of space 0 reserved"])]
#[case("file", &["files"])]
#[case("handle", &["1 handles of db/t left"])]
#[tokio::test(start_paused = true)]
async fn every_check_can_fail(#[case] what: &str, #[case] expected: &[&str]) {
    let old = small();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap();
    db.table("db/t").await;
    let root = srv.row_table(id.0).unwrap().indexes[1].def.root_page_id();
    let trx = db.begin().await;
    let mut allowed = old.clone();
    let mut io = srv.io.mtr().await.unwrap();
    match what {
        "another row" => _ = allowed.rows.insert(1, row(1)),
        "open transaction" => _ = at(&db.engine, &trx, 60).await,
        "empty index" => {
            // A unique index over duplicate values stays empty.
            trx.schema_lock_exclusive().await.unwrap();
            let mut s = trx.index_schema_create("by_x", "db/t").await.unwrap();
            s.add_col("v", 0).unwrap();
            s.set_unique();
            trx.index_create(&s).await.unwrap();
        }
        "tree" => {
            io.latch_page(root, PageLatch::X).await.unwrap();
            let mut p =
                io.page_mut(root.space_id, root.page_no).await.unwrap();
            set!(p, FilHeader, prev, 7u32);
            io.commit().await.unwrap();
        }
        "latch" => io.latch_page(root, PageLatch::X).await.unwrap(),
        "reserved" => {
            assert!(srv.stack.env.reserve_free_extents(0, 100, 1));
        }
        "file" => {
            std::fs::write(db.dir.path().join("db/x.ibd"), []).unwrap();
        }
        "handle" => srv.row_table(id.0).unwrap().dict.shared.inc_handles(),
        _ => {}
    }
    let mut open = Some(trx);
    if what != "open transaction" {
        open.take().unwrap().commit().await.unwrap();
    }
    let crash = what == "another row";
    let bad = db.check("db/t", &[Some(allowed)], crash).await;
    assert_eq!(bad.is_empty(), expected.is_empty(), "{bad:#?}");
    for e in expected {
        assert!(bad.iter().any(|b| b.starts_with(e)), "{e}: {bad:#?}");
    }
}

/// After this table, the columns of the next one are on another page than those
/// of the system tables, which every start reads.
async fn create_wide_table(db: &Db) {
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/wide", TblFmt::Compact, 0).unwrap();
    for i in 0..400 {
        s.add_u32_col(&format!("c{i}")).unwrap();
    }
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// The page with the columns of the newest table.
async fn last_page_of_columns(db: &Db) -> u32 {
    let srv = db.engine.srv().unwrap().clone();
    let columns = srv.dict.table_check_if_in_cache(b"SYS_COLUMNS").unwrap();
    let columns = srv.row_table(columns.id).unwrap();
    let def = &columns.clust().def;
    let mut io = srv.io.mtr().await.unwrap();
    let mut last = BtrPcur::new(def);
    let r = last.open_at_index_side(&mut io, false, def, BTR_SEARCH_LEAF);
    r.await.unwrap();
    let page_no = last.page().page_no;
    assert_ne!(page_no, def.root_page_id().page_no);
    io.commit().await.unwrap();
    page_no
}

/// The files after a crash with an open transaction, which has changed
/// `db/t` but not the empty table `db/n`, and a page from the middle of its
/// undo log. The log has nothing to repeat for that page. The last number is
/// the page with the columns of `db/n`.
async fn crash_with_a_long_undo_log(
    old: &Table,
) -> (tempfile::TempDir, u32, u32) {
    let db = Db::open(Db::files(old).await, 512).await;
    create_wide_table(&db).await;
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&schema("db/n")).await.unwrap();
    trx.commit().await.unwrap();
    let trx = db.begin().await;
    run_all(&db, &trx, &scattered(), old).await;
    let srv = db.engine.srv().unwrap().clone();
    let undo = trx.itrx().unwrap().undo_logs().update_undo.clone();
    let undo = undo.unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    let top = undo_page(&mut io, 0, undo.top_page_no).unwrap();
    let page_no = top.page_node().prev().page_no;
    io.commit().await.unwrap();
    drop(io);
    assert!(page_no != FILL_NULL && page_no != undo.hdr_page_no);
    // The start reads them in any case.
    assert_ne!(page_no, undo.last_page_no);
    drop(srv);
    let columns = last_page_of_columns(&db).await;
    let dir = crash_after_a_checkpoint(db, trx).await;
    remove_copies(dir.path(), page_no);
    (dir, page_no, columns)
}

/// Crashes while the transactions `open` are active.
async fn crash_after_a_checkpoint(
    db: Db,
    open: impl Sized,
) -> tempfile::TempDir {
    let srv = db.engine.srv().unwrap().clone();
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
    db.io.crash_now();
    drop(open);
    let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
    db.dir
}

/// Leaves only one copy of page `page_no` in the system tablespace.
fn remove_copies(dir: &Path, page_no: u32) {
    // As if the doublewrite buffer had been used for other pages since then.
    // Otherwise the start reads the page before it looks at transactions.
    let file = dir.join("ibdata1");
    let mut data = std::fs::read(&file).unwrap();
    let start = page_no as usize * UNIV_PAGE_SIZE;
    let page = data[start..start + UNIV_PAGE_SIZE].to_vec();
    for (i, p) in data.chunks_mut(UNIV_PAGE_SIZE).enumerate() {
        if i != page_no as usize && *p == page[..] {
            p.fill(0);
        }
    }
    std::fs::write(&file, data).unwrap();
}

/// Damages page `page_no` of the system tablespace.
fn damage(dir: &Path, page_no: u32) {
    let file = dir.join("ibdata1");
    let mut data = std::fs::read(&file).unwrap();
    let start = page_no as usize * UNIV_PAGE_SIZE;
    data[start + 1000..start + 2000].fill(0xAB);
    std::fs::write(&file, data).unwrap();
}

/// The start can't read a page of the undo log of an open transaction once.
/// It goes on, and the transaction is rolled back.
#[tokio::test(start_paused = true)]
async fn start_with_a_failed_read_of_an_undo_log() {
    let old = deep();
    let (dir, page_no, _) = crash_with_a_long_undo_log(&old).await;
    let io = CrashIo::new();
    io.fail_read_of(page_no);
    let db = Db::start(dir, 512, io, 0).await;
    assert!(db.io.read_of_failed());
    let srv = db.engine.srv().unwrap().clone();
    srv.wait_for_recovered_rollback().await.unwrap();
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A transaction that is rolled back in the background has no read view, so
/// purge goes on before the second try. A cursor that still has the transaction,
/// as in C, gets an error, and opens no view again.
#[tokio::test(start_paused = true)]
async fn purge_goes_on_before_the_second_try() {
    let old = deep();
    let db = Db::on_copy(Db::files(&old).await.path(), 512).await;
    let e = &db.engine;
    let srv = e.srv().unwrap().clone();
    let trx = db.begin().await;
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.first().await.unwrap();
    let other = db.begin().await;
    let new = run_all(&db, &other, &[Stmt::Delete(300)], &old).await;
    other.commit().await.unwrap();
    run_all(&db, &trx, &scattered(), &new).await;
    let mut purger = srv.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    assert_eq!(srv.trx_sys.history_len(), 1);

    let id = trx.itrx().unwrap().id();
    srv.stack.pool.ensure_free(508).await.unwrap();
    db.io.fail_read(0);
    drop(trx.hand_over().await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(db.io.read_failed() && srv.trx_sys.trx_is_active(id));
    assert_eq!(c.next().await.unwrap_err().code(), DbErr::Error);
    let mut c2 = c.open_index_using_name("by_k").await.unwrap();
    assert_eq!(c2.first().await.unwrap_err().code(), DbErr::Error);
    assert!(trx.itrx().unwrap().read_view().is_none());
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    assert_eq!(srv.trx_sys.history_len(), 0);
    assert!(srv.trx_sys.trx_is_active(id), "too late");
    drop((c, c2, purger, srv));
    drop(trx);
    let bad = db.check("db/t", &[Some(new)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A CREATE TABLE stops at any read, and is not undone yet, as if its rollback
/// had failed, too. Others don't find the table, by its name or its id,
/// although a part of its rows is in the system tables.
#[tokio::test(start_paused = true)]
async fn nobody_finds_a_half_created_table() {
    let old = small();
    let files = Db::files(&old).await;
    let mut failed = 0;
    for n in 0.. {
        let db = Db::on_copy(files.path(), 512).await;
        let e = &db.engine;
        let srv = e.srv().unwrap().clone();
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        srv.stack.pool.ensure_free(508).await.unwrap();
        db.io.fail_read(n);
        let created =
            api0trx::create_table_low(&srv, &trx, &schema("db/n")).await;
        db.io.fail_read(u64::MAX);
        trx.schema_unlock().await.unwrap();
        // Its id, unless it failed before it had one.
        let ids = trx.itrx().unwrap().undone_ddl(0);
        assert!(created.is_err() || !ids.is_empty());
        let id = ids.first().map_or(0, |i| i.0);
        let by_name = e.open_table("db/n", None).await.map(drop);
        let by_id = e.open_table_using_id(TableId(id), None).await.map(drop);
        for r in [by_name, by_id] {
            let r = r.map_err(|e| e.code());
            assert_eq!(r, Err(DbErr::TableNotFound), "{n}");
        }
        // This also finds a table that is not committed, as in 1.0.6.
        let r = e.table_get_id("db/n").await.map_err(|e| e.code());
        assert!(matches!(r, Ok(_) | Err(DbErr::TableNotFound)), "{n}: {r:?}");
        trx.rollback().await.unwrap();
        drop(srv);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let bad = db.check("db/t", &[Some(old.clone())], false).await;
        assert!(bad.is_empty(), "{n}: {bad:#?}");
        if created.is_ok() {
            break;
        }
        failed += 1;
    }
    println!("{failed} reads");
    assert!(failed > 3, "{failed}");
}

/// As long as a page of its undo log can't be read, a recovered transaction
/// stays open. Meanwhile others can open and create tables.
#[tokio::test(start_paused = true)]
async fn others_go_on_before_recovery_tries_again() {
    let old = deep();
    let (dir, page_no, _) = crash_with_a_long_undo_log(&old).await;
    let io = CrashIo::new();
    io.fail_reads_of(Some(page_no));
    let db = Db::start(dir, 512, io, 0).await;
    let srv = db.engine.srv().unwrap().clone();
    let begin = tokio::time::Instant::now();
    while begin.elapsed() < LIMIT {
        assert_eq!(srv.trx_sys.trx_list().len(), 1);
        let others = async {
            drop(db.engine.open_table("db/t", None).await.unwrap());
            let trx = db.begin().await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_create(&schema("db/x")).await.unwrap();
            trx.rollback().await.unwrap();
        };
        let r = tokio::time::timeout(LIMIT / 600, others).await;
        r.expect("waits for the rollback");
        tokio::time::sleep(LIMIT / 600).await;
    }
    db.io.fail_reads_of(None);
    srv.wait_for_recovered_rollback().await.unwrap();
    drop(srv);
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The engine can't read the columns of `db/t`, while an open transaction has
/// changes in it, and purge has work there. That isn't a dropped table: the
/// transaction stays, and is rolled back once they can be read (tables B12).
async fn start_with_an_unreadable_definition(force: u32) {
    let none = table(std::iter::empty());
    let db = Db::open(Db::files(&none).await, 512).await;
    create_wide_table(&db).await;
    // It gets a new id.
    db.engine.table_truncate("db/t").await.unwrap();
    let trx = db.begin().await;
    let rows = small().rows.into_iter();
    let rows: Vec<_> = rows.map(|(id, r)| Stmt::Insert(id, r)).collect();
    let old = run_all(&db, &trx, &rows, &none).await;
    trx.commit().await.unwrap();
    // Keeps the next change from being purged before the crash.
    let reader = db.engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = db.engine.open_table("db/t", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    let trx = db.begin().await;
    let old = run_all(&db, &trx, &[Stmt::Delete(4)], &old).await;
    trx.commit().await.unwrap();
    let trx = db.begin().await;
    run_all(&db, &trx, &[Stmt::Delete(2), Stmt::Insert(1, row(1))], &old)
        .await;

    let page_no = last_page_of_columns(&db).await;
    drop(c);
    let dir = crash_after_a_checkpoint(db, (trx, reader)).await;
    remove_copies(dir.path(), page_no);

    let io = CrashIo::new();
    io.fail_reads_of(Some(page_no));
    let db = Db::start(dir, 512, io, force).await;
    let srv = db.engine.srv().unwrap().clone();
    tokio::time::sleep(LIMIT).await;
    let open = srv.trx_sys.trx_list().len();
    let mut purger = srv.row_env().purger();
    let purge = srv.purge.run_until_idle(&mut purger).await;
    // A foreign key check looks for the table by its name.
    let dict = srv.row_env().dict.clone().unwrap();
    let trx = srv.trx_sys.trx_allocate();
    dict.table_get(&trx, b"db/t").await.unwrap_err();
    db.io.fail_reads_of(None);
    dict.table_get(&trx, b"db/t").await.unwrap().unwrap();
    assert!(dict.table_get(&trx, b"db/x").await.unwrap().is_none());
    srv.wait_for_recovered_rollback().await.unwrap();
    drop((dict, trx, purger, srv));
    let _ = db.engine.shutdown(ShutdownMode::Normal).await;
    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(old)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
    assert_eq!(open, 1);
    assert!(purge.is_err());
}

#[rstest]
#[case(0)]
#[case(1)]
fn a_failed_read_of_a_definition_keeps_the_undo(#[case] force: u32) {
    let run = || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().start_paused(true).build().unwrap();
        rt.block_on(start_with_an_unreadable_definition(force));
    };
    run();
    plant(Some(Plant::UnreadableIsDropped));
    let r = std::panic::catch_unwind(run);
    plant(None);
    assert!(r.is_err());
}

/// The page is damaged for good, so the transaction can't be rolled back. The
/// engine starts nevertheless. Nobody knows all tables that the transaction
/// has changed, so no index can be created on any and none can be dropped, but
/// a table can be read and changed. Level 3 is no way out.
#[rstest]
#[tokio::test(start_paused = true)]
async fn start_with_a_damaged_undo_log(#[values(0, 1, 2, 3)] force: u32) {
    let old = deep();
    let (dir, page_no, _) = crash_with_a_long_undo_log(&old).await;
    damage(dir.path(), page_no);

    let db = Db::start(dir, 512, CrashIo::new(), force).await;
    let srv = db.engine.srv().unwrap().clone();
    let r = srv.wait_for_recovered_rollback().await;
    assert_eq!(r.is_err(), force < 3, "level 3 leaves it out");
    for name in ["db/t", "db/n"] {
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = trx.index_schema_create("by_x", name).await.unwrap();
        s.add_col("v", 0).unwrap();
        let e = trx.index_create(&s).await.unwrap_err();
        assert_eq!(e.code(), DbErr::LockWaitTimeout, "{name}");
        trx.rollback().await.unwrap();
    }
    let trx = db.begin().await;
    run_all(&db, &trx, &[Stmt::Insert(999, row(999))], &old).await;
    trx.commit().await.unwrap();
    assert_eq!(db.table("db/n").await.unwrap().rows.len(), 0);
    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let e = trx.table_drop("db/n").await.unwrap_err();
    assert_eq!(e.code(), DbErr::LockWaitTimeout);
    trx.rollback().await.unwrap();
    let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
}

/// As [`start_with_a_damaged_undo_log`], but the start can't load `db/n`
/// either. The transaction gets its lock on that table, too, which matters
/// once the table can be read again.
#[tokio::test(start_paused = true)]
async fn start_with_a_damaged_undo_log_and_an_unreadable_table() {
    let (dir, page_no, columns) = crash_with_a_long_undo_log(&deep()).await;
    damage(dir.path(), page_no);
    remove_copies(dir.path(), columns);
    let io = CrashIo::new();
    io.fail_reads_of(Some(columns));
    let db = Db::start(dir, 512, io, 0).await;
    let srv = db.engine.srv().unwrap().clone();
    assert!(srv.dict.table_check_if_in_cache(b"db/n").is_none());
    db.io.fail_reads_of(None);

    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = trx.index_schema_create("by_x", "db/n").await.unwrap();
    s.add_col("v", 0).unwrap();
    let e = trx.index_create(&s).await.unwrap_err();
    assert_eq!(e.code(), DbErr::LockWaitTimeout);
    trx.rollback().await.unwrap();
    drop(srv);
    let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
}

/// A read of the definition of `db/n` fails. That is no damage: neither the
/// clean-up after a crash of an older version nor a DROP removes the table.
/// Then it is damaged, and a transaction from before the crash still has a lock
/// on it, so that it can't be dropped either.
#[tokio::test(start_paused = true)]
async fn a_drop_of_an_unreadable_table() {
    let (dir, page_no, columns) = crash_with_a_long_undo_log(&deep()).await;
    damage(dir.path(), page_no);
    remove_copies(dir.path(), columns);
    let io = CrashIo::new();
    io.fail_reads_of(Some(columns));
    let db = Db::start(dir, 512, io, 0).await;
    let srv = db.engine.srv().unwrap().clone();
    let drops = async || {
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        let r = trx.table_drop("db/n").await;
        trx.rollback().await.unwrap();
        r.unwrap_err().code()
    };
    let id = {
        let g = srv.dict.mutex_enter().await;
        *srv.loader().table_ids(&g).await.unwrap().iter().max().unwrap()
    };
    assert_eq!(drops().await, DbErr::Error);
    db.io.fail_reads_of(None);
    // Only one read fails.
    db.io.fail_read_of(columns);
    assert_eq!(drops().await, DbErr::Error);
    db.io.fail_read_of(columns);
    let t = srv.trx_sys.trx_allocate();
    let latch = srv.dict.lock_data_dictionary().await;
    let ops = SrvDdl::new(&srv, &t).await.unwrap();
    ops.ddl()
        .cleanup_after_rollback(&latch, &ops.dtrx, TrxDictOp::Table, id)
        .await
        .unwrap_err();
    assert!(db.io.read_of_failed());
    drop((ops, latch));
    t.commit().await.unwrap();

    assert_eq!(db.engine.table_get_id("db/n").await.unwrap().0, id);
    api0drop_tests::damage(&db.engine, "db/n", "no column", &["db/n"]).await;
    assert_eq!(drops().await, DbErr::TableIsBeingUsed);
    // The transaction has a lock on `db/t`, too, which comes first.
    let r = db.engine.database_drop("db").await;
    assert_eq!(r.unwrap_err().code(), DbErr::LockWaitTimeout);
    assert!(db.engine.open_table("db/t", None).await.is_ok());
    let r = db.engine.table_get_id("db/n").await;
    assert_eq!(r.unwrap_err().code(), DbErr::Corruption);
    drop(srv);
    let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
}

/// The `n`-th read of a statement fails. The statement is then undone as a
/// whole, and the transaction can be committed, unless the engine stops.
#[rstest]
#[case(Stmt::Insert(999, (3, 999, 20_000, 1)))]
#[case(Stmt::Insert(711, (3, 711, 100, 1)))]
#[case(Stmt::Update(200, (3, 999, 20_000, 1)))]
#[case(Stmt::Delete(200))]
#[tokio::test(start_paused = true)]
async fn statement_with_a_failed_read(#[case] s: Stmt) {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let mut found = Vec::new();
    for n in 0.. {
        let db = Db::on_copy(setup.files.path(), setup.frames).await;
        let trx = db.begin().await;
        let some = run_all(&db, &trx, &FIRST, &old).await;
        let e = &db.engine;
        let mut c = match s {
            Stmt::Insert(..) => {
                let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
                c.lock(LckMode::Ix).await.unwrap();
                c
            }
            Stmt::Update(id, _) | Stmt::Delete(id) => at(e, &trx, id).await,
        };
        let mut t = c.clust_read_tuple_create();
        db.io.fail_read(n);
        let r = match s {
            Stmt::Insert(id, r) => {
                write(&mut t, id, r);
                c.insert_row(&t).await
            }
            Stmt::Update(_, r) => update(&mut c, r).await,
            Stmt::Delete(_) => c.delete_row().await,
        };
        let failed = db.io.read_failed();
        db.io.fail_read(u64::MAX);
        drop(c);
        let (db, committed) = db.commit_or_restart(trx).await;
        assert!(committed || r.is_err());
        let now = match r {
            _ if !committed => old.clone(),
            Ok(()) => s.apply(&some),
            Err(_) => some,
        };
        let bad = db.check("db/t", &[Some(now)], false).await;
        if !bad.is_empty() {
            found.push(format!("{n}: {r:?}: {bad:#?}"));
        }
        if !failed {
            assert!(n > 0, "it reads nothing");
            break;
        }
    }
    assert!(found.is_empty(), "{} bad:\n{}", found.len(), found.join("\n"));
}

/// The page that a commit can't read.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Unread {
    /// The page of the log of the inserts, which it changes first.
    Inserts,
    /// The page of the log of the updates, which it changes next.
    Updates,
    /// The header of the rollback segment, for the history list.
    Header,
    /// The page of the log that is first in the history list.
    History,
    /// The page with the segments, to free the log of the inserts after the
    /// commit.
    Segments,
}

/// Reads `db/t` until page `page_no` of the system tablespace is not in the
/// pool, and lets its next read fail. Doesn't read the rows, for which it would
/// need the undo log.
async fn fail_next_read(db: &Db, page_no: u32) {
    let srv = db.engine.srv().unwrap().clone();
    let page = PageId { space_id: 0, page_no };
    // Clean pages leave the pool first.
    let pool = &srv.stack.pool;
    srv.log.make_checkpoint_at(pool, None, true).await.unwrap();
    let len = db.dir.path().join("db/t.ibd").metadata().unwrap().len();
    let space_id = srv.dict.tables_lru()[0].space;
    assert_ne!(space_id, 0);
    for page_no in (0..(len / UNIV_PAGE_SIZE as u64) as u32).cycle().take(5000)
    {
        if !pool.peek(page) {
            break;
        }
        // The second time, the page becomes younger than `page`.
        for _ in 0..2 {
            let id = PageId { space_id, page_no };
            let get = pool.get(id, LatchMode::Shared, GetMode::Always);
            drop(get.await.unwrap());
        }
    }
    assert!(!pool.peek(page), "{page} stays in the pool");
    db.io.fail_read_of(page_no);
}

/// A commit can't read a page. It gets all of them before it changes one, so
/// the engine goes on, and the transaction is rolled back. After the commit,
/// only the log of the inserts can't be freed. The transaction is never left
/// open.
#[rstest]
#[tokio::test(start_paused = true)]
async fn commit_with_a_failed_read(
    #[values(
        Unread::Inserts,
        Unread::Updates,
        Unread::Header,
        Unread::History,
        Unread::Segments
    )]
    unread: Unread,
) {
    use crate::{
        fsp::fsp0types::FSEG_HDR_PAGE_NO, mach::mach0data::mach_read_from_4,
        trx::trx0undo::fseg_hdr,
    };
    let committed = unread == Unread::Segments;
    let mut old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    // Keeps purge away.
    let view = db.begin().await;
    let mut c = db.engine.open_table("db/t", Some(&view)).await.unwrap();
    c.first().await.unwrap();
    drop(c);
    let trx = db.begin().await;
    let mut new = if committed {
        // More than one page of undo log, which is not kept for later.
        let ids = (0..1500).map(|i| 20_000 + i);
        let s: Vec<_> = ids.map(|i| Stmt::Insert(i, (i, i, 10, 1))).collect();
        run_all(&db, &trx, &s, &old).await
    } else {
        run_all(&db, &trx, &FIRST, &old).await
    };
    let srv = db.engine.srv().unwrap().clone();
    let logs = trx.itrx().unwrap().undo_logs();
    let undo = match unread {
        Unread::Inserts | Unread::Segments => &logs.insert_undo,
        _ => &logs.update_undo,
    };
    let undo = undo.as_ref().unwrap();
    let (rseg_id, mut page_no) = (undo.rseg_id, undo.hdr_page_no);
    drop(logs);
    match unread {
        Unread::Inserts | Unread::Updates => {}
        Unread::Header => {
            page_no = srv.trx_sys.rseg(rseg_id).unwrap().lock().page_no;
        }
        Unread::History => {
            // Somebody else commits in the same rollback segment.
            for id in (300..).step_by(2) {
                let other = db.begin().await;
                let s = [Stmt::Update(id, (id, id, 10, 3))];
                old = run_all(&db, &other, &s, &old).await;
                new = s[0].apply(&new);
                let logs = other.itrx().unwrap().undo_logs();
                let undo = logs.update_undo.as_ref().unwrap();
                let at = (undo.rseg_id, undo.hdr_page_no);
                drop(logs);
                other.commit().await.unwrap();
                if at.0 == rseg_id {
                    assert_ne!(at.1, page_no);
                    page_no = at.1;
                    break;
                }
            }
        }
        Unread::Segments => {
            let mut io = srv.io.mtr().await.unwrap();
            let at = fseg_hdr(page_no).off + FSEG_HDR_PAGE_NO;
            let p = io.page(0, page_no).await.unwrap();
            page_no = mach_read_from_4(&p[at..]);
            io.commit().await.unwrap();
        }
    }
    drop(srv);
    fail_next_read(&db, page_no).await;
    let r = trx.commit().await;
    assert!(db.io.read_of_failed());
    assert_eq!(r.is_ok(), committed, "{r:?}");
    view.commit().await.unwrap();
    let now = if committed { new } else { old };
    let bad = db.check("db/t", &[Some(now)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// *Transactions T-C8:* the log fails while a commit waits for the `n`-th time,
/// and its buffer is full. All readers still find the old rows, or all find the
/// new ones, or an error. The next start has the old rows if the log had failed
/// before. Returns `false` if the commit was over before that.
async fn log_fails_in_a_commit(setup: &Setup, n: usize) -> bool {
    let old = deep();
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let srv = db.engine.srv().unwrap().clone();
    let trx = db.begin().await;
    let new = run_all(&db, &trx, &FIRST, &old).await;
    srv.stack.pool.ensure_free(setup.frames as usize - 4).await.unwrap();
    // The log needs something to write.
    let other = db.begin().await;
    insert(&db.engine, &other, 999, row(999)).await.unwrap();

    let mut commit = Box::pin(trx.commit());
    let mut done = None;
    for _ in 0..n {
        let r = poll_fn(|cx| Poll::Ready(commit.as_mut().poll(cx))).await;
        if let Poll::Ready(r) = r {
            done = Some(r);
            break;
        }
        // The I/O goes on.
        tokio::task::yield_now().await;
    }
    let over = done.is_some();
    db.io.fail_log(true);
    // The commit may be writing the log itself.
    let flush = srv.log.flush_up_to(srv.log.get_lsn());
    tokio::time::timeout(Duration::from_secs(1), flush).await.ok();
    // A mini-transaction only waits for the log if its buffer is full as well.
    if srv.log.check_not_failed().is_err() {
        let is_full =
            |st: &mut crate::log::log0log::LogState| st.buf_free > st.buf_size;
        while !srv.log.with_state_locked(is_full) {
            srv.log.append(&[0; 100_000]);
        }
    }
    let committed = match done {
        Some(r) => r,
        None => tokio::time::timeout(LIMIT, commit).await.unwrap(),
    };

    let reader = db.begin().await;
    let rows = async {
        let mut c = db.engine.open_table("db/t", Some(&reader)).await?;
        let mut rows = BTreeMap::new();
        let mut r = c.first().await;
        while r.is_ok() {
            rows.extend([read(&mut c).await?]);
            r = c.next().await;
        }
        match r {
            Err(e) if e.code() != DbErr::EndOfIndex => Err(e),
            _ => Ok(rows),
        }
    };
    let rows = rows.await;
    drop((reader, other));
    drop(srv);
    db.io.fail_log(false);
    let end = db.engine.shutdown(ShutdownMode::Normal);
    let end = tokio::time::timeout(LIMIT, end).await.unwrap();
    // The write of the commit itself was under way already, and succeeded.
    assert!(end.is_err() || committed.is_ok(), "{n}: {committed:?}");
    let db = Db::open(db.dir, 512).await;
    let mut allowed = vec![Some(old.clone())];
    if let Ok(rows) = &rows {
        assert!(*rows == old.rows || *rows == new.rows, "{n}: {committed:?}");
        if *rows == new.rows {
            allowed.push(Some(new));
        }
    }
    let bad = db.check("db/t", &allowed, false).await;
    assert!(bad.is_empty(), "{n}: {bad:#?}");
    assert!(rows.is_ok() || committed.is_err(), "{n}");
    !over
}

#[tokio::test(start_paused = true)]
async fn a_commit_is_whole_when_the_log_fails() {
    let setup = Setup::new(&deep(), false).await;
    let mut n = 0;
    while log_fails_in_a_commit(&setup, n).await {
        n += 1;
    }
    assert!(n > 3, "{n}");
}

/// The rows that `trx` finds by `index`, and how the scan ends.
async fn scan_as(db: &Db, trx: &Trx, index: &str) -> (Vec<(u32, Row)>, DbErr) {
    let t = db.engine.open_table("db/t", Some(trx)).await.unwrap();
    let mut c = t.open_index_using_name(index).await.unwrap();
    c.set_cluster_access();
    let mut rows = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        match read(&mut c).await {
            Ok(row) => rows.push(row),
            Err(e) => return (rows, e.code()),
        }
        r = c.next().await;
    }
    (rows, r.unwrap_err().code())
}

/// *Transactions T-R8:* a reader needs an old version, and a page of the undo
/// log can't be read. It gets an error there, and neither another version nor
/// one row less. The next try finds everything.
async fn versions_with_a_failed_read() {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let reader = db.begin().await;
    let mut before = Vec::new();
    for index in ["PRIMARY", "by_k", "by_v"] {
        let (rows, e) = scan_as(&db, &reader, index).await;
        assert_eq!((rows.len(), e), (old.rows.len(), DbErr::EndOfIndex));
        before.push((index, rows));
    }
    // Two newer versions. The transaction of the last one is still open.
    let one = db.begin().await;
    let now = run_all(&db, &one, &scattered(), &old).await;
    let undo_pages = async |trx: &Trx| {
        let logs = trx.itrx().unwrap().undo_logs();
        let u = logs.update_undo.as_ref().unwrap();
        assert_ne!(u.hdr_page_no, u.top_page_no);
        [u.hdr_page_no, u.top_page_no]
    };
    let mut pages = undo_pages(&one).await.to_vec();
    one.commit().await.unwrap();
    let two = db.begin().await;
    let again: Vec<_> = (scattered().into_iter())
        .map(|s| match s {
            Stmt::Update(id, (k, v, len, b)) => {
                Stmt::Update(id, (k, v + 1, len, b + 1))
            }
            _ => unreachable!(),
        })
        .collect();
    run_all(&db, &two, &again, &now).await;
    pages.extend(undo_pages(&two).await);

    for page_no in pages {
        for (index, before) in &before {
            fail_next_read(&db, page_no).await;
            let (rows, e) = scan_as(&db, &reader, index).await;
            assert!(db.io.read_of_failed(), "{index}: {page_no} isn't read");
            // The table is read some rows ahead. If the error is met there, the
            // move to the row has already tried it again.
            if *index != "PRIMARY" || e != DbErr::EndOfIndex {
                assert_eq!(e, DbErr::Error, "{index}, page {page_no}");
            }
            let n = if e == DbErr::Error { rows.len() } else { before.len() };
            assert_eq!(rows, before[..n], "{index}, page {page_no}");
            let (rows, e) = scan_as(&db, &reader, index).await;
            assert_eq!(e, DbErr::EndOfIndex);
            assert_eq!(rows, *before, "{index}, page {page_no}, again");
        }
    }
}

/// Moves of a scan are dropped while they read a page of the table or the undo
/// log. The next one goes on after the last row that was returned, or says that
/// the cursor has no position. With read-ahead fewer moves wait for a page, so
/// fewer can be dropped.
#[rstest]
#[tokio::test(start_paused = true)]
async fn dropped_moves_of_a_scan(
    #[values(true, false)] up: bool,
    #[values((ReadAhead::Off, 10), (ReadAhead::Tree, 0))] (way, at_least): (
        ReadAhead,
        usize,
    ),
) {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let dir = tempfile::tempdir().unwrap();
    copy(setup.files.path(), dir.path());
    let io = CrashIo::new();
    let db = Db::start_with(dir, setup.frames, io, 0, Some(way)).await;
    db.engine.srv().unwrap().wait_for_recovered_rollback().await.unwrap();
    db.io.suspend();
    let reader = db.begin().await;
    let (mut rows, _) = scan_as(&db, &reader, "PRIMARY").await;
    assert_eq!(rows.len(), old.rows.len());
    if !up {
        rows.reverse();
    }
    // The reader needs an old version of each row.
    let writer = db.begin().await;
    let changes: Vec<_> = (old.rows.iter())
        .map(|(id, r)| Stmt::Update(*id, (r.0 + 5000, 1401 - id, 100, 9)))
        .collect();
    run_all(&db, &writer, &changes, &old).await;

    let mut c = db.engine.open_table("db/t", Some(&reader)).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    let mut n_dropped = 0;
    if up {
        c.first().await.unwrap()
    } else {
        c.last().await.unwrap()
    }
    for i in 0..rows.len() {
        assert!(read(&mut c).await.unwrap() == rows[i], "row {i}");
        if i + 1 == rows.len() {
            break;
        }
        let next = async |c: &mut Cursor<'_>| {
            if up { c.next().await } else { c.prev().await }
        };
        match drop_at(next(&mut c), i % 3 + 1).await {
            Cut::Done(r) => r.unwrap(),
            Cut::Dropped => {
                n_dropped += 1;
                if let Err(e) = next(&mut c).await {
                    assert_eq!(e.code(), DbErr::RecordNotFound);
                    key.write_u32(0, rows[i].0).unwrap();
                    let mode = if up { SrchMode::G } else { SrchMode::L };
                    c.moveto(&key, mode).await.into_result().unwrap();
                }
            }
            Cut::Panicked(e) => panic!("{e}"),
        }
    }
    assert!(n_dropped > at_least, "{n_dropped}");
}

/// The old versions of some rows can't be read, as a page of the undo log is
/// damaged. A scan returns all rows before the first of them, also if it meets
/// the error at a row ahead, and then the error. Once the page can be read, the
/// scan goes on there.
#[tokio::test(start_paused = true)]
async fn an_error_at_a_row_ahead() {
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let reader = db.begin().await;
    let (rows, _) = scan_as(&db, &reader, "PRIMARY").await;
    let writer = db.begin().await;
    // The first rows of the scan keep their versions.
    let changes: Vec<_> = (old.rows.iter().skip(40))
        .map(|(id, r)| Stmt::Update(*id, (r.0 + 5000, 1401 - id, 100, 9)))
        .collect();
    run_all(&db, &writer, &changes, &old).await;
    let page_no = {
        let logs = writer.itrx().unwrap().undo_logs();
        logs.update_undo.as_ref().unwrap().hdr_page_no
    };
    let mut c = db.engine.open_table("db/t", Some(&reader)).await.unwrap();
    c.first().await.unwrap();
    // The error comes in different places of what a move reads.
    for start in 0..15 {
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, rows[start].0).unwrap();
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        fail_next_read(&db, page_no).await;
        db.io.fail_reads_of(Some(page_no));
        for row in &rows[start..40] {
            assert!(read(&mut c).await.unwrap() == *row, "from {start}");
            if row.0 != rows[39].0 {
                c.next().await.unwrap();
            }
        }
        let e = c.next().await.unwrap_err();
        assert_eq!(e.code(), DbErr::Error, "from {start}");
        db.io.fail_reads_of(None);
        key.write_u32(0, rows[39].0).unwrap();
        c.moveto(&key, SrchMode::G).await.into_result().unwrap();
        assert!(read(&mut c).await.unwrap() == rows[40], "from {start}");
    }
}

/// The restore of a position waits for the page, and is dropped. The next one
/// finds the record again (the page is the same as before).
#[tokio::test(start_paused = true)]
async fn a_dropped_restore_of_a_position() {
    let setup = Setup::new(&deep(), false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap().0;
    let table = srv.adapters.row_env().table(id).unwrap();
    let def = &table.clust().def;
    let mut n_dropped = 0;
    for n in 1..6 {
        let mut m = srv.io.mtr().await.unwrap();
        let mut p = BtrPcur::new(def);
        p.open_at_index_side(&mut m, true, def, BTR_SEARCH_LEAF)
            .await
            .unwrap();
        for _ in 0..n * 100 {
            assert!(p.move_to_next_user_rec(&mut m).await.unwrap());
        }
        p.store_position(&mut m, def).unwrap();
        m.commit().await.unwrap();
        let at = (p.page(), p.rec());
        let held =
            srv.stack.pool.get(at.0, LatchMode::Exclusive, GetMode::Always);
        let held = held.await.unwrap();
        let mut m = srv.io.mtr().await.unwrap();
        let r = drop_at(p.restore_position(&mut m, def, BTR_SEARCH_LEAF), 1);
        n_dropped += u32::from(matches!(r.await, Cut::Dropped));
        m.commit().await.unwrap();
        drop(held);
        let mut m = srv.io.mtr().await.unwrap();
        let r = p.restore_position(&mut m, def, BTR_SEARCH_LEAF).await;
        assert_eq!((r, (p.page(), p.rec())), (Ok(true), at));
        m.commit().await.unwrap();
    }
    assert_eq!(n_dropped, 5);
}

#[test]
fn a_reader_gets_the_error_of_an_undo_page() {
    finds(Plant::UnreadableVersionSkipped, versions_with_a_failed_read);
}

/// A prepare can't read the page of an undo log. Then neither log is prepared,
/// and the prepare can be repeated (T-A5).
#[rstest]
#[tokio::test(start_paused = true)]
async fn prepare_with_a_failed_read(#[values(true, false)] inserts: bool) {
    use crate::trx::{
        trx0types::TrxState,
        trx0undo::{TrxUndoState, Xid},
    };
    let old = deep();
    let setup = Setup::new(&old, false).await;
    let db = Db::on_copy(setup.files.path(), setup.frames).await;
    let trx = db.begin().await;
    let itrx = trx.itrx().unwrap().clone();
    itrx.set_support_xa(true);
    let new = run_all(&db, &trx, &FIRST, &old).await;
    let states = async || {
        let logs = itrx.undo_logs();
        let logs = [&logs.insert_undo, &logs.update_undo];
        logs.map(|u| {
            let u = u.as_ref().unwrap();
            (u.hdr_page_no, u.state)
        })
    };
    let before = states().await;
    fail_next_read(&db, before[usize::from(!inserts)].0).await;
    itrx.prepare(Xid::default()).await.unwrap_err();
    assert!(db.io.read_of_failed());
    assert_eq!(itrx.state(), TrxState::Active);
    assert_eq!(states().await, before);
    itrx.prepare(Xid::default()).await.unwrap();
    assert_eq!(states().await.map(|s| s.1), [TrxUndoState::Prepared; 2]);
    drop(itrx);
    trx.commit().await.unwrap();
    let bad = db.check("db/t", &[Some(new)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Where a record of the clustered index has its id, after a byte that says
/// that it isn't NULL, and with the highest bit set.
fn id_at(rec: usize) -> std::ops::Range<usize> {
    rec + 1..rec + 5
}

const ID_BIT: u32 = 1 << 31;

/// The second leaf of the clustered index of `db/t`: its number, the ids on it,
/// the bytes of its records, and how few of them are merged into the first leaf.
async fn second_leaf(db: &Db) -> (PageId, Vec<u32>, usize, usize) {
    let srv = db.engine.srv().unwrap();
    let id = db.engine.table_get_id("db/t").await.unwrap();
    let table = srv.row_table(id.0).unwrap();
    let def = &table.clust().def;
    let mut io = srv.io.mtr().await.unwrap();
    let mut first = BtrPcur::new(def);
    let r = first.open_at_index_side(&mut io, true, def, BTR_SEARCH_LEAF);
    r.await.unwrap();
    let mut page = first.page();
    let p = io.page(page.space_id, page.page_no).await.unwrap();
    page.page_no = btr_page_get_next(p);
    assert_ne!(page.page_no, FILL_NULL);
    let room = page_get_max_insert_size_after_reorganize(p, 1);
    let limit = BTR_CUR_PAGE_COMPRESS_LIMIT
        .min(room.saturating_sub(UNIV_PAGE_SIZE / 8));
    let p = io.page(page.space_id, page.page_no).await.unwrap();
    let mut ids = Vec::new();
    let mut rec = page_get_infimum_rec(p);
    for _ in 0..page_get_n_recs(p) {
        rec = page_rec_get_next(p, rec).unwrap();
        ids.push(mach_read_from_4(&p[id_at(rec)]) ^ ID_BIT);
    }
    let size = page_get_data_size(p);
    io.commit().await.unwrap();
    (page, ids, size, limit)
}

/// A split, or a merge by the purge, meets a damaged page: the first key of a
/// leaf is wrong in memory, so its father seems to lead to another page. That
/// is noticed before the first change. So the engine goes on, and the tree is
/// whole when the page is, also after a crash. Only for the plain format: with
/// a high key, a split and a merge don't look for the father by the first key.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_damaged_page_in_a_tree_change(#[values(false, true)] merge: bool) {
    if PageFormat::from_env() != PageFormat::Plain {
        return;
    }
    let setup = Setup::new(&deep(), false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let mut want = deep();
    // The first leaf has room for a merge, and the others don't.
    let (mut leaf, mut ids, mut size, limit) = second_leaf(&db).await;
    let mut view = None;
    while merge && view.is_none() {
        // The last row that can go without a merge keeps the purge waiting.
        let last = size - size / ids.len() < limit;
        if last {
            let trx = db.begin().await;
            let mut c =
                db.engine.open_table("db/t", Some(&trx)).await.unwrap();
            c.first().await.unwrap();
            drop(c);
            view = Some(trx);
        }
        let trx = db.begin().await;
        let s = [Stmt::Delete(ids.pop().unwrap())];
        want = run_all(&db, &trx, &s, &want).await;
        trx.commit().await.unwrap();
        tokio::time::sleep(LIMIT).await;
        let now = second_leaf(&db).await;
        assert_eq!(now.1.len(), ids.len() + usize::from(last));
        (leaf, size) = (now.0, now.2);
    }

    let srv = db.engine.srv().unwrap().clone();
    let write_first_id = async |id: u32| {
        let pool = &srv.stack.pool;
        let get = pool.get(leaf, LatchMode::Exclusive, GetMode::Always);
        let Some(PageGuard::Write(mut g)) = get.await.unwrap() else {
            panic!()
        };
        let p = g.page_and_zip_internal().0;
        let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        let old = mach_read_from_4(&p[id_at(rec)]) ^ ID_BIT;
        p[id_at(rec)].copy_from_slice(&(id | ID_BIT).to_be_bytes());
        old
    };
    assert_eq!(write_first_id(1).await, ids[0]);

    let trx = db.begin().await;
    if let Some(view) = view {
        view.commit().await.unwrap();
        tokio::time::sleep(LIMIT).await;
        // The purge has not got on.
        assert_eq!(second_leaf(&db).await.1.len(), ids.len() + 1);
    } else {
        let id = ids[ids.len() / 2] + 1;
        let r = insert(&db.engine, &trx, id, (id, id, 7000, 1)).await;
        assert_eq!(r.unwrap_err().code(), DbErr::Corruption);
    }
    assert!(!srv.stack.env.has_stopped());
    write_first_id(ids[0]).await;
    want = run_all(&db, &trx, &[Stmt::Update(1000, row(1000))], &want).await;
    trx.commit().await.unwrap();
    drop(srv);
    db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();

    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(want)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A page outside the trees is wrong in memory: the header page of an undo
/// log, the inode of an index that is dropped, or the list of the free extents
/// of its tablespace. If that is noticed after the first change, the engine
/// stops, and nothing of the half change is there after a restart. The dry run
/// of `fsp` notices it before, and the engine goes on.
#[rstest]
#[case("undo page", false)]
#[case("inode", false)]
#[case("free list", false)]
#[case("list of the inode", false)]
#[tokio::test(start_paused = true)]
async fn a_damaged_page_outside_the_trees(
    #[case] what: &str,
    #[case] changed: bool,
) {
    let setup = Setup::new(&deep(), false).await;
    let db = Db::on_copy(setup.files.path(), 512).await;
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap();
    let table = srv.row_table(id.0).unwrap();
    let by_v = table.indexes.iter().find(|i| i.dict.name == "by_v");
    let mut m = srv.io.mtr().await.unwrap();
    let def = &by_v.unwrap().def;
    btr_validate_index(&mut m, def).await.unwrap();
    drop(m);
    let trx = db.begin().await;
    let first = Stmt::Update(2, (1002, 1, 900, 0));
    run_all(&db, &trx, &[first], &deep()).await;

    // Two bytes of an address in a list or of a number.
    let (space, inode) = (def.space, def.segs.get().unwrap().leaf);
    let (space_id, page_no, off, value) = match what {
        "undo page" => {
            let logs = trx.itrx().unwrap().undo_logs();
            let undo = logs.update_undo.as_ref().unwrap();
            let list = page_list_addr(undo.hdr_page_no);
            (undo.space, list.page_no, list.off() + FLST_LAST + 4, [0xFF; 2])
        }
        "inode" => (
            space,
            inode.page_no,
            inode.off + FSEG_NOT_FULL_N_USED + 2,
            [0; 2],
        ),
        "list of the inode" => {
            let list = inode.list(FsegList::NotFull);
            (space, list.page_no, list.off() + FLST_FIRST + 4, [0xFF; 2])
        }
        _ => {
            let list = FspList::Free.base();
            (space, list.page_no, list.off() + FLST_LAST + 4, [0xFF; 2])
        }
    };
    let page = PageId { space_id, page_no };
    let write = async |value: [u8; 2]| {
        let pool = &srv.stack.pool;
        let get = pool.get(page, LatchMode::Exclusive, GetMode::Always);
        let Some(PageGuard::Write(mut g)) = get.await.unwrap() else {
            panic!()
        };
        let p = g.page_and_zip_internal().0;
        let old = [p[off], p[off + 1]];
        p[off..off + 2].copy_from_slice(&value);
        old
    };
    let sound = write(value).await;

    let mut want = deep();
    let mut failed = None;
    if what == "undo page" {
        for id in 2..=700 {
            let mut c = at(&db.engine, &trx, id * 2).await;
            let r = update(&mut c, (id * 2 + 1000, 1, 900, 0)).await;
            drop(c);
            if let Err(e) = r {
                failed = Some(e.code());
                break;
            }
        }
        assert!(failed.is_some(), "the undo log got its pages");
        write(sound).await;
        trx.rollback().await.unwrap();
    } else {
        trx.rollback().await.unwrap();
        want.indexes.pop();
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        let by_v = db.engine.index_get_id("db/t", "by_v").await.unwrap();
        trx.index_drop(by_v).await.unwrap();
        // It is committed before the pages are freed.
        let _ = trx.commit().await;
        let _ = srv.free_dropped_indexes(true).await;
    }
    assert_eq!(srv.stack.env.has_stopped(), changed);
    if !changed {
        write(sound).await;
        let trx = db.begin().await;
        run_all(&db, &trx, &[Stmt::Insert(1, row(1))], &want).await;
        trx.rollback().await.unwrap();
    }
    drop((srv, table));
    let r = db.engine.shutdown(ShutdownMode::Normal).await;
    assert_eq!(r.is_err(), changed);
    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(want)], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The inode of a dropped index is damaged in the file, too, so no start can
/// free the index. The log says so each time, and the table can be used.
/// `force_recovery` 1 leaves the index alone.
#[test]
fn a_dropped_index_with_a_damaged_inode() {
    let log = Logged::of(Level::ERROR, || {
        let mut b = tokio::runtime::Builder::new_current_thread();
        let rt = b.enable_all().start_paused(true).build().unwrap();
        rt.block_on(free_an_index_with_a_damaged_inode());
    });
    let says = |l: &&str| l.contains("the tree of the dropped index");
    assert_eq!(log.lines().filter(says).count(), 3, "{log}");
}

async fn free_an_index_with_a_damaged_inode() {
    let setup = Setup::new(&small(), false).await;
    let mut db = Db::on_copy(setup.files.path(), 512).await;
    let old = deep();
    let trx = db.begin().await;
    for (id, r) in old.rows.iter().filter(|r| !small().rows.contains_key(r.0))
    {
        insert(&db.engine, &trx, *id, *r).await.unwrap();
    }
    trx.commit().await.unwrap();
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap();
    let table = srv.row_table(id.0).unwrap();
    let mut m = srv.io.mtr().await.unwrap();
    let def = &table.indexes[2].def;
    btr_validate_index(&mut m, def).await.unwrap();
    let inode = def.segs.get().unwrap().leaf;
    let mut p = m.page_mut(def.space, inode.page_no).await.unwrap();
    p.write_u32(inode.off + FSEG_NOT_FULL_N_USED, 0);
    m.commit().await.unwrap();
    drop(m);
    drop((table, srv));

    let trx = db.begin().await;
    trx.schema_lock_exclusive().await.unwrap();
    let by_v = db.engine.index_get_id("db/t", "by_v").await.unwrap();
    trx.index_drop(by_v).await.unwrap();
    let _ = trx.commit().await;
    for force in [0, 0, 1] {
        tokio::time::sleep(LIMIT).await;
        let srv = db.engine.srv().unwrap().clone();
        assert!(!srv.stack.env.has_stopped(), "before {force}");
        drop(srv);
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        db = Db::start(db.dir, 512, CrashIo::new(), force).await;
    }
    tokio::time::sleep(LIMIT).await;
    let trx = db.begin().await;
    insert(&db.engine, &trx, 1, row(1)).await.unwrap();
    trx.commit().await.unwrap();
    let t = db.table("db/t").await.unwrap();
    assert_eq!((t.indexes.len(), t.rows.len()), (2, old.rows.len() + 1));
    assert!(!db.engine.srv().unwrap().stack.env.has_stopped());
    let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
}

/// A dropped CREATE DATABASE leaves no transaction behind. The database was
/// dropped before, and its directory is still there because of a cursor.
#[tokio::test(start_paused = true)]
async fn a_dropped_database_create() {
    let setup = Setup::new(&small(), false).await;
    sweep(&setup, 1, async |db, knife| {
        let e = &db.engine;
        let c = e.open_table("db/t", None).await.unwrap();
        e.database_drop("db").await.unwrap();
        let r = knife.run(e.database_create("db")).await;
        r.unwrap_or(Ok(())).unwrap();
        let srv = e.srv().unwrap().clone();
        let ended = async {
            while !srv.trx_sys.state().trx_list.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(60), ended);
        ended.await.expect("a transaction stays open");
        drop(c);
        e.database_create("db").await.unwrap();
        while srv.dict.has_dropped_indexes() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(db.dir.path().join("db").is_dir());
        vec![None]
    })
    .await;
}

/// A CREATE TABLE fails at each of its reads or is dropped at each of its
/// waits. The table is the missing parent of a constraint. While it is half
/// created, others may meet it: a check of the foreign key, a DROP DATABASE and
/// purge. Once it is undone, nothing of it is left in the cache, and it can be
/// created, by the same transaction, too.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_create_table_is_undone_after_each_step(
    #[values("half created", "failed", "dropped")] how: &str,
    #[values(true, false)] own_file: bool,
) {
    let files = tempfile::tempdir().unwrap();
    let e = meet::start(files.path()).await;
    meet::create(&e, "db/p", false, 10).await;
    meet::create(&e, "db/c", false, 0).await;
    meet::cascade(&e, "db/c").await;
    let d = meet::ddl(&e).await;
    {
        let srv = e.srv().unwrap().clone();
        let mut ops = SrvDdl::new(&srv, d.itrx().unwrap()).await.unwrap();
        ops.dtrx.check_foreigns = false;
        let taken = d.take_latch();
        let latch = taken.get().unwrap();
        let ddl = ops.ddl();
        ddl.drop_table(latch, &ops.dtrx, b"db/p", false).await.unwrap();
    }
    d.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let not_found = Err(DbErr::TableNotFound);
    let mut n = usize::from(how == "dropped");
    loop {
        let db = Db::on_copy(files.path(), 512).await;
        let e = &db.engine;
        e.cfg_set("file_per_table", CfgValue::Bool(own_file)).unwrap();
        let srv = e.srv().unwrap().clone();
        let last = {
            let g = srv.dict.mutex_enter().await;
            *srv.loader().table_ids(&g).await.unwrap().iter().max().unwrap()
        };
        let trx = db.begin().await;
        trx.schema_lock_exclusive().await.unwrap();
        srv.stack.pool.ensure_free(508).await.unwrap();
        let s = meet::schema("db/p", false);
        let cached = |id| {
            srv.dict.table_get_on_id_in_cache(id).is_some()
                || srv.row_table(id).is_some()
        };
        // Each try to create the table takes the next id.
        let gone = || {
            srv.dict.table_check_if_in_cache(b"db/p").is_none()
                && !(last + 1..last + 5).any(cached)
        };
        let done = match how {
            "half created" => {
                db.io.fail_read(n as u64);
                let r = api0trx::create_table_low(&srv, &trx, &s).await;
                db.io.fail_read(u64::MAX);
                trx.schema_unlock().await.unwrap();
                srv.wake_purge();
                let r2 = e.open_table("db/p", None).await.map(drop);
                assert_eq!(r2.map_err(|e| e.code()), not_found);
                let other = db.begin().await;
                let r2 = meet::insert(e, &other, "db/c", (5, 5, 0)).await;
                assert_eq!(r2.unwrap_err().code(), DbErr::NoReferencedRow);
                other.rollback().await.unwrap();
                let r2 = e.database_drop("db").await;
                assert_eq!(r2.unwrap_err().code(), DbErr::LockWaitTimeout);
                r.is_ok()
            }
            "failed" => {
                db.io.fail_read(n as u64);
                let r = trx.table_create(&s).await;
                db.io.fail_read(u64::MAX);
                r.is_ok()
            }
            _ => match drop_at(trx.table_create(&s), n).await {
                Cut::Done(r) => {
                    r.unwrap();
                    true
                }
                Cut::Dropped => {
                    trx.itrx().unwrap().wait_unfinished().await;
                    false
                }
                Cut::Panicked(p) => panic!("{n}: {p}"),
            },
        };
        assert!(!done || cached(last + 1));
        let trx = if how == "half created" {
            trx.rollback().await.unwrap();
            assert!(gone(), "{how} {n}: it is still in the cache");
            let trx = db.begin().await;
            trx.schema_lock_exclusive().await.unwrap();
            trx.table_create(&s).await.unwrap();
            trx
        } else {
            if !done {
                assert!(gone(), "{how} {n}: it is still in the cache");
                trx.table_create(&s).await.unwrap();
            }
            trx
        };
        trx.commit().await.unwrap();
        let trx = db.begin().await;
        meet::insert(e, &trx, "db/c", (5, 5, 0)).await.unwrap_err();
        trx.rollback().await.unwrap();
        let trx = db.begin().await;
        meet::insert(e, &trx, "db/p", (5, 5, 0)).await.unwrap();
        trx.commit().await.unwrap();
        assert_eq!(meet::rows(e, "db/p").await.len(), 1);
        drop(srv);
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        let left = std::fs::read_dir(db.dir.path().join("db")).unwrap();
        let mut left: Vec<_> = left
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let new = if own_file { &["c.ibd", "p.ibd"][..] } else { &["c.ibd"] };
        assert_eq!(left, new, "{how} {n}");
        let e = meet::start(db.dir.path()).await;
        assert_eq!(meet::rows(&e, "db/p").await.len(), 1);
        // The constraint finds its new parent when it is loaded.
        let trx = meet::begin(&e).await;
        meet::insert(&e, &trx, "db/c", (5, 5, 0)).await.unwrap();
        trx.commit().await.unwrap();
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        if done {
            break;
        }
        n += 1;
    }
    assert!(n > 3, "{n}");
}

/// While a cursor opens the read view of a transaction, another thread ends
/// the transaction, as a C program can. The view doesn't stay open.
#[tokio::test]
async fn no_read_view_is_opened_after_the_close() {
    let files = tempfile::tempdir().unwrap();
    let e = meet::start(files.path()).await;
    let trx = meet::begin(&e).await;
    let t = trx.itrx().unwrap().clone();
    let (closed, is_closed) = std::sync::mpsc::channel();
    let mut closer = None;
    let ended = || {
        // The handle is given away right after this check.
        let t = t.clone();
        closer = Some(std::thread::spawn(move || {
            t.close_read_view();
            closed.send(()).unwrap();
        }));
        let r = is_closed.recv_timeout(Duration::from_millis(200));
        assert!(r.is_err(), "closed between the check and the view");
        false
    };
    t.assign_read_view_unless(ended).unwrap();
    closer.unwrap().join().unwrap();
    assert!(t.read_view().is_none());
    assert!(t.assign_read_view_unless(|| true).is_err());
    assert!(t.read_view().is_none());
    trx.rollback().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The DROP of a damaged table fails at each read, or is dropped at each wait,
/// or the engine crashes there. Then the table is there as it was, and can be
/// dropped again. The other table is never touched.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_drop_of_a_damaged_table_stops(
    #[values("failed", "dropped", "crash")] how: &str,
    #[values(true, false)] own: bool,
    #[values(true, false)] database: bool,
) {
    let files = {
        let dir = tempfile::tempdir().unwrap();
        let e = meet::start(dir.path()).await;
        e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
        meet::create(&e, "db/t", false, 10).await;
        meet::create(&e, "db/u", false, 20).await;
        e.database_create("db2").await.unwrap();
        api0drop_tests::damage(&e, "db/t", "no column", &["db/t"]).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        dir
    };
    let gone = async |e: &Engine, name: &str| {
        e.table_get_id(name).await.map_err(|e| e.code())
            == Err(DbErr::TableNotFound)
    };
    let mut n = usize::from(how != "failed");
    loop {
        let mut db = Db::on_copy(files.path(), 512).await;
        let before = api0drop_tests::system_rows(&db.engine).await;
        let srv = db.engine.srv().unwrap().clone();
        srv.stack.pool.ensure_free(508).await.unwrap();
        let trx = db.begin().await;
        if !database {
            trx.schema_lock_exclusive().await.unwrap();
        }
        let e = db.engine.clone();
        let call = async {
            match database {
                true => e.database_drop("db").await,
                false => trx.table_drop("db/t").await,
            }
        };
        let done = if how == "failed" {
            db.io.fail_read(n as u64);
            let r = call.await;
            db.io.fail_read(u64::MAX);
            r.is_ok()
        } else {
            match drop_at(call, n).await {
                Cut::Done(r) => {
                    r.unwrap();
                    true
                }
                Cut::Dropped => false,
                Cut::Panicked(p) => panic!("{n}: {p}"),
            }
        };
        if how == "crash" && !done {
            drop(srv);
            let _ = db.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
            drop((trx, e));
            db = Db::open(db.dir, 512).await;
        } else {
            srv.trx_sys.shared.unfinished.wait().await;
            trx.commit().await.unwrap();
            drop((srv, e));
        }
        let e = &db.engine;
        // A DROP DATABASE commits, so it can have ended although nobody waited.
        let ended = done || database && gone(e, "db/t").await;
        assert_eq!(gone(e, "db/t").await, ended, "{n}");
        assert_eq!(gone(e, "db/u").await, database && ended, "{n}");
        if !ended {
            let now = api0drop_tests::system_rows(e).await;
            assert_eq!(now, before, "{n}");
            assert_eq!(meet::rows(e, "db/u").await.len(), 20);
            if database {
                e.database_drop("db").await.unwrap();
            } else {
                let trx = db.begin().await;
                trx.schema_lock_exclusive().await.unwrap();
                trx.table_drop("db/t").await.unwrap();
                trx.commit().await.unwrap();
            }
        }
        let srv = e.srv().unwrap().clone();
        srv.free_dropped_indexes(true).await.unwrap();
        assert!(!srv.dict.has_dropped_indexes(), "{n}");
        drop(srv);
        e.cfg_set("file_per_table", CfgValue::Bool(own)).unwrap();
        meet::create(e, "db/t", false, 3).await;
        db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
        let e = meet::start(db.dir.path()).await;
        assert_eq!(meet::rows(&e, "db/t").await.len(), 3);
        if !database {
            assert_eq!(meet::rows(&e, "db/u").await.len(), 20);
        }
        let n_files = std::fs::read_dir(db.dir.path().join("db"));
        let n_files = n_files.map_or(0, |d| d.count());
        let want = if own { 2 - usize::from(database) } else { 0 };
        assert_eq!(n_files, want, "{n}");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        if done {
            break;
        }
        n += 1;
    }
    assert!(n > 3);
}

/// The history list of the rollback segments, or a list of the segment of a
/// long column, is wrong in memory. The first is noticed after the first change,
/// so the engine stops, the other one before it. After a restart nothing of the
/// transaction is there.
#[rstest]
#[tokio::test(start_paused = true)]
async fn damage_in_a_commit_or_a_long_column(
    #[values(false, true)] long_column: bool,
) {
    let setup = Setup::new(&deep(), false).await;
    let db = Db::on_copy(setup.files.path(), 1024).await;
    tokio::time::sleep(LIMIT).await;
    let srv = db.engine.srv().unwrap().clone();
    let id = db.engine.table_get_id("db/t").await.unwrap();
    let table = srv.row_table(id.0).unwrap();
    let def = &table.clust().def;
    let mut m = srv.io.mtr().await.unwrap();
    btr_validate_index(&mut m, def).await.unwrap();
    drop(m);
    let trx = db.begin().await;
    run_all(&db, &trx, &[Stmt::Update(2, row(2))], &deep()).await;

    let mut lists = Vec::new();
    if long_column {
        let list = def.segs.get().unwrap().leaf.list(FsegList::Full);
        lists.push((def.space, list));
    } else {
        for &i in srv.trx_sys.rseg_ids() {
            let rseg = srv.trx_sys.rseg(i).unwrap().lock();
            let off = TRX_RSEG + TRX_RSEG_HISTORY;
            lists.push((rseg.space, FilAddr::new(rseg.page_no, off)));
        }
    }
    // The list seems to have a node, but no first and no last one.
    let write = async |(space_id, list): (_, FilAddr), new: [u8; 14]| {
        let page = PageId { space_id, page_no: list.page_no };
        let pool = &srv.stack.pool;
        let get = pool.get(page, LatchMode::Exclusive, GetMode::Always);
        let Some(PageGuard::Write(mut g)) = get.await.unwrap() else {
            panic!()
        };
        let p = &mut g.page_and_zip_internal().0[list.off()..][..14];
        let old: [u8; 14] = (&*p).try_into().unwrap();
        p.copy_from_slice(&new);
        old
    };
    let mut damaged = [0; 14];
    damaged[..4].copy_from_slice(&1u32.to_be_bytes());
    damaged[4..8].copy_from_slice(&FILL_NULL.to_be_bytes());
    damaged[10..14].copy_from_slice(&FILL_NULL.to_be_bytes());
    let mut sound = Vec::new();
    for &list in &lists {
        sound.push(write(list, damaged).await);
    }
    if long_column {
        let r = insert(&db.engine, &trx, 1, (1, 1, 4_000_000, 1)).await;
        r.unwrap_err();
    } else {
        trx.commit().await.unwrap_err();
    }
    let stopped = srv.stack.env.has_stopped();
    if !stopped {
        // The shutdown writes the page.
        for (&list, old) in lists.iter().zip(sound) {
            write(list, old).await;
        }
    }
    drop((srv, table));
    let _ = db.engine.shutdown(ShutdownMode::Normal).await;
    assert_eq!(stopped, !long_column);
    let db = Db::open(db.dir, 512).await;
    let bad = db.check("db/t", &[Some(deep())], false).await;
    assert!(bad.is_empty(), "{bad:#?}");
}
