//! Indexes with `DICT_PREFIX_PAGES` through the API: who gets the flag, what
//! keeps it, the file format number, and the limits for keys and rows
//! (docs/design/page-format.md).

use std::{path::Path, sync::atomic::Ordering::Relaxed, time::Duration};

use rstest::rstest;

use super::{
    api0eng::srv_startup, api0lock_tests::purged, api0lsn_tests::config_in, *,
};
use crate::{
    btr::{
        btr0btr::{
            btr_get_size, btr_node_ptr_get_child_page_no, btr_page_get_next,
            btr_page_get_prev, btr_validate_index,
        },
        btr0io::BtrIo,
    },
    dict::dict0mem::{
        FILE_FORMAT_PREFIX_PAGES, FILE_FORMAT_TRUNCATED_PAGES,
        file_format_of_index,
    },
    fil::fil0types::FILL_NULL,
    fut::fut0fut::FilePages,
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
    page::{
        page0key::{page_left_out, page_rec_get_offsets},
        page0page::{
            page_get_infimum_rec, page_get_level, page_is_unfinished,
            page_rec_get_next,
        },
    },
    rem::rem0types::{
        DICT_CLUSTERED, DICT_NORMALIZED, DICT_PREFIX_PAGES,
        DICT_TRUNCATED_PAGES, DICT_UNIQUE, PREFIX_MAX_NODE_PTR_SIZE,
        PREFIX_MAX_REC_SIZE,
    },
    srv::{KeyFormat, PageFormat, PageSplit, Srv, SrvConfig},
    tests::{
        test0pool::pool_from_env,
        test0rules::{Plant, finds, plant},
    },
    trx::trx0sys::{TRX_SYS_PAGE_NO, TrxSysHeader},
};

const PREFIX: u32 = DICT_NORMALIZED | DICT_PREFIX_PAGES;

/// An engine with these formats, whatever the environment asks for. Only the
/// pool is that of the environment.
pub(super) async fn start(
    dir: &Path,
    page: PageFormat,
    key: KeyFormat,
) -> Engine {
    start_cfg(dir, |cfg| {
        cfg.page_format = page;
        cfg.key_format = key;
    })
    .await
}

/// With the prefix format, and `split` as `INNODB_PAGE_SPLIT`.
async fn start_with(dir: &Path, split: PageSplit) -> Engine {
    start_split(dir, PageFormat::Prefix, split).await
}

/// [`start_with`] with another page format.
async fn start_split(
    dir: &Path,
    page: PageFormat,
    split: PageSplit,
) -> Engine {
    start_cfg(dir, |cfg| {
        cfg.page_format = page;
        cfg.key_format = KeyFormat::Normalized;
        cfg.page_split = split;
    })
    .await
}

pub(super) async fn start_cfg(
    dir: &Path,
    change: impl FnOnce(&mut SrvConfig),
) -> Engine {
    let mut c = config_in(dir);
    let mut s = srv_startup(&c, 1).unwrap();
    s.cfg.pool_impl = pool_from_env();
    change(&mut s.cfg);
    let srv = Srv::startup(s).await.unwrap();
    c.mark_started();
    let inner = super::api0eng::EngineInner {
        config: parking_lot::Mutex::new(c).into(),
        srv: Some(srv),
    };
    Engine { inner: std::sync::Arc::new(inner) }
}

async fn start_prefix(dir: &Path) -> Engine {
    start(dir, PageFormat::Prefix, KeyFormat::Normalized).await
}

/// `CREATE TABLE <name> (id INT UNSIGNED NOT NULL PRIMARY KEY,
/// k VARBINARY(4000) NOT NULL, b BLOB)`.
pub(super) fn schema(name: &str, format: TblFmt) -> TableSchema {
    schema_by(name, format, "id")
}

/// [`schema`] with the primary key `key`.
fn schema_by(name: &str, format: TblFmt, key: &str) -> TableSchema {
    let mut s = TableSchema::new(name, format, 0).unwrap();
    s.add_col("id", ColType::Int, ColAttr::UNSIGNED | ColAttr::NOT_NULL, 0, 4)
        .unwrap();
    s.add_col("k", ColType::Varbinary, ColAttr::NOT_NULL, 0, 4000).unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col(key, 0).unwrap();
    pk.set_clustered();
    s
}

async fn exclusive(e: &Engine) -> Trx {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx
}

pub(super) async fn create(e: &Engine, s: &TableSchema) -> Result<()> {
    let _ = e.database_create("db").await;
    let trx = exclusive(e).await;
    let r = trx.table_create(s).await;
    if r.is_ok() {
        trx.commit().await.unwrap();
    } else {
        trx.rollback().await.unwrap();
    }
    r.map(|_| ())
}

/// `CREATE INDEX <name> ON <table> (<col>(<prefix>))`.
pub(super) async fn create_index(
    e: &Engine,
    table: &str,
    name: &str,
    col: &str,
    prefix: u32,
) -> Result<()> {
    let trx = exclusive(e).await;
    let mut s = trx.index_schema_create(name, table).await.unwrap();
    s.add_col(col, prefix).unwrap();
    let r = trx.index_create(&s).await;
    if r.is_ok() {
        trx.commit().await.unwrap();
    } else {
        trx.rollback().await.unwrap();
    }
    r.map(|_| ())
}

async fn insert(
    e: &Engine,
    table: &str,
    id: u32,
    k: &[u8],
    b: usize,
) -> Result<()> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, id).unwrap();
    row.col_set_value(1, Some(k)).unwrap();
    row.col_set_value(2, Some(&vec![b'b'; b])).unwrap();
    let r = c.insert_row(&row).await;
    drop(c);
    trx.commit().await.unwrap();
    r
}

/// Sets the length of `b` in the first row of `table`.
async fn update(e: &Engine, table: &str, b: usize) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.copy_from(&old).unwrap();
    new.col_set_value(2, Some(&vec![b'c'; b])).unwrap();
    c.update_row(&old, &new).await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
}

/// Sets `k` in the first row of `table`. If that fails, the row must be as it
/// was.
async fn update_key(e: &Engine, table: &str, k: &[u8]) -> Result<()> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c.first().await.unwrap();
    let mut old = c.clust_read_tuple_create();
    c.read_row(&mut old).await.unwrap();
    let mut new = c.clust_read_tuple_create();
    new.copy_from(&old).unwrap();
    new.col_set_value(1, Some(k)).unwrap();
    let r = c.update_row(&old, &new).await;
    if r.is_err() {
        c.first().await.unwrap();
        let mut now = c.clust_read_tuple_create();
        c.read_row(&mut now).await.unwrap();
        for i in 0..3 {
            let (now, old) = (now.col_get_value(i), old.col_get_value(i));
            assert!(now.unwrap() == old.unwrap(), "column {i}");
        }
    }
    drop(c);
    trx.commit().await.unwrap();
    r
}

