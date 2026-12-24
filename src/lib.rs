#![allow(dead_code)]
#![allow(unused_variables)]
#![deny(warnings)]
#![deny(clippy::await_holding_lock, clippy::await_holding_refcell_ref)]
// Loops over fields index several arrays with one number, as in C.
#![allow(clippy::needless_range_loop)]

pub mod api;
pub mod btr;
pub mod buf;
pub mod data;
pub mod dict;
pub mod fil;
pub mod fsp;
pub mod fut;
pub mod ibuf;
pub mod innodb;
pub mod lock;
pub mod log;
pub mod mach;
pub mod mtr;
pub mod os;
pub mod page;
pub mod que;
pub mod read;
pub mod rem;
pub mod row;
pub mod srv;
pub mod tests;
pub mod trx;
pub mod ut;
pub mod utils;
