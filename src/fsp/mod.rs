//! File-space management (`fsp`): space headers, extent descriptors, file
//! segments and page allocation, byte-compatible with Embedded InnoDB 1.0.6.
//!
//! - `fsp0ahead`: a dry run that latches what a change needs;
//! - `fsp0fsp`: views and the allocation algorithms (`fsp/fsp0fsp.c`);
//! - `fsp0io`: the page/file interface they run on, and an in-memory one;
//! - `fsp0sys`: empty index trees on segments (ibuf tree, dictionary roots);
//! - `fsp0types`: constants and small types (`include/fsp0types.h`).
pub mod fsp0ahead;
pub mod fsp0fsp;
mod fsp0fsp_tests;
pub mod fsp0io;
#[cfg(all(test, innodb_shuttle))]
mod fsp0shuttle_tests;
pub mod fsp0sys;
mod fsp0sys_tests;
pub mod fsp0types;
