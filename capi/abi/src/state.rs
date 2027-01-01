//! Process-wide state of the C layer: the configuration set before
//! startup, the started engine, the Tokio runtime and the logger, plus
//! the helpers every entry point uses (`block_on`, panic guards, argument
//! conversion).

use std::{
    cell::Cell,
    ffi::{CStr, CString, c_char},
    future::Future,
    ops::Deref,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    sync::{
        Arc, Once,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::Thread,
    time::Duration,
};

use innodb::{
    api::{Config, DbErr, Engine, Error, Result, poll_at_once},
    os::with_own_thread,
};
use parking_lot::Mutex;
use tokio::runtime::Runtime;

use crate::types::{ib_bool_t, ib_err_t, ib_msg_log_t, ib_msg_stream_t};

/// Mutable global state. Locked only briefly: never across `block_on` or
/// a callback into C.
pub(crate) struct Global {
    /// Configuration between `ib_init` (or `ib_cfg_init`) and startup.
    /// `None` before `ib_init` and after `ib_shutdown`.
    pub(crate) config: Option<Config>,
    /// The engine started by `ib_startup`. [`Global::stop`] takes it.
    pub(crate) engine: Option<Engine>,
    /// Runtime that runs the async API.
    pub(crate) runtime: Option<Arc<OwnRuntime>>,
    /// C strings handed out by `ib_cfg_get` for text variables, by
    /// variable name. An entry is replaced only when the value changes.
    pub(crate) text: Vec<(&'static str, CString)>,
    /// `ib_bool_t` values other than 0 and 1 given to `ib_cfg_set`, by
    /// variable name: 1.0.6 stores the value as given and reads it back.
    pub(crate) raw_bool: Vec<(&'static str, ib_bool_t)>,
    /// Text variables that read back as NULL: `flush_method` after an
    /// invalid value (1.0.6 clears it, the method in effect stays).
    pub(crate) null_text: Vec<&'static str>,
}

impl Global {
    /// Forgets the C-side copies of configuration values.
    pub(crate) fn clear_cfg_cache(&mut self) {
        self.text.clear();
        self.raw_bool.clear();
        self.null_text.clear();
    }

    /// Takes the engine, also out of [`SLOTS`]. No later call gets it.
    pub(crate) fn stop(&mut self) -> Option<Engine> {
        for slot in &SLOTS {
            *slot.0.lock() = None;
        }
        self.engine.take()
    }
}

pub(crate) static GLOBAL: Mutex<Global> = Mutex::new(Global {
    config: None,
    engine: None,
    runtime: None,
    text: Vec::new(),
    raw_bool: Vec::new(),
    null_text: Vec::new(),
});

/// The runtime and the started engine once more, for [`current`]: each thread
/// asks one slot, because all of them would wait for [`GLOBAL`]. Both have
/// their own counters there, for the handles that keep them. A slot
/// changes only while `GLOBAL` is locked, and is empty if no engine is
/// started.
static SLOTS: [Slot; 64] = [const { Slot(Mutex::new(None)) }; 64];

/// Alone in its cache lines (the processor fetches two at once).
#[repr(align(128))]
struct Slot(Mutex<Option<(Arc<ThreadRuntime>, Engine)>>);

impl Slot {
    /// The slot of this thread.
    fn mine() -> &'static Slot {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static MINE: usize = NEXT.fetch_add(1, Ordering::Relaxed);
        }
        &SLOTS[MINE.with(|n| n % SLOTS.len())]
    }
}

/// Where log messages go (`ib_logger_set`).
#[derive(Clone, Copy)]
pub(crate) enum Logger {
    /// The default (1.0.6: `fprintf` to `stderr`).
    Stderr,
    /// A C logger and its stream.
    C(
        unsafe extern "C" fn(ib_msg_stream_t, *const c_char, ...) -> i32,
        Stream,
    ),
    /// `ib_logger_set(NULL, ..)`: messages are discarded.
    Off,
}

/// The logger's stream: an opaque `FILE*` only ever passed back to C.
#[derive(Clone, Copy)]
pub(crate) struct Stream(pub(crate) ib_msg_stream_t);

// SAFETY: the pointer is never dereferenced by Rust, only handed back to
// the C logger, which 1.0.6 also calls from any thread.
unsafe impl Send for Stream {}

pub(crate) static LOGGER: Mutex<Logger> = Mutex::new(Logger::Stderr);

/// Installs a C logger (`ib_logger_set`).
pub(crate) fn set_logger(f: ib_msg_log_t, stream: ib_msg_stream_t) {
    *LOGGER.lock() = match f {
        Some(f) => Logger::C(f, Stream(stream)),
        None => Logger::Off,
    };
}

/// Writes one message through the current logger. A newline is appended
/// if missing.
pub(crate) fn log(msg: &str) {
    let logger = *LOGGER.lock();
    let mut line = msg.to_owned();
    if !line.ends_with('\n') {
        line.push('\n');
    }
    match logger {
        Logger::Stderr => eprint!("{line}"),
        Logger::Off => {}
        Logger::C(f, stream) => {
            let line = CString::new(line.replace('\0', "\\0"))
                .expect("NULs replaced");
            with_own_thread(false, || {
                // SAFETY: the C logger has fprintf semantics; "%s" with a
                // NUL-terminated string is a valid call.
                unsafe {
                    f(stream.0, c"%s".as_ptr(), line.as_ptr());
                }
            });
        }
    }
}

/// Bridges `tracing` events of the Rust engine to the C logger. Installed
/// as the global default subscriber by `ib_init` unless the process
/// already has one. The level comes from `INNODB_LOG` (an `EnvFilter`
/// directive, default `warn`).
pub(crate) fn install_tracing_bridge() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        use tracing_subscriber::{EnvFilter, prelude::*};
        let filter = EnvFilter::try_from_env("INNODB_LOG")
            .unwrap_or_else(|_| EnvFilter::new("warn"));
        let subscriber =
            tracing_subscriber::registry().with(CLoggerLayer).with(filter);
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

struct CLoggerLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CLoggerLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Visitor(String);
        impl tracing::field::Visit for Visitor {
            fn record_debug(
                &mut self,
                field: &tracing::field::Field,
                value: &dyn std::fmt::Debug,
            ) {
                use std::fmt::Write;
                if field.name() == "message" {
                    let _ = write!(self.0, " {value:?}");
                } else {
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
        }
        let meta = event.metadata();
        let mut v =
            Visitor(format!("InnoDB: {} {}:", meta.level(), meta.target()));
        event.record(&mut v);
        log(&v.0);
    }
}

/// The runtime of the C layer. Transactions and cursors keep the one they
/// began with, and their calls borrow it from there: all threads would wait
/// for [`GLOBAL`] if each call asked it, and for the counter of the `Arc` if
/// each call cloned that. Its last user ends it: `ib_shutdown`, a call of
/// another thread that takes longer, or the end of a handle that is still open
/// then. Background tasks get a short grace period.
pub(crate) struct OwnRuntime(Option<Runtime>);

impl Deref for OwnRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Runtime {
        self.0.as_ref().expect("only `drop` takes it")
    }
}

