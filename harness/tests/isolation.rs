//! Concurrent transactions of all isolation levels on a few rows. What
//! they read and wrote is recorded and checked afterwards (see
//! [`harness::isolation`] and the section "Isolation checks" of the book
//! page "Testing").
//!
//! ```sh
//! cargo test -p harness --test isolation
//! INNODB_ISOLATION_SECONDS=300 cargo test -p harness --test isolation \
//!     concurrent -- --nocapture         # 300 seconds for each key format
//! INNODB_TEST_SEED=7 cargo test -p harness --test isolation
//! ```

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use harness::{
    ColAttr, ColType, DbErr, Direction, Engine, IndexDef, InnodbShared, Key,
    OpResult, Row, ScanSpec, SchemaSpec, SharedEngine, TableSchema, TrxLevel,
    Value,
    formats::{FORMATS, rerun_in},
    isolation::{
        Anomaly, History, Recorder, Stats, TABLE, Violation, What, check,
        create_table,
    },
};
use rand::{Rng, SeedableRng, seq::IndexedRandom};
use rand_chacha::ChaCha8Rng;

const LEVELS: [TrxLevel; 4] = [
    TrxLevel::ReadUncommitted,
    TrxLevel::ReadCommitted,
    TrxLevel::RepeatableRead,
    TrxLevel::Serializable,
];

/// The rows that everybody works on.
const KEYS: i64 = 8;

/// A row that nobody changes. 1.0.6 locks no gap after the last row, and
/// with this one there is a next row after every key.
const LAST: i64 = 1000;

const TRXS_PER_THREAD: usize = 100;

