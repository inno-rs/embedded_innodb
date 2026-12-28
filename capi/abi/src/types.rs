//! C types of `innodb.h` and the structs behind the opaque handles.

use std::{
    ffi::{c_char, c_int, c_uint, c_ulong, c_void},
    ops::Deref,
    sync::Arc,
};

use innodb::api::{Cursor, IndexSchema, TableSchema, Trx, Tuple};

use crate::state::ThreadRuntime;

/// `ib_err_t` (`enum db_err`): an `int` holding a [`innodb::api::DbErr`].
pub type ib_err_t = c_int;
/// `ib_ulint_t`: `unsigned long`.
pub type ib_ulint_t = c_ulong;
/// `ib_bool_t`: an `ib_ulint_t` holding `IB_TRUE` or `IB_FALSE`.
pub type ib_bool_t = ib_ulint_t;
/// `ib_id_t`: table id or packed index id.
pub type ib_id_t = u64;
/// `ib_byte_t`.
pub type ib_byte_t = u8;
/// `ib_charset_t` (opaque).
pub type ib_charset_t = *mut c_void;

/// `ib_cfg_type_t`.
pub type ib_cfg_type_t = c_uint;
/// `ib_col_type_t`.
pub type ib_col_type_t = c_uint;
/// `ib_tbl_fmt_t`.
pub type ib_tbl_fmt_t = c_uint;
/// `ib_col_attr_t`.
pub type ib_col_attr_t = c_uint;
/// `ib_lck_mode_t`.
pub type ib_lck_mode_t = c_uint;
/// `ib_srch_mode_t`.
pub type ib_srch_mode_t = c_uint;
/// `ib_match_mode_t`.
pub type ib_match_mode_t = c_uint;
/// `ib_trx_state_t`.
pub type ib_trx_state_t = c_uint;
/// `ib_trx_level_t`.
pub type ib_trx_level_t = c_uint;
/// `ib_shutdown_t`.
pub type ib_shutdown_t = c_uint;
/// `ib_schema_visitor_version_t`.
pub type ib_schema_visitor_version_t = c_uint;

/// `IB_TRUE`.
pub const IB_TRUE: ib_bool_t = 1;
/// `IB_FALSE`.
pub const IB_FALSE: ib_bool_t = 0;
/// `IB_SQL_NULL`.
pub const IB_SQL_NULL: ib_ulint_t = 0xFFFF_FFFF;

/// `ib_cb_t`: callback stored in an `IB_CFG_CB` variable.
pub type ib_cb_t = Option<unsafe extern "C" fn()>;
/// `ib_msg_stream_t` (`FILE*`, opaque here).
pub type ib_msg_stream_t = *mut c_void;
/// `ib_msg_log_t`: a logger with `fprintf` semantics.
pub type ib_msg_log_t =
    Option<unsafe extern "C" fn(ib_msg_stream_t, *const c_char, ...) -> c_int>;

/// `ib_col_meta_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ib_col_meta_t {
    /// `ib_col_type_t`.
    pub type_: ib_col_type_t,
    /// `ib_col_attr_t` flags.
    pub attr: ib_col_attr_t,
    /// Declared length.
    pub type_len: u32,
    /// Client type.
    pub client_type: u16,
    /// Always NULL (1.0.6 does not fill it either).
    pub charset: *mut ib_charset_t,
}

/// `ib_schema_visitor_table_all_t`.
pub type ib_schema_visitor_table_all_t = Option<
    unsafe extern "C" fn(
        arg: *mut c_void,
        name: *const c_char,
        name_len: c_int,
    ) -> c_int,
>;
/// `ib_schema_visitor_table_t`.
pub type ib_schema_visitor_table_t = Option<
    unsafe extern "C" fn(
        arg: *mut c_void,
        name: *const c_char,
        tbl_fmt: ib_tbl_fmt_t,
        page_size: ib_ulint_t,
        n_cols: c_int,
        n_indexes: c_int,
    ) -> c_int,