impl Drop for OwnRuntime {
    fn drop(&mut self) {
        let Some(rt) = self.0.take() else { return };
        if tokio::runtime::Handle::try_current().is_ok() {
            // Tokio panics if a thread of a runtime waits here.
            rt.shutdown_background();
        } else {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

/// The runtime for one of [`SLOTS`], and for the handles that begin with it.
/// They would all count in the same place if they cloned the runtime itself.
/// The counter of the `Arc` has the cache lines to itself.
#[repr(align(128))]
pub(crate) struct ThreadRuntime(Arc<OwnRuntime>);

impl Deref for ThreadRuntime {
    type Target = OwnRuntime;

    fn deref(&self) -> &OwnRuntime {
        &self.0
    }
}

/// The runtime, created on first use.
pub(crate) fn runtime() -> Result<Arc<OwnRuntime>> {
    runtime_of(&mut GLOBAL.lock())
}

/// The runtime and the engine, for a call without a handle that has them. The
/// engine is a detached one if none is started.
pub(crate) fn current() -> Result<(Arc<ThreadRuntime>, Engine)> {
    let slot = Slot::mine();
    if let Some(started) = &*slot.0.lock() {
        return Ok(started.clone());
    }
    let mut g = GLOBAL.lock();
    let rt = Arc::new(ThreadRuntime(runtime_of(&mut g)?));
    let found = (rt, engine_of(&g).with_own_count());
    if g.engine.is_some() {
        *slot.0.lock() = Some(found.clone());
    }
    Ok(found)
}

fn runtime_of(g: &mut Global) -> Result<Arc<OwnRuntime>> {
    if let Some(rt) = &g.runtime {
        return Ok(rt.clone());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("innodb-capi")
        .enable_all()
        .build()
        .map_err(|e| {
            Error::with_context(DbErr::Error, format!("tokio runtime: {e}"))
        })?;
    let rt = Arc::new(OwnRuntime(Some(rt)));
    g.runtime = Some(rt.clone());
    Ok(rt)
}

/// Gives the runtime up (`ib_shutdown`). Later calls without a handle make a
/// new one.
pub(crate) fn shutdown_runtime() {
    let rt = GLOBAL.lock().runtime.take();
    // Without the lock.
    drop(rt);
}

/// The stack that a call must have. If the caller has less left, the call
/// runs on a new stack of [`CALL_STACK`] bytes.
///
/// The deepest call is a delete that cascades through 15 tables: it needs
/// less than 272 KiB in an optimised build, and less than 1.5 MiB in a debug
/// build. All others need less than 70 KiB, or 510 KiB in a debug build.
const MIN_STACK: usize =
    if cfg!(debug_assertions) { 4 << 20 } else { 384 << 10 };
const CALL_STACK: usize = 8 << 20;

thread_local! {
    /// Whether this thread is running a call of the library ([`block_on`]).
    static IN_CALL: Cell<bool> = const { Cell::new(false) };
}

/// Sets [`IN_CALL`] until it is dropped.
struct InCall(bool);

impl InCall {
    fn enter() -> Self {
        InCall(IN_CALL.replace(true))
    }
}

impl Drop for InCall {
    fn drop(&mut self) {
        IN_CALL.set(self.0);
    }
}

/// Whether a call can run on the stack of its caller. [`block_on`] sees to it
/// that there is enough, and a call without it has to ask.
pub(crate) fn has_stack() -> bool {
    stacker::remaining_stack().is_some_and(|n| n >= MIN_STACK)
}

/// Whether the thread belongs to another Tokio runtime, so that [`block_on`]
/// needs a helper thread. Only then can it fail, because there may be none.
pub(crate) fn needs_helper_thread() -> bool {
    tokio::runtime::Handle::try_current().is_ok() && !IN_CALL.get()
}

/// Runs a future of the async API to completion on `rt` and returns its
/// output.
///
/// The future runs on the calling thread, on a new stack if the thread has
/// less than [`MIN_STACK`] left. A C callback calling back into the API from
/// inside a call (a schema visitor) runs its call there, too. For a thread
/// that belongs to another Tokio runtime, a helper thread runs the call.
pub(crate) fn block_on<F>(rt: &OwnRuntime, f: F) -> Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    // Tokio moves the future several times, and it can be 8 KiB large.
    let f = pin!(f);
    if needs_helper_thread() {
        return block_on_helper_thread(rt, f);
    }
    Ok(stacker::maybe_grow(MIN_STACK, CALL_STACK, || {
        let in_call = InCall::enter();
        wait_for(rt, !in_call.0, f)
    }))
}

/// [`block_on`] for a call that mostly has nothing to wait for. Its first poll
/// is without the runtime: to enter that, a thread counts at Tokio's handle,
/// and all threads would wait for each other there.
///
/// So `f` must not need a runtime before it waits for the first time. The
/// compiler doesn't check that. It holds for the callers, also if they fail:
///
/// - The calls of a cursor try to do all of their work at once. If that fails,
///   `poll_at_once` ends there, before they wait or read a page. So do the
///   calls that open a cursor, if they need the dictionary mutex.
/// - `Engine::trx_begin` and `Cursor::reset` have no `.await`. They only change
///   what is in memory. If the engine has stopped, the begin returns an error,
///   and its handle has nothing to roll back.
/// - `Trx::commit_with_lsn` comes here only after `Trx::has_only_read`. The
///   call owns the handle, so no statement can begin after that. Without an id
///   there is no undo log, so the commit changes no page, writes no log and
///   queues nothing for purge. It only asks whether the log has failed, and if
///   so returns that error. The transaction has ended then.
///
/// What a drop leaves to a task doesn't matter: `TrxSys::spawn` and the buffer
/// pool use the runtime on which the engine was started. A thread of another
/// runtime polls `f` in that one, which makes no difference to such an `f`.
///
/// If somebody breaks this, `tokio::spawn`, a timer and `Handle::current`
/// panic. The C call then logs that and returns `DB_ERROR`, and a transaction
/// that was to be committed is rolled back by a task. File I/O asks whether
/// there is a runtime, and without one it is done on this thread: that is slow,
/// but right.
pub(crate) fn block_on_if_it_waits<F>(
    rt: &OwnRuntime,
    f: F,
) -> Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let mut f = pin!(f);
    if has_stack()
        && let Poll::Ready(v) = poll_at_once(f.as_mut())
    {
        return Ok(v);
    }
    block_on(rt, f)
}

/// A call that has both halves apart: `now` does all of it if there is nothing
/// to wait for, and otherwise returns `None`, and `rest` goes on from there.
/// [`block_on_if_it_waits`] does the same with one future for both, but for a
/// call that only takes a few hundred instructions, the future costs too much.
pub(crate) fn now_or_wait<A, F>(
    rt: &OwnRuntime,
    mut args: A,
    now: impl FnOnce(&mut A) -> Option<Result<()>>,
    rest: impl FnOnce(A) -> F,
) -> Result<()>
where
    F: Future<Output = Result<()>> + Send,
{
    if has_stack()
        && let Some(r) = now(&mut args)
    {
        return r;
    }
    block_on(rt, rest(args))?
}

/// Runs `f` on this thread, in the context of `rt`. `Runtime::block_on` would
/// do it, too, but it draws a random seed from a generator behind a mutex that
/// all threads share.
///
/// `is_own`: the thread belongs to this call, so `f` may also wait for the disk
/// here. A call from a callback has none: the callback can have made a
/// runtime on this thread, whose tasks would wait too.
pub(crate) fn wait_for<F: Future>(
    rt: &Runtime,
    is_own: bool,
    f: F,
) -> F::Output {
    thread_local! {
        /// A call inside a call (from a callback) makes its own.
        static WAKEUP: Cell<Option<Arc<Wakeup>>> = const { Cell::new(None) };
    }
    let _context = rt.enter();
    // Without a budget: nothing would refill it.
    let mut f = pin!(tokio::task::unconstrained(f));
    let wakeup = WAKEUP.take().unwrap_or_else(|| {
        let thread = std::thread::current();
        Arc::new(Wakeup { thread, woken: AtomicBool::new(false) })
    });
    let waker = Waker::from(wakeup.clone());
    let mut cx = Context::from_waker(&waker);
    loop {
        let poll = with_own_thread(is_own, || f.as_mut().poll(&mut cx));
        if let Poll::Ready(v) = poll {
            WAKEUP.set(Some(wakeup));
            return v;
        }
        while !wakeup.woken.swap(false, Ordering::Acquire) {
            std::thread::park();
        }
    }
}

/// Wakes a thread in [`wait_for`]. The flag is needed because other code on
/// the thread, like a callback, can use up what `unpark` leaves.
struct Wakeup {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for Wakeup {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.woken.swap(true, Ordering::Release) {
            self.thread.unpark();
        }
    }
}

#[cfg(not(test))]
fn helper_stack() -> usize {
    CALL_STACK
}

/// More than there is if a test wants that no thread can be created.
#[cfg(test)]
fn helper_stack() -> usize {
    match NO_THREADS.load(Ordering::SeqCst) {
        true => 1 << 60,
        false => CALL_STACK,
    }
}

#[cfg(test)]
pub(crate) static NO_THREADS: AtomicBool = AtomicBool::new(false);

fn block_on_helper_thread<F>(rt: &Runtime, f: F) -> Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    std::thread::scope(|s| {
        let h = std::thread::Builder::new()
            .name("innodb-capi-call".into())
            .stack_size(helper_stack())
            .spawn_scoped(s, || {
                let _in_call = InCall::enter();
                wait_for(rt, true, f)
            })
            .map_err(|e| {
                Error::with_context(DbErr::Error, format!("thread: {e}"))
            })?;
        match h.join() {
            Ok(v) => Ok(v),
            // err_guard turns the panic into DB_ERROR on the caller's side.
            Err(p) => std::panic::resume_unwind(p),
        }
    })
}

/// A future that calls C callbacks (schema visitors) declared `Send`
/// for [`block_on`]: the calling thread runs it, or waits while a helper
/// thread runs it, so the callbacks and their argument are used by one
/// thread at a time, as with a direct call. A callback can do anything, so the
/// call doesn't wait for the disk on this thread ([`wait_for`]).
pub(crate) struct CallbackFuture<F>(pub F);

// SAFETY: see the type's docs; the C thread is in `block_on` while the
// future runs.
unsafe impl<F> Send for CallbackFuture<F> {}

impl<F: Future> Future for CallbackFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: structural pinning of the only field.
        let f = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        with_own_thread(false, || f.poll(cx))
    }
}