/// Forgets `table`, so that it is loaded from the system tables again.
async fn evict(e: &Engine, table: &str) {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap().0;
    srv.unregister_table(id);
    srv.dict.table_remove_from_cache(id).unwrap();
}

/// The types of the indexes of `table` in the system tables. Checks also its
/// trees.
pub(super) async fn types(e: &Engine, table: &str) -> Vec<u32> {
    evict(e, table).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    drop(e.open_table(table, Some(&trx)).await.unwrap());
    trx.commit().await.unwrap();
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    for index in &rt.indexes {
        assert_eq!(index.def.type_, index.dict.type_);
        btr_validate_index(&mut io, &index.def).await.unwrap();
        io.commit().await.unwrap();
    }
    rt.indexes.iter().map(|i| i.dict.type_).collect()
}

/// The file format number in the data file, whatever is in the pool.
fn number_in_file(dir: &Path) -> Option<u32> {
    let f = std::fs::read(dir.join("ibdata1")).unwrap();
    let at = TRX_SYS_PAGE_NO as usize * UNIV_PAGE_SIZE;
    TrxSysHeader::new_checked(&f[at..at + UNIV_PAGE_SIZE])
        .unwrap()
        .file_format_id()
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_stays(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(TblFmt::Compact, TblFmt::Dynamic)] format: TblFmt,
    #[values(true, false)] file_per_table: bool,
) {
    let flags = DICT_NORMALIZED | page.index_type();
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    e.cfg_set("file_per_table", CfgValue::Bool(file_per_table)).unwrap();
    create(&e, &schema("db/t", format)).await.unwrap();
    // Without a primary key: GEN_CLUST_INDEX.
    let mut s = TableSchema::new("db/gen", format, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_index("by_a").unwrap().add_col("a", 0).unwrap();
    create(&e, &s).await.unwrap();
    for id in 0..30 {
        insert(&e, "db/t", id, &[id as u8; 100], 3000).await.unwrap();
    }
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    let t = [DICT_CLUSTERED | DICT_UNIQUE | flags, flags];
    assert_eq!(types(&e, "db/t").await, t);
    assert_eq!(types(&e, "db/gen").await, [DICT_CLUSTERED | flags, flags]);

    let trx = exclusive(&e).await;
    trx.table_rename("db/t", "db/u").await.unwrap();
    trx.commit().await.unwrap();
    assert_eq!(types(&e, "db/u").await, t);

    // After a crash, and with other settings.
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start(dir.path(), PageFormat::Plain, KeyFormat::Typed).await;
    assert_eq!(types(&e, "db/u").await, t);
    e.table_truncate("db/u").await.unwrap();
    assert_eq!(types(&e, "db/u").await, t);
    insert(&e, "db/u", 1, b"k", 10).await.unwrap();
    // A new index has the format of the settings, not that of the table.
    create_index(&e, "db/u", "typed", "k", 500).await.unwrap();
    assert_eq!(types(&e, "db/u").await, [t[0], t[1], 0]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    assert_eq!(types(&e, "db/u").await, [t[0], t[1], 0]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The setting is ignored where the format isn't possible, and then the file
/// format number stays low.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_keeps_the_old_format(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    create(&e, &schema("db/redundant", TblFmt::Redundant)).await.unwrap();
    let pk = DICT_CLUSTERED | DICT_UNIQUE;
    assert_eq!(types(&e, "db/redundant").await, [pk | DICT_NORMALIZED]);
    let mut s = TableSchema::new("db/zip", TblFmt::Compressed, 8).unwrap();
    s.add_u32_col("id").unwrap();
    let mut key = s.add_index("PRIMARY").unwrap();
    key.add_col("id", 0).unwrap();
    key.set_clustered();
    // This engine doesn't create compressed tables, whatever the setting is.
    let r = create(&e, &s).await;
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    let srv = e.srv().unwrap();
    for name in ["SYS_TABLES", "SYS_INDEXES", "SYS_FOREIGN"] {
        let t = srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
        assert!(t.indexes.iter().all(|i| i.type_ & PREFIX == 0), "{name}");
    }
    assert!(srv.file_format_max().await <= 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let e = start(dir.path(), page, KeyFormat::Typed).await;
    create(&e, &schema("db/typed", TblFmt::Compact)).await.unwrap();
    assert_eq!(types(&e, "db/typed").await, [pk]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();

    let e = start(dir.path(), PageFormat::Plain, KeyFormat::Normalized).await;
    create(&e, &schema("db/plain", TblFmt::Compact)).await.unwrap();
    assert_eq!(types(&e, "db/plain").await, [pk | DICT_NORMALIZED]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert!(number_in_file(dir.path()).is_none_or(|n| n <= 1));
}

/// The number is in the data file as soon as it is raised, with and without
/// a redo log, and an index can't be created before.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_number_is_durable_before_the_first_page(
    #[values(true, false)] redo: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut s = srv_startup(&config_in(dir.path()), 1).unwrap();
    s.cfg.pool_impl = pool_from_env();
    s.cfg.redo_log = redo;
    let srv = Srv::startup(s).await.unwrap();
    let kind = DICT_CLUSTERED | PREFIX;
    assert!(srv.dict.check_index_type(kind).is_err());
    let before = srv.log.last_checkpoint_lsn();
    assert!(
        srv.file_format_max_upgrade(FILE_FORMAT_PREFIX_PAGES).await.unwrap()
    );
    assert_eq!(number_in_file(dir.path()), Some(FILE_FORMAT_PREFIX_PAGES));
    assert_eq!(srv.log.last_checkpoint_lsn() > before, redo);
    srv.dict.check_index_type(kind).unwrap();
    // Only once.
    assert!(
        !srv.file_format_max_upgrade(FILE_FORMAT_PREFIX_PAGES).await.unwrap()
    );
    srv.shutdown(crate::srv::SrvShutdown::Normal).await.unwrap();
}

/// The number survives a crash right after the table was created. A database
/// with a table but without the number is refused.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_without_the_number_is_refused(
    #[values(
        (PageFormat::Prefix, FILE_FORMAT_PREFIX_PAGES),
        (PageFormat::Truncated, FILE_FORMAT_TRUNCATED_PAGES),
    )]
    format: (PageFormat, u32),
) {
    let (page, number) = format;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    create(&e, &schema("db/t", TblFmt::Compact)).await.unwrap();
    assert_eq!(number_in_file(dir.path()), Some(number));
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    let srv = e.srv().unwrap().clone();
    assert_eq!(srv.file_format_max().await, number);

    srv.dict.set_file_format(number - 1);
    let r = create_index(&e, "db/t", "by_k", "k", 500).await;
    assert_eq!(r.unwrap_err(), DbErr::Corruption);
    evict(&e, "db/t").await;
    let r = e.open_table("db/t", None).await.map(|_| ());
    assert_eq!(r.unwrap_err(), DbErr::Corruption);
    srv.dict.set_file_format(number);
    assert_eq!(types(&e, "db/t").await.len(), 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A build that doesn't know the bit refuses the table, and only this one.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_build_refuses_the_table(
    #[values(
        (PageFormat::Plain, PageFormat::Prefix),
        (PageFormat::Prefix, PageFormat::Truncated),
    )]
    formats: (PageFormat, PageFormat),
) {
    let (old, new) = formats;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), old, KeyFormat::Normalized).await;
    create(&e, &schema("db/old", TblFmt::Compact)).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start(dir.path(), new, KeyFormat::Normalized).await;
    create(&e, &schema("db/t", TblFmt::Compact)).await.unwrap();

    let known = DICT_CLUSTERED | DICT_UNIQUE | DICT_NORMALIZED;
    let known = known | old.index_type();
    e.srv().unwrap().dict.known_index_types.store(known, Relaxed);
    evict(&e, "db/t").await;
    let r = e.open_table("db/t", None).await.map(|_| ());
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    let r = create_index(&e, "db/old", "by_k", "k", 500).await;
    assert_eq!(r.unwrap_err(), DbErr::Unsupported);
    assert_eq!(types(&e, "db/old").await.len(), 1);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The setting for users: its values, and that it can't be changed after the
