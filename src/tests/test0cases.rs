//! The rare cases that the simulated power failures are for: did they come
//! up at all?
//!
//! A test of torn pages proves nothing if no page was ever torn. So each run
//! says which cases its [`Trace`] has, and the parent of the runs fails if
//! one came up in none of them.

use std::collections::BTreeMap;

use crate::tests::test0event::{
    CheckpointDone, CheckpointRequested, CheckpointStarted, EngineDied,
    LogRecovered, PagesRecovered, TornPageRestored, Trace, UndoRecPurged,
    ViewClosed, ViewOpened,
};

/// The rare cases, each of which came up in a quarter or more of the first
/// 300 runs.
const CASES: [&str; 4] = [
    "torn pages restored",
    "crashes in recovery",
    "crashes in a checkpoint",
    "views open during a purge",
];

/// So many runs must have every case. If the engine or the test changes, so
/// that the seeds stand for other runs, the chance that one is missing just
/// by bad luck is below one in 10,000. With fewer runs nothing is asked.
const ENOUGH_RUNS: usize = 40;

/// How often each of [`CASES`] came up.
fn count(trace: &Trace) -> [usize; CASES.len()] {
    let [mut torn, mut in_recovery, mut in_checkpoint, mut views] =
        [0; CASES.len()];
    // What has begun and not ended.
    let (mut recovery, mut checkpoint) = (false, false);
    // The views open now, each with whether purge has removed something since.
    let mut open = BTreeMap::new();
    for (_, event) in trace.iter() {
        if event.is::<TornPageRestored>() {
            torn += 1;
            recovery = true;
        } else if let Some(r) = event.downcast_ref::<LogRecovered>() {
            recovery |= r.up_to > r.checkpoint;
        } else if event.is::<PagesRecovered>() {
            recovery = false;
        } else if event.is::<CheckpointRequested>()
            || event.is::<CheckpointStarted>()
        {
            checkpoint = true;
        } else if event.is::<CheckpointDone>() {
            checkpoint = false;
        } else if let Some(v) = event.downcast_ref::<ViewOpened>() {
            open.insert(v.view, false);
        } else if let Some(v) = event.downcast_ref::<ViewClosed>() {
            views += usize::from(open.remove(&v.view) == Some(true));
        } else if event.is::<UndoRecPurged>() {
            open.values_mut().for_each(|purged| *purged = true);
        } else if event.is::<EngineDied>() {
            open.clear();
            in_recovery += usize::from(std::mem::take(&mut recovery));
            in_checkpoint += usize::from(std::mem::take(&mut checkpoint));
        }
    }
    [torn, in_recovery, in_checkpoint, views]
}

/// How often each of [`CASES`] came up, as text for [`check`].
pub(crate) fn report(trace: &Trace) -> String {
    let counts = count(trace);
    let counts = CASES.iter().zip(counts);
    let counts: Vec<_> =
        counts.map(|(case, n)| format!("{n} {case}")).collect();
    counts.join(", ")
}

/// Panics if one of [`CASES`] came up in none of `runs`, the
/// [`report`]s of [`ENOUGH_RUNS`] or more.
pub(crate) fn check(runs: &[String]) {
    for case in CASES {
        let none = format!(" 0 {case}");
        let n = runs.iter().filter(|r| !r.contains(&none)).count();
        println!("{case}: in {n} of {} runs", runs.len());
        assert!(
            n > 0 || runs.len() < ENOUGH_RUNS,
            "no {case} in {} runs: they don't test what they are for",
            runs.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 39 runs without a torn page, and `last`.
    fn check_with(last: &str) {
        let none = "seed 1; 0 torn pages restored, 10 crashes in recovery, \
                    1 crashes in a checkpoint, 1 views open during a purge";
        let mut runs = vec![none.to_owned(); 39];
        check(&runs);
        runs.push(last.to_owned());
        check(&runs);
    }

    #[test]
    fn one_run_with_a_case_is_enough() {
        check_with(
            "seed 2; 1 torn pages restored, 0 crashes in recovery, \
             0 crashes in a checkpoint, 0 views open during a purge",
        );
    }

    #[test]
    #[should_panic(expected = "no torn pages restored in 40 runs")]
    fn a_case_that_never_came_up_fails() {
        check_with(
            "seed 2; 0 torn pages restored, 0 crashes in recovery, \
             0 crashes in a checkpoint, 0 views open during a purge",
        );
    }
}
