//! How many MB/s one thread scans (issue #725), alone and while other
//! threads work.
//!
//! This is the program for one run. `benches/round.py` builds it, makes the
//! files, sets the limits, and has a step for it.
//!
//! ```text
//! scan_speed load DIR MB ROW TABLES
//! scan_speed run  DIR MB ROW SCAN POOL_MB SECONDS OTHERS THREADS [NAME=VALUE...]
//! ```
//!
//! * `MB` (1,000,000 bytes) of rows, each with `ROW` bytes in its columns. Rows
//!   of more than 8 KB have most of their long column in pages of its own.
//! * `TABLES`: `one`; `index` or `index-random`, with a secondary index; or
//!   `two`, with another table that is six times as large. `index` isn't in
//!   random order: it goes through the table in regular jumps, and so it comes
//!   back to the same leaves much sooner than `index-random`. With `random` instead of `one`, and
//!   `random-two`, the rows are inserted in random order, so the leaves of the
//!   scanned table aren't in the order of the keys in the file.
//! * `SCAN`: `forward` or `backward` by primary key, `index` through the
//!   secondary index alone, or `index-rows` through it with the whole row.
//!   `forward-100` and `backward-100` are short scans of so many rows, each
//!   from a random place.
//! * `OTHERS`: what `THREADS` other threads do meanwhile: `nothing`, `reads`
//!   and `updates` of single rows, `inserts` between the rows, or
//!   `other-table`, reads of the other table. `updates-100` are at most 100
//!   updates per second and thread. Without a limit, a scan from the disk can
//!   take minutes: the longer it takes, the more old versions of rows it has
//!   to build, from undo pages that also come from the disk.
//! * `NAME=VALUE`: settings of the engine, such as `io_backend=io_uring`,
//!   `flush_method=O_DIRECT` and `read_ahead=off`. The run fails if the system
//!   has no `io_uring` or no `O_DIRECT`, instead of measuring something else.
//!
//! `run` changes the files in `DIR`: give it a copy. It scans the table once
//! to warm up, and then again and again, always to the end, until `SECONDS`
//! are over. Each scan has a transaction of its own, so old versions pile up
//! for one scan at most. If the pool is smaller than one of the tables that are
//! read, the files are taken out of the system's page cache before each scan,
//! outside the measured time. With short scans, that happens every 50 ms.
//!
//! The scanning thread has a core of its own. All other threads, also those of
//! the engine, run on one hardware thread of each other core.
//!
//! The result is one line of JSON:
//!
//! * `mb_s`: bytes of the columns that the scan returned.
//! * `pages_mb_s`: the pages that the first scan reads from the files. Not
//!   with `inserts`, where the table grows.
//! * `rows_s`, and `cpu_ns`: CPU time of the scanning thread for each row.
//! * `scans`, and `view_s`: the longest scan, and so the age of its view.
//! * `scan_us` and `scan_us_p99`, only for short scans: the median and the 99th
//!   percentile of their times.
//! * `out_of_order`: the share of leaves whose next leaf isn't the next page of
//!   the file, before the run.
//! * `others_s`: operations of the other threads, and `alone_s`: the same
//!   before the scans began.
//! * `engine_cpus`: how many CPUs the engine's own tasks used.
//! * `disk_mb_s`: what the process read from a disk.
//! * `disk_mb` and `pool_mb`, for each scan: what the process read from a disk,
//!   and what the pool asked for. Both have the reads of the other threads. If
//!   the first is smaller, the page cache answered the rest.
//! * `ahead_pages`, for each scan: the pages that were read ahead, and
//!   `unused_pages`: those that left the pool without having been used. A page
//!   counts when it leaves, so a scan can have some of the one before it.
//! * `memory_max`, `io_max`: the limits of the cgroup, or `none`.

use std::{
    collections::BTreeSet,
    fs,
    hint::black_box,
    io::Read,
    ops::Range,
    os::fd::AsRawFd,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread::Scope,
    time::{Duration, Instant},
};