/// startup. The tables get the flag by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_setting() {
    if std::env::var("INNODB_PAGE_FORMAT").is_ok() {
        // It is stronger than the setting.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut c = config_in(dir.path());
    for wrong in ["", "Prefix", "2"] {
        let r = c.set_text("page_format", wrong);
        assert_eq!(r.unwrap_err(), DbErr::InvalidInput);
    }
    assert!(!Config::get_all().contains(&"page_format"));
    let pk = DICT_CLUSTERED | DICT_UNIQUE | DICT_NORMALIZED;
    let prefix = pk | DICT_PREFIX_PAGES;
    for (name, format, want) in [
        ("db/a", "plain", pk),
        ("db/b", "prefix", prefix),
        ("db/c", "truncated", prefix | DICT_TRUNCATED_PAGES),
    ] {
        c.set_text("PAGE_FORMAT", format).unwrap();
        let e = Engine::startup(c.clone(), None).await.unwrap();
        let value = CfgValue::Text(format.into());
        assert_eq!(e.cfg_get("page_format").unwrap(), value);
        let r = e.cfg_set("page_format", value);
        assert_eq!(r.unwrap_err(), DbErr::Readonly);
        create(&e, &schema(name, TblFmt::Compact)).await.unwrap();
        assert_eq!(types(&e, name).await, [want]);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    }
}

/// The new format in a database that has indexes in an older one. Nothing
/// changes until the first index in the new format, and then only the number:
/// the old indexes keep their format. Both kinds work with both settings, also
/// after a crash, and the number stays when the last such index is gone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_database_is_upgraded(
    #[values(
        (PageFormat::Plain, PageFormat::Prefix, FILE_FORMAT_PREFIX_PAGES),
        (PageFormat::Plain, PageFormat::Truncated, FILE_FORMAT_TRUNCATED_PAGES),
        (PageFormat::Prefix, PageFormat::Truncated, FILE_FORMAT_TRUNCATED_PAGES),
    )]
    formats: (PageFormat, PageFormat, u32),
) {
    let (old, new, number) = formats;
    let dir = tempfile::tempdir().unwrap();
    let pk = DICT_CLUSTERED | DICT_UNIQUE;
    let old_type = DICT_NORMALIZED | old.index_type();
    let new_type = DICT_NORMALIZED | new.index_type();
    let e = start(dir.path(), old, KeyFormat::Normalized).await;
    create(&e, &schema("db/old", TblFmt::Compact)).await.unwrap();
    for id in 0..200 {
        insert(&e, "db/old", id, &[id as u8; 100], 300).await.unwrap();
    }
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();

    let e = start(dir.path(), new, KeyFormat::Normalized).await;
    assert_eq!(types(&e, "db/old").await, [pk | old_type]);
    insert(&e, "db/old", 200, b"k", 10).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let before = file_format_of_index(old_type).max(1);
    assert!(number_in_file(dir.path()).is_none_or(|n| n <= before));

    let e = start(dir.path(), new, KeyFormat::Normalized).await;
    create_index(&e, "db/old", "by_k", "k", 500).await.unwrap();
    create(&e, &schema("db/new", TblFmt::Dynamic)).await.unwrap();
    assert_eq!(number_in_file(dir.path()), Some(number));
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();

    for (id, page) in [(201, old), (202, new)] {
        let e = start(dir.path(), page, KeyFormat::Normalized).await;
        for table in ["db/old", "db/new"] {
            insert(&e, table, id, b"k", 3000).await.unwrap();
        }
        assert_eq!(types(&e, "db/old").await, [pk | old_type, new_type]);
        assert_eq!(types(&e, "db/new").await, [pk | new_type]);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    }

    let e = start(dir.path(), old, KeyFormat::Normalized).await;
    let trx = exclusive(&e).await;
    trx.table_drop("db/old").await.unwrap();
    trx.table_drop("db/new").await.unwrap();
    trx.commit().await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(number_in_file(dir.path()), Some(number));
}

