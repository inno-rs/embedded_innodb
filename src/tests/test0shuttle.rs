use std::{env, process::Command};

use shuttle::{
    Config, Runner,
    scheduler::{PctScheduler, RandomScheduler, ReplayScheduler},
};

/// The environment variable with the number of schedules per scheduler.
pub(crate) const ITERATIONS: &str = "SHUTTLE_ITERATIONS";
const DEFAULT_ITERATIONS: usize = 20_000;

/// The environment variable with a schedule that a failed test printed.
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
pub(crate) fn check_n(default_iterations: usize, test: fn()) {
    let mut config = Config::new();
    // The warning that atomics are always sequentially consistent.
    config.silence_warnings = true;

    if let Ok(schedule) = env::var(REPLAY) {
        let scheduler = ReplayScheduler::new_from_encoded(schedule.trim());
        Runner::new(scheduler, config).run(test);
        return;
    }
    let n = env::var(ITERATIONS).map_or(default_iterations, |n| {
        n.parse().expect("SHUTTLE_ITERATIONS is a number")
    });
    Runner::new(RandomScheduler::new(n), config.clone()).run(test);
    Runner::new(PctScheduler::new(PCT_DEPTH, n), config).run(test);
}

/// The environment variable with the name of the bug to switch on.
const PLANT_BUG: &str = "INNODB_SHUTTLE_PLANT_BUG";

/// Whether this process is to run with the planted bug `bug`.
pub(crate) fn bug_is_planted(bug: &str) -> bool {
    env::var(PLANT_BUG).is_ok_and(|b| b == bug)
}

/// Checks that Shuttle finds the planted bug `bug`, and that the schedule
/// it prints shows the bug again. `test` is the path of the test that has to
/// fail, `message` a part of what it then prints.
pub(crate) fn assert_bug_is_found(test: &str, bug: &str, message: &str) {
    let printed = run_with_bug(test, bug, message, None);
    let (_, rest) = printed.split_once("failing schedule:\n\"\n").unwrap();
    let (schedule, _) = rest.split_once("\n\"\n").unwrap();
    run_with_bug(test, bug, message, Some(schedule));
}

/// Runs `test` with the planted bug in a process of its own, and returns
/// what it printed. It has to fail.
fn run_with_bug(
    test: &str,
    bug: &str,
    message: &str,
    replay: Option<&str>,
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
    assert!(stderr.contains(message), "{stderr}");
    stderr
}