use innodb::{
    api::{
        CfgValue, ColAttr, ColType, Config, Cursor, DbErr, Engine, LckMode,
        ShutdownMode, SrchMode, TableSchema, TblFmt, TrxLevel,
    },
    buf::pool::BufferPool,
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use tokio::runtime::Handle;

const TABLE: &str = "bench/t";
const OTHER: &str = "bench/other";
/// The other table has this many times the rows.
const OTHER_SIZE: u64 = 6;
/// Names of the threads that aren't the engine's.
const SCAN: &str = "scan";
const OTHERS: &str = "others";
/// For so long, short scans run without a look at the page cache.
const BATCH: Duration = Duration::from_millis(50);

/// The key of the `i`th loaded row. There is room for new rows between them.
fn key(i: u64) -> u64 {
    i << 32
}

/// The order of the secondary index.
#[derive(Clone, Copy)]
enum IndexOrder {
    /// Another one than that of the primary key, but not a random one. With
    /// 200,000 rows, the next entry is always 18,233, 113,189 or 131,422 rows
    /// away.
    RegularJumps,
    /// A random permutation of so many loaded rows.
    Random(u64),
}

impl IndexOrder {
    /// The key in the secondary index of the row with the primary key `key`.
    fn index_key(self, key: u64) -> u64 {
        match self {
            Self::RegularJumps => key.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            Self::Random(rows) => permute(key >> 32, rows),
        }
    }
}

/// A random permutation of the numbers below `n`: a Feistel network over the
/// next power of four, repeated until the result is below `n`.
fn permute(mut i: u64, n: u64) -> u64 {
    let half = n.next_power_of_two().ilog2().div_ceil(2);
    let mask = (1 << half) - 1;
    loop {
        for round in 0..4 {
            let (l, r) = (i >> half, i & mask);
            let mut z = (r + round * 7919).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            i = (r << half) | (l ^ ((z ^ (z >> 31)) & mask));
        }
        if i < n {
            return i;
        }
    }
}

async fn start(dir: &str, pool: u64, settings: &[String]) -> Engine {
    let mut c = Config::new();
    c.set_text("data_home_dir", &format!("{dir}/")).unwrap();
    c.set_text("log_group_home_dir", &format!("{dir}/")).unwrap();
    c.set_int("buffer_pool_size", pool).unwrap();
    c.set_int("log_file_size", 256 << 20).unwrap();
    c.set_int("log_buffer_size", 16 << 20).unwrap();
    c.set_int("flush_log_at_trx_commit", 0).unwrap();
    c.set_bool_off("print_verbose_log").unwrap();
    for s in settings {
        let (name, value) = s.split_once('=').expect("NAME=VALUE");
        c.set_text(name, value).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    Engine::startup(c, None).await.unwrap()
}

/// Fails if the engine doesn't use the files as `settings` say.
fn check_settings(engine: &Engine, dir: &str, settings: &[String]) {
    for s in settings {
        // The environment can be stronger.
        let (name, value) = s.split_once('=').unwrap();
        let now = engine.cfg_get(name).unwrap();
        assert_eq!(now, CfgValue::Text(value.into()), "{name}");
    }
    let has = |s: &str| settings.iter().any(|x| x == s);
    let backend = format!("{:?}", engine.srv().unwrap().backend);
    let std = backend.contains("StdIoBackend");
    assert!(!(has("io_backend=io_uring") && std), "no io_uring: {backend}");
    if !has("flush_method=O_DIRECT") {
        return;
    }
    let table = fs::canonicalize(table_file(dir)).unwrap();
    let mut open = 0;
    for fd in fs::read_dir("/proc/self/fd").unwrap() {
        let fd = fd.unwrap();
        if fs::read_link(fd.path()).is_ok_and(|p| p == table) {
            let info = fd.file_name().into_string().unwrap();
            let info = fs::read_to_string(format!("/proc/self/fdinfo/{info}"));
            let info = info.unwrap();
            let flags = info.lines().find_map(|l| l.strip_prefix("flags:"));
            let flags = i32::from_str_radix(flags.unwrap().trim(), 8).unwrap();
            assert!(flags & libc::O_DIRECT != 0, "no O_DIRECT");
            open += 1;
        }
    }
    assert!(open > 0, "the table isn't open");
}

fn table_file(dir: &str) -> String {
    format!("{dir}/{TABLE}.ibd")
}

/// The share of the leaves of the primary key whose next leaf isn't the next
/// page of the file. For the files of an engine that isn't running.
fn out_of_order(dir: &str) -> f64 {
    const PAGE: usize = 16384;
    const NONE: u32 = u32::MAX;
    /// The type of a page of an index.
    const INDEX: [u8; 2] = 17855u16.to_be_bytes();
    let mut file = fs::File::open(table_file(dir)).unwrap();
    let pages = file.metadata().unwrap().len() as usize / PAGE;
    let mut page = vec![0; PAGE];
    // Of each leaf: its index, and the page numbers of its neighbours.
    let mut leaves: Vec<Option<([u8; 8], u32, u32)>> = vec![None; pages];
    let mut primary = [0; 8];
    for (no, leaf) in leaves.iter_mut().enumerate() {
        file.read_exact(&mut page).unwrap();
        let index: [u8; 8] = page[66..74].try_into().unwrap();
        if no == 3 {
            // The root of the first index.
            primary = index;
        }
        if page[24..26] == INDEX && page[64..66] == [0, 0] {
            let u32_at =
                |i| u32::from_be_bytes(page[i..i + 4].try_into().unwrap());
            *leaf = Some((index, u32_at(8), u32_at(12)));
        }
    }
    leaves.iter_mut().for_each(|l| {
        // Those of another index.
        l.take_if(|(index, ..)| *index != primary);
    });
    let first = leaves.iter().position(|l| l.is_some_and(|l| l.1 == NONE));
    let mut at = first.unwrap() as u32;
    let (mut n, mut elsewhere) = (1, 0);
    loop {
        let (_, _, next) = leaves[at as usize].unwrap();
        if next == NONE {
            break;
        }
        assert_eq!(leaves[next as usize].unwrap().1, at, "a wrong neighbour");
        n += 1;
        elsewhere += usize::from(next != at + 1);
        at = next;
    }
    assert_eq!(n, leaves.iter().flatten().count());
    elsewhere as f64 / (n - 1).max(1) as f64
}

async fn create_table(engine: &Engine, name: &str, index: bool) {
    let mut s = TableSchema::new(name, TblFmt::Compact, 0).unwrap();
    s.add_u64_notnull_col("k").unwrap();
    if index {
        // The scan of an index only gets columns with small numbers.
        s.add_u64_notnull_col("s").unwrap();
    }
    s.add_col("v", ColType::Blob, ColAttr::NONE, 0, 0).unwrap();
    let mut primary = s.add_index("PRIMARY").unwrap();
    primary.add_col("k", 0).unwrap();
    primary.set_clustered();
    if index {
        s.add_index("s").unwrap().add_col("s", 0).unwrap();
    }
    let trx = engine.trx_begin(TrxLevel::Serializable).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
}

/// Inserts rows with these keys in one transaction.
async fn insert(
    engine: &Engine,
    table: &str,
    row_bytes: usize,
    index: Option<IndexOrder>,
    keys: impl Iterator<Item = u64>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
    let mut row = c.clust_read_tuple_create();
    let numbers = 1 + usize::from(index.is_some());
    let long = vec![b'x'; row_bytes - 8 * numbers];
    row.col_set_value(numbers, Some(&long)).unwrap();
    for k in keys {
        row.write_u64(0, k).unwrap();
        if let Some(order) = index {
            row.write_u64(1, order.index_key(k)).unwrap();
        }
        c.insert_row(&row).await.unwrap();
    }
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Reads the row with key `k`, and updates it if there is a `new` value.
async fn access(
    engine: &Engine,
    table: &str,
    k: u64,
    new: Option<(u8, usize)>,
) {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = engine.open_table(table, Some(&trx)).await.unwrap();
    if new.is_some() {
        c.set_lock_mode(LckMode::X).await.unwrap();
    }
    let mut key = c.clust_search_tuple_create();
    key.write_u64(0, k).unwrap();
    let m = c.moveto(&key, SrchMode::Ge).await;
    assert_eq!(m.into_result().unwrap(), 0);
    let mut row = c.clust_read_tuple_create();
    c.read_row(&mut row).await.unwrap();
    if let Some((byte, row_bytes)) = new {
        let mut changed = c.clust_read_tuple_create();
        changed.write_u64(0, k).unwrap();
        changed.col_set_value(1, Some(&vec![byte; row_bytes - 8])).unwrap();
        c.update_row(&row, &changed).await.unwrap();
    }
    c.close().await.unwrap();
    trx.commit().await.unwrap();
}

/// Loads the rows with one thread, in the order of their keys, so that they
/// are in this order in the file, too, or in `random` order.
async fn load(
    engine: &Engine,
    name: &str,
    rows: u64,
    row: usize,
    index: Option<IndexOrder>,
    random: bool,
) {
    create_table(engine, name, index.is_some()).await;
    let mut order: Vec<u64> = (0..rows).collect();
    if random {
        // Each load makes the same file.
        order.shuffle(&mut StdRng::seed_from_u64(1));
    }
    for part in order.chunks(1000) {
        let keys = part.iter().map(|&i| key(i));
        insert(engine, name, row, index, keys).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Forward,
    Backward,
    Index,
    IndexRows,
}

/// Scans the loaded rows `part`, which are all of the `loaded` ones for a scan
/// of an index, and checks that none is missing. Returns the rows and their
/// bytes, with those that were inserted since.
async fn scan(
    engine: &Engine,
    scan: Scan,
    part: Range<u64>,
    loaded: u64,
) -> (u64, u64) {
    let whole = part == (0..loaded);
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let table = engine.open_table(TABLE, Some(&trx)).await.unwrap();
    let mut c: Cursor<'_> = match scan {
        Scan::Forward | Scan::Backward => table,
        _ => {
            let index = table.open_index_using_name("s").await.unwrap();
            table.close().await.unwrap();
            index
        }
    };
    let mut row = match scan {
        Scan::Index => c.sec_read_tuple_create(),
        _ => c.clust_read_tuple_create(),
    };
    if scan == Scan::IndexRows {
        c.set_cluster_access();
    }
    let (mut rows, mut bytes) = (0, 0);
    let (mut old_rows, mut sum) = (0, 0);
    let mut at = match scan {
        Scan::Backward if whole => c.last().await,
        _ if whole => c.first().await,
        _ => {
            let from = match scan {
                Scan::Backward => part.end - 1,
                _ => part.start,
            };
            let mut k = c.clust_search_tuple_create();
            k.write_u64(0, key(from)).unwrap();
            let m = c.moveto(&k, SrchMode::Ge).await;
            assert_eq!(m.into_result().unwrap(), 0);
            Ok(())
        }
    };
    let n = part.end - part.start;
    while at.is_ok() {
        c.read_row(&mut row).await.unwrap();
        // An entry of the index has the key and its own column.
        for column in 0..row.n_user_cols().min(row.n_cols()) {
            let value = black_box(row.col_get_value(column).unwrap());
            bytes += value.unwrap().len() as u64;
        }
        rows += 1;
        let k = row.read_u64(0).unwrap().unwrap();
        if k == key(k >> 32) {
            old_rows += 1;
            sum += k >> 32;
        }
        if !whole && old_rows == n {
            break;
        }
        at = match scan {
            Scan::Backward => c.prev().await,
            _ => c.next().await,
        };
    }
    if whole {
        assert_eq!(at.unwrap_err().code(), DbErr::EndOfIndex);
    }
    // The sum of all numbers of the rows.
    let all = (part.start + part.end - 1) * n / 2;
    assert_eq!((old_rows, sum), (n, all));
    c.close().await.unwrap();
    trx.commit().await.unwrap();
    (rows, bytes)
}

/// The CPUs this thread may use.
fn allowed_cpus() -> BTreeSet<usize> {
    // SAFETY: an empty set is all zeros, and the kernel fills it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let size = size_of_val(&set);
        assert_eq!(libc::sched_getaffinity(0, size, &mut set), 0);
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&i| libc::CPU_ISSET(i, &set))
            .collect()
    }
}

/// Pins this thread. Threads that it starts inherit that.
fn pin(cpus: &BTreeSet<usize>) {
    // SAFETY: as above.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        cpus.iter().for_each(|&i| libc::CPU_SET(i, &mut set));
        assert_eq!(libc::sched_setaffinity(0, size_of_val(&set), &set), 0);
    }
    assert_eq!(&allowed_cpus(), cpus);
}

