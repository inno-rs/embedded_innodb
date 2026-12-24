//! Helpers shared by the ports (the Rust side of `test0aux.c`, written
//! from scratch).

use std::{
    io::Write,
    sync::{
        Barrier,
        mpsc::{RecvTimeoutError, channel},
    },
    time::Duration,
};

use harness::{DbErr, Engine, OpResult, Row, ScanSpec, SharedEngine, Value};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

pub fn s(v: &str) -> Value {
    Value::from(v)
}

pub fn u(v: u64) -> Value {
    Value::UInt(v)
}

pub fn i(v: i64) -> Value {
    Value::Int(v)
}

/// Every row of `table` in clustered-index order.
pub fn scan_all(e: &mut dyn Engine, table: &str) -> Vec<Row> {
    e.scan(table, &ScanSpec::full(None)).expect("full scan")
}

/// Every row of `table` in the order of secondary index `index`.
pub fn scan_index(e: &mut dyn Engine, table: &str, index: &str) -> Vec<Row> {
    e.scan(table, &ScanSpec::full(Some(index))).expect("index scan")
}

/// The seed of a randomised port: `INNODB_TEST_SEED` or a constant,
/// printed so that a failure can be replayed.
pub fn rng(salt: u64) -> ChaCha8Rng {
    let seed = std::env::var("INNODB_TEST_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x0106_u64);
    eprintln!("INNODB_TEST_SEED={seed} (salt {salt})");
    ChaCha8Rng::seed_from_u64(seed ^ salt)
}

/// Random lowercase text of length `1..=max` from the first `alphabet`
/// letters (lowercase only, so that byte order and InnoDB's latin1
/// collation agree).
pub fn text(rng: &mut ChaCha8Rng, max: usize, alphabet: u8) -> String {
    let n = rng.random_range(1..=max);
    (0..n).map(|_| (b'a' + rng.random_range(0..alphabet)) as char).collect()
}

/// `true` for results a statement may legitimately end with under
/// concurrency (the codes `ib_mt_drv` / `ib_mt_stress` count as normal).
pub fn tolerated_mt(r: &OpResult<impl Sized>) -> bool {
    matches!(
        r,
        Ok(_)
            | Err(DbErr::Deadlock
                | DbErr::LockWaitTimeout
                | DbErr::DuplicateKey
                | DbErr::RecordNotFound
                | DbErr::TableNotFound
                | DbErr::TableIsBeingUsed)
    )
}

/// Runs `f(worker number, connection)` on `n` OS threads, each with its
/// own connection to `shared`, and waits for all of them. Engine calls
/// block (lock waits, I/O), so workers are threads, as the C programs'
/// pthreads are. A panic in a worker fails the test.
pub fn workers(
    shared: &dyn SharedEngine,
    n: usize,
    f: impl Fn(usize, &mut dyn Engine, &Barrier) + Sync,
) {
    let barrier = Barrier::new(n);
    std::thread::scope(|scope| {
        for w in 0..n {
            let (f, barrier) = (&f, &barrier);
            std::thread::Builder::new()
                .name(format!("worker-{w}"))
                .spawn_scoped(scope, move || {
                    let mut c = shared.connect();
                    f(w, c.as_mut(), barrier);
                })
                .expect("spawn worker");
        }
    });
}

/// How long a multithreaded test may take. They take seconds.
const TIME_LIMIT: Duration = Duration::from_secs(180);

/// Runs `f`, the test `name`. If it takes longer than [`TIME_LIMIT`], says
/// so and ends the process: threads that hang can't be stopped otherwise.
pub fn time_limited(name: &'static str, f: impl FnOnce()) {
    let (_running, ended) = channel::<()>();
    std::thread::spawn(move || {
        if ended.recv_timeout(TIME_LIMIT) == Err(RecvTimeoutError::Timeout) {
            // Not `eprintln!`: the test harness would capture it.
            let _ = writeln!(
                std::io::stderr(),
                "{name} hangs: not finished after {TIME_LIMIT:?}"
            );
            std::process::exit(1);
        }
    });
    f();
}
