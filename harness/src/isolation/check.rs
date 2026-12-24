//! Judges a [`History`]. It works in four steps:
//!
//! 1. Replay each transaction alone: what it has written when, what a
//!    savepoint took back, and for how long it held the lock of each row.
//! 2. Put the changes of each row in order. A row that is written stays
//!    locked until the transaction ends, so the times of two transactions
//!    don't overlap, and the clock alone gives the order.
//! 3. Compare each read with these changes, and each write with the row it
//!    found.
//! 4. Look for one moment for each commit and each snapshot, so that every
//!    snapshot sees exactly what was committed before it
//!    ([`Moments::solve`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
};

use super::{
    History, State, What, ends_trx,
    order::{Moments, Step},
    show,
};
use crate::engine::{DbErr, TrxLevel};

/// What is wrong with a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anomaly {
    /// A statement failed with an error that it must not have.
    WrongError,
    /// G0: a row was written while another transaction had it locked.
    DirtyWrite,
    /// Somebody wrote a row whose presence or absence was locked by a
    /// failed insert, update or delete.
    LockIgnored,
    /// A write did not work on the newest row: it inserted one that was
    /// there, changed one that was not, or failed without a reason.
    StaleWrite,
    /// A read gave a value that nobody wrote, or a row twice.
    InventedRead,
    /// G1a: a read saw a change that was rolled back later.
    AbortedRead,
    /// G1b: a read saw a value that its writer replaced before the commit.
    IntermediateRead,
    /// A transaction did not see its own change.
    OwnWriteMissed,
    /// Two reads of a row in one transaction gave different values.
    NonRepeatableRead,
    /// A row was there for one read of a transaction, but not for another.
    Phantom,
    /// No order of commits and snapshots explains the reads: G1c, read
    /// skew, and snapshots that are too old or too new.
    NoSnapshot,
    /// READ UNCOMMITTED: the row did not look like that during the read.
    StaleRead,
}

/// An anomaly, and the transactions that show it.
#[derive(Clone, Debug)]
pub struct Violation {
    pub anomaly: Anomaly,
    /// Numbers of the transactions in the history.
    pub trxs: BTreeSet<usize>,
    why: Vec<String>,
    log: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:?}", self.anomaly)?;
        for line in &self.why {
            writeln!(f, "  {line}")?;
        }
        write!(
            f,
            "\nThe transactions, with start and end of each statement:"
        )?;
        write!(f, "\n{}", self.log)
    }
}

/// What a history without mistakes contains.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub committed: usize,
    pub rolled_back: usize,
    pub deadlocks: usize,
    pub timeouts: usize,
    /// Rows that were read, or found missing.
    pub reads: usize,
    /// Missing rows for which it stays open which of several states, all
    /// without the row, was seen.
    pub open: usize,
    /// The engine allows these two at every level.
    pub lost_updates: usize,
    pub write_skews: usize,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, other: Stats) {
        self.committed += other.committed;
        self.rolled_back += other.rolled_back;
        self.deadlocks += other.deadlocks;
        self.timeouts += other.timeouts;
        self.reads += other.reads;
        self.open += other.open;
        self.lost_updates += other.lost_updates;
        self.write_skews += other.write_skews;
    }
}

/// A row changed at some time between `start` and `end`.
#[derive(Clone, Copy)]
struct Change {
    start: u64,
    end: u64,
    /// For a write: whether it needs the row to be there.
    needs: Option<bool>,
    /// `None` if the row is again as it was before the transaction.
    to: Option<State>,
}

/// The time in which a transaction had a row locked for its writes.
struct Hold {
    trx: usize,
    changes: Vec<Change>,
    /// The lock was held at least until here.
    until: u64,
    /// What the transaction has committed.
    committed: Option<State>,
}

/// Takes writes back, the last one first. A dirty read can see each step.
fn take_back(
    undo: Vec<(i64, Option<State>)>,
    (start, end): (u64, u64),
    own: &mut BTreeMap<i64, State>,
    holds: &mut BTreeMap<i64, Hold>,
) {
    for (key, to) in undo.into_iter().rev() {
        match to {
            Some(state) => own.insert(key, state),
            None => own.remove(&key),
        };
        let hold = holds.get_mut(&key).expect("a write");
        hold.changes.push(Change { start, end, needs: None, to });
    }
}