/// The started engine, or a detached one (no storage) built from the
/// current configuration.
pub(crate) fn engine() -> Engine {
    engine_of(&GLOBAL.lock())
}

fn engine_of(g: &Global) -> Engine {
    match &g.engine {
        Some(e) => e.clone(),
        None => Engine::detached(g.config.clone().unwrap_or_default()),
    }
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> &str {
    p.downcast_ref::<&str>()
        .copied()
        .or_else(|| p.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(non-string panic payload)")
}

/// Runs `f`, turning a panic into `on_panic` after logging it.
pub(crate) fn guard<R>(func: &str, on_panic: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => {
            std::hint::cold_path();
            log(&format!(
                "InnoDB: internal error (panic) in {func}: {}",
                panic_message(p.as_ref())
            ));
            on_panic
        }
    }
}

/// Runs `f` and maps its result to an `ib_err_t`; a panic is `DB_ERROR`.
pub(crate) fn err_guard(
    func: &str,
    f: impl FnOnce() -> Result<()>,
) -> ib_err_t {
    guard(func, DbErr::Error.as_i32(), || match f() {
        Ok(()) => DbErr::Success.as_i32(),
        Err(e) => {
            std::hint::cold_path();
            if let Some(c) = e.context() {
                tracing::debug!("{func}: {}: {c}", e.code().name());
            }
            e.code().as_i32()
        }
    })
}

/// The error for a NULL argument.
#[cold]
fn is_null(what: &str) -> Error {
    invalid(&format!("{what} is NULL"))
}

/// `DB_INVALID_INPUT`.
pub(crate) fn invalid(what: &str) -> Error {
    Error::with_context(DbErr::InvalidInput, what.to_owned())
}

/// A NUL-terminated UTF-8 string argument. NULL or non-UTF-8 is
/// `DB_INVALID_INPUT`.
///
/// # Safety
///
/// `p` is NULL or points to a NUL-terminated string that outlives `'a`.
pub(crate) unsafe fn cstr<'a>(
    p: *const c_char,
    what: &str,
) -> Result<&'a str> {
    if p.is_null() {
        return Err(invalid(&format!("{what} is NULL")));
    }
    // SAFETY: the caller guarantees a NUL-terminated string.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| invalid(&format!("{what} is not UTF-8")))
}

/// A handle argument. NULL is `DB_INVALID_INPUT`.
///
/// # Safety
///
/// `p` is NULL or a live handle that is not used elsewhere during `'a`.
pub(crate) unsafe fn handle<'a, T>(
    p: *mut T,
    what: &str,
) -> Result<&'a mut T> {
    // SAFETY: as documented.
    unsafe { p.as_mut() }.ok_or_else(|| is_null(what))
}

/// An out-pointer argument. NULL is `DB_INVALID_INPUT`.
///
/// # Safety
///
/// `p` is NULL or valid for writes.
pub(crate) unsafe fn out<'a, T>(p: *mut T, what: &str) -> Result<&'a mut T> {
    // SAFETY: as documented.
    unsafe { p.as_mut() }.ok_or_else(|| is_null(what))
}

/// Converts a C enum value to its Rust enum (`DB_INVALID_INPUT` if it is
/// not a member).
pub(crate) fn c_enum<E: TryFrom<u32, Error = Error>>(v: u32) -> Result<E> {
    E::try_from(v)
}
