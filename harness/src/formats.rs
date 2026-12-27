//! The key and page formats the tests run with.
//!
//! The format of new indexes is an engine-wide default taken from the
//! environment, so a test gets another format by running again in a child
//! process ([`rerun_in`]). A test is of one of three kinds:
//!
//! * it is about the 1.0.6 bytes (the C engine opens files we wrote, or
//!   pages or tree shapes are compared): `rerun_in(&[TYPED], name)`;
//! * it is about behaviour, or our engine opens files the C engine wrote:
//!   `rerun_in(FORMATS, name)`;
//! * it does not start our engine: nothing.
//!
//! With the environment already set to one of the wanted formats, such as
//! `INNODB_KEY_FORMAT=normalized`, a test runs in that format only.

use std::process::Command;

/// Environment variables that select a format, and a name for reports.
#[derive(Debug, PartialEq, Eq)]
pub struct Format {
    pub name: &'static str,
    env: &'static [(&'static str, &'static str)],
}

/// The format of Embedded InnoDB 1.0.6, the only one the C engine reads.
pub const TYPED: Format =
    Format { name: "typed", env: &[("INNODB_KEY_FORMAT", "typed")] };

/// Normalised keys on pages in the prefix format. The C engine doesn't start
/// with a database that has such an index.
pub const PREFIX: Format = Format {
    name: "prefix",
    env: &[
        ("INNODB_KEY_FORMAT", "normalized"),
        ("INNODB_PAGE_FORMAT", "prefix"),
    ],
};

/// The same with pages in the truncated format, which leave out what all their
/// keys begin with.
pub const TRUNCATED: Format = Format {
    name: "truncated",
    env: &[
        ("INNODB_KEY_FORMAT", "normalized"),
        ("INNODB_PAGE_FORMAT", "truncated"),
    ],
};

/// Every format. A new page version is one more line here.
pub const FORMATS: &[Format] = &[
    TYPED,
    Format { name: "normalized", env: &[("INNODB_KEY_FORMAT", "normalized")] },
    PREFIX,
    TRUNCATED,
];

impl Format {
    /// Whether the environment selects this format.
    pub fn is_current(&self) -> bool {
        self.env.iter().all(|(k, v)| std::env::var(k).as_deref() == Ok(v))
    }

    /// The command that runs the test function `test` of this test binary
    /// with this format.
    pub fn command(&self, test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([test, "--exact", "--nocapture", "--include-ignored"])
            .envs(self.env.iter().copied());
        command
    }

    /// Runs the test function `test` of this test binary in a child
    /// process with this format and the variables `env`. Panics with its
    /// output if it fails.
    pub fn run_test(&self, test: &str, env: &[(&str, &str)]) {
        let out =
            self.command(test).envs(env.iter().copied()).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // A name that matches no test succeeds, too.
        assert!(
            out.status.success() && text.contains("test result: ok. 1 passed"),
            "{test} failed with the {} format:\n{text}",
            self.name
        );
        println!("{} format:\n{text}", self.name);
    }
}

/// Runs the calling test, whose name is `test`, once per format in child
/// processes and returns true; the caller then returns. Returns false in
/// such a child: the test goes on.
#[must_use]
pub fn rerun_in(formats: &[Format], test: &str) -> bool {
    if formats.iter().any(Format::is_current) {
        return false;
    }
    for f in formats {
        f.run_test(test, &[]);
    }
    true
}
