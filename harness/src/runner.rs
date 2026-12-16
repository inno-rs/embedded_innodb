//! Applies one [`Case`] to two engines in lock step, compares every result
//! (rows and error codes), and renders a readable report on divergence.
//!
//! Transaction bookkeeping is the runner's, so both engines see exactly the
//! same calls: a row operation outside a transaction is preceded by an
//! implicit `begin(REPEATABLE READ)`; `commit`, `rollback` and savepoint
//! operations outside a transaction are skipped. After the last operation
//! the runner commits and compares a full scan of every index.

use std::fmt::{self, Write as _};

use crate::{
    engine::{Engine, OpResult, Row, ScanSpec, TrxLevel},
    opgen::{Case, Op, TABLE},
};

/// The outcome of one step on one engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The operation returned no data.
    Done,
    /// The operation returned rows.
    Rows(Vec<Row>),
}

/// One step as run on both engines.
#[derive(Clone, Debug)]
pub struct Step {
    /// What was run.
    pub what: String,
    /// Result on engine A.
    pub a: OpResult<Outcome>,
    /// Result on engine B.
    pub b: OpResult<Outcome>,
}

/// A failed differential run.
#[derive(Clone, Debug)]
pub struct Divergence {
    /// Engine names (A, B).
    pub engines: (String, String),
    /// The case that was run.
    pub case: Case,
    /// Every step up to and including the failing one.
    pub steps: Vec<Step>,
    /// How many operations of `case.ops` ran, including the failing one
    /// (`case.ops.len()` if the run failed in the final comparison). Later
    /// operations are irrelevant to the failure.
    pub ops_run: usize,
    /// Why the run failed.
    pub reason: String,
}

fn show(r: &OpResult<Outcome>) -> String {
    match r {
        Ok(Outcome::Done) => "ok".into(),
        Ok(Outcome::Rows(rows)) => format!("{} row(s) {rows:?}", rows.len()),
        Err(e) => e.name().into(),
    }
}

impl fmt::Display for Divergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (a, b) = &self.engines;
        writeln!(
            f,
            "differential divergence between A={a} and B={b}: {}",
            self.reason
        )?;
        writeln!(f, "schema: {:?}", self.case.schema)?;
        writeln!(
            f,
            "steps (operations 0..{} of {} ran; implicit steps are the runner's):",
            self.ops_run,
            self.case.ops.len()
        )?;
        let last = self.steps.len().saturating_sub(1);
        for (i, s) in self.steps.iter().enumerate() {
            let mark = if i == last { ">>" } else { "  " };
            if s.a == s.b {
                writeln!(
                    f,
                    "{mark} {i:>3}. {:<50} => {}",
                    s.what,
                    show(&s.a)
                )?;
            } else {
                writeln!(f, "{mark} {i:>3}. {}", s.what)?;
                writeln!(f, "            A: {}", show(&s.a))?;
                writeln!(f, "            B: {}", show(&s.b))?;
            }
        }
        Ok(())
    }
}

struct Run<'a> {
    a: &'a mut dyn Engine,
    b: &'a mut dyn Engine,
    case: &'a Case,
    steps: Vec<Step>,
    ops_run: usize,
}

impl Run<'_> {
    fn fail(&self, reason: String) -> Box<Divergence> {
        Box::new(Divergence {
            engines: (self.a.name(), self.b.name()),
            case: self.case.clone(),
            steps: self.steps.clone(),
            ops_run: self.ops_run,
            reason,
        })
    }

    fn step(
        &mut self,
        what: String,
        f: &mut dyn FnMut(&mut dyn Engine) -> OpResult<Outcome>,
    ) -> Result<OpResult<Outcome>, Box<Divergence>> {
        let a = f(self.a);
        let b = f(self.b);
        let same = a == b;
        self.steps.push(Step { what, a: a.clone(), b });
        if !same {
            return Err(self.fail("results differ".into()));
        }
        for e in [&*self.a, &*self.b] {
            if let Err(msg) = e.check_invariants() {
                return Err(self
                    .fail(format!("{} invariant violated: {msg}", e.name())));
            }
        }
        Ok(a)
    }
}