fn var(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// One random transaction.
fn transaction(c: &mut Recorder, rng: &mut ChaCha8Rng, values: &AtomicU64) {
    c.begin(*LEVELS.choose(rng).unwrap());
    // Some last longer, so that their snapshot gets old.
    let max = if rng.random_ratio(1, 8) { 25 } else { 6 };
    let mut savepoints: Vec<u8> = Vec::new();
    for _ in 0..rng.random_range(1..=max) {
        let key = rng.random_range(1..=KEYS);
        let value = || values.fetch_add(1, Ordering::Relaxed);
        let result = match rng.random_range(0..100) {
            0..25 => c.get(key),
            25..35 => c.scan(key, rng.random_range(1..=KEYS as usize + 1)),
            35..40 => c.scan_by_index(Direction::Forward),
            40..45 => c.scan_by_index(Direction::Backward),
            45..68 => c.update(key, value()),
            68..80 => c.insert(key, value()),
            80..90 => c.delete(key),
            90..95 => {
                let name = rng.random_range(0..3);
                c.savepoint(name);
                savepoints.retain(|n| *n != name);
                savepoints.push(name);
                Ok(())
            }
            _ => {
                if let Some(name) = savepoints.choose(rng).copied() {
                    c.rollback_to(name);
                    let at = savepoints.iter().position(|n| *n == name);
                    savepoints.truncate(at.unwrap() + 1);
                }
                Ok(())
            }
        };
        match result {
            Ok(()) | Err(DbErr::RecordNotFound | DbErr::DuplicateKey) => {}
            // A deadlock, or an error that the checker reports.
            Err(_) => return c.rollback(),
        }
    }
    if rng.random_ratio(4, 5) { c.commit() } else { c.rollback() }
}

/// Runs `threads` threads with random transactions, and at the end one
/// that reads everything.
fn round(
    shared: &dyn SharedEngine,
    initial: BTreeMap<i64, u64>,
    threads: u64,
    seed: u64,
    values: &AtomicU64,
) -> History {
    let clock = AtomicU64::new(1);
    let connect = || Recorder::new(shared.connect(), &clock);
    let mut trxs: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|w| {
                scope.spawn(move || {
                    let mut c = connect();
                    let mut rng = ChaCha8Rng::seed_from_u64(seed);
                    rng.set_stream(w);
                    for _ in 0..TRXS_PER_THREAD {
                        transaction(&mut c, &mut rng, values);
                    }
                    c.into_trxs()
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().expect("worker")).collect()
    });
    trxs.sort_by_key(|t| t.ops[0].start);
    let mut c = connect();
    c.begin(TrxLevel::RepeatableRead);
    c.scan(0, usize::MAX).unwrap();
    c.scan_by_index(Direction::Forward).unwrap();
    c.commit();
    trxs.extend(c.into_trxs());
    History { initial, trxs }
}

/// Runs and checks rounds for `time`, or until one has a violation.
fn run(shared: &dyn SharedEngine, time: Duration) -> Result<Stats, Violation> {
    let start = Instant::now();
    let first_seed = var("INNODB_TEST_SEED").unwrap_or(310);
    let values = AtomicU64::new(1);
    let clock = AtomicU64::new(1);
    let mut c = shared.connect();
    create_table(c.as_mut()).unwrap();
    let mut c = Recorder::new(c, &clock);
    let mut rows = BTreeMap::new();
    c.begin(TrxLevel::RepeatableRead);
    for key in (1..=KEYS).chain([LAST]) {
        let value = values.fetch_add(1, Ordering::Relaxed);
        c.insert(key, value).unwrap();
        rows.insert(key, value);
    }
    c.commit();
    let mut stats = Stats::default();
    for seed in first_seed.. {
        // From the seed, so that a repeated run has as many threads.
        let threads = [16, 2, 8, 4][seed as usize % 4];
        let history = round(shared, rows, threads, seed, &values);
        stats += check(&history).inspect_err(|_| {
            eprintln!("INNODB_TEST_SEED={seed}, {threads} threads:");
        })?;
        shared.validate(TABLE).unwrap();
        let last = &history.trxs.last().unwrap().ops[0].what;
        let What::Read { rows: Ok(read), .. } = last else { panic!() };
        rows = read.iter().copied().collect();
        if start.elapsed() > time {
            println!("{} rounds: {stats:?}", seed - first_seed + 1);
            break;
        }
    }
    Ok(stats)
}

#[test]
fn concurrent_transactions_keep_their_isolation_level() {
    if rerun_in(FORMATS, "concurrent_transactions_keep_their_isolation_level")
    {
        return;
    }
    let seconds = var("INNODB_ISOLATION_SECONDS").unwrap_or(5);
    let stats = run(&InnodbShared::new(), Duration::from_secs(seconds))
        .unwrap_or_else(|v| panic!("{v}"));
    // Every wait ends with a commit or a deadlock within a moment, so a
    // timeout (after 60 seconds) means that a wakeup was lost.
    assert_eq!(stats.timeouts, 0);
    // The transactions did meet.
    assert!(stats.deadlocks > 0 && stats.lost_updates > 0, "{stats:?}");
}

/// An insert writes the record first and then the pages with the rest of a
/// long column (`row_ins_index_entry_low`). In between, a dirty read gets
/// the first 768 bytes as if they were the whole value. The C library does
/// the same.
#[test]
#[ignore = "as in 1.0.6: a dirty read can get a part of a long value"]
fn a_dirty_read_gets_whole_values() {
    let shared = InnodbShared::new();
    let spec = SchemaSpec::new("test/t")
        .col("id", ColType::Int, ColAttr::NOT_NULL, 8)
        .col("text", ColType::Blob, ColAttr::NONE, 0)
        .index(IndexDef::primary(&["id"]));
    shared.connect().define_table(&spec).unwrap();
    let (id, long) = (Value::Int(1), Value::Bytes(vec![b'a'; 9000]));
    let done = AtomicBool::new(false);
    let read = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut c = shared.connect();
            while !done.load(Ordering::Relaxed) {
                c.begin(TrxLevel::RepeatableRead).unwrap();
                c.insert("test/t", &vec![id.clone(), long.clone()]).unwrap();
                c.rollback().unwrap();
            }
        });
        let mut c = shared.connect();
        let start = Instant::now();
        let mut read = Vec::new();
        while start.elapsed() < Duration::from_secs(5) {
            c.begin(TrxLevel::ReadUncommitted).unwrap();
            read.extend(c.get("test/t", None, &vec![id.clone()]).unwrap());
            c.commit().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        read
    });
    let whole = read.iter().filter(|row| row[1] == long).count();
    assert_eq!(whole, read.len(), "whole values and all values");
}