>;
/// `ib_schema_visitor_table_col_t`.
pub type ib_schema_visitor_table_col_t = Option<
    unsafe extern "C" fn(
        arg: *mut c_void,
        name: *const c_char,
        col_type: ib_col_type_t,
        len: ib_ulint_t,
        attr: ib_col_attr_t,
    ) -> c_int,
>;
/// `ib_schema_visitor_index_t`.
pub type ib_schema_visitor_index_t = Option<
    unsafe extern "C" fn(
        arg: *mut c_void,
        name: *const c_char,
        clustered: ib_bool_t,
        unique: ib_bool_t,
        n_cols: c_int,
    ) -> c_int,
>;
/// `ib_schema_visitor_index_col_t`.
pub type ib_schema_visitor_index_col_t = Option<
    unsafe extern "C" fn(
        arg: *mut c_void,
        name: *const c_char,
        prefix_len: ib_ulint_t,
    ) -> c_int,
>;

/// `ib_schema_visitor_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ib_schema_visitor_t {
    /// Which callbacks are called.
    pub version: ib_schema_visitor_version_t,
    /// Table header.
    pub table: ib_schema_visitor_table_t,
    /// Each column.
    pub table_col: ib_schema_visitor_table_col_t,
    /// Each index.
    pub index: ib_schema_visitor_index_t,
    /// Each index column.
    pub index_col: ib_schema_visitor_index_col_t,
}

/// What an `ib_trx_t` points to.
pub struct ib_trx_struct {
    /// Shared with the cursors and index schemas that have it. The C caller
    /// may use them after it has ended the transaction, as with 1.0.6.
    pub(crate) trx: Arc<OwnTrx>,
}

/// A transaction and the runtime that its calls run on. They are in one `Arc`,
/// so that a call that has the transaction can borrow the runtime.
pub struct OwnTrx {
    pub(crate) trx: Trx,
    pub(crate) rt: Arc<ThreadRuntime>,
}

impl Deref for OwnTrx {
    type Target = Trx;

    fn deref(&self) -> &Trx {
        &self.trx
    }
}

/// What an `ib_crsr_t` points to.
pub struct ib_crsr_struct {
    pub(crate) cur: Cursor<'static>,
    /// The transaction that `cur` borrows. It must not go first.
    pub(crate) trx: Option<Arc<OwnTrx>>,
    /// The runtime that the calls run on.
    pub(crate) rt: Arc<ThreadRuntime>,
}

/// What an `ib_tpl_t` points to.
pub struct ib_tpl_struct {
    pub(crate) tpl: Tuple,
}

/// What an `ib_tbl_sch_t` points to: the schema and the index handles
/// given out by `ib_table_schema_add_index`, freed with it.
pub struct ib_tbl_sch_struct {
    pub(crate) schema: TableSchema,
    // Boxed: C holds pointers to the elements, which must not move.
    #[allow(clippy::vec_box)]
    pub(crate) indexes: Vec<Box<ib_idx_sch_struct>>,
}

/// What an `ib_idx_sch_t` points to.
pub enum ib_idx_sch_struct {
    /// An index of a table schema (`ib_table_schema_add_index`), owned by
    /// it and addressed by name.
    InTable {
        /// The owning table schema handle.
        table: *mut ib_tbl_sch_struct,
        /// Index name.
        name: String,
    },
    /// A definition on an existing table (`ib_index_schema_create`),
    /// with the transaction that created it, which `ib_index_create` uses.
    Standalone {
        /// The definition.
        schema: IndexSchema,
        /// The creating transaction.
        trx: Arc<OwnTrx>,
    },
}

/// Opaque handle types, as in `innodb.h`.
pub type ib_trx_t = *mut ib_trx_struct;
/// `ib_crsr_t`.
pub type ib_crsr_t = *mut ib_crsr_struct;
/// `ib_tpl_t`.
pub type ib_tpl_t = *mut ib_tpl_struct;
/// `ib_tbl_sch_t`.
pub type ib_tbl_sch_t = *mut ib_tbl_sch_struct;
/// `ib_idx_sch_t`.
pub type ib_idx_sch_t = *mut ib_idx_sch_struct;
