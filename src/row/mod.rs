//! The row layer (`row/` of Embedded InnoDB 1.0.6): row operations on
//! top of the B-tree, the transaction system and the lock system.
//!
//! * [`row0types`]: owned record copies, the row layer's table and index
//!   descriptors.
//! * [`row0rea`]: read-ahead for scans.
//! * [`row0row`]: building index entries and rows, row references, the
//!   system columns, row ids.
//! * [`row0key`]: column values and stored fields, search keys.
//! * [`row0ext`]: prefixes of externally stored columns.
//! * [`row0upd`]: update vectors.
//! * [`row0trx`]: the transaction side of B-tree modifications (record
//!   locks and undo logging).
mod row0blob_tests;
pub mod row0env;
pub mod row0ext;
mod row0fk_tests;
pub mod row0ins;
mod row0ins_tests;
pub mod row0key;
#[cfg(test)]
mod row0levels_tests;
pub mod row0lock;
mod row0model_tests;
mod row0pool_tests;
pub mod row0purge;
mod row0purge_tests;
pub mod row0rea;
pub mod row0row;
mod row0row_tests;
pub mod row0sel;
mod row0sel_tests;
#[cfg(all(test, innodb_shuttle))]
pub(crate) mod row0shuttle_tests;
#[cfg(test)]
pub(crate) mod row0test;
pub mod row0trx;
pub mod row0types;
pub mod row0undo;
pub mod row0upd;
mod row0upd_tests;
pub mod row0updn;
pub mod row0vers;
