//! A quick look whether the engine works at all: rows are inserted, read,
//! updated and deleted, pages split, a transaction rolls back, and the process
//! dies and starts again. `.github/short-check.sh` runs it with the C programs.
//!
//! The other tests look closer. This one is for the time in which many of them
//! fail, and says which of the basic things still work: each step prints its
//! name before it begins.

use std::{
    collections::BTreeMap, path::Path, process::Command, time::Duration,
};

use innodb::api::{
    Config, Cursor, DbErr, Engine, LckMode, ShutdownMode, SrchMode,
    TableSchema, TblFmt, Trx, TrxLevel, Tuple,
};

/// A table with the columns `id`, `v` and `b`, and an index on `v`.
struct Table {
    name: &'static str,
    /// How many bytes of `v` are in the index.
    prefix: u32,
    /// `v` is shorter than this and 8 bytes more.
    longest: usize,
}

const T: Table = Table { name: "db/t", prefix: 20, longest: 150 };
/// Its file grows beyond the first [`GROUP`] pages while its indexes split, and
/// few entries of the index fit on a leaf.
const WIDE: Table = Table { name: "db/wide", prefix: 700, longest: 1200 };

const PAGE: usize = 16 << 10;
/// So many pages have a bitmap page for the insert buffer.
const GROUP: usize = 16_384;
/// The numbers of rows with [`LONG`] bytes begin here.
const FIRST_LONG: u32 = 1_000_000;
const LONG: usize = 8 << 20;

/// The directory of the database, for the process that dies.
const HOME: &str = "SHORT_CHECK_HOME";

/// The rows: from the key to a number that gives the columns `v` and `b`.
type Rows = BTreeMap<u32, u32>;

/// The indexed column.
fn v_of(t: &Table, n: u32) -> Vec<u8> {
    let mut v = format!("{:08}", n.wrapping_mul(2_654_435_761) % 100_000_000);
    v.push_str(&"v".repeat(n as usize % t.longest));
    v.into_bytes()
}

/// One value in 50 has several pages of its own.
fn b_of(n: u32) -> Vec<u8> {
    let len = match n {
        FIRST_LONG.. => LONG,
        n if n.is_multiple_of(50) => 40_000,
        n => n as usize % 100,
    };
    // The same if only `v` changes ([`wide_n`]).
    vec![(n % 100) as u8; len]
}

fn fill(t: &Table, row: &mut Tuple, id: u32, n: u32) {
    row.write_u32(0, id).unwrap();
    row.col_set_value(1, Some(&v_of(t, n))).unwrap();
    row.col_set_value(2, Some(&b_of(n))).unwrap();
}