/// A read of one row.
struct Seen {
    trx: usize,
    time: (u64, u64),
    key: i64,
    state: State,
    /// The change of the transaction itself, if it had made one.
    own: Option<State>,
}

/// An insert, update or delete that failed because of the row it found.
struct Refused {
    trx: usize,
    time: (u64, u64),
    key: i64,
    /// Whether the row was there.
    present: bool,
    own: Option<State>,
}

/// A committed state of a row.
#[derive(Clone, Copy)]
struct Version {
    /// `None` for the initial state.
    trx: Option<usize>,
    state: State,
}

/// The states of one row, in order.
#[derive(Default)]
struct Row {
    /// What the page contained: start and end of the change, who made it,
    /// and the state after it.
    page: Vec<(u64, u64, Option<usize>, State)>,
    versions: Vec<Version>,
    /// Where a state is in `page` and in `versions`.
    in_page: HashMap<State, Vec<usize>>,
    in_versions: HashMap<State, Vec<usize>>,
}

struct Checker<'a> {
    history: &'a History,
    keys: BTreeSet<i64>,
    holds: BTreeMap<i64, Vec<Hold>>,
    seen: Vec<Seen>,
    refused: Vec<Refused>,
    /// When each transaction took its snapshot, and when it committed.
    snapshot: Vec<Option<(u64, u64)>>,
    commit: Vec<Option<(u64, u64)>>,
    /// When each transaction began to end.
    ending: Vec<u64>,
    /// Who wrote a value.
    writer: HashMap<u64, usize>,
    rows: BTreeMap<i64, Row>,
    stats: Stats,
}

type Checked<T = ()> = Result<T, Violation>;

/// Checks a history. The error is the first anomaly that was found.
pub fn check(history: &History) -> Checked<Stats> {
    let mut c = Checker {
        history,
        keys: history.initial.keys().copied().collect(),
        holds: BTreeMap::new(),
        seen: Vec::new(),
        refused: Vec::new(),
        snapshot: vec![None; history.trxs.len()],
        commit: vec![None; history.trxs.len()],
        ending: vec![0; history.trxs.len()],
        writer: HashMap::new(),
        rows: BTreeMap::new(),
        stats: Stats::default(),
    };
    for op in history.trxs.iter().flat_map(|t| &t.ops) {
        if let What::Write { key, .. } = op.what {
            c.keys.insert(key);
        }
    }
    for trx in 0..history.trxs.len() {
        c.replay(trx)?;
    }
    c.order_changes()?;
    c.check_refused()?;
    let snapshots = c.check_reads()?;
    let open = c.check_snapshots(&snapshots)?;
    let (lost_updates, write_skews) = c.count_allowed(&snapshots);
    Ok(Stats { open, lost_updates, write_skews, ..c.stats })
}