/// The first hardware thread of the core that `cpu` is on.
fn core_of(cpu: usize) -> usize {
    let file = format!(
        "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
    );
    let list = fs::read_to_string(file).unwrap();
    list.split([',', '-']).next().unwrap().trim().parse().unwrap()
}

/// A CPU for the scan, and those for everybody else: one hardware thread of
/// each other core.
fn divide_cpus() -> (BTreeSet<usize>, BTreeSet<usize>) {
    let mut cores = BTreeSet::new();
    let mut cpus = allowed_cpus();
    cpus.retain(|&cpu| cores.insert(core_of(cpu)));
    let scan = cpus.pop_last().unwrap();
    assert!(!cpus.is_empty(), "the scan needs a core of its own");
    ([scan].into(), cpus)
}

/// CPU time in ns of the threads for which `which` is true for the name. Only
/// for threads that don't end meanwhile.
fn cpu_ns(which: impl Fn(&str) -> bool) -> u64 {
    let mut ns = 0;
    for task in fs::read_dir("/proc/self/task").unwrap() {
        let read =
            |f| fs::read_to_string(task.as_ref().unwrap().path().join(f));
        // A thread may have ended.
        if let (Ok(name), Ok(stat)) = (read("comm"), read("schedstat"))
            && which(name.trim())
        {
            ns += stat.split(' ').next().unwrap().parse::<u64>().unwrap();
        }
    }
    ns
}

