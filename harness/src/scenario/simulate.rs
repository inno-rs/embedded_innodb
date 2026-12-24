//! Plays a scenario on a simulated machine
//! ([`innodb::tests::test0machine`]), whose power can fail.
//!
//! The engine, the player and the sessions are tasks of one thread. It
//! switches between them where they wait: for the disk, for a lock, or for the
//! random time before a statement of [`super::at_the_same_time`]. All
//! of that follows from the seed.

use std::{cell::Cell, mem::ManuallyDrop, rc::Rc, sync::Arc, time::Duration};

use innodb::tests::test0machine::{self, Machine, Plant};
use tokio::task::LocalSet;

use super::{
    Step, Table,
    play::{
        Action, Chance, Crash, End, Failure, Moments, Stage, explain, line,
        play_on, tables,
    },
};
use crate::innodb_engine::Db;

/// Simulated time without an event after which a scenario hangs.
const LIMIT: Duration = Duration::from_secs(60);

/// std takes its random bytes from here, see
/// [`innodb::tests::test0machine::getrandom`].
///
/// # Safety
///
/// As `getrandom(2)`: `buf` must be valid for writes of `len` bytes.
#[cfg(not(miri))]
#[unsafe(no_mangle)]
unsafe extern "C" fn getrandom(
    buf: *mut libc::c_void,
    len: libc::size_t,
    flags: libc::c_uint,
) -> libc::ssize_t {
    // SAFETY: the caller's contract is the same.
    unsafe { test0machine::getrandom(buf, len, flags) }
}

/// The machine, and when its power fails.
struct Power {
    machine: Machine,
    fails_after: Cell<u64>,
}

impl Chance for Power {
    fn below(&self, n: u64) -> u64 {
        self.machine.below(n)
    }

    fn fail_soon(&self) {
        // Often early, since a short transaction does little I/O.
        let steps = 1 + self.below(1 << self.below(7));
        self.fails_after.set(steps);
        self.machine.fail_after(steps);
    }
}

/// Plays the steps in this process, which must do nothing else. A panic of
/// the engine ends the process, after it was given to `say`.
pub(super) fn simulate(
    steps: &[(&'static str, Step)],
    seed: u64,
    mistake: Option<Plant>,
    say: fn(String),
) -> End {
    test0machine::use_one_processor(seed);
    std::thread::scope(|s| {
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        let play = move || play_lives(steps, seed, mistake, say);
        thread.spawn_scoped(s, play).unwrap().join().unwrap()
    })
}

/// Plays the steps, with a new engine after each crash.
fn play_lives(
    steps: &[(&'static str, Step)],
    seed: u64,
    mistake: Option<Plant>,
    say: fn(String),
) -> End {
    let machine = Machine::new(seed, mistake);
    let power = Rc::new(Power { machine, fails_after: Cell::new(0) });
    let moments = Moments::default();
    let mut from = 0;
    loop {
        let end = power.machine.live(async {
            // Dropping the sessions would do what a dead process does not.
            let tasks = ManuallyDrop::new(LocalSet::new());
            let life = live(steps, from, &power, &moments, say);
            tasks.run_until(life).await
        });
        let next = match end {
            Some(End::CrashBefore(next)) => next,
            Some(end) => {
                let hash = format!("{:016x}", power.machine.hash());
                say(line("end", "a hash of what the disk did", &hash));
                return end;
            }
            None => {
                let during = |(_, step): &(_, Step)| {
                    matches!(
                        step.action,
                        Action::Together { power_fails: true, .. }
                    )
                };
                let step = steps[from..].iter().position(during);
                from + step.expect("the power fails only there") + 1
            }
        };
        match steps[next - 1].1.action {
            Action::Crash(Crash::ProcessKilled) => power.machine.kill(),
            Action::Crash(Crash::PowerFails) => power.machine.power_off(),
            _ => {
                let when = match end {
                    None => format!("at I/O step {}", power.fails_after.get()),
                    Some(_) => "after all of them".into(),
                };
                say(line("", "the power fails", &when));
                power.machine.power_off();
            }
        }
        from = next;
    }
}

/// One life of the engine.
async fn live(
    steps: &[(&'static str, Step)],
    from: usize,
    power: &Rc<Power>,
    moments: &Moments,
    say: fn(String),
) -> End {
    let schemas: Result<Vec<_>, _> =
        tables(&steps[..from]).map(Table::schema).collect();
    let db = match schemas {
        Ok(schemas) => Db::start_on(&power.machine, &schemas)
            .await
            .map_err(|e| e.name().to_owned()),
        Err(wrong) => Err(wrong),
    };
    match db {
        Ok(db) => {
            // Its end is a crash, or that of the process.
            let db = ManuallyDrop::new(Arc::new(db));
            let stage = Stage::Simulated(Arc::clone(&db), power.clone());
            let say = &mut |line| say(line);
            play_on(steps, from, stage, moments, LIMIT, say).await
        }
        Err(found) => {
            say(line("then", "the engine starts", "FAILED"));
            let expected = "the engine to start".into();
            explain(&Failure { expected, found }).into_iter().for_each(say);
            End::Failed
        }
    }
}