/// Keys: a node pointer of 3,072 bytes is the longest. With other formats, the
/// limit is half a page.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limit_for_keys(#[values(true, false)] prefix: bool) {
    let page = if prefix { PageFormat::Prefix } else { PageFormat::Plain };
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    // The key of the clustered index is the only one that is not checked
    // when the table is created.
    let mut s = schema("db/t", TblFmt::Dynamic);
    s.add_index("dummy").unwrap().add_col("k", 10).unwrap();
    create(&e, &s).await.unwrap();
    create(&e, &schema_by("db/k", TblFmt::Dynamic, "k")).await.unwrap();

    // 5 bytes of header, 1 for the NULL bit of `b`, 2 for the length, the
    // value with 2 bytes at its end, and 4 for the page number.
    let longest = PREFIX_MAX_NODE_PTR_SIZE - 5 - 1 - 2 - 2 - 4;
    insert(&e, "db/k", 1, &vec![b'k'; longest], 10).await.unwrap();
    let r = insert(&e, "db/k", 2, &vec![b'l'; longest + 1], 10).await;
    assert_eq!(r.is_ok(), !prefix);
    if let Err(r) = r {
        assert_eq!(r, DbErr::TooBigRecord);
    }
    let r = update_key(&e, "db/k", &vec![b'j'; longest + 1]).await;
    assert_eq!(r.is_ok(), !prefix);
    if let Err(r) = r {
        assert_eq!(r, DbErr::TooBigRecord);
    }
    update_key(&e, "db/k", &vec![b'j'; longest]).await.unwrap();
    // A zero byte takes two.
    let mut k = vec![b'm'; longest - 1];
    insert(&e, "db/k", 3, &k, 10).await.unwrap();
    k[7] = 0;
    insert(&e, "db/k", 4, &k, 10).await.unwrap();
    k[8] = 0;
    assert_eq!(insert(&e, "db/k", 5, &k, 10).await.is_ok(), !prefix);

    // The definition of a secondary index: the longest value, without the 2
    // bytes at its end. The last key is one of the clustered index, id.
    let longest = (PREFIX_MAX_NODE_PTR_SIZE - 5 - 2 - 4 - 4) as u32;
    create_index(&e, "db/t", "fits", "k", longest).await.unwrap();
    let r = create_index(&e, "db/t", "too_long", "k", longest + 1).await;
    assert_eq!(r.is_ok(), !prefix);
    if let Err(r) = r {
        assert_eq!(r, DbErr::TooBigRecord);
    }
    let longest = longest as usize - 2;
    insert(&e, "db/t", 1, &vec![b'k'; longest], 10).await.unwrap();
    let r = insert(&e, "db/t", 2, &vec![b'k'; longest + 1], 10).await;
    assert_eq!(r.is_ok(), !prefix);
    // The first column of the index, not the key of the row.
    let r = update_key(&e, "db/t", &vec![b'j'; longest + 1]).await;
    assert_eq!(r.is_ok(), !prefix);
    if let Err(r) = r {
        assert_eq!(r, DbErr::TooBigRecord);
    }
    update_key(&e, "db/t", &vec![b'j'; longest]).await.unwrap();

    // Splits with the longest keys.
    for id in 10..60u32 {
        let mut k = vec![b'a' + (id * 7 % 23) as u8; longest - 4];
        k.extend(id.to_be_bytes().map(|b| b + 1));
        insert(&e, "db/k", id, &k, 10).await.unwrap();
        insert(&e, "db/t", id, &k, 10).await.unwrap();
    }
    types(&e, "db/k").await;
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Creating an index on rows that have too long keys fails, also if the
/// definition is fine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limit_for_keys_of_existing_rows() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_prefix(dir.path()).await;
    create(&e, &schema("db/t", TblFmt::Compact)).await.unwrap();
    insert(&e, "db/t", 1, &[0; 1600], 10).await.unwrap();
    create_index(&e, "db/t", "short", "k", 1500).await.unwrap();
    let r = create_index(&e, "db/t", "long", "k", 1600).await;
    assert_eq!(r.unwrap_err(), DbErr::TooBigRecord);
    assert_eq!(types(&e, "db/t").await.len(), 2);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The key and the length of `b` for the row `id` in tests of splits.
fn split_row(id: u32) -> ([u8; 400], usize) {
    ([(id % 251) as u8; 400], 700)
}

/// Whether the clustered index of `table` has exactly the rows `ids`, read
/// forwards and backwards.
async fn check_ids(
    e: &Engine,
    table: &str,
    ids: impl IntoIterator<Item = u32>,
) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table(table, Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let mut found = vec![];
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut row).await.unwrap();
        found.push(row.read_u32(0).unwrap().unwrap());
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
    assert_eq!(found, ids.into_iter().collect::<Vec<_>>());
    let mut r = c.last().await;
    while r.is_ok() {
        c.read_row(&mut row).await.unwrap();
        assert_eq!(row.read_u32(0).unwrap(), found.pop());
        r = c.prev().await;
    }
    assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
    assert!(found.is_empty());
    drop(c);
    trx.commit().await.unwrap();
}

/// How many leaves of all indexes have a link to the page before that names
/// another page, and how many have an unfinished split.
async fn leaves(e: &Engine, table: &str) -> (usize, usize) {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    let (mut inexact, mut unfinished) = (0, 0);
    for index in &rt.indexes {
        let def = &index.def;
        let mut page_no = def.page;
        loop {
            let p = io.page(def.space, page_no).await.unwrap();
            if page_get_level(p) == 0 {
                break;
            }
            let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
            let offsets =
                page_rec_get_offsets(p, rec, def, usize::MAX).unwrap();
            page_no =
                btr_node_ptr_get_child_page_no(p, rec, &offsets).unwrap();
        }
        let mut before = FILL_NULL;
        while page_no != FILL_NULL {
            let p = io.page(def.space, page_no).await.unwrap();
            inexact += usize::from(btr_page_get_prev(p) != before);
            unfinished += usize::from(page_is_unfinished(p));
            (before, page_no) = (page_no, btr_page_get_next(p));
        }
        io.commit().await.unwrap();
    }
    (inexact, unfinished)
}

