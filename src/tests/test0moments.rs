//! Moments for a power failure: between two steps of the engine where a
//! crash is dangerous, but which a random one seldom hits.
//!
//! A moment is a sequence of events ([`Moment::comes`]). Those of the disk
//! mean the time just after the operation began (a write) or ended (an
//! fsync). A write that has begun can survive whole, in part or not at all.
//!
//! A change in memory is lost anyway, together with its log. So where a
//! moment is about the middle of some changes, the engine is held there until
//! the log is synced: then the first changes are durable, and the others are
//! not.

use std::time::Duration;

use crate::{
    innodb::innodb0types::UNIV_PAGE_SIZE,
    log::log0types::LOG_FILE_HDR_SIZE,
    tests::{
        DBLWR_PAGES,
        test0event::{
            ChangeUndone, CheckpointDone, DiskWrite, EngineDied, Event,
            FileCreated, FileSynced, LogRecovered, LogSynced, PageWritten,
            PagesRecovered, Recorder, ShutdownStarted, Stopped,
            TornPageRestored, UndoLogFreed, UndoRecPurged,
        },
        test0sim::{Rng, name_is},
    },
};

/// See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moment {
    /// A write of the log goes on in the next file.
    LogGoesOnInNextFile,
    /// The checkpoint is being written to its block.
    CheckpointBlock,
    /// The copies of pages are being written to the doublewrite buffer.
    CopiesWritten,
    /// The copies are synced, and no page is written to its own place yet.
    CopiesSynced,
    /// Pages are being written to their own places.
    PagesWritten,
    /// Some of the files with these pages are synced.
    PagesSynced,
    /// Recovery restores torn pages.
    TornPages,
    /// Recovery has read the log.
    LogRead,
    /// Recovery writes the pages that it has repaired.
    RecoveredPages,
    /// Recovery has repaired all pages, and nothing is undone yet.
    PagesRecovered,
    /// The transactions that recovery found open are being rolled back.
    RecoveredRollback,
    /// A client rolls back.
    Rollback,
    /// Purge has removed rows whose undo logs are still there.
    Purge,
    /// Purge has removed undo logs.
    UndoLogsFreed,
    /// The file of a new table is being filled.
    NewFile,
    /// The engine writes its pages at the shutdown.
    Shutdown,
    /// The last checkpoint of the shutdown is done, and the data files are
    /// being marked as closed.
    FilesClosed,
    /// Recovery writes pages with changes from log that a killed process had
    /// not synced.
    LogOfKilledProcess,
    /// The first checkpoint is done after a start that has found pages which
    /// a killed process had not synced.
    PagesOfKilledProcess,
}

/// All moments.
pub(crate) const MOMENTS: [Moment; 19] = [
    Moment::LogGoesOnInNextFile,
    Moment::CheckpointBlock,
    Moment::CopiesWritten,
    Moment::CopiesSynced,
    Moment::PagesWritten,
    Moment::PagesSynced,
    Moment::TornPages,
    Moment::LogRead,
    Moment::RecoveredPages,
    Moment::PagesRecovered,
    Moment::RecoveredRollback,
    Moment::Rollback,
    Moment::Purge,
    Moment::UndoLogsFreed,
    Moment::NewFile,
    Moment::Shutdown,
    Moment::FilesClosed,
    Moment::LogOfKilledProcess,
    Moment::PagesOfKilledProcess,
];

fn to_log(w: &DiskWrite) -> bool {
    name_is(&w.file, "ib_logfile")
}

fn to_ibdata(w: &DiskWrite) -> bool {
    name_is(&w.file, "ibdata")
}

pub(crate) fn to_doublewrite_buffer(w: &DiskWrite) -> bool {
    to_ibdata(w)
        && !w.pages.is_empty()
        && DBLWR_PAGES.contains(&(w.offset / UNIV_PAGE_SIZE as u64))
}

/// Waits for events, one after the other.
struct Steps<'a> {
    events: &'a Recorder,
    /// Holds the engine at the last one until the next is waited for.
    at: Option<Box<dyn Send>>,
}

