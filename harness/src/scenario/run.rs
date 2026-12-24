//! [`Scenario::run`]: one scenario on every engine, and the report.
//!
//! The model runs in the process of the test. Our engine takes its key
//! format from the environment, and it can be killed only with its
//! process, so it runs in a child process: this test binary, started again
//! with the same test. There `run` finds in the environment that it is the
//! child, plays the scenario and prints the story, which the test reads.
//! At a crash the test kills the child and starts another one, which goes
//! on with the next step on the same files.

use std::{
    collections::BTreeMap,
    env,
    io::{BufRead, BufReader, Read},
    panic::Location,
    path::Path,
    process::{Child, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    time::Duration,
};

use super::{
    Scenario, Step, Table,
    play::{
        Action, Crash, End, Expected, Failure, Moments, Op, explain, line,
        play, tables,
    },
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
/// In that directory: the moments that were remembered before a crash, as
/// lines of LSN and name. Only a file outlives the process.
const MOMENTS_FILE: &str = "moments";
/// The number of the step to begin with, after a crash.
const FROM_ENV: &str = "SCENARIO_FROM";

/// What a child prints before a line of the story, and at the end.
const STORY: &str = "scenario| ";
const PASSED: &str = "scenario: passed";
const FAILED: &str = "scenario: failed";
const CRASHED: &str = "scenario: crashed before step ";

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
        let crashes = self
            .steps
            .iter()
            .any(|(_, step)| matches!(step.action, Action::Crash(_)));
        let truncates = self.steps.iter().any(|(_, step)| {
            matches!(
                step.action,
                Action::Statement { op: Op::Truncate(_), .. }
            )
        });
        // Without this step no moment can be remembered.
        let past = self
            .steps
            .iter()
            .any(|(_, step)| matches!(step.action, Action::KeepHistory));
        match on {
            On::Model | On::CLibrary if past => Some("it can't read the past"),
            On::Model if truncates => Some("it can't truncate a table"),
            On::Model if waits => Some("it has no locks to wait for"),
            On::CLibrary if waits => Some("it does not tell who waits"),
            On::CLibrary if crashes => Some("only our engine is killed"),
            On::CLibrary => self.c_library_bug,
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
                    self.play_on(model, &mut story)
                }
                On::Innodb(format) => self
                    .play_in_children(format, "innodb", test, &id, &mut story),
                On::CLibrary => {
                    self.play_in_children(&TYPED, "c", test, &id, &mut story)
                }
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

    fn play_on(
        &self,
        model: &'static ModelShared,
        story: &mut Vec<String>,
    ) -> End {
        let moments = Moments::default();
        let mut from = 0;
        loop {
            let say = &mut |line| story.push(line);
            match play(&self.steps, from, model, &moments, LIMIT, say) {
                End::CrashBefore(next) => {
                    model.crash();
                    from = next;
                }
                end => return end,
            }
        }
    }

    /// Plays the scenario, which is `id` in the test `test`, in child
    /// processes, one after each crash, and adds their lines to `story`.
    fn play_in_children(
        &self,
        format: &Format,
        engine: &str,
        test: &str,
        id: &str,
        story: &mut Vec<String>,
    ) -> End {
        let dir = tempfile::tempdir().expect("a directory for the engine");
        let mut from = 0;
        loop {
            let mut child = format
                .command(test)
                .env(SCENARIO_ENV, id)
                .env(ENGINE_ENV, engine)
                .env(DIR_ENV, dir.path())
                .env(FROM_ENV, from.to_string())
                // The C library puts its files there.
                .env("TMPDIR", dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("a child process");
            let end = read_story(&lines_of(&mut child), LIMIT * 2, story);
            // Also at the end of the story, where nothing is left to do.
            child.kill().expect("the child is ours");
            child.wait().expect("the child is ours");
            let End::CrashBefore(next) = end else { return end };
            let Action::Crash(how) = self.steps[next - 1].1.action else {
                unreachable!("only that step ends a child like this");
            };
            match how {
                // Another kind of crash would change the files here.
                Crash::ProcessKilled => {}
            }
            from = next;
        }
    }

    /// Plays the scenario in a child process, which then waits to be
    /// killed, or for the end of the test's process.
    fn play_as_child(&self) -> ! {
        // The test harness has begun a line with the name of the test.
        println!();
        let mut say = |line| println!("{STORY}{line}");
        let from: usize = env::var(FROM_ENV)
            .map_or(0, |n| n.parse().expect("set by the test"));
        let dir = env::var(DIR_ENV).expect("set by the test");
        let file = Path::new(&dir).join(MOMENTS_FILE);
        let moments = if from > 0 { load(&file) } else { Moments::default() };
        let end = match start_engine(&self.steps[..from]) {
            Ok(engine) => {
                play(&self.steps, from, engine, &moments, LIMIT, &mut say)
            }
            Err(found) => {
                say(line("then", "the engine starts", "FAILED"));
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
            End::CrashBefore(next) => {
                save(&moments, &file);
                println!("{CRASHED}{next}");
            }
        }
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(0);
    }
}

fn save(moments: &Moments, file: &Path) {
    let moments = moments.lock().unwrap();
    let lines: String =
        moments.iter().map(|(name, lsn)| format!("{lsn} {name}\n")).collect();
    std::fs::write(file, lines).expect("the directory is ours");
}

fn load(file: &Path) -> Moments {
    let lines = std::fs::read_to_string(file).expect("written at the crash");
    let moment = |line: &str| {
        let (lsn, name) = line.split_once(' ')?;
        Some((name.to_owned(), lsn.parse().ok()?))
    };
    let moments = lines.lines().map(|l| moment(l).expect("a moment"));
    Moments::new(moments.collect::<BTreeMap<_, _>>().into())
}

/// The engine of a child process, on files that have the tables of the
/// steps `before`. It lives until the process ends.
fn start_engine(
    before: &[(&'static str, Step)],
) -> Result<&'static dyn SharedEngine, String> {
    #[cfg(feature = "c-oracle")]
    if env::var(ENGINE_ENV).as_deref() == Ok("c") {
        return Ok(Box::leak(Box::new(crate::COracleShared::new())));
    }
    let dir = env::var(DIR_ENV).expect("set by the test");
    let tables: Result<Vec<_>, _> =
        tables(before).map(Table::schema).collect();
    match InnodbShared::open(Path::new(&dir), &tables?) {
        Ok(engine) => Ok(Box::leak(Box::new(engine))),
        Err(e) => Err(e.name().into()),
    }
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
            Ok(line) if line.starts_with(CRASHED) => {
                let next = line[CRASHED.len()..].parse().expect("a number");
                return End::CrashBefore(next);
            }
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
