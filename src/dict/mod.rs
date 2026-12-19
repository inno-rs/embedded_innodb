//! The data dictionary (`dict/` of Embedded InnoDB 1.0.6).
//!
//! * [`dict0mem`]: the in-memory table, column, index, field and foreign
//!   key objects (`dict_table_t`, ...).
//! * [`dict0dict`]: the dictionary cache [`dict0dict::DictSys`]
//!   (`dict_sys_t`) and its latches; also the interim `Dict` cache of the
//!   legacy B-tree descriptors.
//! * [`dict0boot`]: the dictionary header page, its id counters
//!   ([`dict0boot::DictHeaderOps`]) and the hard-coded boot tables.
//! * [`dict0rec`]: the records of the system tables.
//! * [`dict0load`]: loading table definitions from the system tables
//!   through [`dict0load::SysTableReader`].
//! * [`dict0crea`] / [`dict0ddl`]: native DDL (create, drop, rename,
//!   truncate) through the integration traits [`dict0crea::SysTableWriter`],
//!   [`dict0crea::BtreeOps`], [`dict0crea::DictTrx`] and
//!   [`dict0crea::DdlFil`].
//! * [`dict0sysmem`]: an in-memory system table store and a reader of
//!   system table index pages.
//! * [`dict0adapt`]: the integration traits over the real engine
//!   ([`dict0adapt::DictAdapters`]: B-tree scans of the system tables,
//!   single-table tablespaces).
//! * [`dict0err`]: the dictionary error codes.
//! * `dict0types` / `dict0table`: the legacy `Index`/`Table` descriptors
//!   the B-tree code uses until the integration step moves it to
//!   [`dict0mem::DictIndex`].
pub mod dict0adapt;
mod dict0adapt_tests;
pub mod dict0boot;
pub mod dict0crea;
pub mod dict0ddl;
mod dict0ddl_tests;
pub mod dict0dict;
mod dict0dict_tests;
pub mod dict0err;
pub mod dict0load;
mod dict0load_tests;
pub mod dict0mem;
mod dict0mem_tests;
pub mod dict0rec;
mod dict0rec_tests;
pub mod dict0sysmem;
pub(crate) mod dict0table;
pub(crate) mod dict0types;
