//! Operations that end even if their caller drops them (not in 1.0.6,
//! where a call can't be given up).
//!
//! An operation that changes data can't stop just anywhere: its
//! mini-transaction may have changed a part of the pages, and a statement
//! may have changed only some of the indexes. [`Trx::finish`] therefore
//! owns the operation. The caller polls it directly, without a task. If the
//! caller drops it midway, a task takes it over:
//!
//! * it doesn't wait for a lock any more: the wait ends with
//!   [`DbErr::Interrupted`], and the statement is rolled back
//!   ([`Trx::is_abandoned`]);
//! * the next operation of the transaction waits for the task
//!   ([`Trx::wait_unfinished`]);
//! * if the task ends with more than its own statement undone, nobody has
//!   heard of that, so the next operation returns the error
//!   ([`Trx::failure`]).
//!
//! Two statements of one transaction, which the caller polls at the same time,
//! run one after the other ([`Trx::turn`]). A statement that fails rolls back
//! to the undo number of its start, and so would undo changes of the other.
//!
//! An operation that panics can't be finished, and nothing undoes its
//! statement alone. After that only a rollback of the whole transaction can go
//! on ([`Trx::failure`]).
//!
//! A shutdown waits for all operations, dropped or not
//! ([`TrxSys::close`]), or they would change pages after it. It ends their
//! lock waits like those of a dropped one. It also waits for reads
//! ([`TrxSys::begin_read`]), which need the insert buffer.
//!
//! The start and the shutdown of the engine are finished in the same way
//! ([`finish_uncounted`]), but no shutdown waits for them.
//!
//! A shutdown doesn't wait for idle transactions, and they can have the
//! dictionary latch. So whatever it waits for must not wait for the latch
//! without an end ([`TrxSys::no_latch_any_more`]).

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

#[cfg(all(test, innodb_shuttle))]
use crate::{
    api::api0shuttle_tests::{BEGUN_READ_FIRST, COUNTED_BY_NOBODY},
    tests::test0shuttle::bug_is_planted,
};
use crate::{
    buf::pool::{
        runtime::{BoxFuture, pin_in_place},
        sync::PerThread,
    },
    innodb::innodb0types::DbErr,
    trx::{
        trx0changes::{Changes, Flag},
        trx0sys::{TrxSys, TrxSysShared},
        trx0trx::Trx,
        trx0types::TrxState,
    },
    ut::{
        ut0latch::Operation,
        ut0sync::{
            AsyncMutexGuard, AtomicBool, AtomicU64, AtomicUsize, Handle,
            Notify, Ordering, select,
        },
    },
};

/// Counts the tasks that finish the operations of a transaction.
#[derive(Debug, Default)]
pub struct Unfinished {
    n: AtomicUsize,
    done: Notify,
}

impl Unfinished {
    fn any(&self) -> bool {
        self.n.load(Ordering::SeqCst) > 0
    }

    /// Waits until there is none.
    pub async fn wait(&self) {
        wait_for_none(|| self.any(), &self.done).await;
    }

    /// `number`: [`Trx::changes`].
    fn enter(self: &Arc<Self>, number: &Changes) -> Entered {
        self.n.fetch_add(1, Ordering::SeqCst);
        number.raise();
        Entered(self.clone())
    }
}

/// Waits until there `are_any` no more. Then, `done` wakes.
async fn wait_for_none(are_any: impl Fn() -> bool, done: &Notify) {
    while are_any() {
        let done = done.notified();
        tokio::pin!(done);
        done.as_mut().enable();
        if are_any() {
            done.await;
        }
    }
}

/// Counts what a shutdown waits for. There can be millions in a second, so
/// each thread counts in its own place. An operation may begin on one thread
/// and end on another.
#[derive(Debug, Default)]
pub struct Running {
    n: PerThread<Counts>,
    done: Notify,
}

/// Both only grow.
#[derive(Debug, Default)]
struct Counts {
    begun: AtomicU64,
    ended: AtomicU64,
}

impl Running {
    fn begin(&self) {
        self.n.mine().begun.fetch_add(1, Ordering::SeqCst);
    }