impl Run<'_> {
    /// [`Run::step`] when the result itself is not needed.
    fn go(
        &mut self,
        what: String,
        f: &mut dyn FnMut(&mut dyn Engine) -> OpResult<Outcome>,
    ) -> Result<(), Box<Divergence>> {
        self.step(what, f).map(drop)
    }
}

fn done(r: OpResult<()>) -> OpResult<Outcome> {
    r.map(|()| Outcome::Done)
}

fn rows(r: OpResult<Vec<Row>>) -> OpResult<Outcome> {
    r.map(Outcome::Rows)
}

/// Runs `case` on `a` and `b` (both fresh) and compares them step by step.
pub fn run_case(
    case: &Case,
    a: &mut dyn Engine,
    b: &mut dyn Engine,
) -> Result<(), Box<Divergence>> {
    let mut run = Run { a, b, case, steps: Vec::new(), ops_run: 0 };
    let schema = &case.schema.schema;
    let created = run
        .step(format!("create table {}", schema.name()), &mut |e| {
            done(e.create_table(schema))
        })?;
    if created.is_err() {
        // Both engines refused the table the same way: nothing to compare.
        return Ok(());
    }
    let mut in_trx = false;
    for op in &case.ops {
        run.ops_run += 1;
        let needs_trx = !matches!(
            op,
            Op::Commit
                | Op::Rollback
                | Op::Savepoint(_)
                | Op::RollbackToSavepoint(_)
        );
        if needs_trx && !in_trx {
            run.go("begin (implicit)".into(), &mut |e| {
                done(e.begin(TrxLevel::RepeatableRead))
            })?;
            in_trx = true;
        }
        if !needs_trx && !in_trx {
            continue;
        }
        let what = format!("{op:?}");
        match op {
            Op::Insert(r) => {
                run.go(what, &mut |e| done(e.insert(TABLE, r)))?
            }
            Op::Update(k, r) => {
                run.go(what, &mut |e| done(e.update(TABLE, k, r)))?
            }
            Op::Delete(k) => {
                run.go(what, &mut |e| done(e.delete(TABLE, k)))?
            }
            Op::Get(i, k) => {
                run.go(what, &mut |e| rows(e.get(TABLE, i.as_deref(), k)))?
            }
            Op::Scan(s) => run.go(what, &mut |e| rows(e.scan(TABLE, s)))?,
            Op::Commit => {
                in_trx = false;
                run.go(what, &mut |e| done(e.commit()))?
            }
            Op::Rollback => {
                in_trx = false;
                run.go(what, &mut |e| done(e.rollback()))?
            }
            Op::Savepoint(n) => {
                run.go(what, &mut |e| done(e.savepoint(&[b's', *n])))?
            }
            Op::RollbackToSavepoint(n) => run.go(what, &mut |e| {
                done(e.rollback_to_savepoint(&[b's', *n]))
            })?,
        }
    }
    // Final state: commit and compare every index in full.
    if in_trx {
        run.go("commit (final)".into(), &mut |e| done(e.commit()))?;
    }
    run.go("begin (final check)".into(), &mut |e| {
        done(e.begin(TrxLevel::RepeatableRead))
    })?;
    let mut indexes = vec![None];
    indexes.extend(case.schema.secondary.iter().map(|(n, _)| Some(n.clone())));
    for index in indexes {
        let spec = ScanSpec::full(index.as_deref());
        let name = index.unwrap_or_else(|| "PRIMARY".into());
        run.go(format!("final full scan of {name}"), &mut |e| {
            rows(e.scan(TABLE, &spec))
        })?;
    }
    run.go("commit (final check)".into(), &mut |e| done(e.commit()))?;
    Ok(())
}

/// Renders a divergence for a proptest failure message.
pub fn report(d: &Divergence) -> String {
    let mut s = String::new();
    let _ = write!(s, "{d}");
    s
}
