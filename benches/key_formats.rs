//! What the page formats cost and save for different keys (issue #799): the
//! pages of an index, point reads, scans and inserts.
//!
//! This is the program for one run. `benches/round.py` builds it, makes the
//! files, and has a step for it.
//!
//! ```text
//! key_formats load DIR KEYS ORDER ROWS
//! key_formats run  DIR KEYS ORDER ROWS SECONDS
//! ```
//!
//! * `KEYS`: `url` of about 80 characters, `uuid` as text, which begins with
//!   the time, or `bigint`. They are the primary key. With `url-index` and
//!   `uuid-index`, they are in a secondary index, and the primary key is a
//!   number. Each row has 100 bytes more.
//! * `ORDER`: rows arrive in `rising` order of their keys, or in `random`
//!   order. URLs only have the second.
//! * `ROWS`: the rows that `load` inserts. The keys are made up, and the same
//!   for each load.
//!
//! The page format comes from `INNODB_PAGE_FORMAT`. The run fails if the
//! engine has another one, instead of measuring something else.
//!
//! `run` changes the files in `DIR`: give it a copy. One thread does all the
//! work, with everything in the buffer pool. With `KEYS_POOL_MB`, `run` has a
//! pool of so many MB instead, and `O_DIRECT` keeps the files out of the page
//! cache. The results are lines `RESULT
//! NAME NUMBER`:
//!
//! * `leaves`, `inner`: the pages of the index after the load.
//! * `reads_s`: reads of single entries of the index, each by its key.
//! * `scan_rows_s`: entries for each second in scans of the whole index.
//! * `inserts_s`: new rows, half as many as there were. In random order, they
//!   come between the old ones.

use std::{
    hint::black_box,
    time::{Duration, Instant},
};

use innodb::api::{
    CfgValue, ColAttr, ColType, Config, DbErr, Engine, ShutdownMode, SrchMode,
    TableSchema, TblFmt, Trx, TrxLevel, Tuple,
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

const TABLE: &str = "bench/t";
const PAYLOAD: [u8; 100] = [b'x'; 100];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Url,
    Uuid,
    Bigint,
}

#[derive(Clone, Copy)]
struct Keys {
    kind: Kind,
    /// Whether they are in a secondary index.
    index: bool,
}

impl Keys {
    fn parse(s: &str) -> Self {
        let (kind, index) = match s.strip_suffix("-index") {
            Some(kind) => (kind, true),
            None => (s, false),
        };
        let kind = match kind {
            "url" => Kind::Url,
            "uuid" => Kind::Uuid,
            "bigint" => Kind::Bigint,
            _ => panic!("keys: {s}"),
        };
        Keys { kind, index }
    }

    /// Sets the key column of `tuple` to the `n`th key.
    fn set(self, tuple: &mut Tuple, column: usize, n: u64) {
        let text = match self.kind {
            Kind::Bigint => return tuple.write_u64(column, n).unwrap(),
            Kind::Url => url(n),
            Kind::Uuid => uuid(n),
        };
        tuple.col_set_value(column, Some(text.as_bytes())).unwrap();
    }
}

