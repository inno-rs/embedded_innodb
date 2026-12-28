//! Operating system abstraction layer.
//!
//! The engine is async-first: [`os0io::IoBackend`] / [`os0io::IoFile`] are the
//! async I/O interface, with [`os0io::StdIoBackend`] (positional std I/O on
//! Tokio's blocking pool) as the default implementation, and `os0uring` as
//! another one for Linux. [`os0file`] holds the blocking primitives they are
//! built on and the [`os0file::OsError`] type.
//! Nothing in this layer creates a runtime or panics on an I/O error.
#[cfg(target_os = "linux")]
pub(crate) mod os0direct;
pub(crate) mod os0file;
mod os0file_tests;
pub(crate) mod os0io;
#[cfg(test)]
pub(crate) mod os0io_tests;
#[cfg(target_os = "linux")]
pub(crate) mod os0uring;

#[doc(hidden)]
pub use os0io::{is_own_thread, with_own_thread};
