//! What the engine logs during a test.

use std::{io::Write, sync::Arc};

use parking_lot::Mutex;

/// The errors that the engine logs on this thread.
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
    pub(crate) fn of(work: impl FnOnce()) -> String {
        let out = Logged::default();
        let w = out.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::with_default(sub, work);
        String::from_utf8(out.0.lock().clone()).unwrap()
    }
}
