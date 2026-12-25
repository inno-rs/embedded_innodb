//! `force_recovery`: what each level is for can be opened with it and not
//! with the one below, and a normal start of undamaged files afterwards finds
//! everything.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use rstest::rstest;

use super::{
    api0eng::{EngineInner, srv_startup},
    api0lsn_tests::config_in,
    *,
};
use crate::{
    buf::pool::api::BufferPool,
    fil::fil0types::{FILL_NULL, FilHeader, FilPageType},
    fsp::fsp0sys::DICT_IBUF_ID_MIN,
    fut::fut0lst::FIL_ADDR_SIZE,
    innodb::innodb0types::UNIV_PAGE_SIZE,
    page::page0page::{
        page_get_index_id, page_get_user_recs, page_is_leaf, page_rec_set_next,
    },
    srv::Srv,
    tests::test0crash::CrashIo,
    trx::trx0undo::{
        TRX_UNDO_PAGE_HDR, TRX_UNDO_PAGE_NODE, TRX_UNDO_PAGE_START,
        TRX_UNDO_SEG_HDR, Xid,
    },
};

/// `id` and `v`.
type Rows = BTreeMap<u32, String>;

const N: u32 = 600;

const POOL: u64 = 8 << 20;

struct Db {
    engine: Engine,
    io: CrashIo,
}

fn value(id: u32, version: u32) -> String {
    format!("{:05}-{version}{}", id * 7919 % 100_000, "x".repeat(300))
}

fn rows(version: u32) -> Rows {
    (0..N).map(|id| (id, value(id, version))).collect()
}

/// The engine on the files in `dir`, with an empty insert buffer or a pool
/// that is too small for the table.
async fn start_with(
    dir: &Path,
    level: u32,
    pool: u64,
    redo_log: bool,
) -> Result<Db> {
    let mut c = config_in(dir);
    c.set_int("lock_wait_timeout", 1).unwrap();
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.buf_pool_size = pool;
    s.cfg.print_verbose_log = false;
    s.cfg.force_recovery = level;
    s.cfg.redo_log = redo_log;
    let io = CrashIo::new();
    let srv = Srv::startup_with_backend(s, io.backend()).await?;
    c.mark_started();
    let inner =
        EngineInner { config: parking_lot::Mutex::new(c), srv: Some(srv) };
    Ok(Db { engine: Engine { inner: Arc::new(inner) }, io })
}

async fn start(dir: &Path, level: u32) -> Result<Db> {
    start_with(dir, level, POOL, true).await
}

impl Db {
    async fn begin(&self, level: TrxLevel) -> Trx {
        self.engine.trx_begin(level).await.unwrap()
    }