    fn end(&self) {
        self.n.mine().ended.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether one runs. If not, there was a moment in which none did: when
    /// this had looked at all ends, and not yet at a beginning. Both numbers
    /// only grow, so if they are the same, all that had begun by then had
    /// ended.
    ///
    /// The other way round, this could count the end of an operation, but not
    /// the task that it has left behind in the meantime.
    fn any(&self) -> bool {
        let ended = || self.n.sum(|c| c.ended.load(Ordering::SeqCst));
        let begun = || self.n.sum(|c| c.begun.load(Ordering::SeqCst));
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(BEGUN_READ_FIRST) {
            let begun = begun();
            return begun != ended();
        }
        let ended = ended();
        ended != begun()
    }

    /// Waits until there is none. Only what ends after a shutdown has begun,
    /// or in a task, wakes this.
    pub async fn wait(&self) {
        wait_for_none(|| self.any(), &self.done).await;
    }
}

/// One of [`Running`] for a task, until it is dropped.
pub(crate) struct InTask(Arc<Running>);

impl Drop for InTask {
    fn drop(&mut self) {
        self.0.end();
        self.0.done.notify_waiters();
    }
}

/// One of [`Unfinished`], until it is dropped.
pub(crate) struct Entered(Arc<Unfinished>);

impl Drop for Entered {
    fn drop(&mut self) {
        if self.0.n.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.done.notify_waiters();
        }
    }
}

/// A read or an operation that a shutdown waits for, until it is dropped.
/// It borrows, only counts, and wakes nobody before a shutdown has begun.
pub(crate) struct Reading<'a>(&'a TrxSysShared);

impl Reading<'_> {
    /// The same for a task, which can't borrow. The task is what was counted
    /// before, so there is no moment in which a shutdown would not wait.
    fn into_task(self) -> (InTask, Option<Handle>) {
        let shared = self.0;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(COUNTED_BY_NOBODY) {
            drop(self);
            shared.unfinished.begin();
            return (
                InTask(shared.unfinished.clone()),
                shared.runtime.clone(),
            );
        }
        std::mem::forget(self);
        (InTask(shared.unfinished.clone()), shared.runtime.clone())
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.unfinished.end();
        if self.0.closing.begun.get() {
            self.0.unfinished.done.notify_waiters();
        }
    }
}

/// How far a shutdown is.
#[derive(Debug, Default)]
pub struct Closing {
    pub(crate) begun: Flag,
    /// No call and no DDL runs any more ([`TrxSys::calls_have_ended`]).
    calls_ended: AtomicBool,
    notify: Notify,
}

/// The future of [`Trx::finish`], [`TrxSys::finish`] and
/// [`finish_uncounted`]. There is one for each statement, so it borrows what
/// only a dropped one needs for itself.
#[must_use = "a dropped operation runs in the background"]
pub struct Finish<'a, T: Send + 'static> {
    /// The runtime of an operation that isn't counted.
    rt: Option<Handle>,
    trx: Option<&'a Arc<Trx>>,
    /// `None` once it has ended.
    f: Option<BoxFuture<'static, Result<T, DbErr>>>,
    /// The holder of its latches.
    operation: Operation,
    /// A shutdown waits for this.
    running: Option<Reading<'a>>,
}

impl<T: Send + 'static> Future for Finish<'_, T> {
    type Output = Result<T, DbErr>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        let this = &mut *self;
        // Taken out, so that nobody polls it again if it panics.
        let mut f = this.f.take().expect("polled after it has ended");
        let trx = this.trx.map(|t| &**t);
        let r = this.operation.within(|| poll_guarded(trx, &mut f, cx));
        if r.is_pending() {
            this.f = Some(f);
        }
        r
    }
}

/// Polls the operation `f` of `trx`. If it panics, [`Trx::failure`] is set
/// before the caller unwinds.
fn poll_guarded<T>(
    trx: Option<&Trx>,
    f: &mut BoxFuture<'static, T>,
    cx: &mut Context<'_>,
) -> Poll<T> {
    let half_done = HalfDone(trx);
    let r = f.as_mut().poll(cx);
    std::mem::forget(half_done);
    r
}

/// Dropped only if the operation panics: its statement can't be committed.
struct HalfDone<'t>(Option<&'t Trx>);

impl Drop for HalfDone<'_> {
    fn drop(&mut self) {
        if let Some(trx) = self.0 {
            let failure = Some((DbErr::Error, 0));
            trx.set_failure(&mut trx.lock_inner(), failure);
        }
    }
}

