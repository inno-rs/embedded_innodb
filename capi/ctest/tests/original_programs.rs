//! Native conformance runner: the 24 original Embedded InnoDB 1.0.6 test
//! programs, unchanged, run (a) against the ORIGINAL C library and (b)
//! against our C ABI, and compared.
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p innodb-capi-ctest --features c-oracle \
//!     --test original_programs -- --ignored
//! ```
//!
//! Each program runs as its own process in a fresh temporary directory
//! (the programs create `ibdata1`, `log/` and the database directories in
//! the current directory), with a timeout. Its exit status, stdout and
//! stderr are captured and normalised with the program's [`Norm`] rule,
//! which removes what legitimately differs between runs and engines
//! (engine log lines, timestamps, counters, thread interleavings). Then:
//!
//! * the C library's run must end as [`Spec::c_status`] says (it
//!   is the reference; if it fails, the environment is broken);
//! * our run must give the same status and the same normalised output,
//!   unless the program is in [`EXPECTED_FAIL`]. A program in that list
//!   that now matches fails the test, so the list only shrinks: remove it.
//!
//! See docs/compat/CONFORMANCE.md section 7 for the per-program table.
//! Set `INNODB_CONFORMANCE_OUT=<dir>` to keep every run's raw and
//! normalised output there, and `INNODB_CONFORMANCE_FULL=1` to run
//! `ib_mt_stress` for its full 30 minutes instead of a liveness window.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use innodb_capi_ctest::refprogs;

/// Programs on which our engine does not yet behave like the C library.
/// Integration shrinks this list to empty; a listed program that matches
/// makes its test fail, so that it is removed.
const EXPECTED_FAIL: &[&str] = &[
    // Compressed tables are DB_UNSUPPORTED by decision (page0zip is not
    // ported); the program asserts on its first compressed table.
    "ib_zip",
];

/// How a program's output is compared. Every rule first replaces the
/// executable path (`argv[0]`, printed in usage messages) with `<argv0>`
/// and drops engine log lines from stderr (see [`is_engine_log`]): what
/// remains is what the program itself printed.
#[derive(Clone, Copy, Debug)]
enum Norm {
    /// Deterministic output: stdout and the program's stderr lines must
    /// be identical.
    Exact,
    /// `ib_status`: `name: value` lines; the counter values depend on the
    /// engine's I/O, so only the names (and their order) are compared.
    StatusNames,
    /// `ib_mt_drv`: 20 threads for 100 s. Compared: how many workers
    /// started and finished, and the operation names of the per-operation
    /// report, in order. Every error code in the reported histograms must
    /// be one the program tolerates ([`TOLERATED_MT_ERRORS`]); the counts
    /// are not compared.
    MtSummary,
    /// `ib_deadlock`: the per-thread outcome lines (`Thread#N - trx
    /// committed.` / `- deadlock, trx rolled back.`) depend on which
    /// thread the lock manager picks as the victim. Compared: the other
    /// lines, and that every thread reported one of the two outcomes.
    Deadlock,
    /// `ib_perf1`: timings. Compared: the phase lines, with numbers
    /// masked; the timing table is dropped.
    Perf,
    /// `ib_mt_stress`: 64 threads, random workload. Compared: the
    /// program's own lines with numbers masked and duplicates collapsed,
    /// and how many workers of each kind started, since their order is
    /// chance; the engine's deadlock reports are dropped.
    Stress,
}

/// `ib_err_t` codes the multithreaded programs count as normal outcomes:
/// DB_DEADLOCK, DB_DUPLICATE_KEY, DB_TABLE_NOT_FOUND,
/// DB_TABLE_IS_BEING_USED, DB_LOCK_WAIT_TIMEOUT, DB_RECORD_NOT_FOUND,
/// DB_END_OF_INDEX.
const TOLERATED_MT_ERRORS: &[u32] = &[16, 18, 31, 33, 35, 1500, 1501];

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    /// Exited with this code.
    Exit(i32),
    /// Killed by this signal (an `assert()` aborts).
    Signal(i32),
    /// Still running at the deadline (killed by the runner).
    TimedOut,
}

