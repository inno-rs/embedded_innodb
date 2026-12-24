//! [`Scenario::run`]: one scenario on every engine, and the report.
//!
//! The model runs in the process of the test. Our engine takes its key
//! format from the environment, and it can be killed only with its
//! process, so it runs in a child process: this test binary, started again
//! with the same test. There `run` finds in the environment that it is the
//! child, plays the scenario and prints the story, which the test reads.

use std::{
    env,
    io::{BufRead, BufReader, Read},
    panic::Location,
    path::Path,
    process::{Child, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    time::Duration,
};

use super::{
    Scenario,
    play::{Action, End, Expected, Failure, explain, line, play},
};
use crate::{
    InnodbShared, ModelShared,
    engine::{DbErr, SharedEngine},
    formats::{FORMATS, Format, TYPED},
};

/// How long nothing may happen before a scenario counts as hanging. It is
/// long because it must never matter on a busy machine.
const LIMIT: Duration = Duration::from_secs(60);

/// For the child process: which scenario it plays, on which engine, and
/// where the files are.
const SCENARIO_ENV: &str = "SCENARIO";
const ENGINE_ENV: &str = "SCENARIO_ENGINE";
const DIR_ENV: &str = "SCENARIO_DIR";

/// What a child prints before a line of the story, and at the end.
const STORY: &str = "scenario| ";
const PASSED: &str = "scenario: passed";
const FAILED: &str = "scenario: failed";

#[derive(Clone, Copy, PartialEq, Eq)]
enum On {
    Model,
    Innodb(&'static Format),
    CLibrary,
}

impl On {
    fn all() -> Vec<On> {
        let current: Vec<&Format> =
            FORMATS.iter().filter(|f| f.is_current()).collect();
        let formats = if current.is_empty() {
            FORMATS.iter().collect()
        } else {
            current
        };
        let mut all = vec![On::Model];
        all.extend(formats.into_iter().map(On::Innodb));
        if cfg!(feature = "c-oracle") {
            all.push(On::CLibrary);
        }
        all
    }

    fn name(self) -> String {
        match self {
            On::Model => "model".into(),
            On::Innodb(f) => format!("innodb, {} keys", f.name),
            On::CLibrary => "C library".into(),
        }
    }
}

impl Scenario {
    /// Why the scenario can't run on an engine.
    fn cannot_run(&self, on: On) -> Option<&'static str> {
        let waits = self.steps.iter().any(|(_, step)| match &step.action {
            Action::Statement { expected, waits, .. } => {
                *waits
                    || matches!(
                        expected,
                        Expected::Error(
                            DbErr::Deadlock | DbErr::LockWaitTimeout
                        )
                    )
            }
            _ => false,
        });
        match on {
            On::Model if waits => Some("it has no locks to wait for"),
            On::CLibrary if waits => Some("it does not tell who waits"),
            _ => None,
        }
    }

    /// Runs the scenario on every engine, and panics with the story if it
    /// fails on one of them. Prints where it ran, and where it can't.
    ///
    /// It must be called on the thread of a `#[test]` function.
    #[track_caller]
    pub fn run(self) {
        // Two scenarios of a test may have the same title.
        let id = format!("{} at {}", self.title, Location::caller());
        if let Ok(wanted) = env::var(SCENARIO_ENV) {
            if wanted == id {
                self.play_as_child();
            }
            return;
        }
        let thread = std::thread::current();
        let test = thread.name().filter(|n| *n != "main").expect(
            "a scenario must run on the thread of its #[test] function",
        );
        println!("{}", self.title);
        let mut skipped = String::new();
        for on in On::all() {
            if let Some(why) = self.cannot_run(on) {
                let line = format!("  not run on the {}: {why}", on.name());
                println!("{line}");
                skipped += &format!("\n{line}");
                continue;
            }
            let mut story = Vec::new();
            let end = match on {
                On::Model => {
                    let model: &ModelShared = Box::leak(Box::default());
                    play(&self.steps, model, LIMIT, &mut |l| story.push(l))
                }
                On::Innodb(format) => {
                    run_child(format, "innodb", test, &id, &mut story)
                }
                On::CLibrary => run_child(&TYPED, "c", test, &id, &mut story),
            };
            if end == End::Failed {
                panic!(
                    "{}   [{}]\n{}{skipped}",
                    self.title,
                    on.name(),
                    story.join("\n")
                );
            }
            println!("  {:<24} ok", on.name());
        }
    }

    /// Plays the scenario in a child process, which then waits to be
    /// killed, or for the end of the test's process.
    fn play_as_child(&self) -> ! {
        // The test harness has begun a line with the name of the test.
        println!();
        let mut say = |line| println!("{STORY}{line}");
        let end = match start_engine() {
            Ok(engine) => play(&self.steps, engine, LIMIT, &mut say),
            Err(found) => {
                say(line("given", "a running engine", "FAILED"));
                let expected = "the engine to start".into();
                explain(&Failure { expected, found })
                    .into_iter()
                    .for_each(say);
                End::Failed
            }
        };
        match end {
            End::Passed => println!("{PASSED}"),
            End::Failed => println!("{FAILED}"),
        }
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(0);
    }
}

/// The engine of a child process. It lives until the process ends.
fn start_engine() -> Result<&'static dyn SharedEngine, String> {
    #[cfg(feature = "c-oracle")]
    if env::var(ENGINE_ENV).as_deref() == Ok("c") {
        return Ok(Box::leak(Box::new(crate::COracleShared::new())));
    }
    let dir = env::var(DIR_ENV).expect("set by the test");
    match InnodbShared::open(Path::new(&dir)) {
        Ok(engine) => Ok(Box::leak(Box::new(engine))),
        Err(e) => Err(e.name().into()),
    }
}

/// Plays the scenario `id` of `test` in a child process and adds its lines
/// to `story`.
fn run_child(
    format: &Format,
    engine: &str,
    test: &str,
    id: &str,
    story: &mut Vec<String>,
) -> End {
    let dir = tempfile::tempdir().expect("a directory for the engine");
    let mut child = format
        .command(test)
        .env(SCENARIO_ENV, id)
        .env(ENGINE_ENV, engine)
        .env(DIR_ENV, dir.path())
        // The C library puts its files there.
        .env("TMPDIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("a child process");
    let end = read_story(&lines_of(&mut child), LIMIT * 2, story);
    child.kill().expect("the child is ours");
    child.wait().expect("the child is ours");
    end
}

/// The lines that the child prints, read by a thread so that waiting for
/// one can end.
fn lines_of(child: &mut Child) -> Receiver<String> {
    let out = BufReader::new(child.stdout.take().expect("piped"));
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in out.lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    lines
}

/// Reads the child's story up to its end.
fn read_story(
    lines: &Receiver<String>,
    limit: Duration,
    story: &mut Vec<String>,
) -> End {
    loop {
        let found = match lines.recv_timeout(limit) {
            Ok(line) if line == PASSED => return End::Passed,
            Ok(line) if line == FAILED => return End::Failed,
            Ok(line) => {
                story.extend(line.strip_prefix(STORY).map(str::to_owned));
                continue;
            }
            Err(RecvTimeoutError::Timeout) => format!("no line for {limit:?}"),
            Err(RecvTimeoutError::Disconnected) => {
                "the end of its process, which may say more on stderr".into()
            }
        };
        story.push(line("then", "the engine goes on", "FAILED"));
        let expected = "the next line of the story".into();
        story.extend(explain(&Failure { expected, found }));
        return End::Failed;
    }
}