impl Steps<'_> {
    /// Waits for the `n`th event from here for which `is_it` holds.
    async fn nth<E: Event + Clone>(
        &mut self,
        n: u64,
        is_it: impl Fn(&E) -> bool + Send + 'static,
    ) {
        let mut left = n;
        let pause = self.events.pause_at(move |e: &E| {
            left -= u64::from(is_it(e));
            left == 0
        });
        self.at = None;
        let stopped: Stopped<E> = pause.reached().await;
        self.at = Some(Box::new(stopped));
    }

    /// Waits until the log is synced, while the engine still stops where it
    /// is: what it did before is in the log, and what comes next is not.
    async fn log_is_synced(&mut self) {
        let pause = self.events.pause_at(|_: &LogSynced| true);
        // If nobody writes, all of the log is synced already.
        let wait = Duration::from_secs(5);
        let stopped = tokio::time::timeout(wait, pause.reached()).await;
        self.at = Some(Box::new((self.at.take(), stopped)));
    }

    async fn next<E: Event + Clone>(
        &mut self,
        is_it: impl Fn(&E) -> bool + Send + 'static,
    ) {
        self.nth(1, is_it).await;
    }
}

impl Moment {
    /// The moment for every other power failure of the run, so that this one
    /// can come.
    pub(crate) fn prepared_by(self) -> Moment {
        match self {
            // Only a crash in a write tears pages.
            Moment::TornPages => Moment::PagesWritten,
            // It leaves an open transaction with changes in the log.
            Moment::RecoveredRollback => Moment::Rollback,
            Moment::LogOfKilledProcess => Moment::LogGoesOnInNextFile,
            Moment::PagesOfKilledProcess => Moment::PagesWritten,
            _ => self,
        }
    }

    /// Whether only the process is killed at [`Moment::prepared_by`], and the
    /// power stays on.
    pub(crate) fn is_after_kill(self) -> bool {
        matches!(
            self,
            Moment::LogOfKilledProcess | Moment::PagesOfKilledProcess
        )
    }

    /// Whether the engine must shut down before its work.
    pub(crate) fn is_in_shutdown(self) -> bool {
        matches!(self, Moment::Shutdown | Moment::FilesClosed)
    }