/// One original program.
struct Spec {
    name: &'static str,
    /// Command-line arguments (the programs' defaults unless noted).
    args: &'static [&'static str],
    /// Number of consecutive runs in the same directory (`ib_zip` is meant
    /// to be re-run on its own files).
    runs: u32,
    timeout: Duration,
    /// How the C library's run ends. Not always success: see `ib_compressed`.
    c_status: Status,
    norm: Norm,
}

const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn spec(name: &str) -> Spec {
    let full = std::env::var_os("INNODB_CONFORMANCE_FULL").is_some();
    let stress_secs = std::env::var("INNODB_CONFORMANCE_STRESS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let ok = Status::Exit(0);
    let (args, runs, timeout, c_status, norm): (
        &'static [&'static str],
        u32,
        Duration,
        Status,
        Norm,
    ) = match name {
        // Upstream bug: OK(ib_database_create(...)) treats the IB_TRUE it
        // returns as an error code, so the C library run exits 1 with
        // "ib_database_create(DBNAME): Unknown error". Conformance is
        // that same behaviour.
        "ib_compressed" => (&[], 1, secs(120), Status::Exit(1), Norm::Exact),
        "ib_status" => (&[], 1, secs(120), ok, Norm::StatusNames),
        "ib_zip" => (&[], 2, secs(120), ok, Norm::Exact),
        "ib_shutdown" => (&[], 1, secs(180), ok, Norm::Exact),
        "ib_test2" => (&[], 1, secs(600), ok, Norm::Exact),
        "ib_test5" => (&[], 1, secs(900), ok, Norm::Exact),
        "ib_recover" => (&[], 1, secs(300), ok, Norm::Exact),
        "ib_mt_drv" => (&[], 1, secs(600), ok, Norm::MtSummary),
        "ib_deadlock" => (&[], 1, secs(600), ok, Norm::Deadlock),
        "ib_perf1" => (&[], 1, secs(1800), ok, Norm::Perf),
        // Runs for 1800 s and has no option to shorten it: by default the
        // runner checks it is alive and well after a window, then kills
        // it (both engines must still be running).
        "ib_mt_stress" if full => (&[], 1, secs(2400), ok, Norm::Stress),
        "ib_mt_stress" => {
            (&[], 1, secs(stress_secs), Status::TimedOut, Norm::Stress)
        }
        _ => (&[], 1, secs(180), ok, Norm::Exact),
    };
    let name = PROGRAMS.iter().copied().find(|p| *p == name).expect("program");
    Spec { name, args, runs, timeout, c_status, norm }
}

/// All 24 programs, as in upstream `tests/CMakeLists.txt`.
const PROGRAMS: &[&str] = &[
    "ib_cfg",
    "ib_compressed",
    "ib_cursor",
    "ib_ddl",
    "ib_dict",
    "ib_drop",
    "ib_index",
    "ib_logger",
    "ib_recover",
    "ib_shutdown",
    "ib_status",
    "ib_tablename",
    "ib_test1",
    "ib_test2",
    "ib_test3",
    "ib_test5",
    "ib_types",
    "ib_update",
    "ib_zip",
    "ib_search",
    "ib_deadlock",
    "ib_mt_drv",
    "ib_mt_stress",
    "ib_perf1",
];

/// Raw result of running a program (all runs concatenated).
struct Run {
    status: Status,
    stdout: String,
    stderr: String,
}

fn status_of(s: ExitStatus) -> Status {
    use std::os::unix::process::ExitStatusExt;
    match (s.code(), s.signal()) {
        (Some(c), _) => Status::Exit(c),
        (None, Some(sig)) => Status::Signal(sig),
        (None, None) => Status::Exit(-1),
    }
}