impl<T: Send + 'static> Drop for Finish<'_, T> {
    fn drop(&mut self) {
        let Some(mut f) = self.f.take() else { return };
        let trx = self.trx.cloned();
        let abandoned = trx.as_ref().map(|t| t.unfinished.enter(t.changes()));
        let (running, rt) = match self.running.take() {
            Some(r) => {
                let (running, rt) = r.into_task();
                (Some(running), rt)
            }
            None => (None, self.rt.take()),
        };
        let operation = std::mem::take(&mut self.operation);
        spawn_on(rt, async move {
            // The next operation begins once `abandoned` is dropped, and must
            // find the failure then, also after a panic.
            let r = poll_fn(|cx| {
                operation.within(|| poll_guarded(trx.as_deref(), &mut f, cx))
            });
            if let Err(e) = r.await
                && let Some(trx) = trx
                && trx.state() == TrxState::NotStarted
            {
                // A deadlock or a timeout has rolled back everything.
                trx.set_failure(&mut trx.lock_inner(), Some((e, 0)));
            }
            drop(abandoned);
            drop(running);
        });
    }
}

fn spawn_on(rt: Option<Handle>, f: impl Future<Output = ()> + Send + 'static) {
    let Some(rt) = rt.or_else(|| Handle::try_current().ok()) else {
        tracing::error!("no runtime to finish an operation on");
        return;
    };
    rt.spawn(f);
}

/// The operation `f`, which ends even if the returned future is dropped, but
/// for which no shutdown waits: the start or the shutdown itself.
pub(crate) fn finish_uncounted<T: Send + 'static>(
    rt: Option<Handle>,
    f: impl Future<Output = Result<T, DbErr>> + Send + 'static,
) -> Finish<'static, T> {
    Finish {
        rt,
        trx: None,
        f: Some(Box::pin(f)),
        operation: Operation::default(),
        running: None,
    }
}

impl TrxSys {
    /// Runs `f` in a task that a shutdown waits for, on the runtime on
    /// which the transaction system was opened: the caller may be outside
    /// of any.
    pub(crate) fn spawn(&self, f: impl Future<Output = ()> + Send + 'static) {
        let running = self.enter();
        spawn_on(self.shared.runtime.clone(), async move {
            f.await;
            drop(running);
        });
    }

    /// The operation `f` of no transaction, which ends even if the
    /// returned future is dropped.
    pub(crate) fn finish<T: Send + 'static>(
        &self,
        f: impl Future<Output = Result<T, DbErr>> + Send + 'static,
    ) -> Finish<'_, T> {
        Finish {
            rt: None,
            trx: None,
            f: Some(Box::pin(f)),
            operation: Operation::default(),
            running: Some(self.count()),
        }
    }

    /// Whether an operation runs that a shutdown would wait for.
    #[cfg(test)]
    pub(crate) fn has_unfinished(&self) -> bool {
        self.shared.unfinished.any()
    }

    fn enter(&self) -> InTask {
        self.shared.unfinished.begin();
        InTask(self.shared.unfinished.clone())
    }

    /// Begins an operation that a shutdown waits for, until the result is
    /// dropped. `DB_ERROR` once a shutdown has begun.
    pub(crate) fn begin_operation(&self) -> Result<InTask, DbErr> {
        let running = self.enter();
        self.check_open()?;
        Ok(running)
    }

    /// The same for a caller that keeps the transaction system until then: a
    /// read of the index pages, or a short operation.
    pub(crate) fn begin_read(&self) -> Result<Reading<'_>, DbErr> {
        let reading = self.count();
        self.check_open()?;
        Ok(reading)
    }

    fn count(&self) -> Reading<'_> {
        self.shared.unfinished.begin();
        Reading(&self.shared)
    }

    /// See `trx0changes`.
    pub(crate) fn changes(&self) -> &Changes {
        &self.shared.changes.0
    }

    /// `DB_ERROR` once a shutdown has begun.
    pub(crate) fn check_open(&self) -> Result<(), DbErr> {
        match self.shared.closing.begun.get() {
            true => Err(DbErr::Error),
            false => Ok(()),
        }
    }

    /// Lets no new operation begin, ends the lock waits, and waits for the
    /// operations that run.
    pub(crate) async fn close(&self) {
        self.shared.closing.begun.set(self.changes());
        self.shared.closing.notify.notify_waiters();
        self.shared.unfinished.wait().await;
    }

    /// Ends when a shutdown begins.
    pub(crate) async fn closing(&self) {
        self.wait_for(|| self.shared.closing.begun.get()).await;
    }

    /// The part of a shutdown after [`Self::close`], when the background
    /// drop has stopped, too. Whoever still has the dictionary latch in X
    /// mode is an idle transaction, which may keep it for ever.
    pub(crate) fn calls_have_ended(&self) {
        self.shared.closing.calls_ended.store(true, Ordering::SeqCst);
        self.shared.closing.notify.notify_waiters();
    }

    /// When a wait for the dictionary latch has no hope any more. A call
    /// gives up once a shutdown has begun, because nothing can commit then.
    /// A background task still waits for the calls that run.
    pub(crate) async fn no_latch_any_more(&self, background: bool) {
        let c = &self.shared.closing;
        self.wait_for(|| {
            if background {
                c.calls_ended.load(Ordering::SeqCst)
            } else {
                c.begun.get()
            }
        })
        .await;
    }

    async fn wait_for(&self, is_set: impl Fn() -> bool) {
        while !is_set() {
            let changed = self.shared.closing.notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !is_set() {
                changed.await;
            }
        }
    }
}