    /// Waits for the moment. The engine is stopped there until the result is
    /// dropped. `rng` chooses between similar ones. Call it before the engine
    /// starts. The moment may never come.
    pub(crate) async fn comes(
        self,
        events: Recorder,
        mut rng: Rng,
        log_file_size: u64,
    ) -> impl Sized {
        let mut s = Steps { events: &events, at: None };
        // Up to 2, 4, 8 or 16: the first ones are not always the best.
        let max = 2 << rng.below(4);
        let mut some = || 1 + rng.below(max);
        // What a killed process has left for this start.
        let left = events.trace();
        let left = left.iter().filter_map(|(_, e)| e.downcast_ref()).last();
        let left = |is_it: fn(&EngineDied) -> bool| left.is_some_and(is_it);
        let has_come = match self {
            Moment::LogOfKilledProcess => left(|d| d.unsynced_log),
            Moment::PagesOfKilledProcess => left(|d| d.unsynced_pages),
            _ => true,
        };
        if !has_come {
            std::future::pending::<()>().await;
        }
        match self {
            Moment::LogGoesOnInNextFile => {
                s.next(move |w: &DiskWrite| {
                    to_log(w) && w.offset + w.len as u64 == log_file_size
                })
                .await;
                // The header of the next file, or the log in it.
                s.nth(1 + some() % 2, to_log).await;
            }
            Moment::CheckpointBlock => {
                let header = 1..LOG_FILE_HDR_SIZE as u64;
                s.nth(some(), move |w: &DiskWrite| {
                    to_log(w) && header.contains(&w.offset)
                })
                .await;
            }
            Moment::CopiesWritten => {
                s.nth(some(), to_doublewrite_buffer).await;
            }
            Moment::CopiesSynced => {
                s.nth(some(), to_doublewrite_buffer).await;
                s.next(|f: &FileSynced| name_is(&f.file, "ibdata")).await;
            }
            Moment::PagesWritten => {
                // Many writes that are not synced yet.
                s.nth(4 * some(), |_: &PageWritten| true).await;
            }
            Moment::PagesSynced => {
                s.nth(some(), |f: &FileSynced| !f.pages.is_empty()).await;
            }
            Moment::TornPages => {
                s.nth(1 + some() % 4, |_: &TornPageRestored| true).await;
            }
            Moment::LogRead => {
                s.next(|r: &LogRecovered| r.up_to > r.checkpoint).await;
            }
            Moment::RecoveredPages | Moment::LogOfKilledProcess => {
                s.next(|r: &LogRecovered| r.up_to > r.checkpoint).await;
                s.nth(some(), |_: &DiskWrite| true).await;
            }
            Moment::PagesRecovered => {
                s.next(|r: &LogRecovered| r.up_to > r.checkpoint).await;
                s.next(|_: &PagesRecovered| true).await;
            }
            Moment::RecoveredRollback => {
                s.nth(1 + some() % 4, |c: &ChangeUndone| c.recovered).await;
                s.log_is_synced().await;
            }
            Moment::Rollback => {
                s.nth(some(), |c: &ChangeUndone| !c.recovered).await;
                s.log_is_synced().await;
            }
            Moment::Purge => {
                s.nth(some(), |_: &UndoRecPurged| true).await;
                s.log_is_synced().await;
            }
            Moment::UndoLogsFreed => {
                s.nth(some(), |_: &UndoLogFreed| true).await;
                s.log_is_synced().await;
            }
            Moment::NewFile => {
                let is_table = |p: &std::path::Path| {
                    p.extension().is_some_and(|e| e == "ibd")
                };
                s.nth(1 + some() % 3, move |c: &FileCreated| {
                    is_table(&c.file)
                })
                .await;
                let writes = some() % 4;
                if writes > 0 {
                    s.nth(writes, move |w: &DiskWrite| is_table(&w.file))
                        .await;
                }
            }
            Moment::Shutdown => {
                s.next(|_: &ShutdownStarted| true).await;
                s.nth(some(), |_: &DiskWrite| true).await;
            }
            Moment::FilesClosed => {
                s.next(|_: &ShutdownStarted| true).await;
                s.next(|_: &CheckpointDone| true).await;
                s.next(|w: &DiskWrite| to_ibdata(w) && w.offset == 0).await;
            }
            Moment::PagesOfKilledProcess => {
                s.next(|_: &CheckpointDone| true).await;
            }
        }
        s.at
    }
}

/// With so many runs for each moment, one of them must get there. Most
/// moments come in every run, [`Moment::TornPages`] in about half of them: a
/// third of the simulated disks never tear a write.
pub(crate) const ENOUGH_RUNS: usize = 7;

/// In how many of `runs` the power failed at `moment`, and how many were for
/// it. Each is the line that a run ends with.
fn count(runs: &[String], moment: Moment) -> (usize, usize) {
    let mine = format!(" cuts at {moment:?}");
    let none = format!("; 0{mine}");
    let of = runs.iter().filter(|r| r.ends_with(&mine)).count();
    (of - runs.iter().filter(|r| r.ends_with(&none)).count(), of)
}

/// Those of [`MOMENTS`] at which the power failed in none of `runs`.
pub(crate) fn missing(runs: &[String]) -> Vec<Moment> {
    let came = |m| count(runs, m).0 > 0;
    MOMENTS.into_iter().filter(|m| !came(*m)).collect()
}

/// Panics if there is one of these ([`missing`]).
pub(crate) fn check(runs: &[String]) {
    for moment in MOMENTS {
        let (n, of) = count(runs, moment);
        println!("{moment:?}: in {n} of {of} runs");
    }
    let missing = missing(runs);
    assert!(missing.is_empty(), "never at {missing:?}");
}