/// CPU time in ns of the whole process, also of threads that have ended: those
/// that read files end when they had nothing to do for ten seconds.
fn process_cpu_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Bytes that this process has read from a disk.
fn disk_bytes() -> u64 {
    let io = fs::read_to_string("/proc/self/io").unwrap();
    let line = io.lines().find_map(|l| l.strip_prefix("read_bytes: "));
    line.unwrap().parse().unwrap()
}

/// A limit of the cgroup that is in force, or `none`.
fn limit(file: &str) -> String {
    let groups = fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = groups.lines().find_map(|l| l.strip_prefix("0::"));
    let file = format!("/sys/fs/cgroup{}/{file}", group.unwrap_or(""));
    match fs::read_to_string(file).unwrap_or_default().trim() {
        "" | "max" => "none".into(),
        limit => limit.into(),
    }
}

/// Takes the files out of the page cache. Only what is on the disk can go.
fn drop_page_cache(dir: &str) {
    for f in fs::read_dir(dir).unwrap() {
        let path = f.unwrap().path();
        if path.is_dir() {
            drop_page_cache(path.to_str().unwrap());
            continue;
        }
        let f = fs::File::open(path).unwrap();
        f.sync_all().unwrap();
        let advice = libc::POSIX_FADV_DONTNEED;
        // SAFETY: the descriptor is open.
        let r = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, advice) };
        assert_eq!(r, 0);
    }
}