/// The C library, judged in the same way.
#[cfg(feature = "c-oracle")]
#[test]
fn the_c_library_keeps_the_same_isolation_levels() {
    let seconds = var("INNODB_ISOLATION_SECONDS").unwrap_or(5);
    let shared = harness::COracleShared::new();
    run(&shared, Duration::from_secs(seconds))
        .unwrap_or_else(|v| panic!("{v}"));
}

/// Mistakes that an engine could make.
#[derive(Clone, Copy, Debug)]
enum Mistake {
    /// A read sees the newest committed row instead of its snapshot.
    NewestRead,
    /// A read sees changes that are not committed.
    DirtyRead,
    /// An update succeeds, but changes nothing.
    ForgottenUpdate,
}

/// An engine that sometimes makes a mistake.
struct Careless<'a> {
    engine: &'a InnodbShared,
    mistake: Mistake,
}

struct CarelessConn<'a> {
    engine: Box<dyn Engine + 'a>,
    /// Reads what the transaction must not see.
    other: Box<dyn Engine + 'a>,
    mistake: Mistake,
    statements: usize,
    /// The transaction has written nothing yet, and its level is not READ
    /// UNCOMMITTED.
    only_reads: bool,
}

impl CarelessConn<'_> {
    fn makes_mistake(&mut self) -> bool {
        self.statements += 1;
        self.statements % 4 == 0
    }
}

impl SharedEngine for Careless<'_> {
    fn name(&self) -> String {
        format!("{:?}", self.mistake)
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        Box::new(CarelessConn {
            engine: self.engine.connect(),
            other: self.engine.connect(),
            mistake: self.mistake,
            statements: 0,
            only_reads: false,
        })
    }
}

impl Engine for CarelessConn<'_> {
    fn name(&self) -> String {
        format!("{:?}", self.mistake)
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.engine.create_table(schema)
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        self.only_reads = level != TrxLevel::ReadUncommitted;
        self.engine.begin(level)
    }

    fn commit(&mut self) -> OpResult<()> {
        self.engine.commit()
    }

    fn rollback(&mut self) -> OpResult<()> {
        self.engine.rollback()
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.engine.savepoint(name)
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        self.engine.rollback_to_savepoint(name)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        self.only_reads = false;
        self.engine.insert(table, row)
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        self.only_reads = false;
        if matches!(self.mistake, Mistake::ForgottenUpdate)
            && self.makes_mistake()
        {
            return Ok(());
        }
        self.engine.update(table, pk, row)
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        self.only_reads = false;
        self.engine.delete(table, pk)
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        let level = match self.mistake {
            Mistake::NewestRead => TrxLevel::ReadCommitted,
            Mistake::DirtyRead => TrxLevel::ReadUncommitted,
            Mistake::ForgottenUpdate => {
                return self.engine.get(table, index, key);
            }
        };
        if !self.only_reads || !self.makes_mistake() {
            return self.engine.get(table, index, key);
        }
        self.other.begin(level)?;
        let rows = self.other.get(table, index, key);
        self.other.commit()?;
        rows
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.engine.scan(table, spec)
    }
}

/// The checker finds mistakes in runs with real threads.
#[test]
fn mistakes_are_found() {
    if rerun_in(FORMATS, "mistakes_are_found") {
        return;
    }
    use Anomaly::*;
    let wrong_snapshot = [NonRepeatableRead, Phantom, NoSnapshot];
    // A long column that is only half written looks like an invented one.
    let dirty = [AbortedRead, IntermediateRead, InventedRead];
    let forgotten =
        [StaleWrite, StaleRead, OwnWriteMissed, DirtyWrite, LockIgnored];
    for (mistake, expected) in [
        (Mistake::NewestRead, wrong_snapshot.to_vec()),
        (Mistake::DirtyRead, [&dirty[..], &wrong_snapshot].concat()),
        (Mistake::ForgottenUpdate, [&forgotten[..], &wrong_snapshot].concat()),
    ] {
        let engine = InnodbShared::new();
        let careless = Careless { engine: &engine, mistake };
        // It ends with the first mistake. On a busy machine that takes long.
        let v = run(&careless, Duration::from_secs(120))
            .expect_err("the mistake was not found");
        println!("{mistake:?} was found: {v}");
        assert!(expected.contains(&v.anomaly), "{mistake:?}: {v}");
    }
}