/// Different numbers for different `n`, without an order.
fn mix(n: u64) -> u64 {
    let n = (n ^ (n >> 31)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (n ^ (n >> 29)).wrapping_mul(0xbf58_476d_1ce4_e5b9)
}

/// The page of a product in a shop. The number at the end makes it unique.
fn url(n: u64) -> String {
    const AREAS: [&str; 4] =
        ["home-and-garden", "electronics", "books", "toys"];
    const KINDS: [&str; 8] = [
        "accessories",
        "bestsellers",
        "clearance",
        "for-beginners",
        "new-arrivals",
        "professional",
        "refurbished",
        "spare-parts",
    ];
    const WORDS: [&str; 16] = [
        "amber", "basic", "classic", "compact", "deluxe", "extra", "folding",
        "green", "heavy", "light", "modern", "portable", "quiet", "robust",
        "small", "wooden",
    ];
    let h = mix(n) as usize;
    format!(
        "https://shop.example.com/{}/{}/{}-{}-{n:08}.html",
        AREAS[h % 4],
        KINDS[h / 4 % 8],
        WORDS[h / 32 % 16],
        WORDS[h / 512 % 16],
    )
}

/// A UUID of version 7: 48 bits of time in milliseconds, with ten rows in
/// each second, and random bits.
fn uuid(n: u64) -> String {
    let ms = 1_700_000_000_000 + n * 100;
    let h = mix(n);
    format!(
        "{:08x}-{:04x}-7{:03x}-{:04x}-{:012x}",
        ms >> 16,
        ms & 0xffff,
        h & 0xfff,
        0x8000 | h >> 12 & 0x3fff,
        mix(h) >> 16,
    )
}

/// `pool_mb`: a pool that is smaller than the data, instead of a large one.
async fn start(dir: &str, pool_mb: Option<u64>) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("buffer_pool_size", pool_mb.unwrap_or(2048) << 20).unwrap();
    if pool_mb.is_some() {
        c.set_text("flush_method", "O_DIRECT").unwrap();
    }
    c.set_int("log_file_size", 256 << 20).unwrap();
    c.set_int("log_buffer_size", 16 << 20).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    let engine = Engine::startup(c, None).await.unwrap();
    let wanted = std::env::var("INNODB_PAGE_FORMAT").unwrap();
    let format = engine.cfg_get("page_format").unwrap();
    assert_eq!(format, CfgValue::Text(wanted), "page_format");
    engine
}

async fn begin(engine: &Engine) -> Trx {
    engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap()
}

