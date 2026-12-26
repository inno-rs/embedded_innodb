//! Operating system abstraction layer.
//!
//! The engine is async-first: [`os0io::IoBackend`] / [`os0io::IoFile`] are the
//! async I/O interface, with [`os0io::StdIoBackend`] (positional std I/O on
//! Tokio's blocking pool) as the default implementation. [`os0file`] holds
//! the blocking primitives it is built on and the [`os0file::OsError`] type.
//! Nothing in this layer creates a runtime or panics on an I/O error.
pub(crate) mod os0file;
mod os0file_tests;
pub(crate) mod os0io;
#[cfg(test)]
pub(crate) mod os0io_tests;
