//! The data dictionary (`dict/` of Embedded InnoDB 1.0.6).
//!
//! * [`dict0mem`]: the in-memory table, column, index, field and foreign
//!   key objects (`dict_table_t`, ...).
//! * [`dict0dict`]: the dictionary cache [`dict0dict::DictSys`]
//!   (`dict_sys_t`) and its latches; also the interim `Dict` cache of the
//!   legacy B-tree descriptors.
//! * [`dict0boot`]: the dictionary header page and its id counters.
//! * [`dict0err`]: the dictionary error codes.
//! * `dict0types` / `dict0table`: the legacy `Index`/`Table` descriptors
//!   the B-tree code uses until the integration step moves it to
//!   [`dict0mem::DictIndex`].
pub mod dict0boot;
pub mod dict0dict;
mod dict0dict_tests;
pub mod dict0err;
pub mod dict0mem;
mod dict0mem_tests;
pub(crate) mod dict0table;
pub(crate) mod dict0types;
