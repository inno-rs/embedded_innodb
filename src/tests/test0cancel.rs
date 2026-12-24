//! Dropping a future in the middle, as `tokio::time::timeout` and
//! `select!` do.

use std::{
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    task::Poll,
};

/// What became of a future.
#[derive(Debug, PartialEq, Eq)]
pub enum Cut<T> {
    /// It completed.
    Done(T),
    /// It was dropped.
    Dropped,
    /// It panicked while it ran or was dropped.
    Panicked(String),
}

/// Runs `f` until it has returned `Pending` `n` times and then drops it;
/// 0 drops it before the first poll. An uncontended `.await` doesn't
/// return `Pending`, so the test has to make `f` wait: for I/O (see
/// [`CrashIo::suspend`](super::test0crash::CrashIo::suspend)), for a lock
/// or for a page.
pub async fn drop_at<F: Future>(f: F, n: usize) -> Cut<F::Output> {
    let mut f = Some(Box::pin(f));
    let mut left = n;
    poll_fn(|cx| {
        let r = catch_unwind(AssertUnwindSafe(|| {
            if left > 0
                && let Poll::Ready(v) = f.as_mut().unwrap().as_mut().poll(cx)
            {
                return Some(Cut::Done(v));
            }
            left = left.saturating_sub(1);
            if left > 0 {
                return None;
            }
            f = None;
            Some(Cut::Dropped)
        }));
        match r {
            Ok(Some(r)) => Poll::Ready(r),
            Ok(None) => Poll::Pending,
            Err(p) => {
                let text = p.downcast_ref::<String>().cloned();
                let text =
                    text.or(p.downcast_ref().map(|s: &&str| (*s).into()));
                Poll::Ready(Cut::Panicked(text.unwrap_or_default()))
            }
        }
    })
    .await
}

#[tokio::test]
async fn drops_after_n_pendings() {
    use std::cell::Cell;
    let steps = Cell::new(0);
    let f = async || {
        for _ in 0..3 {
            steps.set(steps.get() + 1);
            tokio::task::yield_now().await;
        }
        steps.get()
    };
    for n in 0..=3 {
        steps.set(0);
        assert_eq!(drop_at(f(), n).await, Cut::Dropped);
        assert_eq!(steps.get(), n);
    }
    steps.set(0);
    assert_eq!(drop_at(f(), 4).await, Cut::Done(3));
}