async fn start(home: &Path) -> Engine {
    let mut c = Config::new();
    let home = format!("{}/", home.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    // Smaller than the table, so that pages are written and read again.
    c.set_int("buffer_pool_size", 5 << 20).unwrap();
    // A long row that is read drives out nearly all other pages.
    c.set_int("lru_old_blocks_pct", 95).unwrap();
    c.set_int("log_file_size", 8 << 20).unwrap();
    c.set_bool_on("file_per_table").unwrap();
    Engine::startup(c, Some("Barracuda")).await.unwrap()
}

async fn create(e: &Engine, t: &Table) {
    let mut s = TableSchema::new(t.name, TblFmt::Dynamic, 0).unwrap();
    s.add_u32_col("id").unwrap();
    s.add_blob_col("v").unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered();
    s.add_index("by_v").unwrap().add_col("v", t.prefix).unwrap();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

async fn begin(e: &Engine) -> Trx {
    e.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

async fn open<'t>(e: &Engine, t: &Table, trx: &'t Trx) -> Cursor<'t> {
    let mut c = e.open_table(t.name, Some(trx)).await.unwrap();
    c.lock(LckMode::Ix).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    c
}

async fn insert(
    t: &Table,
    c: &mut Cursor<'_>,
    rows: &mut Rows,
    id: u32,
    n: u32,
) {
    let mut row = c.clust_read_tuple_create();
    fill(t, &mut row, id, n);
    c.insert_row(&row).await.unwrap();
    assert!(rows.insert(id, n).is_none());
}

/// Moves to a row, which must be there, and reads it.
async fn seek(c: &mut Cursor<'_>, id: u32) -> Tuple {
    let mut k = c.clust_search_tuple_create();
    k.write_u32(0, id).unwrap();
    let r = c.moveto(&k, SrchMode::Ge).await.into_result().unwrap();
    assert_eq!(r, 0, "row {id} isn't there");
    let mut t = c.clust_read_tuple_create();
    c.read_row(&mut t).await.unwrap();
    t
}

async fn update(
    t: &Table,
    c: &mut Cursor<'_>,
    rows: &mut Rows,
    id: u32,
    n: u32,
) {
    let old = seek(c, id).await;
    let mut new = c.clust_read_tuple_create();
    fill(t, &mut new, id, n);
    c.update_row(&old, &new).await.unwrap();
    rows.insert(id, n);
}

async fn delete(c: &mut Cursor<'_>, rows: &mut Rows, id: u32) {
    seek(c, id).await;
    c.delete_row().await.unwrap();
    rows.remove(&id).unwrap();
}

/// Inserts, updates and deletes among the rows that are there in [`T`]. `n` tells the
/// new values from the old ones.
async fn change(c: &mut Cursor<'_>, rows: &mut Rows, n: u32) {
    let ids: Vec<_> = rows.keys().copied().collect();
    for (i, id) in ids.into_iter().enumerate() {
        match i % 5 {
            0 => update(&T, c, rows, id, id + n).await,
            1 => delete(c, rows, id).await,
            2 => insert(&T, c, rows, id + 100_000 * n, id + n).await,
            _ => {}
        }
    }
}

/// The keys in the secondary index, read without the rows. With them, a reader
/// skips an entry that doesn't fit its row, and nobody would see that it is
/// wrong. `None`: an entry can't be read, as long as the transaction that was
/// open in the crash is being rolled back.
async fn secondary_alone(e: &Engine, t: &Table) -> Option<Vec<u32>> {
    let trx = begin(e).await;
    let table = e.open_table(t.name, Some(&trx)).await.unwrap();
    let mut c = table.open_index_using_name("by_v").await.unwrap();
    let mut entries = Vec::new();
    let mut r = c.first().await;
    while r.is_ok() {
        let mut row = c.sec_read_tuple_create();
        match c.read_row(&mut row).await {
            Err(e) if e == DbErr::RecordNotFound => return None,
            r => r.unwrap(),
        }
        entries.push(row.read_u32(0).unwrap().unwrap());
        r = c.next().await;
    }
    assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
    drop((c, table));
    trx.commit().await.unwrap();
    Some(entries)
}

/// Both indexes must have exactly `rows`, and the secondary one no old entry.
async fn check(e: &Engine, t: &Table, rows: &Rows) {
    let trx = begin(e).await;
    for index in ["PRIMARY", "by_v"] {
        let table = e.open_table(t.name, Some(&trx)).await.unwrap();
        let mut c = table.open_index_using_name(index).await.unwrap();
        c.set_cluster_access();
        let mut found = Rows::new();
        let mut last = Vec::new();
        let mut r = c.first().await;
        while r.is_ok() {
            let mut row = table.clust_read_tuple_create();
            c.read_row(&mut row).await.unwrap();
            let id = row.read_u32(0).unwrap().unwrap();
            let n = *rows.get(&id).unwrap_or_else(|| {
                panic!("{index}: row {id} shouldn't be there")
            });
            let v = row.col_get_value(1).unwrap().unwrap();
            assert!(v == v_of(t, n), "{index}: `v` of row {id} is wrong");
            let b = row.col_get_value(2).unwrap().unwrap();
            assert!(b == b_of(n), "{index}: `b` of row {id} is wrong");
            let key = match index {
                "by_v" => v[..8].to_vec(),
                _ => id.to_be_bytes().to_vec(),
            };
            assert!(last <= key, "{index}: row {id} is in the wrong place");
            last = key;
            assert!(found.insert(id, n).is_none(), "{index}: {id} twice");
            r = c.next().await;
        }
        assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
        let lost: Vec<_> =
            rows.keys().filter(|id| !found.contains_key(id)).collect();
        assert!(lost.is_empty(), "{index}: rows are missing: {lost:?}");
    }
    trx.commit().await.unwrap();
    let mut n_tries = 0;
    let mut entries = loop {
        if let Some(entries) = secondary_alone(e, t).await {
            break entries;
        }
        n_tries += 1;
        assert!(n_tries < 300, "the rollback after the crash doesn't end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    entries.sort();
    let wrong: Vec<_> = entries
        .chunk_by(|a, b| a == b)
        .filter(|ids| ids.len() > 1 || !rows.contains_key(&ids[0]))
        .map(|ids| ids[0])
        .collect();
    assert!(wrong.is_empty(), "by_v has old entries of the rows {wrong:?}");
    assert_eq!(entries.len(), rows.len(), "entries of by_v are missing");
}

/// The rows that both processes begin with.
fn first_rows() -> Vec<u32> {
    // In no order, so that pages split everywhere.
    (0..3000).map(|i| i * 1777 % 3000).collect()
}

/// What the process that dies has committed.
async fn work(e: &Engine, rows: &mut Rows) {
    println!("create");
    e.database_create("db").await.unwrap();
    create(e, &T).await;
    println!("insert, with splits");
    let trx = begin(e).await;
    let mut c = open(e, &T, &trx).await;
    for id in first_rows() {
        insert(&T, &mut c, rows, id, id).await;
    }
    drop(c);
    trx.commit().await.unwrap();
    println!("read");
    check(e, &T, rows).await;
    println!("update and delete");
    let trx = begin(e).await;
    let mut c = open(e, &T, &trx).await;
    change(&mut c, rows, 1).await;
    drop(c);
    trx.commit().await.unwrap();
    check(e, &T, rows).await;
    println!("rollback");
    let trx = begin(e).await;
    let mut c = open(e, &T, &trx).await;
    change(&mut c, &mut rows.clone(), 2).await;
    drop(c);
    trx.rollback().await.unwrap();
    check(e, &T, rows).await;
}

/// How many long rows [`WIDE`] has. They take most of the first [`GROUP`]
/// pages.
const N_LONG: u32 = 30;
/// How many others.
const N_WIDE: u32 = 4000;
/// How often `v` of these changes.
const N_CHANGES: u32 = 2;

/// The number of the row `id` of [`WIDE`] after so many changes. `v` keeps its
/// length and `b` its value, so nothing but the index on `v` grows.
fn wide_n(id: u32, n_changes: u32) -> u32 {
    id + n_changes * WIDE.longest as u32
}

/// How many rows are inserted when their pages have left the pool.
const N_COLD: u32 = 100;

/// Such a row: its key and its number, with the longest `v`.
fn cold_row(i: u32) -> (u32, u32) {
    let longest = WIDE.longest as u32;
    (10_000 + i, (i + 10) * longest + longest - 1)
}

fn wide_rows() -> Rows {
    let long = (0..N_LONG).map(|i| (FIRST_LONG + i, FIRST_LONG + i));
    let others = (0..N_WIDE).map(|id| (id, wide_n(id, N_CHANGES)));
    let cold = (0..N_COLD).map(cold_row);
    others.chain(long).chain(cold).collect()
}

/// Two tasks change [`WIDE`] at once. So splits meet each other, and pages
/// that they need leave the pool.
async fn grow_wide(e: &Engine) {
    println!("a table with long rows");
    create(e, &WIDE).await;
    let trx = begin(e).await;
    let mut c = open(e, &WIDE, &trx).await;
    for i in 0..N_LONG {
        let id = FIRST_LONG + i;
        insert(&WIDE, &mut c, &mut Rows::new(), id, id).await;
    }
    drop(c);
    trx.commit().await.unwrap();
    // The changes are in one transaction, so that purge leaves the old entries.
    let part = async |odd: u32, changes: std::ops::RangeInclusive<u32>| {
        let trx = begin(e).await;
        let mut c = open(e, &WIDE, &trx).await;
        for i in changes.flat_map(|n| (0..N_WIDE / 2).map(move |i| (n, i))) {
            let id = (i.1 * 1777 % (N_WIDE / 2)) * 2 + odd;
            let (rows, n) = (&mut Rows::new(), wide_n(id, i.0));
            match i.0 {
                0 => insert(&WIDE, &mut c, rows, id, n).await,
                _ => update(&WIDE, &mut c, rows, id, n).await,
            }
        }
        drop(c);
        trx.commit().await.unwrap();
    };
    println!("its indexes grow beyond the first group of pages");
    tokio::join!(part(0, 0..=0), part(1, 0..=0));
    println!("its index on `v` grows alone");
    tokio::join!(part(0, 1..=N_CHANGES), part(1, 1..=N_CHANGES));
    println!("splits of pages that have left the pool");
    let trx = begin(e).await;
    let mut c = open(e, &WIDE, &trx).await;
    for i in 0..N_COLD {
        seek(&mut c, FIRST_LONG + i % N_LONG).await;
        let (id, n) = cold_row(i);
        insert(&WIDE, &mut c, &mut Rows::new(), id, n).await;
    }
    drop(c);
    trx.commit().await.unwrap();
    check(e, &WIDE, &wide_rows()).await;
}

/// Whether the index on `v` was the first to need a page behind the first group.
/// Otherwise this test has not tested what it should.
fn check_groups(home: &Path) {
    let file = std::fs::read(home.join("db/wide.ibd")).unwrap();
    // The number of the index and that of the page, for each leaf.
    let leaves: Vec<_> = file
        .chunks(PAGE)
        .enumerate()
        // The type of the page, and its level in the tree.
        .filter(|(_, p)| p[24..26] == 17855_u16.to_be_bytes())
        .filter(|(_, p)| p[64..66] == [0, 0])
        .map(|(n, p)| (u64::from_be_bytes(p[66..74].try_into().unwrap()), n))
        .collect();
    // It was created after the clustered index.
    let by_v = leaves.iter().map(|l| l.0).max();
    let behind: Vec<_> = leaves.iter().filter(|l| l.1 >= GROUP).collect();
    println!("{} leaves behind the first group", behind.len());
    assert_eq!(behind.first().map(|l| l.0), by_v);
}

fn run(f: impl Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    // A step that hangs has printed its name.
    let limit = Duration::from_secs(240);
    rt.block_on(async { tokio::time::timeout(limit, f).await })
        .expect("it hangs");
}

/// The process that dies. Does nothing in a normal run.
#[test]
fn child() {
    let Some(home) = std::env::var_os(HOME) else { return };
    run(async {
        let e = start(home.as_ref()).await;
        let mut rows = Rows::new();
        work(&e, &mut rows).await;
        grow_wide(&e).await;
        println!("crash");
        let trx = begin(&e).await;
        let mut c = open(&e, &T, &trx).await;
        change(&mut c, &mut rows.clone(), 3).await;
        let mut wide = open(&e, &WIDE, &trx).await;
        for id in N_WIDE..N_WIDE + 300 {
            insert(&WIDE, &mut wide, &mut Rows::new(), id, id).await;
        }
        // This commit writes the log of the open transaction, too.
        let other = begin(&e).await;
        let mut c = open(&e, &T, &other).await;
        insert(&T, &mut c, &mut rows, 5_000_000, 7).await;
        drop(c);
        other.commit().await.unwrap();
        println!("dies");
        std::process::abort();
    });
}

#[test]
fn the_engine_works() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--nocapture"])
        .env(HOME, home.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    println!("{said}");
    assert!(said.contains("\ndies\n"), "{err}");
    run(async {
        // What it had committed.
        let mut rows: Rows =
            first_rows().iter().map(|id| (*id, *id)).collect();
        for (i, id) in (0..3000).enumerate() {
            match i % 5 {
                0 => drop(rows.insert(id, id + 1)),
                1 => drop(rows.remove(&id)),
                2 => drop(rows.insert(id + 100_000, id + 1)),
                _ => {}
            }
        }
        rows.insert(5_000_000, 7);
        println!("start after the crash");
        let e = start(home.path()).await;
        check(&e, &T, &rows).await;
        check(&e, &WIDE, &wide_rows()).await;
        println!("changes after the crash");
        let trx = begin(&e).await;
        let mut c = open(&e, &T, &trx).await;
        change(&mut c, &mut rows, 4).await;
        drop(c);
        trx.commit().await.unwrap();
        println!("shutdown and start");
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        let e = start(home.path()).await;
        check(&e, &T, &rows).await;
        check(&e, &WIDE, &wide_rows()).await;
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        check_groups(home.path());
    });
}
