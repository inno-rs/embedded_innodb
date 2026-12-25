//! What the engine logs during a test.

use std::{io::Write, sync::Arc};

use parking_lot::Mutex;
use tracing::Level;

/// What the engine logs on this thread.
#[derive(Clone, Default)]
pub(crate) struct Logged(Arc<Mutex<Vec<u8>>>);

impl Write for Logged {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    /// The messages of `level` and more serious ones during `work`.
    pub(crate) fn of(level: Level, work: impl FnOnce()) -> String {
        let out = Logged::default();
        let w = out.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::with_default(sub, work);
        String::from_utf8(out.0.lock().clone()).unwrap()
    }
}