impl Trx {
    /// The operation `f` of this transaction, which ends even if the
    /// returned future is dropped (module docs).
    pub(crate) fn finish<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl Future<Output = Result<T, DbErr>> + Send + 'static,
    ) -> Finish<'_, T> {
        self.finish_with(|| f)
    }

    /// [`Self::finish`] of the future that `make` returns, for a statement on
    /// one row or a commit ([`pin_in_place`]).
    pub(crate) fn finish_with<T, F>(
        self: &Arc<Self>,
        make: impl FnOnce() -> F,
    ) -> Finish<'_, T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, DbErr>> + Send + 'static,
    {
        Finish {
            rt: None,
            trx: Some(self),
            f: Some(pin_in_place(make)),
            operation: Operation::default(),
            running: self.sys_handle().ok().map(TrxSys::count),
        }
    }

    /// Runs `f`, a part of a statement that isn't in a [`Finish`]. If it
    /// panics, the transaction can't go on, as after a panic in one.
    pub(crate) fn run_part<T>(&self, f: impl FnOnce() -> T) -> T {
        let half_done = HalfDone(Some(self));
        let r = f();
        std::mem::forget(half_done);
        r
    }

    /// Whether the caller of an operation has dropped it, and a task still
    /// finishes it.
    pub(crate) fn is_abandoned(&self) -> bool {
        self.unfinished.any()
    }

    /// Ends when the caller of the running operation has dropped it. It
    /// needs no waker, because the task that takes the operation over polls
    /// it at once.
    pub(crate) async fn abandoned(&self) {
        std::future::poll_fn(|_| {
            if self.is_abandoned() { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    }

    /// Waits for the operations whose caller has dropped them.
    pub(crate) async fn wait_unfinished(&self) {
        self.unfinished.wait().await;
    }

    /// Waits until no other statement of the transaction runs, and lets none
    /// begin before the guard is dropped. A statement needs it if it rolls
    /// back when it fails, or if it can wait for a lock: a deadlock or a
    /// timeout rolls back the whole transaction. So does a call that takes a
    /// savepoint or the schema latch.
    ///
    /// The caller may have polled the other statement and then forgotten it.
    /// So this ends after `lock_wait_timeout` (`LockWaitTimeout`), or when a
    /// shutdown begins (`Error`).
    ///
    /// Take the guard before the operation begins. If the caller drops both,
    /// the operation is then already counted as unfinished when the next
    /// statement gets its turn, which waits for that, too.
    ///
    /// What runs inside of a statement must not call this.
    pub(crate) async fn turn(&self) -> Result<AsyncMutexGuard<'_, ()>, DbErr> {
        if let Some(turn) = self.try_turn() {
            return Ok(turn);
        }
        let turn = self.wait_for_turn().await?;
        self.wait_unfinished().await;
        Ok(turn)
    }

    /// [`Self::turn`] if nothing has to be waited for.
    pub(crate) fn try_turn(&self) -> Option<AsyncMutexGuard<'_, ()>> {
        let turn = self.turn.try_lock().ok()?;
        (!self.unfinished.any()).then_some(turn)
    }

    async fn wait_for_turn(&self) -> Result<AsyncMutexGuard<'_, ()>, DbErr> {
        let sys = self.sys_handle()?;
        let turn = async {
            select! {
                biased;
                () = sys.closing() => Err(DbErr::Error),
                t = self.turn.lock() => Ok(t),
            }
        };
        match sys.lock_sys().lock_wait_timeout() {
            Some(d) => tokio::time::timeout(d, turn)
                .await
                .map_err(|_| DbErr::LockWaitTimeout)?,
            None => turn.await,
        }
    }

    /// The error of an earlier operation that the caller has to hear of:
    /// once if it has ended the transaction, else until a rollback that goes
    /// far enough has repaired it.
    pub(crate) fn failure(&self) -> Option<DbErr> {
        let mut i = self.lock_inner();
        let f = i.failure.clone();
        if i.state == TrxState::NotStarted {
            self.set_failure(&mut i, None);
        }
        f.map(|(e, _)| e)
    }
}
