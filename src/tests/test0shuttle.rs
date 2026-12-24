use std::env;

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
    let mut config = Config::new();
    // The warning that atomics are always sequentially consistent.
    config.silence_warnings = true;

    if let Ok(schedule) = env::var(REPLAY) {
        let scheduler = ReplayScheduler::new_from_encoded(schedule.trim());
        Runner::new(scheduler, config).run(test);
        return;
    }
    let n = env::var(ITERATIONS).map_or(DEFAULT_ITERATIONS, |n| {
        n.parse().expect("SHUTTLE_ITERATIONS is a number")
    });
    Runner::new(RandomScheduler::new(n), config.clone()).run(test);
    Runner::new(PctScheduler::new(PCT_DEPTH, n), config).run(test);
}