struct Run<'a> {
    rt: &'a Handle,
    engine: &'a Engine,
    dir: &'a str,
    settings: &'a [String],
    rows: u64,
    row: usize,
    scan: Scan,
    /// The rows of a short scan.
    short: Option<u64>,
    from_disk: bool,
    out_of_order: f64,
    time: Duration,
    others: &'a str,
    threads: usize,
    /// At most so many operations per second for each of them.
    limit: Option<u32>,
    /// The CPUs of all threads but the one that scans.
    cpus: BTreeSet<usize>,
    /// Operations of the other threads.
    ops: AtomicU64,
    stop: AtomicBool,
}

impl Run<'_> {
    /// One of the other threads.
    fn work(&self) {
        pin(&self.cpus);
        let (engine, mut rng) = (self.engine, rand::rng());
        let mut next = Instant::now();
        while !self.stop.load(Relaxed) {
            if let Some(limit) = self.limit {
                next =
                    next.max(Instant::now()) + Duration::from_secs(1) / limit;
            }
            let k = key(rng.random_range(0..self.rows));
            let n = self.ops.load(Relaxed);
            self.rt.block_on(async {
                match self.others {
                    "reads" => access(engine, TABLE, k, None).await,
                    "updates" => {
                        let new = Some((n as u8, self.row));
                        access(engine, TABLE, k, new).await
                    }
                    "inserts" => {
                        let k = k + rng.random_range(1..1 << 32);
                        let keys = std::iter::once(k);
                        insert(engine, TABLE, self.row, None, keys).await
                    }
                    "other-table" => {
                        let rows = self.rows * OTHER_SIZE;
                        let k = key(rng.random_range(0..rows));
                        access(engine, OTHER, k, None).await
                    }
                    o => panic!("others: {o}"),
                }
            });
            self.ops.fetch_add(1, Relaxed);
            if self.limit.is_some() {
                std::thread::sleep(
                    next.saturating_duration_since(Instant::now()),
                );
            }
        }
    }

    /// The thread that scans. It starts the others in `scope`.
    fn measure<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        let one_scan = |part| {
            self.rt.block_on(scan(self.engine, self.scan, part, self.rows))
        };
        let pages_read =
            || self.engine.status_get_i64("bytes_total_read").unwrap();
        let pages_ahead = || {
            let s = self.engine.srv().unwrap().stack.pool.stats();
            // `round.py` also builds this program with a version that hasn't
            // this counter.
            let s = format!("{s:?}");
            let get = |name| {
                let (_, n) = s.split_once(name)?;
                n.split([',', ' ']).next()?.parse::<u64>().ok()
            };
            let pages = get(" read_ahead_pages: ").unwrap();
            (pages, get(" read_ahead_evicted: ").unwrap_or(0))
        };
        let before = pages_read();
        let (_, table_bytes) = one_scan(0..self.rows);
        check_settings(self.engine, self.dir, self.settings);
        let pages = (pages_read() - before) as f64;

        for _ in 0..self.threads {
            thread(OTHERS).spawn_scoped(scope, || self.work()).unwrap();
        }
        let pause = self.time.min(Duration::from_secs(1));
        let mut alone = 0.0;
        if self.threads > 0 {
            std::thread::sleep(pause);
            let (n, begin) = (self.ops.load(Relaxed), Instant::now());
            std::thread::sleep(pause);
            alone = (self.ops.load(Relaxed) - n) as f64
                / begin.elapsed().as_secs_f64();
        }

        let engine_cpu = || {
            let not_engine = cpu_ns(|name| name == SCAN || name == OTHERS);
            process_cpu_ns().saturating_sub(not_engine)
        };
        let (ops, engine_before) = (self.ops.load(Relaxed), engine_cpu());
        let begin = Instant::now();
        let (mut time, mut view) = (Duration::ZERO, Duration::ZERO);
        let (mut scans, mut rows, mut bytes) = (0, 0, 0);
        let (mut cpu, mut disk, mut pool) = (0, 0, 0);
        let (mut ahead, mut unused) = (0, 0);
        let mut times = Vec::new();
        let mut rng = rand::rng();
        while begin.elapsed() < self.time {
            if self.from_disk {
                drop_page_cache(self.dir);
            }
            let (disk_0, cpu_0) = (disk_bytes(), cpu_ns(|name| name == SCAN));
            let (pool_0, ahead_0) = (pages_read(), pages_ahead());
            let batch = Instant::now();
            loop {
                let part = match self.short {
                    Some(n) => {
                        let from = rng.random_range(0..=self.rows - n);
                        from..from + n
                    }
                    None => 0..self.rows,
                };
                let t = Instant::now();
                let n = one_scan(part);
                let t = t.elapsed();
                (scans, rows, bytes) = (scans + 1, rows + n.0, bytes + n.1);
                (time, view) = (time + t, view.max(t));
                times.push(t);
                if self.short.is_none() || batch.elapsed() >= BATCH {
                    break;
                }
            }
            cpu += cpu_ns(|name| name == SCAN) - cpu_0;
            disk += disk_bytes() - disk_0;
            pool += pages_read() - pool_0;
            let ahead_1 = pages_ahead();
            ahead += ahead_1.0 - ahead_0.0;
            unused += ahead_1.1 - ahead_0.1;
        }
        let wall = begin.elapsed().as_secs_f64();
        let others = (self.ops.load(Relaxed) - ops) as f64 / wall;
        let engine_cpus =
            engine_cpu().saturating_sub(engine_before) as f64 / wall / 1e9;
        self.stop.store(true, Relaxed);

        let s = time.as_secs_f64();
        let mb_s = bytes as f64 / 1e6 / s;
        print!("{{\"mb_s\": {mb_s:.1}");
        if self.others != "inserts" {
            print!(
                ", \"pages_mb_s\": {:.1}",
                mb_s * pages / table_bytes as f64
            );
        }
        print!(", \"rows_s\": {:.0}", rows as f64 / s);
        print!(", \"cpu_ns\": {:.1}", cpu as f64 / rows as f64);
        print!(", \"scans\": {scans}, \"view_s\": {:.6}", view.as_secs_f64());
        if self.short.is_some() {
            times.sort();
            let us = |part| {
                let i = (times.len() - 1) as f64 * part;
                times[i as usize].as_secs_f64() * 1e6
            };
            print!(", \"scan_us\": {:.1}", us(0.5));
            print!(", \"scan_us_p99\": {:.1}", us(0.99));
        }
        print!(", \"out_of_order\": {:.4}", self.out_of_order);
        if self.threads > 0 {
            print!(", \"others_s\": {others:.0}, \"alone_s\": {alone:.0}");
        }
        print!(", \"engine_cpus\": {engine_cpus:.2}");
        print!(", \"disk_mb_s\": {:.1}", disk as f64 / 1e6 / s);
        let each = |n: f64| n / scans as f64;
        print!(", \"disk_mb\": {:.4}", each(disk as f64 / 1e6));
        print!(", \"pool_mb\": {:.4}", each(pool as f64 / 1e6));
        print!(", \"ahead_pages\": {:.2}", each(ahead as f64));
        print!(", \"unused_pages\": {:.2}", each(unused as f64));
        println!(
            ", \"memory_max\": \"{}\", \"io_max\": \"{}\"}}",
            limit("memory.max"),
            limit("io.max")
        );
    }
}

