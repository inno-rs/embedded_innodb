//! The pool's only coupling to an async runtime (design 3.6): spawning
//! detached tasks (read-in, flusher) and sleeping (flusher period,
//! `alloc_wait`). Implemented for Tokio now, Monoio later.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// A boxed `Send` future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `Box::pin(make())` without a copy of the whole future. `Box::pin` gets it
/// on the stack, and moves all the kilobytes that it may need later. Here the
/// memory is there first, so the compiler writes only what `make` captures.
#[inline]
pub(crate) fn pin_in_place<F>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
    let memory = Box::<F>::new_uninit();
    let f: Box<F> = Box::write(memory, make());
    Box::into_pin(f)
}

/// Spawns detached tasks.
pub trait Spawner: Send + Sync + std::fmt::Debug {
    /// Run `f` to completion in the background.
    fn spawn(&self, f: BoxFuture<'static, ()>);

    /// Calls `f` here, but what it starts belongs to this runtime, and not to
    /// that of the caller.
    fn within(&self, f: &mut dyn FnMut()) {
        f();
    }
}

/// Timers.
pub trait Sleeper: Send + Sync + std::fmt::Debug {
    /// A future that completes after `d`.
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()>;
}

/// A runtime: both shims.
pub trait PoolRuntime: Spawner + Sleeper {}
impl<T: Spawner + Sleeper> PoolRuntime for T {}

/// The Tokio shim. Captures a runtime handle at construction, so pool
/// internals can spawn from any thread (including `Drop` paths). That runtime
/// may have ended when another one calls the pool. So a sleep is on the
/// runtime of its caller, if there is one.
#[derive(Debug, Clone)]
pub struct TokioRuntime {
    handle: tokio::runtime::Handle,
}

impl TokioRuntime {
    /// Use the runtime of the calling context. Panics outside a runtime.
    pub fn current() -> Arc<Self> {
        Arc::new(Self { handle: tokio::runtime::Handle::current() })
    }

    /// Use `handle`.
    pub fn new(handle: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new(Self { handle })
    }
}

impl Spawner for TokioRuntime {
    fn spawn(&self, f: BoxFuture<'static, ()>) {
        #[cfg(test)]
        let f = async {
            crate::ut::ut0probe::probe!(EngineTaskRuns { name: "pool" });
            f.await
        };
        drop(self.handle.spawn(f));
    }

    fn within(&self, f: &mut dyn FnMut()) {
        let _entered = self.handle.enter();
        f();
    }
}

impl Sleeper for TokioRuntime {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        let handle = self.handle.clone();
        Box::pin(async move {
            if tokio::runtime::Handle::try_current().is_ok() {
                return tokio::time::sleep(d).await;
            }
            // A timer must be registered inside the runtime context.
            let timer =
                handle.spawn(async move { tokio::time::sleep(d).await });
            if timer.await.is_err() {
                std::thread::sleep(d);
            }
        })
    }
}