/// Tasks that insert side by side into a table with a secondary index, with
/// both ways to split. Only a split in steps leaves inexact links to the page
/// before. All rows are there, also after a crash.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn inserts_split_side_by_side(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    const TASKS: u32 = 8;
    const ROWS: u32 = 1600;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, split).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    let tasks: Vec<_> = (0..TASKS)
        .map(|t| {
            let e = e.clone();
            tokio::spawn(async move {
                for i in (t..ROWS).step_by(TASKS as usize) {
                    let id = i * 677 % ROWS;
                    let (k, b) = split_row(id);
                    insert(&e, "db/t", id, &k, b).await.unwrap();
                }
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    types(&e, "db/t").await;
    let (inexact, unfinished) = leaves(&e, "db/t").await;
    assert_eq!(inexact > 0, split == PageSplit::New, "{inexact}");
    assert_eq!(unfinished, 0);

    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start_split(dir.path(), page, split).await;
    types(&e, "db/t").await;
    assert_eq!(leaves(&e, "db/t").await, (inexact, 0));
    check_ids(&e, "db/t", 0..ROWS).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Tasks that insert and delete rows side by side, and roll back every fourth
/// transaction, while purge removes the deleted rows. The tree grows, and at
/// the end only a few rows are left. All is right, also after a crash, and
/// the empty pages are gone.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn rows_come_and_go_side_by_side(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    const TASKS: u32 = 8;
    const ROWS: u32 = 1600;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, split).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    let ids = move |t: u32| (t..ROWS).step_by(TASKS as usize);
    let stays = |id: &u32| id.is_multiple_of(200);
    let mut most_leaves = 0;
    for round in 0..2 {
        let tasks: Vec<_> = (0..TASKS)
            .map(|t| {
                let e = e.clone();
                tokio::spawn(async move {
                    for i in ids(t) {
                        let id = i * 677 % ROWS;
                        let (k, b) = split_row(id);
                        if round == 0 || !stays(&id) {
                            if i / TASKS % 4 == 0 {
                                insert_and_roll_back(&e, id, &k, b).await;
                            }
                            insert(&e, "db/t", id, &k, b).await.unwrap();
                        }
                        // Some rows go again while others still come.
                        let old =
                            (i.max(80 * TASKS) - 80 * TASKS) * 677 % ROWS;
                        if i >= 80 * TASKS && !stays(&old) {
                            delete(&e, old).await;
                        }
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        most_leaves = most_leaves.max(n_leaves(&e, "db/t").await);
        let tasks: Vec<_> = (0..TASKS)
            .map(|t| {
                let e = e.clone();
                tokio::spawn(async move {
                    for i in ids(t).filter(|i| *i >= ROWS - 80 * TASKS) {
                        let id = i * 677 % ROWS;
                        if !stays(&id) {
                            delete(&e, id).await;
                        }
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        check_ids(&e, "db/t", (0..ROWS).filter(stays)).await;
    }
    // Purge has to merge the pages before the leaves are counted.
    purged(&e, 8).await;
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start_split(dir.path(), page, split).await;
    types(&e, "db/t").await;
    check_ids(&e, "db/t", (0..ROWS).filter(stays)).await;
    let left = n_leaves(&e, "db/t").await;
    assert!(most_leaves > 50 && left < 10, "{most_leaves} {left}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// With the new setting, purge merges pages while somebody else holds the
/// index latch shared. With the old one, it would wait for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_merges_under_the_shared_index_latch() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), PageSplit::New).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    for id in 0..300 {
        let (k, b) = split_row(id);
        insert(&e, "db/t", id, &k, b).await.unwrap();
    }
    let before = n_leaves(&e, "db/t").await;
    let srv = e.srv().unwrap();
    let id = e.table_get_id("db/t").await.unwrap();
    let table = srv.row_table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    io.lock_index(&table.clust().def, false).await.unwrap();
    let merged = tokio::time::timeout(Duration::from_secs(60), async {
        for id in 0..300 {
            delete(&e, id).await;
        }
        while n_leaves(&e, "db/t").await > 1 {
            srv.wake_purge();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(merged.await.is_ok() && before > 10, "{before}");
    io.commit().await.unwrap();
    drop(io);
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn insert_and_roll_back(e: &Engine, id: u32, k: &[u8], b: usize) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    row.write_u32(0, id).unwrap();
    row.col_set_value(1, Some(k)).unwrap();
    row.col_set_value(2, Some(&vec![b'r'; b])).unwrap();
    c.insert_row(&row).await.unwrap();
    drop(c);
    trx.rollback().await.unwrap();
}

/// A rollback merges the pages that it empties, in both indexes. Nothing is
/// left for purge.
#[rstest]
#[tokio::test]
async fn a_rollback_merges_pages(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
    #[values(false, true)] update: bool,
) {
    const ROWS: u32 = 150;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, split).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    if update {
        for id in 0..ROWS {
            insert(&e, "db/t", id, &[1; 20], 20).await.unwrap();
        }
    }
    let before = n_leaves(&e, "db/t").await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    for id in 0..ROWS {
        let (k, b) = split_row(id);
        let mut new = c.clust_read_tuple_create();
        new.write_u32(0, id).unwrap();
        new.col_set_value(1, Some(&k)).unwrap();
        if update {
            // Only the entry in the other index grows much.
            new.col_set_value(2, Some(&[b'b'; 20])).unwrap();
            let mut key = c.clust_search_tuple_create();
            key.write_u32(0, id).unwrap();
            c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
            let mut old = c.clust_read_tuple_create();
            c.read_row(&mut old).await.unwrap();
            c.update_row(&old, &new).await.unwrap();
        } else {
            new.col_set_value(2, Some(&vec![b'b'; b])).unwrap();
            c.insert_row(&new).await.unwrap();
        }
    }
    drop(c);
    let most = n_leaves(&e, "db/t").await;
    trx.rollback().await.unwrap();
    let after = n_leaves(&e, "db/t").await;
    assert!(most > before + 5, "{before} {most}");
    assert_eq!(after, before);
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Deletes row `id` of `db/t`.
async fn delete(e: &Engine, id: u32) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    let mut key = c.clust_search_tuple_create();
    key.write_u32(0, id).unwrap();
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
    c.delete_row().await.unwrap();
    drop(c);
    trx.commit().await.unwrap();
}

/// The number of leaves of all indexes of `table`.
async fn n_leaves(e: &Engine, table: &str) -> usize {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    let mut n = 0;
    for index in &rt.indexes {
        n += btr_get_size(&mut io, &index.def, true).await.unwrap();
    }
    n
}

/// Splits that a crash has left behind are finished by later inserts, also if
/// these split pages in the old way. Until then all rows are found.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_inserts_finish_splits(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] later: PageSplit,
) {
    const ROWS: u32 = 1200;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, PageSplit::New).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    let id = |i: u32| i * 677 % ROWS;
    for i in 0..ROWS / 3 {
        // The inserts run on this thread, like the plant.
        plant((i > 100).then_some(Plant::SplitsLeftBehind));
        let (k, b) = split_row(id(i));
        insert(&e, "db/t", id(i), &k, b).await.unwrap();
    }
    plant(None);
    let left = leaves(&e, "db/t").await.1;
    assert!(left > 5, "{left}");

    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    let e = start_split(dir.path(), page, later).await;
    types(&e, "db/t").await;
    assert_eq!(leaves(&e, "db/t").await.1, left);
    let mut ids: Vec<u32> = (0..ROWS / 3).map(id).collect();
    ids.sort();
    check_ids(&e, "db/t", ids).await;
    for i in ROWS / 3..ROWS {
        let (k, b) = split_row(id(i));
        insert(&e, "db/t", id(i), &k, b).await.unwrap();
    }
    assert_eq!(leaves(&e, "db/t").await.1, 0);
    types(&e, "db/t").await;
    check_ids(&e, "db/t", 0..ROWS).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The first row of a page that has no node pointer yet is still found as a
/// duplicate, by an entry that belongs to the end of the page before it.
#[rstest]
#[tokio::test]
async fn duplicates_are_found_behind_unfinished_splits(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, PageSplit::New).await;
    let mut s = schema("db/t", TblFmt::Dynamic);
    let mut by_k = s.add_index("by_k").unwrap();
    by_k.add_col("k", 500).unwrap();
    by_k.set_unique();
    create(&e, &s).await.unwrap();
    let k = |i: u32| format!("{i:0300}").into_bytes();
    plant(Some(Plant::SplitsLeftBehind));
    for i in 0..300 {
        let i = i * 67 % 300;
        insert(&e, "db/t", 1000 + i, &k(i), 0).await.unwrap();
    }
    let left = leaves(&e, "db/t").await.1;
    assert!(left > 5, "{left}");
    // The entry is below that of the row with the same value.
    for i in 0..300 {
        let r = insert(&e, "db/t", i, &k(i), 0).await;
        assert_eq!(r.unwrap_err(), DbErr::DuplicateKey, "row {i}");
    }
    plant(None);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// `CREATE INDEX` splits pages as the setting says.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_index_is_split_as_set(
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start_with(dir.path(), split).await;
    create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
    // Rising ids leave no inexact links in the clustered index.
    for id in 0..500 {
        let (k, b) = split_row(id * 677);
        insert(&e, "db/t", id, &k, b).await.unwrap();
    }
    assert_eq!(leaves(&e, "db/t").await, (0, 0));
    create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
    let (inexact, unfinished) = leaves(&e, "db/t").await;
    assert_eq!(inexact > 0, split == PageSplit::New, "{inexact}");
    assert_eq!(unfinished, 0);
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The setting changes at each start, and before each start the engine
/// crashes in a transaction, which is rolled back in the other way than its
/// pages were split.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_split_changes_between_starts(
    #[values(PageSplit::Old, PageSplit::New)] first: PageSplit,
) {
    const ROWS: u32 = 300;
    let dir = tempfile::tempdir().unwrap();
    let mut split = first;
    let mut there = std::collections::BTreeSet::new();
    let mut any_inexact = false;
    for round in 0..4 {
        let e = start_with(dir.path(), split).await;
        if round == 0 {
            create(&e, &schema("db/t", TblFmt::Dynamic)).await.unwrap();
            create_index(&e, "db/t", "by_k", "k", 500).await.unwrap();
        }
        types(&e, "db/t").await;
        check_ids(&e, "db/t", there.iter().copied()).await;
        // Most rows of the last round go, so pages are merged.
        for id in there.clone().into_iter().filter(|id| id % 5 != 0) {
            delete(&e, id).await;
            there.remove(&id);
        }
        purged(&e, there.len()).await;
        // Even ids stay, and odd ones are never committed.
        let id = |i: u32| 2 * ((i * 677 + round) % (4 * ROWS));
        for i in round * ROWS..(round + 1) * ROWS {
            let (k, b) = split_row(id(i));
            if there.insert(id(i)) {
                insert(&e, "db/t", id(i), &k, b).await.unwrap();
            }
        }
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        for i in 0..ROWS {
            let id = id(i) + 1;
            let (k, b) = split_row(id);
            let mut row = c.clust_read_tuple_create();
            row.write_u32(0, id).unwrap();
            row.col_set_value(1, Some(&k)).unwrap();
            row.col_set_value(2, Some(&vec![b'o'; b])).unwrap();
            c.insert_row(&row).await.unwrap();
        }
        drop(c);
        let (inexact, unfinished) = leaves(&e, "db/t").await;
        any_inexact |= inexact > 0;
        assert_eq!(unfinished, 0);
        let srv = e.srv().unwrap().clone();
        srv.log.flush_up_to(srv.log.get_lsn()).await.unwrap();
        drop(srv);
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
        drop(trx);
        split = match split {
            PageSplit::Old => PageSplit::New,
            PageSplit::New => PageSplit::Old,
        };
    }
    assert!(any_inexact);
    let e = start_with(dir.path(), split).await;
    types(&e, "db/t").await;
    check_ids(&e, "db/t", there).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The size of the first row of `table`, whose tree is one page, and whether a column is stored
/// externally.
async fn first_row(e: &Engine, table: &str) -> (usize, bool) {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let def = &rt.clust().def;
    let mut io = srv.io.mtr().await.unwrap();
    let root = PageId { space_id: def.space, page_no: def.page };
    let p = io.page(root.space_id, root.page_no).await.unwrap();
    let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
    let offsets = page_rec_get_offsets(p, rec, def, usize::MAX).unwrap();
    let r = (offsets.size(), offsets.any_extern());
    io.commit().await.unwrap();
    r
}

/// Rows: a record of 6,500 bytes is the longest without external columns,
/// for inserts and for updates that make a row longer.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limit_for_rows(
    #[values(true, false)] prefix: bool,
    #[values(TblFmt::Compact, TblFmt::Dynamic)] format: TblFmt,
) {
    let page = if prefix { PageFormat::Prefix } else { PageFormat::Plain };
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    let tables = ["db/a", "db/b", "db/c", "db/d"];
    for t in tables {
        create(&e, &schema(t, format)).await.unwrap();
    }
    insert(&e, "db/a", 1, b"k", 1000).await.unwrap();
    let longest = 1000 + PREFIX_MAX_REC_SIZE - first_row(&e, "db/a").await.0;
    update(&e, "db/a", longest).await;
    insert(&e, "db/b", 1, b"k", longest).await.unwrap();
    insert(&e, "db/c", 1, b"k", longest + 1).await.unwrap();
    // The other rows fill the page enough for an optimistic update.
    for id in 1..4 {
        insert(&e, "db/d", id, b"k", 3000).await.unwrap();
    }
    update(&e, "db/d", longest + 1).await;
    let fits = (PREFIX_MAX_REC_SIZE, false);
    assert_eq!(first_row(&e, "db/a").await, fits);
    assert_eq!(first_row(&e, "db/b").await, fits);
    for t in ["db/c", "db/d"] {
        assert_eq!(first_row(&e, t).await.1, prefix, "{t}");
    }
    for t in tables {
        types(&e, t).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The longest rows and the longest keys in one tree: a leaf has room for two
/// such rows and a high key, whatever the order of the inserts.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn longest_rows_and_keys_fit_together(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] page: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    const ROWS: u32 = 211;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), page, split).await;
    // As in `limit_for_keys`.
    let longest = PREFIX_MAX_NODE_PTR_SIZE - 5 - 1 - 2 - 2 - 4;
    for (table, step) in [("db/up", 1), ("db/down", ROWS - 1), ("db/mix", 83)]
    {
        create(&e, &schema_by(table, TblFmt::Dynamic, "k")).await.unwrap();
        for i in 1..=ROWS {
            let id = i * step % ROWS;
            let k = vec![id as u8 + 1; if id % 3 == 0 { 9 } else { longest }];
            // The header, the NULL bit, the length and the end of the key,
            // the system columns, `id` and the length of `b`.
            let others = 5 + 1 + 2 + k.len() + 2 + 13 + 4 + 2;
            // Short keys have a length of one byte.
            let others = others - usize::from(k.len() < 100);
            insert(&e, table, id, &k, PREFIX_MAX_REC_SIZE - others)
                .await
                .unwrap();
            if i == 1 {
                let fits = (PREFIX_MAX_REC_SIZE, false);
                assert_eq!(first_row(&e, table).await, fits);
            }
        }
        types(&e, table).await;
        check_ids(&e, table, 0..ROWS).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Rows whose columns have a fixed length can't be made shorter, so the
/// table is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limit_for_rows_of_fixed_length() {
    let dir = tempfile::tempdir().unwrap();
    let e = start_prefix(dir.path()).await;
    // 5 bytes of header, 4 of the key, 13 for the transaction.
    let longest = (PREFIX_MAX_REC_SIZE - 5 - 4 - 13) as u32;
    for (name, len, fits) in
        [("db/a", longest, true), ("db/b", longest + 1, false)]
    {
        let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
        s.add_col("id", ColType::Int, ColAttr::NOT_NULL, 0, 4).unwrap();
        s.add_col("c", ColType::Binary, ColAttr::NOT_NULL, 0, len).unwrap();
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
        let r = create(&e, &s).await;
        assert_eq!(r.is_ok(), fits, "{name}: {r:?}");
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// How many bytes the records of each leaf of the clustered index leave out.
async fn left_out(e: &Engine, table: &str) -> Vec<usize> {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let def = &rt.clust().def;
    let mut io = srv.io.mtr().await.unwrap();
    let mut page_no = def.page;
    loop {
        let p = io.page(def.space, page_no).await.unwrap();
        if page_get_level(p) == 0 {
            break;
        }
        let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        let offsets = page_rec_get_offsets(p, rec, def, usize::MAX).unwrap();
        page_no = btr_node_ptr_get_child_page_no(p, rec, &offsets).unwrap();
    }
    let mut found = vec![];
    while page_no != FILL_NULL {
        let p = io.page(def.space, page_no).await.unwrap();
        found.push(page_left_out(p).len());
        page_no = btr_page_get_next(p);
    }
    io.commit().await.unwrap();
    found
}

/// What happens to the rows in [`rows_change_in_a_truncated_tree`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// `b` gets this length, and up to 600 bytes more.
    Update(usize),
    /// The row is deleted. In the same transaction, one with the same key and
    /// this length of `b` comes in place of the record with the delete mark.
    Again(usize),
}

/// The key of row `id`: long beginnings that many rows have in common.
fn long_key(id: u32) -> Vec<u8> {
    let mut k = vec![b'a' + (id % 3) as u8; 300];
    k.extend(format!("{id:05}").bytes());
    k
}

/// The rows of `db/t` in the order of their keys: `id`, and the first byte and
/// the length of `b`. All bytes of `b` are the same.
async fn rows_of(e: &Engine) -> Vec<(u32, u8, usize)> {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let mut found = vec![];
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut row).await.unwrap();
        let id = row.read_u32(0).unwrap().unwrap();
        assert_eq!(row.col_get_value(1).unwrap().unwrap(), long_key(id));
        let b = row.col_get_value(2).unwrap().unwrap();
        assert!(b.iter().all(|x| *x == b[0]));
        found.push((id, b[0], b.len()));
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
    drop(c);
    trx.commit().await.unwrap();
    found
}

/// Rows change in a tree whose leaves leave out most of the key: they grow so
/// that their pages are split, they get an external column and lose it, and
/// they come again in place of their delete-marked records. All is also rolled
/// back.
#[rstest]
#[tokio::test]
async fn rows_change_in_a_truncated_tree(
    #[values(
        (100, Change::Update(2500)),
        (100, Change::Update(20_000)),
        (20_000, Change::Update(100)),
        (100, Change::Again(100)),
        (100, Change::Again(2500)),
        (20_000, Change::Again(20_000)),
    )]
    case: (usize, Change),
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
    #[values(false, true)] rollback: bool,
) {
    const ROWS: u32 = 300;
    let (size, change) = case;
    let dir = tempfile::tempdir().unwrap();
    let e = start_split(dir.path(), PageFormat::Truncated, split).await;
    let mut s = TableSchema::new("db/t", TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_col("k", ColType::Varbinary, ColAttr::NOT_NULL, 0, 400).unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("k", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_id").unwrap().add_col("id", 0).unwrap();
    create(&e, &s).await.unwrap();
    for i in 0..ROWS {
        let id = i * 77 % ROWS;
        insert(&e, "db/t", id, &long_key(id), size).await.unwrap();
    }
    let before = rows_of(&e).await;
    assert_eq!(before.len(), ROWS as usize);
    let p = left_out(&e, "db/t").await;
    let most = p.iter().filter(|p| **p >= 300).count();
    assert!(most > 0 && 2 * most >= p.len(), "{p:?}");

    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    let (Change::Update(new_size) | Change::Again(new_size)) = change;
    // The sizes differ, so that some rows only just fit on their page.
    let new_size = |id: u32| new_size + (id as usize * 7) % 600;
    for i in 0..ROWS {
        let id = i * 131 % ROWS;
        let mut key = c.clust_search_tuple_create();
        key.col_set_value(0, Some(&long_key(id))).unwrap();
        c.moveto(&key, SrchMode::Ge).await.into_result().unwrap();
        let mut old = c.clust_read_tuple_create();
        c.read_row(&mut old).await.unwrap();
        assert_eq!(old.read_u32(0).unwrap(), Some(id));
        let mut new = c.clust_read_tuple_create();
        new.copy_from(&old).unwrap();
        new.col_set_value(2, Some(&vec![b'c'; new_size(id)])).unwrap();
        if let Change::Again(_) = change {
            c.delete_row().await.unwrap();
            c.insert_row(&new).await.unwrap();
        } else {
            c.update_row(&old, &new).await.unwrap();
        }
    }
    drop(c);
    let want = if rollback {
        trx.rollback().await.unwrap();
        before
    } else {
        trx.commit().await.unwrap();
        before.iter().map(|(id, ..)| (*id, b'c', new_size(*id))).collect()
    };
    assert_eq!(rows_of(&e).await, want);
    types(&e, "db/t").await;
    assert!(left_out(&e, "db/t").await.iter().any(|p| *p >= 300));
    purged(&e, ROWS as usize).await;
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start_split(dir.path(), PageFormat::Truncated, split).await;
    assert_eq!(rows_of(&e).await, want);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// A row with the key of another one in a unique secondary index, and with a
/// smaller primary key, belongs before it. If the other one is the first of its
/// leaf, the search ends on the leaf before, and only the page above has shown
/// that there can be a duplicate.
async fn a_duplicate_on_the_next_leaf(page: PageFormat, key: KeyFormat) {
    const N: u32 = 1500;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, key).await;
    let mut s = schema("db/t", TblFmt::Compact);
    let mut unique = s.add_index("k").unwrap();
    unique.add_col("k", 100).unwrap();
    unique.set_unique();
    create(&e, &s).await.unwrap();
    let k = |i: u32| [&[7; 40][..], &i.to_be_bytes()].concat();
    for i in 0..N {
        insert(&e, "db/t", N + i, &k(2 * i), 0).await.unwrap();
    }
    for i in 0..N {
        let r = insert(&e, "db/t", i, &k(2 * i), 0).await;
        let code = r.unwrap_err().code();
        assert_eq!(code, DbErr::DuplicateKey, "{i}");
        insert(&e, "db/t", i, &k(2 * i + 1), 0).await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicates_on_the_next_leaf(
    #[values(
        (PageFormat::Plain, KeyFormat::Typed),
        (PageFormat::Plain, KeyFormat::Normalized),
        (PageFormat::Prefix, KeyFormat::Normalized),
        (PageFormat::Truncated, KeyFormat::Normalized)
    )]
    (page, key): (PageFormat, KeyFormat),
) {
    a_duplicate_on_the_next_leaf(page, key).await;
}

#[test]
fn a_forgotten_match_lets_a_duplicate_in() {
    finds(Plant::UpperLimitForgotten, || {
        a_duplicate_on_the_next_leaf(PageFormat::Plain, KeyFormat::Normalized)
    });
}

/// Rows with SQL NULL and with a long value in each place are read as they were
/// written, in each format. So are those of a new table with the name of an old
/// one, and other columns.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_with_null_in_each_place(
    #[values(PageFormat::Plain, PageFormat::Prefix, PageFormat::Truncated)]
    page: PageFormat,
    #[values(TblFmt::Redundant, TblFmt::Compact)] format: TblFmt,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), page, KeyFormat::Normalized).await;
    // `i` and `v` are columns of fixed and of variable length, `b` is a BLOB.
    for cols in ["iivib", "vbii", "biiv", "iiii"] {
        let mut s = TableSchema::new("db/t", format, 0).unwrap();
        let attr = ColAttr::UNSIGNED | ColAttr::NOT_NULL;
        s.add_col("id", ColType::Int, attr, 0, 4).unwrap();
        for (i, col) in cols.chars().enumerate() {
            let name = format!("c{i}");
            match col {
                'i' => s.add_col(&name, ColType::Int, ColAttr::NONE, 0, 4),
                'v' => {
                    s.add_col(&name, ColType::Varbinary, ColAttr::NONE, 0, 90)
                }
                _ => s.add_blob_col(&name),
            }
            .unwrap();
        }
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered();
        create(&e, &s).await.unwrap();
        for (i, col) in cols.chars().enumerate() {
            let prefix = if col == 'b' { 20 } else { 0 };
            let (name, col) = (format!("k{i}"), format!("c{i}"));
            create_index(&e, "db/t", &name, &col, prefix).await.unwrap();
        }

        let value = |id: u32, i: usize| {
            let len = match cols.as_bytes()[i] {
                b'i' => 4,
                b'v' => id as usize % 90,
                _ if id % 64 == 0 => 20_000,
                _ => id as usize % 300,
            };
            (id >> i & 1 == 0).then(|| vec![id as u8; len])
        };
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        for id in 0..600 {
            let mut row = c.clust_read_tuple_create();
            row.write_u32(0, id).unwrap();
            for i in 0..cols.len() {
                row.col_set_value(i + 1, value(id, i).as_deref()).unwrap();
            }
            c.insert_row(&row).await.unwrap();
        }
        c.first().await.unwrap();
        for id in 0..600 {
            let mut row = c.clust_read_tuple_create();
            c.read_row(&mut row).await.unwrap();
            assert_eq!(row.read_u32(0).unwrap(), Some(id));
            for i in 0..cols.len() {
                let got = row.col_get_value(i + 1).unwrap();
                assert!(got == value(id, i).as_deref(), "{cols} {id} {i}");
            }
            assert_eq!(c.next().await.is_ok(), id < 599);
        }
        drop(c);
        trx.commit().await.unwrap();
        // This checks the trees.
        assert_eq!(types(&e, "db/t").await.len(), cols.len() + 1);

        let trx = exclusive(&e).await;
        trx.table_drop("db/t").await.unwrap();
        trx.commit().await.unwrap();
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
