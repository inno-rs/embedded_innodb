//! Transactions, undo logs and rollback segments (L8).
//!
//! - `trx0undo`: undo log pages, segments and logs (`trx/trx0undo.c`);
//! - `trx0rec`: undo records and roll pointers (`trx/trx0rec.c`);
//! - `trx0rseg`: rollback segment header page and memory object;
//! - `trx0sys`: the trx sys header page;
//! - `trx0trx`: the transaction object.
pub mod trx0rec;
mod trx0rec_tests;
pub mod trx0rseg;
pub mod trx0sys;
pub(crate) mod trx0trx;
mod trx0trx_tests;
pub(crate) mod trx0types;
pub mod trx0undo;
mod trx0undo_tests;
