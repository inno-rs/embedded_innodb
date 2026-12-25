//! The pool's only coupling to an async runtime (design 3.6): spawning
//! detached tasks (read-in, flusher) and sleeping (flusher period,
//! `alloc_wait`). Implemented for Tokio now, Monoio later.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// A boxed `Send` future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Spawns detached tasks.
pub trait Spawner: Send + Sync + std::fmt::Debug {
    /// Run `f` to completion in the background.
    fn spawn(&self, f: BoxFuture<'static, ()>);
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
/// internals can spawn from any thread (including `Drop` paths).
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
}

impl Sleeper for TokioRuntime {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        let handle = self.handle.clone();
        Box::pin(async move {
            // A timer must be registered inside the runtime context.
            let s = {
                let _g = handle.enter();
                tokio::time::sleep(d)
            };
            s.await
        })
    }
}
