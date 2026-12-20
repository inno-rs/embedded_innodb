//! `open_files` (`srv_max_n_open_files`): with more single-table
//! tablespaces than the limit, the engine closes the least recently used
//! idle file before opening another (`fil_try_to_close_file_in_LRU`), and
//! every table stays readable and writable.

use innodb::api::{
    ColAttr, ColType, Config, DbErr, Engine, LckMode, ShutdownMode,
    TableSchema, TblFmt, TrxLevel,
};

const TABLES: u32 = 40;
const OPEN_FILES: u64 = 10;

fn config_in(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c.set_int("buffer_pool_size", 8 << 20).unwrap();
    c.set_int("open_files", OPEN_FILES).unwrap();
    c.set_bool_on("file_per_table").unwrap();
    c
}

fn name(i: u32) -> String {
    format!("db/t{i}")
}

async fn insert(e: &Engine, i: u32, id: u32) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    {
        let mut c = e.open_table(&name(i), Some(&trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut t = c.clust_read_tuple_create();
        t.write_u32(0, id).unwrap();
        c.insert_row(&t).await.unwrap();
    }
    trx.commit().await.unwrap();
}

async fn count(e: &Engine, i: u32) -> u32 {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut n = 0;
    {
        let mut c = e.open_table(&name(i), Some(&trx)).await.unwrap();
        let mut r = c.first().await;
        while r.is_ok() {
            n += 1;
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert!(matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound));
    }
    trx.commit().await.unwrap();
    n
}

/// The data files open: the system tablespace stays open, so at most
/// `open_files` (1.0.6 lets a few more through only when nothing can be
/// closed).
fn n_open(e: &Engine) -> usize {
    e.srv().unwrap().fil.n_open()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_files_limit_closes_idle_tablespace_files() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    e.database_create("db").await.unwrap();
    for i in 0..TABLES {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut s = TableSchema::new(&name(i), TblFmt::Compact, 0).unwrap();
        s.add_col(
            "id",
            ColType::Int,
            ColAttr::NOT_NULL | ColAttr::UNSIGNED,
            0,
            4,
        )
        .unwrap();
        s.add_index("PRIMARY").unwrap().add_col("id", 0).unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        trx.table_create(&s).await.unwrap();
        trx.commit().await.unwrap();
    }
    let mut max_open = 0;
    for round in 0..3 {
        for i in 0..TABLES {
            insert(&e, i, round).await;
            max_open = max_open.max(n_open(&e));
        }
    }
    // Checkpoint: every page written and fsynced, then read every table
    // back from disk through a fresh engine.
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = Engine::startup(config_in(dir.path()), Some("Barracuda"))
        .await
        .unwrap();
    for i in 0..TABLES {
        assert_eq!(count(&e, i).await, 3, "table {i}");
        max_open = max_open.max(n_open(&e));
    }
    // Dirty pages may keep a few more files open between flushes; never
    // anywhere near one per table.
    assert!(
        max_open <= OPEN_FILES as usize + 5,
        "{max_open} files open with open_files = {OPEN_FILES}"
    );
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