impl Checker<'_> {
    fn level(&self, trx: usize) -> TrxLevel {
        self.history.trxs[trx].level
    }

    fn violation(
        &self,
        anomaly: Anomaly,
        trxs: impl IntoIterator<Item = usize>,
        why: Vec<String>,
    ) -> Violation {
        let trxs: BTreeSet<usize> = trxs.into_iter().collect();
        let mut ops: Vec<_> = trxs
            .iter()
            .flat_map(|t| self.history.trxs[*t].ops.iter().map(|o| (*t, o)))
            .collect();
        ops.sort_by_key(|(_, op)| op.start);
        let log = ops
            .iter()
            .map(|(t, op)| {
                let level = format!("{:?}", self.level(*t));
                let time = format!("{}-{}", op.start, op.end);
                format!("  {time:>13}  T{t:<5} {level:<16} {}\n", op.what)
            })
            .collect();
        Violation { anomaly, trxs, why, log }
    }

    /// Step 1.
    fn replay(&mut self, trx: usize) -> Checked {
        let ops = &self.history.trxs[trx].ops;
        let last = ops.last().expect("an operation");
        assert!(
            matches!(last.what, What::Commit | What::Rollback),
            "T{trx} has no end"
        );
        // The changes that are not taken back, and the rows in the hands of
        // this transaction.
        let mut own: BTreeMap<i64, State> = BTreeMap::new();
        let mut holds: BTreeMap<i64, Hold> = BTreeMap::new();
        // For each write the key and what `own` had before. A savepoint is
        // a position in this list.
        let mut undo: Vec<(i64, Option<State>)> = Vec::new();
        let mut savepoints: Vec<(u8, usize)> = Vec::new();
        for op in ops {
            let time = (op.start, op.end);
            self.ending[trx] = op.start;
            if matches!(op.what, What::Read { .. } | What::Write { .. }) {
                self.snapshot[trx].get_or_insert(time);
            }
            match &op.what {
                What::Read { rows: Err(e), .. } => {
                    let why = format!("a read of T{trx} failed: {}", e.name());
                    return Err(self.violation(
                        Anomaly::WrongError,
                        [trx],
                        vec![why],
                    ));
                }
                What::Read { by_index, keys, rows: Ok(rows) } => {
                    self.replay_read(trx, time, *by_index, *keys, rows, &own)?
                }
                What::Write { insert, key, new, result } => {
                    if let Some(value) = new {
                        self.writer.insert(*value, trx);
                    }
                    match result {
                        Ok(()) => {
                            let hold =
                                holds.entry(*key).or_insert_with(|| Hold {
                                    trx,
                                    changes: Vec::new(),
                                    until: 0,
                                    committed: None,
                                });
                            hold.changes.push(Change {
                                start: op.start,
                                end: op.end,
                                needs: Some(!insert),
                                to: Some(*new),
                            });
                            undo.push((*key, own.insert(*key, *new)));
                        }
                        Err(e) if ends_trx(*e) => {
                            match e {
                                DbErr::Deadlock => self.stats.deadlocks += 1,
                                _ => self.stats.timeouts += 1,
                            }
                            break;
                        }
                        Err(DbErr::DuplicateKey) if *insert => {}
                        Err(DbErr::RecordNotFound) if !insert => {}
                        Err(e) => {
                            let why = format!(
                                "a write of T{trx} failed: {}",
                                e.name()
                            );
                            return Err(self.violation(
                                Anomaly::WrongError,
                                [trx],
                                vec![why],
                            ));
                        }
                    }
                    if result.is_err() {
                        self.refused.push(Refused {
                            trx,
                            time,
                            key: *key,
                            present: *insert,
                            own: own.get(key).copied(),
                        });
                    }
                }
                What::Savepoint(name) => {
                    savepoints.retain(|(n, _)| n != name);
                    savepoints.push((*name, undo.len()));
                }
                What::RollbackTo(name) => {
                    let at = savepoints
                        .iter()
                        .position(|(n, _)| n == name)
                        .expect("a savepoint");
                    savepoints.truncate(at + 1);
                    let from = savepoints[at].1;
                    let undone = undo.split_off(from);
                    take_back(undone, time, &mut own, &mut holds);
                    // The lock of an insert goes with its record.
                    let (kept, gone): (BTreeMap<_, _>, BTreeMap<_, _>) =
                        holds.into_iter().partition(|(key, hold)| {
                            own.contains_key(key)
                                || hold.changes[0].needs == Some(true)
                        });
                    holds = kept;
                    for (key, mut hold) in gone {
                        hold.until = op.start;
                        self.holds.entry(key).or_default().push(hold);
                    }
                }
                What::Commit | What::Rollback => {}
            }
        }
        let committed = matches!(last.what, What::Commit);
        if committed {
            self.stats.committed += 1;
            self.commit[trx] = Some((last.start, last.end));
        } else {
            self.stats.rolled_back += 1;
        }
        // After a deadlock this is the start of the statement that failed.
        let until = self.ending[trx];
        if !committed {
            take_back(undo, (until, last.end), &mut own, &mut holds);
        }
        for (key, mut hold) in holds {
            hold.until = until;
            hold.committed = own.get(&key).copied();
            self.holds.entry(key).or_default().push(hold);
        }
        Ok(())
    }

    fn replay_read(
        &mut self,
        trx: usize,
        time: (u64, u64),
        by_index: bool,
        (from, to): (i64, i64),
        rows: &[(i64, u64)],
        own: &BTreeMap<i64, State>,
    ) -> Checked {
        let dirty = self.level(trx) == TrxLevel::ReadUncommitted;
        let mut found: BTreeMap<i64, u64> = BTreeMap::new();
        for (key, value) in rows {
            let known = (from..=to).contains(key) && self.keys.contains(key);
            let twice = found.insert(*key, *value).is_some();
            // A dirty scan can meet a row again that moved in the index.
            if !known || twice && !(by_index && dirty) {
                let why = format!(
                    "T{trx} read key {key}, which {}",
                    if twice { "it had read before" } else { "is wrong" }
                );
                let anomaly = Anomaly::InventedRead;
                return Err(self.violation(anomaly, [trx], vec![why]));
            }
        }
        for key in self.keys.range(from..=to) {
            let state = found.get(key).copied();
            // For the same reason, a dirty scan can miss a row.
            if state.is_none() && by_index && dirty {
                continue;
            }
            self.stats.reads += 1;
            self.seen.push(Seen {
                trx,
                time,
                key: *key,
                state,
                own: own.get(key).copied(),
            });
        }
        Ok(())
    }

    /// Step 2, and the writes of step 3.
    fn order_changes(&mut self) -> Checked {
        for key in &self.keys {
            let mut holds = self.holds.remove(key).unwrap_or_default();
            holds.sort_by_key(|h| h.changes[0].end);
            for two in holds.windows(2) {
                let (a, b) = (&two[0], &two[1]);
                if a.trx != b.trx && b.changes[0].end < a.until {
                    let why = format!(
                        "T{} wrote key {key} before T{} ended, which had \
                         written it",
                        b.trx, a.trx
                    );
                    return Err(self.violation(
                        Anomaly::DirtyWrite,
                        [a.trx, b.trx],
                        vec![why],
                    ));
                }
            }
            let state = self.history.initial.get(key).copied();
            let mut row = Row {
                page: vec![(0, 0, None, state)],
                versions: vec![Version { trx: None, state }],
                ..Row::default()
            };
            for hold in &holds {
                let before = *row.versions.last().expect("the first");
                let mut now = before.state;
                for c in &hold.changes {
                    if c.needs.is_some_and(|needs| needs != now.is_some()) {
                        let why = format!(
                            "T{} wrote key {key}, but it found {}",
                            hold.trx,
                            show(now)
                        );
                        return Err(self.violation(
                            Anomaly::StaleWrite,
                            before.trx.into_iter().chain([hold.trx]),
                            vec![why],
                        ));
                    }
                    now = c.to.unwrap_or(before.state);
                    row.page.push((c.start, c.end, Some(hold.trx), now));
                }
                if let Some(state) = hold.committed {
                    row.versions.push(Version { trx: Some(hold.trx), state });
                }
            }
            for (i, (.., state)) in row.page.iter().enumerate() {
                row.in_page.entry(*state).or_default().push(i);
            }
            for (i, v) in row.versions.iter().enumerate() {
                row.in_versions.entry(v.state).or_default().push(i);
            }
            self.rows.insert(*key, row);
        }
        Ok(())
    }

    /// Step 3 for the writes that failed.
    fn check_refused(&self) -> Checked {
        let commit = |v: &Version| match v.trx {
            None => (0, 0),
            Some(t) => self.commit[t].expect("a committed version"),
        };
        for r in &self.refused {
            let Refused { trx, time, key, present, own } = r;
            let row = &self.rows[key];
            let explained = match own {
                Some(state) => state.is_some() == *present,
                None => row.versions.iter().enumerate().any(|(i, v)| {
                    let next = row.versions.get(i + 1);
                    v.state.is_some() == *present
                        && commit(v).0 < time.1
                        && next.is_none_or(|n| time.0 < commit(n).1)
                }),
            };
            if !explained {
                let why = format!(
                    "a write of T{trx} failed because key {key} was {}, but \
                     it wasn't",
                    if *present { "there" } else { "missing" }
                );
                let near = row.versions.iter().rfind(|v| commit(v).0 < time.1);
                let near = near.and_then(|v| v.trx);
                return Err(self.violation(
                    Anomaly::StaleWrite,
                    near.into_iter().chain([*trx]),
                    vec![why],
                ));
            }
            // The failed statement has locked the row, or the gap where it
            // would be. READ COMMITTED locks no gaps.
            if own.is_some()
                || !present && self.level(*trx) == TrxLevel::ReadCommitted
            {
                continue;
            }
            let ignored = row.page.iter().find(|(start, end, other, _)| {
                *other != Some(*trx)
                    && *start > time.1
                    && *end < self.ending[*trx]
            });
            if let Some((_, _, Some(other), _)) = ignored {
                let why = format!(
                    "T{other} wrote key {key}, although a failed write of \
                     T{trx} had locked it"
                );
                return Err(self.violation(
                    Anomaly::LockIgnored,
                    [*trx, *other],
                    vec![why],
                ));
            }
        }
        Ok(())
    }

    /// Step 3 for the reads. Returns those that need a snapshot, one for
    /// each transaction and row.
    fn check_reads(&self) -> Checked<Vec<&Seen>> {
        let mut first: HashMap<(usize, i64), State> = HashMap::new();
        let mut snapshots = Vec::new();
        for s in &self.seen {
            let Seen { trx, time, key, state, own } = s;
            let row = &self.rows[key];
            let writer = state.and_then(|v| self.writer.get(&v).copied());
            let fail = |anomaly, other: Option<usize>, text: String| {
                let trxs = other.into_iter().chain([*trx]);
                let why = format!(
                    "T{trx} read key {key} and saw {}, {text}",
                    show(*state)
                );
                Err(self.violation(anomaly, trxs, vec![why]))
            };
            let places = row.in_page.get(state);
            if state.is_some() && places.is_none() {
                let text = "which nobody wrote there".into();
                return fail(Anomaly::InventedRead, writer, text);
            }
            if self.level(*trx) == TrxLevel::ReadUncommitted {
                let was_there = places.into_iter().flatten().any(|i| {
                    row.page[*i].0 < time.1
                        && row.page.get(i + 1).is_none_or(|n| time.0 < n.1)
                });
                if !was_there {
                    // Who made the last change before the read.
                    let last = row.page.iter().rfind(|c| c.1 < time.0);
                    let last = last.and_then(|c| c.2);
                    let trxs = writer.into_iter().chain(last).chain([*trx]);
                    let why = format!(
                        "T{trx} read key {key} and saw {}, which was not \
                         the newest state at that time",
                        show(*state)
                    );
                    return Err(self.violation(
                        Anomaly::StaleRead,
                        trxs,
                        vec![why],
                    ));
                }
                continue;
            }
            if let Some(own) = own {
                if own != state {
                    let text = format!("but it had left {}", show(*own));
                    return fail(Anomaly::OwnWriteMissed, writer, text);
                }
                continue;
            }
            if state.is_some() && !row.in_versions.contains_key(state) {
                let by = writer.expect("written by somebody");
                return if self.commit[by].is_some() {
                    let text = format!("but T{by} did not commit this value");
                    fail(Anomaly::IntermediateRead, writer, text)
                } else {
                    let text = format!("but T{by} was rolled back");
                    fail(Anomaly::AbortedRead, writer, text)
                };
            }
            if !row.in_versions.contains_key(state) {
                let text = "but nobody committed that".into();
                let last = row.page.iter().rfind(|c| c.0 < time.1);
                return fail(
                    Anomaly::NoSnapshot,
                    last.and_then(|c| c.2),
                    text,
                );
            }
            match first.insert((*trx, *key), *state) {
                None => snapshots.push(s),
                Some(before) if before != *state => {
                    let anomaly = if before.is_some() && state.is_some() {
                        Anomaly::NonRepeatableRead
                    } else {
                        Anomaly::Phantom
                    };
                    let text = format!("but before it saw {}", show(before));
                    let other = before.and_then(|v| self.writer.get(&v));
                    return fail(anomaly, writer.or(other.copied()), text);
                }
                Some(_) => {}
            }
        }
        Ok(snapshots)
    }

    /// Step 4. The moments are the snapshot (`2 * trx`) and the commit
    /// (`2 * trx + 1`) of each transaction. Returns how many reads stay
    /// open.
    fn check_snapshots(&self, snapshots: &[&Seen]) -> Checked<usize> {
        let any = (0, u64::MAX);
        let time = self.snapshot.iter().zip(&self.commit);
        let mut commits = Moments::new(
            time.flat_map(|(s, c)| [s.unwrap_or(any), c.unwrap_or(any)])
                .collect(),
        );
        for (key, row) in &self.rows {
            for two in row.versions.windows(2) {
                if let (Some(a), Some(b)) = (two[0].trx, two[1].trx) {
                    commits.add(2 * a + 1, 2 * b + 1, *key);
                }
            }
        }
        // The versions each read may have seen. There can be several only
        // if the row was missing.
        let mut options: Vec<Vec<usize>> = snapshots
            .iter()
            .map(|s| self.rows[&s.key].in_versions[&s.state].clone())
            .collect();
        loop {
            let mut moments = commits.clone();
            for (s, options) in snapshots.iter().zip(&options) {
                let versions = &self.rows[&s.key].versions;
                // This is true whichever of the versions it was.
                let last = options.last().expect("an option");
                if let Some(t) = versions[options[0]].trx {
                    moments.add(2 * t + 1, 2 * s.trx, s.key);
                }
                if let Some(t) = versions.get(last + 1).and_then(|v| v.trx) {
                    moments.add(2 * s.trx, 2 * t + 1, s.key);
                }
            }
            let left = moments.solve().map_err(|c| self.explain(&c))?;
            let mut changed = false;
            for (s, options) in snapshots.iter().zip(&mut options) {
                if options.len() == 1 {
                    continue;
                }
                let versions = &self.rows[&s.key].versions;
                let snapshot = left[2 * s.trx];
                let not_too_new = |i: usize| {
                    versions[i]
                        .trx
                        .is_none_or(|t| left[2 * t + 1].0 < snapshot.1)
                };
                let not_too_old = |i: usize| {
                    versions
                        .get(i + 1)
                        .and_then(|v| v.trx)
                        .is_none_or(|t| snapshot.0 < left[2 * t + 1].1)
                };
                let before = options.len();
                let nearest = options.iter().rfind(|i| not_too_new(**i));
                let nearest = *nearest.unwrap_or(&options[0]);
                options.retain(|i| not_too_new(*i) && not_too_old(*i));
                if options.is_empty() {
                    // The next round explains why it can't be this one.
                    options.push(nearest);
                }
                changed |= options.len() < before;
            }
            if !changed {
                return Ok(options.iter().filter(|o| o.len() > 1).count());
            }
        }
    }

    fn explain(&self, circle: &[Step]) -> Violation {
        let name = |m: usize| {
            let what = if m % 2 == 0 { "snapshot" } else { "commit" };
            format!("the {what} of T{}", m / 2)
        };
        let why = circle.iter().map(|Step { from, to, key }| {
            let (a, b) = (from / 2, to / 2);
            let fact = match (key, from % 2, to % 2) {
                (None, ..) => "the clock says so".into(),
                (Some(key), 1, 1) => {
                    format!("T{a} wrote key {key} before T{b}")
                }
                (Some(key), 1, _) => {
                    format!("T{b} saw what T{a} did to key {key}, or later")
                }
                (Some(key), ..) => {
                    format!("T{a} did not see what T{b} did to key {key}")
                }
            };
            format!("{} was before {}: {fact}", name(*from), name(*to))
        });
        self.violation(
            Anomaly::NoSnapshot,
            circle.iter().map(|s| s.from / 2),
            ["these can't all be true:".into()]
                .into_iter()
                .chain(why)
                .collect(),
        )
    }

    /// Counts what the engine allows: a transaction replaced a version it
    /// had not seen, or two transactions each missed a write of the other.
    fn count_allowed(&self, snapshots: &[&Seen]) -> (usize, usize) {
        let mut lost_updates = 0;
        let mut missed: HashMap<(usize, usize), i64> = HashMap::new();
        for s in snapshots {
            let row = &self.rows[&s.key];
            // Which missing row it was may be open.
            if s.state.is_none() || self.commit[s.trx].is_none() {
                continue;
            }
            let later = &row.versions[row.in_versions[&s.state][0] + 1..];
            if let Some(Version { trx: Some(next), .. }) = later.first()
                && *next != s.trx
            {
                missed.insert((s.trx, *next), s.key);
                if later.iter().any(|v| v.trx == Some(s.trx)) {
                    lost_updates += 1;
                }
            }
        }
        let skews = missed.iter().filter(|((a, b), key)| {
            a < b && missed.get(&(*b, *a)).is_some_and(|k| k != *key)
        });
        (lost_updates, skews.count())
    }
}
