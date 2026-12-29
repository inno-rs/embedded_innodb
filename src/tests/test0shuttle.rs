use std::{env, fs, io::Write, path::Path, process::Command, sync::OnceLock};

use shuttle::{
    Config, Runner,
    scheduler::{PctScheduler, RandomScheduler, ReplayScheduler},
};
use tempfile::NamedTempFile;

/// The environment variable with the number of schedules per scheduler.
pub(crate) const ITERATIONS: &str = "SHUTTLE_ITERATIONS";
const DEFAULT_ITERATIONS: usize = 20_000;

/// The environment variable with a schedule that a failed test printed, or
/// with the name of a file that contains it: Linux refuses variables of more
/// than 128 KiB.
pub(crate) const REPLAY: &str = "SHUTTLE_REPLAY";

/// How many preemptions PCT places in one schedule.
const PCT_DEPTH: usize = 3;

/// Runs `test` under many schedules, half of them from the random and half
/// from the PCT scheduler, or only under the schedule in `SHUTTLE_REPLAY`.
pub(crate) fn check(test: fn()) {
    check_n(DEFAULT_ITERATIONS, test);
}

/// [`check`] with another default for the number of schedules, for tests
/// that are slower.
pub(crate) fn check_n(
    default_iterations: usize,
    test: impl Fn() + Copy + Send + Sync + 'static,
) {
    let mut config = Config::new();
    // The warning that atomics are always sequentially consistent.
    config.silence_warnings = true;

    if let Ok(replay) = env::var(REPLAY) {
        let schedule = fs::read_to_string(&replay).unwrap_or(replay);
        let scheduler = ReplayScheduler::new_from_encoded(schedule.trim());
        Runner::new(scheduler, config).run(test);
        return;
    }
    let n = env::var(ITERATIONS).map_or(default_iterations, |n| {
        n.parse().expect("SHUTTLE_ITERATIONS is a number")
    });
    // A planted bug ends the test, so its search goes on for long. Some bugs are
    // only found by one of the schedulers, so that they take turns soon.
    let (n, rounds) = match env::var_os(PLANT_BUG) {
        Some(_) => (20, n),
        None => (n, 1),
    };
    for _ in 0..rounds {
        Runner::new(RandomScheduler::new(n), config.clone()).run(test);
        let pct = PctScheduler::new(PCT_DEPTH, n);
        Runner::new(pct, config.clone()).run(test);
    }
}

/// The environment variable with the name of the bug to switch on.
const PLANT_BUG: &str = "INNODB_SHUTTLE_PLANT_BUG";

/// Whether this process is to run with the planted bug `bug`.
pub(crate) fn bug_is_planted(bug: &str) -> bool {
    static PLANTED: OnceLock<Option<String>> = OnceLock::new();
    PLANTED.get_or_init(|| env::var(PLANT_BUG).ok()).as_deref() == Some(bug)
}

/// What the check of the order of latches (`ut::ut0latch`) says. For a page it
/// comes when the page is latched. So if somebody else has the page, the
/// deadlock can come first.
pub(crate) const LEFT_AFTER_RIGHT: &str = "(left before right). Held";
pub(crate) const FATHER_AFTER_CHILD: &str = "(father before child). Held";

/// Checks that Shuttle finds the planted bug `bug`, and that the schedule
/// it prints shows the bug again. `test` is the path of the test that has to
/// fail, `message` a part of what it then prints.
pub(crate) fn assert_bug_is_found(test: &str, bug: &str, message: &str) {
    assert_bug_shows(test, bug, &[message]);
}

/// The same for a bug that can show in several ways: `messages` has a part
/// of what each prints.
pub(crate) fn assert_bug_shows(test: &str, bug: &str, messages: &[&str]) {
    let printed = run_with_bug(test, bug, messages, None);
    let (_, rest) = printed.split_once("failing schedule:\n\"\n").unwrap();
    let (schedule, _) = rest.split_once("\n\"\n").unwrap();
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(schedule.as_bytes()).unwrap();
    run_with_bug(test, bug, messages, Some(file.path()));
}

/// Runs `test` with the planted bug in a process of its own, and returns
/// what it printed. It has to fail.
fn run_with_bug(
    test: &str,
    bug: &str,
    messages: &[&str],
    replay: Option<&Path>,
) -> String {
    let (_crate, test) = test.split_once("::").unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args([test, "--exact", "--nocapture"])
        .env(PLANT_BUG, bug)
        .env_remove(ITERATIONS);
    match replay {
        Some(schedule) => cmd.env(REPLAY, schedule),
        None => cmd.env_remove(REPLAY),
    };
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success(), "the bug was not found:\n{stderr}");
    // Shuttle doesn't see a deadlock while another task waits with a time-out,
    // which is a yield here. Then that task runs until the steps are used up.
    let deadlock = messages.iter().any(|m| m.starts_with("deadlock"));
    let shows = messages.iter().any(|m| stderr.contains(m))
        || deadlock && stderr.contains("exceeded max_steps");
    assert!(shows, "{stderr}");
    stderr
}