fn thread(name: &str) -> std::thread::Builder {
    std::thread::Builder::new().name(name.into()).stack_size(16 << 20)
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
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        hook(p);
        std::process::exit(101);
    }));
    let (scan_cpu, cpus) = divide_cpus();
    pin(&cpus);
    let engine_cpus = cpus.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(16 << 20)
        .thread_name("engine")
        // The thread that scans may start a thread for a read of a file. It
        // would inherit the core.
        .on_thread_start(move || pin(&engine_cpus))
        .enable_all()
        .build()
        .unwrap();
    let dir = args[1].as_str();
    let n = |i: usize| args[i].parse::<u64>().unwrap();
    let (mb, row) = (n(2), n(3) as usize);
    let rows = mb * 1_000_000 / row as u64;
    if args[0] == "load" {
        rt.block_on(async {
            let engine = start(dir, 1 << 30, &[]).await;
            engine.database_create("bench").await.unwrap();
            let (index, random, two) = match args[4].as_str() {
                "one" => (None, false, false),
                "index" => (Some(IndexOrder::RegularJumps), false, false),
                "index-random" => {
                    (Some(IndexOrder::Random(rows)), false, false)
                }
                "two" => (None, false, true),
                "random" => (None, true, false),
                "random-two" => (None, true, true),
                t => panic!("tables: {t}"),
            };
            load(&engine, TABLE, rows, row, index, random).await;
            if two {
                let rows = rows * OTHER_SIZE;
                load(&engine, OTHER, rows, row, None, false).await;
            }
            engine.shutdown(ShutdownMode::Normal).await.unwrap();
        });
        return;
    }
    assert_eq!(args[0], "run");
    let (scan, short) = match args[4].split_once('-') {
        Some((way @ ("forward" | "backward"), n)) => {
            (way, Some(n.parse().unwrap()))
        }
        _ => (args[4].as_str(), None),
    };
    let scan = match scan {
        "forward" => Scan::Forward,
        "backward" => Scan::Backward,
        "index" => Scan::Index,
        "index-rows" => Scan::IndexRows,
        s => panic!("scan: {s}"),
    };
    let (others, limit) = match args[7].split_once("updates-") {
        Some((_, n)) => ("updates", Some(n.parse().unwrap())),
        _ => (args[7].as_str(), None),
    };
    let from_disk = n(5) < mb || args[7] == "other-table";
    let out_of_order = out_of_order(dir);
    if from_disk {
        drop_page_cache(dir);
    }
    let settings = &args[9..];
    let engine = rt.block_on(start(dir, n(5) * 1_000_000, settings));
    let run = Run {
        rt: rt.handle(),
        engine: &engine,
        dir,
        settings,
        rows,
        row,
        scan,
        short,
        from_disk,
        out_of_order,
        time: Duration::from_secs_f64(args[6].parse().unwrap()),
        others,
        threads: n(8) as usize,
        limit,
        cpus,
        ops: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    };
    std::thread::scope(|scope| {
        let measure = || {
            pin(&scan_cpu);
            run.measure(scope);
        };
        thread(SCAN).spawn_scoped(scope, measure).unwrap();
    });
    // The files are thrown away: no orderly shutdown.
    std::process::exit(0);
}