async fn create_table(engine: &Engine, keys: Keys) {
    let mut s = TableSchema::new(TABLE, TblFmt::Compact, 0).unwrap();
    if keys.index {
        s.add_u64_notnull_col("id").unwrap();
    }
    match keys.kind {
        Kind::Bigint => s.add_u64_notnull_col("k").unwrap(),
        _ => {
            let attr = ColAttr::NOT_NULL;
            s.add_col("k", ColType::Varchar, attr, 0, 200).unwrap();
        }
    }
    let len = PAYLOAD.len() as u32;
    s.add_col("v", ColType::Varbinary, ColAttr::NONE, 0, len).unwrap();
    let mut primary = s.add_index("PRIMARY").unwrap();
    primary.add_col(if keys.index { "id" } else { "k" }, 0).unwrap();
    primary.set_clustered();
    if keys.index {
        s.add_index("k").unwrap().add_col("k", 0).unwrap();
    }
    engine.database_create("bench").await.unwrap();
    let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Inserts the rows with the `numbers`, 100 in a transaction. The primary key
/// beside a secondary index rises from `id`.
async fn insert(engine: &Engine, keys: Keys, id: u64, numbers: &[u64]) {
    let column = usize::from(keys.index);
    let mut ids = id..;
    for part in numbers.chunks(100) {
        let trx = begin(engine).await;
        let mut c = engine.open_table(TABLE, Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        row.col_set_value(column + 1, Some(&PAYLOAD)).unwrap();
        for (&n, id) in part.iter().zip(&mut ids) {
            if keys.index {
                row.write_u64(0, id).unwrap();
            }
            keys.set(&mut row, column, n);
            c.insert_row(&row).await.unwrap();
        }
        c.close().await.unwrap();
        trx.commit().await.unwrap();
    }
}

/// Leaves and inner pages of the index with the keys. For the files of an
/// engine that isn't running.
fn count_pages(dir: &str, keys: Keys) -> (usize, usize) {
    const PAGE: usize = 16384;
    /// The type of a page of an index.
    const INDEX: [u8; 2] = 17855u16.to_be_bytes();
    let file = std::fs::read(format!("{dir}/{TABLE}.ibd")).unwrap();
    // The root of the primary key is the first page of an index.
    let id = |p: &[u8]| -> [u8; 8] { p[66..74].try_into().unwrap() };
    let primary = id(&file[3 * PAGE..]);
    let (mut leaves, mut inner) = (0, 0);
    for p in file.as_chunks::<PAGE>().0.iter().filter(|p| p[24..26] == INDEX) {
        if (id(p) == primary) != keys.index {
            match p[64..66] {
                [0, 0] => leaves += 1,
                _ => inner += 1,
            }
        }
    }
    (leaves, inner)
}

/// Reads random entries for `time`, or scans the index again and again.
/// Returns entries for each second.
async fn read(
    engine: &Engine,
    keys: Keys,
    rows: u64,
    scan: bool,
    time: Duration,
) -> f64 {
    let mut rng = StdRng::seed_from_u64(2);
    let (mut done, start) = (0, Instant::now());
    while start.elapsed() < time {
        let trx = begin(engine).await;
        let table = engine.open_table(TABLE, Some(&trx)).await.unwrap();
        let (mut c, mut key, mut row);
        if keys.index {
            c = table.open_index_using_name("k").await.unwrap();
            table.close().await.unwrap();
            (key, row) =
                (c.sec_search_tuple_create(), c.sec_read_tuple_create());
        } else {
            c = table;
            key = c.clust_search_tuple_create();
            row = c.clust_read_tuple_create();
        }
        if scan {
            let mut at = c.first().await;
            let before = done;
            while at.is_ok() {
                c.read_row(&mut row).await.unwrap();
                black_box(&row);
                done += 1;
                at = c.next().await;
            }
            assert_eq!(at.unwrap_err().code(), DbErr::EndOfIndex);
            assert_eq!(done - before, rows);
        } else {
            for _ in 0..1000 {
                keys.set(&mut key, 0, 2 * rng.random_range(0..rows));
                let m = c.moveto(&key, SrchMode::Ge).await;
                assert_eq!(m.into_result().unwrap(), 0);
                c.read_row(&mut row).await.unwrap();
                black_box(&row);
            }
            done += 1000;
        }
        c.close().await.unwrap();
        trx.commit().await.unwrap();
    }
    done as f64 / start.elapsed().as_secs_f64()
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench") // `cargo bench` adds it
        .collect();
    if args.len() < 5 {
        println!("run benches/round.py instead");
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(16 << 20)
        .enable_all()
        .build()
        .unwrap();
    let (dir, keys) = (args[1].as_str(), Keys::parse(&args[2]));
    let random = match args[3].as_str() {
        "random" => true,
        "rising" => false,
        o => panic!("order: {o}"),
    };
    assert!(random || keys.kind != Kind::Url, "URLs in rising order");
    let rows: u64 = args[4].parse().unwrap();
    // The loaded rows have the even numbers. New ones come between them or
    // behind them.
    let shuffled = |numbers: Vec<u64>| {
        let mut numbers = numbers;
        if random {
            numbers.shuffle(&mut StdRng::seed_from_u64(1));
        }
        numbers
    };
    let work = async {
        if args[0] == "load" {
            let engine = start(dir, None).await;
            create_table(&engine, keys).await;
            let numbers = shuffled((0..rows).map(|n| 2 * n).collect());
            insert(&engine, keys, 0, &numbers).await;
            engine.shutdown(ShutdownMode::Normal).await.unwrap();
            return;
        }
        assert_eq!(args[0], "run");
        let time = Duration::from_secs_f64(args[5].parse().unwrap());
        let (leaves, inner) = count_pages(dir, keys);
        println!("RESULT leaves {leaves}\nRESULT inner {inner}");
        let pool_mb = std::env::var("KEYS_POOL_MB");
        let pool_mb = pool_mb.ok().map(|mb| mb.parse().unwrap());
        let engine = start(dir, pool_mb).await;
        // The first scan fills the buffer pool.
        read(&engine, keys, rows, true, Duration::from_nanos(1)).await;
        let reads = read(&engine, keys, rows, false, time).await;
        println!("RESULT reads_s {reads:.0}");
        let scanned = read(&engine, keys, rows, true, time).await;
        println!("RESULT scan_rows_s {scanned:.0}");
        let first = if random { 1 } else { 2 * rows };
        let mut numbers = shuffled((0..rows).map(|n| first + 2 * n).collect());
        numbers.truncate(rows as usize / 2);
        let start = Instant::now();
        insert(&engine, keys, rows, &numbers).await;
        let per_s = numbers.len() as f64 / start.elapsed().as_secs_f64();
        println!("RESULT inserts_s {per_s:.0}");
    };
    let done = std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn_scoped(s, || runtime.block_on(work))
            .unwrap()
            .join()
    });
    // The files are thrown away: no orderly shutdown.
    std::process::exit(if done.is_ok() { 0 } else { 101 });
}
