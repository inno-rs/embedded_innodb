//! Pages that a plain function doesn't find, although they are in the pool.
//!
//! A function that never waits stops at the first page that isn't there. Then
//! it must have changed nothing, because it begins again once the page has
//! come. In a test nearly all pages are in the pool, so those stops never
//! happen by themselves. Here a test asks for them: [`once`] hides every page
//! one time, [`nth`] hides one page one time, and [`at_random`] hides any page now
//! and then.
//!
//! Only `try_get` and `try_read` of the pool ask [`says_missing`]. The async
//! functions, which can read the page, always find it.

use std::{cell::RefCell, collections::HashSet};

use crate::{
    innodb::innodb0types::{Lsn, PageId},
    mtr::mtr0stop::Stop,
    tests::test0sim::Rng,
};

enum Mode {
    /// The pages that have been missing already.
    Once(HashSet<PageId>),
    /// The one that is looked for after so many others.
    Nth(usize),
    /// One in so many times.
    Random(Rng, u64),
}

thread_local! {
    static MODE: RefCell<Option<Mode>> = const { RefCell::new(None) };
}

/// Pages can be missing on this thread until this is dropped.
#[must_use]
pub(crate) struct Missing(());

impl Drop for Missing {
    fn drop(&mut self) {
        MODE.take();
    }
}

fn set(mode: Mode) -> Missing {
    let before = MODE.replace(Some(mode));
    assert!(before.is_none(), "pages are missing on this thread already");
    Missing(())
}

/// Each page is missing the first time.
pub(crate) fn once() -> Missing {
    set(Mode::Once(HashSet::new()))
}

/// Only the page that is looked for after `n` others is missing, and only then.
pub(crate) fn nth(n: usize) -> Missing {
    set(Mode::Nth(n))
}

/// Whether the page of [`nth`] was missing already.
pub(crate) fn nth_was_missing() -> bool {
    MODE.with_borrow(|mode| matches!(mode, Some(Mode::Nth(usize::MAX))))
}

/// A page is missing one in `n` times, as `seed` decides.
pub(crate) fn at_random(seed: u64, n: u64) -> Missing {
    set(Mode::Random(Rng::new(seed), n))
}

/// Whether a plain function doesn't find `id` this time.
pub(crate) fn says_missing(id: PageId) -> bool {
    MODE.with_borrow_mut(|mode| match mode {
        None => false,
        Some(Mode::Once(seen)) => seen.insert(id),
        // After the page it stays at `usize::MAX`.
        Some(Mode::Nth(usize::MAX)) => false,
        Some(Mode::Nth(n)) => {
            let is_it = *n == 0;
            *n = n.checked_sub(1).unwrap_or(usize::MAX);
            is_it
        }
        Some(Mode::Random(rng, n)) => rng.below(*n) == 0,
    })
}

/// The pages that [`once`] has hidden so far.
fn n_missed() -> usize {
    MODE.with_borrow(|mode| match mode {
        Some(Mode::Once(seen)) => seen.len(),
        _ => 0,
    })
}

/// Calls `step` until it no longer stops, while pages are missing as in
/// [`once`]. Panics if it has written to the log, whose end `lsn` tells,
/// and stops nevertheless, or if it stops for another reason than such a page.
/// Returns how often it stopped, and its result.
pub(crate) fn stop_at_each_page<T>(
    lsn: impl Fn() -> Lsn,
    mut step: impl FnMut() -> Result<T, Stop>,
) -> (usize, T) {
    let _missing = once();
    for n in 0..1000 {
        let before = (lsn(), n_missed());
        let stop = match step() {
            Ok(r) => return (n, r),
            Err(stop) => stop,
        };
        assert_eq!(lsn(), before.0, "stop {n} came after a change");
        assert!(
            matches!(stop, Stop::Page(_) | Stop::PageInIo(_))
                && n_missed() > before.1,
            "stop {n} has another reason: {stop:?}"
        );
    }
    panic!("it always stops");
}

/// [`stop_at_each_page`] for a function that doesn't say why it stops.
pub(crate) fn none_at_each_page<T>(
    lsn: impl Fn() -> Lsn,
    mut step: impl FnMut() -> Option<T>,
) -> (usize, T) {
    // Whether it was for a page is still seen in how many have been hidden.
    let some_page = PageId { space_id: 0, page_no: 0 };
    stop_at_each_page(lsn, || step().ok_or(Stop::Page(some_page)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGES: [PageId; 3] = [
        PageId { space_id: 0, page_no: 1 },
        PageId { space_id: 0, page_no: 2 },
        PageId { space_id: 0, page_no: 3 },
    ];

    /// Needs all pages, and writes to the log once it has `n` of them.
    fn step(lsn: &std::cell::Cell<Lsn>, n: usize) -> Result<(), Stop> {
        for (i, page) in PAGES.into_iter().enumerate() {
            if i == n {
                lsn.set(lsn.get() + 1);
            }
            if says_missing(page) {
                return Err(Stop::Page(page));
            }
        }
        Ok(())
    }

    #[test]
    fn a_step_stops_once_at_each_page() {
        let lsn = std::cell::Cell::new(0);
        let (n, ()) = stop_at_each_page(|| lsn.get(), || step(&lsn, 3));
        assert_eq!(n, 3);
        // Afterwards nothing is missing.
        assert!(step(&lsn, 3).is_ok());
    }

    #[test]
    #[should_panic(expected = "stop 2 came after a change")]
    fn a_stop_after_a_change_is_found() {
        let lsn = std::cell::Cell::new(0);
        stop_at_each_page(|| lsn.get(), || step(&lsn, 2));
    }

    #[test]
    #[should_panic(expected = "stop 0 has another reason")]
    fn a_stop_for_another_reason_is_found() {
        none_at_each_page(|| 0, || None::<()>);
    }

    #[test]
    #[should_panic(expected = "stop 0 has another reason: LogRoom(1)")]
    fn a_stop_for_room_in_the_log_is_found() {
        stop_at_each_page(
            || 0,
            || {
                says_missing(PAGES[0]);
                Err::<(), _>(Stop::LogRoom(1))
            },
        );
    }

    #[test]
    fn one_page_is_missing_once() {
        let _missing = nth(2);
        let found = [(); 5].map(|()| says_missing(PAGES[0]));
        assert_eq!(found, [false, false, true, false, false]);
        assert!(nth_was_missing());
    }

    #[test]
    fn pages_are_missing_as_the_seed_says() {
        let run = |seed| {
            let _missing = at_random(seed, 4);
            (0..200).map(|_| says_missing(PAGES[0])).collect::<Vec<_>>()
        };
        assert_eq!(run(1), run(1));
        assert_ne!(run(1), run(2));
        let n = run(1).iter().filter(|m| **m).count();
        assert!((25..75).contains(&n), "{n}");
    }
}