    async fn insert(&self, trx: &Trx, id: u32, v: &str) -> Result<()> {
        let mut c = self.engine.open_table("db/t", Some(trx)).await?;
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

    /// What a scan of `index` finds, and how it ends.
    async fn scan(&self, index: &str, level: TrxLevel) -> (Rows, DbErr) {
        let trx = self.begin(level).await;
        let t = self.engine.open_table("db/t", Some(&trx)).await.unwrap();
        let mut c = t.open_index_using_name(index).await.unwrap();
        c.set_cluster_access();
        let mut found = Rows::new();
        let mut r = c.first().await;
        while r.is_ok() {
            let mut t = c.clust_read_tuple_create();
            r = c.read_row(&mut t).await;
            if r.is_err() {
                break;
            }
            let v = t.col_get_value(1).unwrap().unwrap().to_vec();
            let id = t.read_u32(0).unwrap().unwrap();
            found.insert(id, String::from_utf8_lossy(&v).into_owned());
            r = c.next().await;
        }
        (found, r.unwrap_err().code())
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

    async fn recovered(
        &self,
    ) -> std::result::Result<(), impl std::fmt::Debug> {
        self.engine.srv().unwrap().wait_for_recovered_rollback().await
    }

    async fn shutdown(self) -> Result<()> {
        self.engine.shutdown(ShutdownMode::Normal).await
    }

    /// Loses everything that is not in the files.
    async fn crash(self) {
        self.io.crash_now();
        let _ = self.engine.shutdown(ShutdownMode::NoBufpoolFlush).await;
    }
}

/// `CREATE TABLE db/t (id INT UNSIGNED PRIMARY KEY, v VARCHAR(400),
/// KEY by_v (v))`
async fn create(db: &Db) {
    db.engine.database_create("db").await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    trx.schema_lock_exclusive().await.unwrap();
    let mut s = TableSchema::new("db/t", TblFmt::Compact, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_varchar_col("v", 400).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_v").unwrap().add_col("v", 0).unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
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

fn copy(files: &Path) -> tempfile::TempDir {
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

/// Level 1: a page of the table is damaged. The rows on the others are read,
/// and those before the damage. Nothing writes the page.
#[rstest]
#[tokio::test]
async fn a_damaged_table_page(#[values("list", "record", "body")] what: &str) {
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
    let (found, e) = db.scan("PRIMARY", TrxLevel::RepeatableRead).await;
    if what == "body" {
        // Nothing is left of the page, not even the next one's number.
        assert_eq!(e, DbErr::Corruption);
        assert_eq!(found.len(), first_lost as usize);
    } else {
        assert_eq!(e, DbErr::EndOfIndex);
        let lost: Vec<_> = (0..N).filter(|i| !found.contains_key(i)).collect();
        let bad = first_lost + if what == "list" { 10 } else { 9 };
        assert_eq!(lost[0], bad);
        assert!(lost.len() < 60 && (what == "list") == (lost.len() > 1));
        assert!(found.iter().all(|(id, v)| *v == value(*id, 0)));
    }
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let e = db.update(&trx, first_lost, "new").await.unwrap_err();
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
        let history = srv.trx_sys.state().rseg_history_len;
        assert!(history > 0);
        let trx = db.begin(TrxLevel::RepeatableRead).await;
        db.insert(&trx, N, "new").await.unwrap();
        trx.commit().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(srv.trx_sys.state().rseg_history_len >= history);
        drop(srv);
        db.shutdown().await.unwrap();
    }

    let db = start(sound.path(), 0).await.unwrap();
    let mut all = rows(1);
    all.insert(N, "new".into());
    assert!(db.table().await == all);
    db.shutdown().await.unwrap();
    let db = start(sound.path(), 0).await.unwrap();
    assert_eq!(db.engine.srv().unwrap().trx_sys.state().rseg_history_len, 0);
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
    db.crash().await;
    let db = start(dir.path(), 3).await.unwrap();
    db.recovered().await.unwrap();
    let (found, e) = db.scan("PRIMARY", TrxLevel::ReadUncommitted).await;
    assert_eq!((found, e), (rows(1), DbErr::EndOfIndex));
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
async fn assert_read_only(db: &Db) {
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    let e = &db.engine;
    let mut refused = vec![
        db.insert(&trx, 1_000_000, "new").await,
        db.update(&trx, 3, "new").await,
        e.database_create("db2").await.map(drop),
        e.database_drop("db").await,
        e.table_truncate("db/t").await.map(drop),
    ];
    trx.schema_lock_exclusive().await.unwrap();
    refused.push(trx.table_drop("db/t").await);
    let mut s = trx.index_schema_create("by_x", "db/t").await.unwrap();
    s.add_col("v", 0).unwrap();
    refused.push(trx.index_create(&s).await.map(drop));
    let mut s = TableSchema::new("db/n", TblFmt::Compact, 0).unwrap();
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
        assert_read_only(&db).await;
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
        assert_read_only(&db).await;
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
async fn a_damaged_log(#[values(true, false)] redo_log: bool) {
    let sound = files().await;
    let db = start(sound.path(), 0).await.unwrap();
    let trx = db.begin(TrxLevel::RepeatableRead).await;
    db.update(&trx, 3, &value(3, 1)).await.unwrap();
    trx.commit().await.unwrap();
    db.crash().await;
    let dir = copy(sound.path());
    for i in 0..2 {
        let file = dir.path().join(format!("ib_logfile{i}"));
        let mut log = std::fs::read(&file).unwrap();
        log[2048..].fill(0);
        std::fs::write(&file, log).unwrap();
    }

    let e = start(dir.path(), 5).await.err().unwrap();
    assert_eq!(e.code(), DbErr::Corruption);
    for dir in [&dir, &sound] {
        let before = contents(dir.path());
        let db = start_with(dir.path(), 6, POOL, redo_log).await.unwrap();
        assert!(db.table().await == rows(0));
        assert_read_only(&db).await;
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
