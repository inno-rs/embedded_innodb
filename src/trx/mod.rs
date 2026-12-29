//! Transactions, undo logs and rollback segments (L8).
//!
//! - `trx0undo`: undo log pages, segments and logs (`trx/trx0undo.c`);
//! - `trx0rec`: undo records and roll pointers (`trx/trx0rec.c`);
//! - `trx0report`: how a change writes its undo record;
//! - `trx0rseg`: rollback segment header page and memory object;
//! - `trx0sys`: the trx sys header page;
//! - `trx0trx`: the transaction object.
pub mod trx0changes;
pub mod trx0finish;
#[cfg(test)]
mod trx0free_tests;
pub mod trx0purge;
mod trx0purge_tests;
pub mod trx0rec;
mod trx0rec_tests;
pub mod trx0report;
#[cfg(test)]
mod trx0report_tests;
pub mod trx0roll;
mod trx0roll_tests;
pub mod trx0rseg;
pub mod trx0sys;
pub mod trx0trx;
mod trx0trx_tests;
pub mod trx0types;
pub mod trx0undo;
mod trx0undo_tests;