/// Runs `exe` (with `env`) `spec.runs` times in a fresh directory.
fn run(spec: &Spec, exe: &Path, env: &[(&str, &str)]) -> Run {
    let dir = tempfile::Builder::new()
        .prefix(&format!("{}-", spec.name))
        .tempdir()
        .expect("temp dir");
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let mut status = Status::Exit(0);
    for i in 0..spec.runs {
        let out = dir.path().join(format!("stdout.{i}"));
        let err = dir.path().join(format!("stderr.{i}"));
        let mut cmd = Command::new(exe);
        cmd.args(spec.args)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn program");
        let start = Instant::now();
        status = loop {
            if let Some(s) = child.try_wait().expect("wait") {
                break status_of(s);
            }
            if start.elapsed() >= spec.timeout {
                let _ = child.kill();
                let _ = child.wait();
                break Status::TimedOut;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if spec.runs > 1 {
            stdout.push_str(&format!("--- run {} ---\n", i + 1));
            stderr.push_str(&format!("--- run {} ---\n", i + 1));
        }
        stdout.push_str(&String::from_utf8_lossy(&fs::read(&out).unwrap()));
        stderr.push_str(&String::from_utf8_lossy(&fs::read(&err).unwrap()));
        if status != Status::Exit(0) {
            break;
        }
    }
    let exe = exe.display().to_string();
    Run {
        status,
        stdout: stdout.replace(&exe, "<argv0>"),
        stderr: stderr.replace(&exe, "<argv0>"),
    }
}

/// True for lines the engine (not the program) wrote to stderr: InnoDB's
/// `InnoDB: ...` messages, its timestamped lines (`YYMMDD HH:MM:SS ...`),
/// its deadlock and lock-wait reports, and `tracing` lines from our
/// engine.
fn is_engine_log(line: &str) -> bool {
    let b = line.as_bytes();
    let timestamped = b.len() >= 15
        && b[..6].iter().all(u8::is_ascii_digit)
        && b[6] == b' '
        && (b[7] == b' ' || b[7].is_ascii_digit())
        && b[9] == b':';
    let iso = b.len() >= 11
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[10] == b'T';
    line.starts_with("InnoDB:")
        || line.starts_with("*** ")
        || line.starts_with("RECORD LOCKS")
        || line.starts_with("TABLE LOCK")
        || line.starts_with("TRANSACTION ")
        || line.starts_with("LOCK WAIT")
        || line.starts_with("Record lock")
        || line.starts_with("------")
        || line.starts_with(" 0: len")
        || line.starts_with(" 1: len")
        || line.contains("mysql tables in use")
        || timestamped
        || iso
}

/// Lines of a long semaphore wait report (`sync_array_print_long_waits`)
/// that do not start with `InnoDB:`. The C library prints them, and then
/// an InnoDB Monitor block, when a latch wait exceeds 240 s, which
/// happens to the concurrent programs on a loaded machine.
fn is_wait_report(line: &str) -> bool {
    [
        "--Thread ",
        "X-lock on RW-latch",
        "S-lock on RW-latch",
        "X-lock (wait_ex) on RW-latch",
        "Mutex at ",
        "a writer (thread id",
        "number of readers ",
        "Last time read locked",
        "Last time write locked",
        "Last time reserved in file",
        "waiters flag ",
    ]
    .iter()
    .any(|p| line.starts_with(p))
}

/// The program's own lines of `s`: engine log lines, long semaphore wait
/// reports and InnoDB Monitor blocks (`INNODB MONITOR OUTPUT` up to
/// `END OF INNODB MONITOR OUTPUT` and its closing rule) are dropped.
fn program_lines(s: &str) -> impl Iterator<Item = &str> {
    let mut lines = s.lines().peekable();
    let mut out = Vec::new();
    while let Some(l) = lines.next() {
        if l.starts_with("=====")
            && lines
                .peek()
                .is_some_and(|n| n.ends_with("INNODB MONITOR OUTPUT"))
        {
            for m in lines.by_ref() {
                if m.starts_with("END OF INNODB MONITOR OUTPUT") {
                    break;
                }
            }
            if lines.peek().is_some_and(|n| n.starts_with("=====")) {
                lines.next();
            }
            continue;
        }
        if !is_engine_log(l) && !is_wait_report(l) {
            out.push(l);
        }
    }
    out.into_iter()
}

fn mask_numbers(l: &str) -> String {
    let mut out = String::with_capacity(l.len());
    let mut in_num = false;
    for c in l.chars() {
        if c.is_ascii_digit() {
            if !in_num {
                out.push('#');
            }
            in_num = true;
        } else {
            in_num = false;
            out.push(c);
        }
    }
    out
}

/// The comparable form of a run under `norm`.
fn normalize(norm: Norm, r: &Run) -> String {
    let mut out = Vec::<String>::new();
    match norm {
        Norm::Exact => {
            out.push("[stdout]".into());
            out.extend(r.stdout.lines().map(str::to_owned));
            out.push("[stderr]".into());
            out.extend(program_lines(&r.stderr).map(str::to_owned));
        }
        Norm::StatusNames => {
            out.push("[stdout]".into());
            out.extend(r.stdout.lines().map(|l| match l.split_once(": ") {
                Some((name, v)) if v.trim().parse::<i64>().is_ok() => {
                    format!("{name}: <n>")
                }
                _ => l.to_owned(),
            }));
            out.push("[stderr]".into());
            out.extend(program_lines(&r.stderr).map(str::to_owned));
        }
        Norm::MtSummary => {
            let mut workers = BTreeMap::<&str, usize>::new();
            let all = r.stdout.lines().chain(program_lines(&r.stderr));
            for l in all {
                let t = l.trim();
                if t.ends_with("worker up!") || t.ends_with("worker done!") {
                    *workers.entry(t).or_default() += 1;
                } else if let Some((op, _)) = t.split_once(": n_ops =") {
                    out.push(format!("op {op}"));
                } else if let Some((code, freq)) =
                    t.split_once(char::is_whitespace)
                    && let (Ok(code), Ok(_)) =
                        (code.parse::<u32>(), freq.trim().parse::<u64>())
                {
                    if !TOLERATED_MT_ERRORS.contains(&code) {
                        out.push(format!("untolerated error code {code}"));
                    }
                } else if t == "err  freq" || t.starts_with("=====") {
                } else if !t.is_empty() {
                    out.push(format!("line {t}"));
                }
            }
            for (w, n) in workers {
                out.push(format!("{n} x {w}"));
            }
        }
        Norm::Deadlock => {
            let mut outcomes = 0;
            for l in r.stdout.lines().chain(program_lines(&r.stderr)) {
                if let Some(rest) = l.strip_prefix("Thread#") {
                    let outcome = rest.split_once(" - ").map(|x| x.1);
                    match outcome {
                        Some(
                            "trx committed." | "deadlock, trx rolled back.",
                        ) => outcomes += 1,
                        _ => out.push(format!("unexpected: {l}")),
                    }
                } else {
                    out.push(l.to_owned());
                }
            }
            out.push(format!("threads reporting an outcome: {outcomes}"));
        }
        Norm::Perf => {
            for l in r.stdout.lines().chain(program_lines(&r.stderr)) {
                let t = l.trim();
                if t.starts_with(|c: char| c.is_ascii_alphabetic())
                    && !t.starts_with("avg:")
                {
                    out.push(mask_numbers(t));
                }
            }
        }
        Norm::Stress => {
            let mut workers = BTreeMap::<String, usize>::new();
            for l in r.stdout.lines().chain(program_lines(&r.stderr)) {
                let m = mask_numbers(l.trim());
                if m.ends_with("worker up") {
                    *workers.entry(m).or_default() += 1;
                } else if !m.is_empty() && out.last() != Some(&m) {
                    out.push(m);
                }
            }
            for (w, n) in workers {
                out.push(format!("{n} x {w}"));
            }
        }
    }
    out.join("\n")
}

/// The first differing line, with context, for a failure message.
fn diff(a: &str, b: &str) -> String {
    let (al, bl): (Vec<&str>, Vec<&str>) =
        (a.lines().collect(), b.lines().collect());
    let i = al.iter().zip(&bl).take_while(|(x, y)| x == y).count();
    let from = i.saturating_sub(3);
    let show = |v: &[&str]| {
        v.iter()
            .enumerate()
            .skip(from)
            .take(i - from + 4)
            .map(|(n, l)| format!("  {:>5} | {l}", n + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "first difference at line {} (C library {} lines, ours {} lines)\n\
         C library:\n{}\nours:\n{}",
        i + 1,
        al.len(),
        bl.len(),
        show(&al),
        show(&bl)
    )
}

fn keep(name: &str, which: &str, r: &Run, norm: &str) {
    let Some(dir) = std::env::var_os("INNODB_CONFORMANCE_OUT") else {
        return;
    };
    let dir = PathBuf::from(dir).join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{which}.stdout")), &r.stdout).unwrap();
    fs::write(dir.join(format!("{which}.stderr")), &r.stderr).unwrap();
    fs::write(
        dir.join(format!("{which}.normalized")),
        format!("status: {:?}\n{norm}\n", r.status),
    )
    .unwrap();
}

fn oracle_exe(name: &str) -> Option<&'static str> {
    refprogs::ORACLE_EXES.iter().find(|(n, _)| *n == name).map(|(_, p)| *p)
}

/// Programs that cannot be built on this platform: POSIX barriers are
/// missing on macOS.
fn unbuildable_here(name: &str) -> bool {
    cfg!(target_os = "macos") && matches!(name, "ib_deadlock" | "ib_perf1")
}

fn conformance(name: &str) {
    if cfg!(refprogs_missing) {
        panic!(
            "the oracle submodule is missing: git submodule update --init \
             oracle/innodb-c/embedded_innodb"
        );
    }
    let spec = spec(name);
    let Some(c_exe) = oracle_exe(name) else {
        assert!(
            unbuildable_here(name),
            "{name} did not build against the C library: {:?}",
            refprogs::ORACLE_FAILED.iter().find(|(n, _)| *n == name)
        );
        eprintln!("{name}: skipped, needs pthread_barrier_t (Linux only)");
        return;
    };
    assert!(
        refprogs::main_of(name).is_some(),
        "{name} did not compile against our innodb.h"
    );

    // (a) The reference.
    let c = run(&spec, Path::new(c_exe), &[]);
    let c_norm = normalize(spec.norm, &c);
    keep(name, "c", &c, &c_norm);
    assert_eq!(
        c.status, spec.c_status,
        "{name} against the C library ended with {:?}, expected {:?}\n\
         stdout:\n{}\nstderr:\n{}",
        c.status, spec.c_status, c.stdout, c.stderr
    );

    // (b) Ours.
    // The long-running programs skip the redo self-check of debug builds
    // (it replays every mini-transaction's log on a copy of its pages).
    let redo_verify = if matches!(
        name,
        "ib_test5" | "ib_mt_drv" | "ib_mt_stress" | "ib_perf1"
    ) {
        "0"
    } else {
        "1"
    };
    // A debug build needs more than 40 minutes for `ib_test5`.
    let exe = match name {
        "ib_test5" => optimised(),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_refprogs")),
    };
    let ours = run(
        &spec,
        &exe,
        &[("REFPROG", name), ("INNODB_REDO_VERIFY", redo_verify)],
    );
    let ours_norm = normalize(spec.norm, &ours);
    keep(name, "ours", &ours, &ours_norm);
    let matches = ours.status == c.status && ours_norm == c_norm;
    let report = || {
        format!(
            "status: C library {:?}, ours {:?}\n{}",
            c.status,
            ours.status,
            diff(&c_norm, &ours_norm)
        )
    };
    if EXPECTED_FAIL.contains(&name) {
        assert!(
            !matches,
            "{name} now behaves like the C library: remove it from \
             EXPECTED_FAIL in capi/ctest/tests/original_programs.rs and \
             update docs/compat/CONFORMANCE.md section 7"
        );
        eprintln!("{name}: expected failure\n{}", report());
    } else {
        assert!(matches, "{name} differs from the C library\n{}", report());
        eprintln!("{name}: conforms");
    }
}

/// `refprogs` from a release build, which this makes if the test is a debug
/// build.
fn optimised() -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_refprogs"));
    if !cfg!(debug_assertions) {
        return exe.to_owned();
    }
    let target = exe.ancestors().nth(2).unwrap();
    let status = Command::new(env!("CARGO"))
        .args(["build", "--release", "-p", "innodb-capi-ctest"])
        .args(["--bin", "refprogs", "--target-dir"])
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success(), "the release build has failed");
    target.join("release").join(exe.file_name().unwrap())
}

/// The inventory is consistent: every program has a spec, built against
/// the C library (except where the platform cannot) and against ours, and
/// the expected-failure list only names known programs. Fast; not ignored.
#[test]
fn inventory_is_consistent() {
    if cfg!(refprogs_missing) {
        eprintln!("oracle submodule missing: nothing to check");
        return;
    }
    assert_eq!(PROGRAMS.len(), 24);
    for p in PROGRAMS {
        let _ = spec(p);
        assert!(
            oracle_exe(p).is_some() || unbuildable_here(p),
            "{p} did not build against the C library: {:?}",
            refprogs::ORACLE_FAILED
        );
        assert!(
            refprogs::main_of(p).is_some() || unbuildable_here(p),
            "{p} did not compile against our innodb.h"
        );
    }
    for p in EXPECTED_FAIL {
        assert!(PROGRAMS.contains(p), "unknown program {p} in EXPECTED_FAIL");
    }
}

#[test]
fn engine_log_filter() {
    assert!(is_engine_log("261218 22:38:21  InnoDB: Setting file"));
    assert!(is_engine_log(
        "261218 22:38:22 Embedded InnoDB 1.0.6.6750 started"
    ));
    assert!(is_engine_log("InnoDB: Doublewrite buffer created"));
    assert!(is_engine_log("2026-12-18T10:00:00.000Z  INFO innodb: x"));
    assert!(!is_engine_log("ib_database_create(DBNAME): Unknown error"));
    assert!(!is_engine_log("test.conf: No such file or directory"));
    let monitor = "ok\n--Thread 1 has waited at x.c line 1 for 303.00 seconds the semaphore:\n\
                   X-lock on RW-latch at 0x1 created in file buf0buf.c line 726\n\
                   number of readers 0, waiters flag 0, lock_word: 100000\n\
                   =====================================\n\
                   261219  6:29:57 INNODB MONITOR OUTPUT\n\
                   =====================================\n\
                   SEMAPHORES\n\
                   ----------------------------\n\
                   END OF INNODB MONITOR OUTPUT\n\
                   ============================\n\
                   done";
    assert_eq!(program_lines(monitor).collect::<Vec<_>>(), ["ok", "done"]);
    assert_eq!(mask_numbers("a 12 b3 x"), "a # b# x");
}

/// The threads of `ib_mt_stress` report in any order that they are up.
#[test]
fn stress_workers_start_in_any_order() {
    let norm = |stdout: &str| {
        let r = Run {
            status: Status::Exit(0),
            stdout: stdout.into(),
            stderr: "initial insertions = 1902\nerr  freq\n".into(),
        };
        normalize(Norm::Stress, &r)
    };
    let c = norm("ins_worker up\nins_worker up\nupd_worker up\n");
    let ours = norm("ins_worker up\nupd_worker up\nins_worker up\n");
    assert_eq!(c, ours);
    assert_eq!(
        c,
        "initial insertions = #\nerr  freq\n2 x ins_worker up\n\
         1 x upd_worker up"
    );
    // A worker that never started still shows.
    assert_ne!(c, norm("ins_worker up\nupd_worker up\n"));
}

macro_rules! programs {
    ($($name:ident),* $(,)?) => {$(
        #[test]
        #[ignore = "slow: runs the original program on the C library and on ours; \
                    see the module docs"]
        fn $name() {
            conformance(stringify!($name));
        }
    )*};
}

programs!(
    ib_cfg,
    ib_compressed,
    ib_cursor,
    ib_ddl,
    ib_dict,
    ib_drop,
    ib_index,
    ib_logger,
    ib_recover,
    ib_shutdown,
    ib_status,
    ib_tablename,
    ib_test1,
    ib_test2,
    ib_test3,
    ib_test5,
    ib_types,
    ib_update,
    ib_zip,
    ib_search,
    ib_deadlock,
    ib_mt_drv,
    ib_mt_stress,
    ib_perf1,
);
