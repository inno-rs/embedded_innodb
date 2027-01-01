//! Rust tests of the C ABI: they call the exported `extern "C"`
//! functions exactly as C would.
//!
//! Tests that touch the process-wide state (`ib_init`, configuration,
//! logger, `ib_shutdown`) take [`SERIAL`]; the others only use their own
//! handles and run in parallel.

use std::{
    ffi::{CStr, c_char, c_int, c_ulong, c_void},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use innodb::{
    api::{Cursor, DbErr, Engine, TableId},
    buf::pool::{BufferPool, GetMode, LatchMode, vm_bench::PageId},
    os::is_own_thread,
};
use parking_lot::Mutex;

use crate::{state, *};

static SERIAL: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    // The variadic prototypes of the naked trampolines (variadic.rs).
    #[link_name = "ib_cfg_set"]
    fn cfg_set(name: *const c_char, ...) -> ib_err_t;
    #[link_name = "ib_exec_sql"]
    fn exec_sql(sql: *const c_char, n_args: ib_ulint_t, ...) -> ib_err_t;
    #[link_name = "ib_exec_ddl_sql"]
    fn exec_ddl_sql(sql: *const c_char, n_args: ib_ulint_t, ...) -> ib_err_t;
}

const SUCCESS: ib_err_t = DbErr::Success as i32;

fn code(e: DbErr) -> ib_err_t {
    e.as_i32()
}

#[test]
fn all_110_functions_are_exported() {
    // Taking the address of every entry point: this fails to compile if
    // one is missing. 106 from innodb.h, 4 from api0api.h.
    let fns: [usize; 110] = [
        ib_api_version as *const () as usize,
        ib_init as *const () as usize,
        ib_startup as *const () as usize,
        ib_shutdown as *const () as usize,
        ib_cfg_var_get_type as *const () as usize,
        ib_cfg_set as *const () as usize,
        ib_cfg_get as *const () as usize,
        ib_cfg_get_all as *const () as usize,
        ib_cfg_init as *const () as usize,
        ib_cfg_shutdown as *const () as usize,
        ib_trx_begin as *const () as usize,
        ib_trx_start as *const () as usize,
        ib_trx_state as *const () as usize,
        ib_trx_release as *const () as usize,
        ib_trx_commit as *const () as usize,
        ib_trx_rollback as *const () as usize,
        ib_savepoint_take as *const () as usize,
        ib_savepoint_release as *const () as usize,
        ib_savepoint_rollback as *const () as usize,
        ib_table_lock as *const () as usize,
        ib_table_schema_create as *const () as usize,
        ib_table_schema_add_col as *const () as usize,
        ib_table_schema_add_index as *const () as usize,
        ib_table_schema_delete as *const () as usize,
        ib_index_schema_create as *const () as usize,
        ib_index_schema_add_col as *const () as usize,
        ib_index_schema_set_clustered as *const () as usize,
        ib_index_schema_set_unique as *const () as usize,
        ib_index_schema_delete as *const () as usize,
        ib_table_create as *const () as usize,
        ib_table_rename as *const () as usize,
        ib_table_drop as *const () as usize,
        ib_table_truncate as *const () as usize,
        ib_table_get_id as *const () as usize,
        ib_index_create as *const () as usize,
        ib_index_drop as *const () as usize,
        ib_index_get_id as *const () as usize,
        ib_database_create as *const () as usize,
        ib_database_drop as *const () as usize,
        ib_schema_lock_shared as *const () as usize,
        ib_schema_lock_exclusive as *const () as usize,
        ib_schema_lock_is_exclusive as *const () as usize,
        ib_schema_lock_is_shared as *const () as usize,
        ib_schema_unlock as *const () as usize,
        ib_table_schema_visit as *const () as usize,
        ib_schema_tables_iterate as *const () as usize,
        ib_cursor_open_table as *const () as usize,
        ib_cursor_open_table_using_id as *const () as usize,
        ib_cursor_open_index_using_id as *const () as usize,
        ib_cursor_open_index_using_name as *const () as usize,
        ib_cursor_reset as *const () as usize,
        ib_cursor_close as *const () as usize,
        ib_cursor_insert_row as *const () as usize,
        ib_cursor_update_row as *const () as usize,
        ib_cursor_delete_row as *const () as usize,
        ib_cursor_read_row as *const () as usize,
        ib_cursor_prev as *const () as usize,
        ib_cursor_next as *const () as usize,
        ib_cursor_first as *const () as usize,
        ib_cursor_last as *const () as usize,
        ib_cursor_moveto as *const () as usize,
        ib_cursor_attach_trx as *const () as usize,
        ib_cursor_set_match_mode as *const () as usize,
        ib_cursor_set_simple_select as *const () as usize,
        ib_cursor_truncate as *const () as usize,
        ib_cursor_is_positioned as *const () as usize,
        ib_cursor_lock as *const () as usize,
        ib_cursor_set_lock_mode as *const () as usize,
        ib_cursor_set_cluster_access as *const () as usize,
        ib_cursor_stmt_begin as *const () as usize,
        ib_col_set_value as *const () as usize,
        ib_col_get_len as *const () as usize,
        ib_col_copy_value as *const () as usize,
        ib_col_get_value as *const () as usize,
        ib_col_get_meta as *const () as usize,
        ib_tuple_read_i8 as *const () as usize,
        ib_tuple_read_u8 as *const () as usize,
        ib_tuple_read_i16 as *const () as usize,
        ib_tuple_read_u16 as *const () as usize,
        ib_tuple_read_i32 as *const () as usize,
        ib_tuple_read_u32 as *const () as usize,
        ib_tuple_read_i64 as *const () as usize,
        ib_tuple_read_u64 as *const () as usize,
        ib_tuple_read_float as *const () as usize,
        ib_tuple_read_double as *const () as usize,
        ib_tuple_write_i8 as *const () as usize,
        ib_tuple_write_i16 as *const () as usize,
        ib_tuple_write_i32 as *const () as usize,
        ib_tuple_write_i64 as *const () as usize,
        ib_tuple_write_u8 as *const () as usize,
        ib_tuple_write_u16 as *const () as usize,
        ib_tuple_write_u32 as *const () as usize,
        ib_tuple_write_u64 as *const () as usize,
        ib_tuple_write_float as *const () as usize,
        ib_tuple_write_double as *const () as usize,
        ib_tuple_clear as *const () as usize,
        ib_tuple_get_cluster_key as *const () as usize,
        ib_tuple_copy as *const () as usize,
        ib_sec_search_tuple_create as *const () as usize,
        ib_sec_read_tuple_create as *const () as usize,
        ib_clust_search_tuple_create as *const () as usize,
        ib_clust_read_tuple_create as *const () as usize,
        ib_tuple_get_n_user_cols as *const () as usize,
        ib_tuple_get_n_cols as *const () as usize,
        ib_tuple_delete as *const () as usize,
        ib_logger_set as *const () as usize,
        ib_strerror as *const () as usize,
        ib_status_get_i64 as *const () as usize,
        ib_exec_sql as *const () as usize,
        ib_exec_ddl_sql as *const () as usize,
    ];
    let mut sorted = fns.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 110);
}

#[test]
fn extensions_are_exported_and_check_their_arguments() {
    let _serial = SERIAL.lock();
    // SAFETY: NULL or valid pointers; no engine is started.
    unsafe {
        let (mut trx, mut lsn) = (null_mut(), 0);
        let invalid = code(DbErr::InvalidInput);
        assert_eq!(ib_trx_begin_at_lsn(1, null_mut()), invalid);
        assert_ne!(ib_trx_begin_at_lsn(1, &mut trx), SUCCESS);
        assert!(trx.is_null());
        assert_eq!(ib_trx_commit_with_lsn(null_mut(), &mut lsn), invalid);
        assert_eq!(ib_lsn_readable(null_mut(), &mut lsn), invalid);
        assert_ne!(ib_lsn_readable(&mut lsn, &mut lsn), SUCCESS);
        assert_ne!(ib_history_set_retention(0), SUCCESS);
        assert_ne!(ib_history_trim(0), SUCCESS);
        let error = code(DbErr::Error);
        assert_eq!(ib_buffer_pool_resize(8 << 20), error);
        assert_eq!(ib_buffer_pool_limits(null_mut(), &mut lsn), invalid);
        assert_eq!(ib_buffer_pool_limits(&mut lsn, null_mut()), invalid);
        let mut max = 0;
        assert_eq!(ib_buffer_pool_limits(&mut lsn, &mut max), error);
    }
}

#[test]
fn version_and_strerror() {
    assert_eq!(ib_api_version(), 3 << 32);
    for e in DbErr::ALL {
        // SAFETY: ib_strerror returns a static C string.
        let s = unsafe { CStr::from_ptr(ib_strerror(e.as_i32())) };
        assert_eq!(s.to_str().unwrap(), e.message());
    }
    // SAFETY: as above.
    let s = unsafe { CStr::from_ptr(ib_strerror(-7)) };
    assert_eq!(s.to_bytes(), b"Unknown error");
}

#[test]
fn panics_do_not_unwind_into_c() {
    let r = state::guard("test", 5, || -> i32 { panic!("boom") });
    assert_eq!(r, 5);
    let r = state::err_guard("test", || panic!("boom"));
    assert_eq!(r, code(DbErr::Error));
}

static LOGGED: AtomicUsize = AtomicUsize::new(0);

// Stable Rust cannot define a variadic function; this logger ignores its
// arguments, so it is installed through a cast of its pointer.
unsafe extern "C" fn count_logger(
    _stream: ib_msg_stream_t,
    _fmt: *const c_char,
) -> c_int {
    LOGGED.fetch_add(1, Ordering::SeqCst);
    0
}

fn count_logger_ptr() -> ib_msg_log_t {
    let f: unsafe extern "C" fn(ib_msg_stream_t, *const c_char) -> c_int =
        count_logger;
    // SAFETY: the callee reads only its two named arguments.
    Some(unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(ib_msg_stream_t, *const c_char) -> c_int,
            unsafe extern "C" fn(ib_msg_stream_t, *const c_char, ...) -> c_int,
        >(f)
    })
}

#[test]
fn config_lifecycle() {
    let _g = SERIAL.lock();
    // SAFETY: every call below passes valid C strings and out-pointers of
    // the variable's C type.
    unsafe {
        // Before ib_init the configuration does not exist.
        assert_eq!(ib_shutdown(0), SUCCESS);
        assert_eq!(
            cfg_set(c"buffer_pool_size".as_ptr(), 1 << 24),
            code(DbErr::Error)
        );

        assert_eq!(ib_init(), SUCCESS);
        let mut t: ib_cfg_type_t = 99;
        assert_eq!(
            ib_cfg_var_get_type(c"log_group_home_dir".as_ptr(), &mut t),
            SUCCESS
        );
        assert_eq!(t, 3);
        assert_eq!(
            ib_cfg_var_get_type(c"nope".as_ptr(), &mut t),
            code(DbErr::NotFound)
        );
        assert_eq!(
            ib_cfg_var_get_type(null(), &mut t),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_cfg_var_get_type(c"version".as_ptr(), null_mut()),
            code(DbErr::InvalidInput)
        );

        // ulint
        let big: ib_ulint_t = 64 << 20;
        assert_eq!(cfg_set(c"buffer_pool_size".as_ptr(), big), SUCCESS);
        let mut v: c_ulong = 0;
        assert_eq!(
            ib_cfg_get(c"BUFFER_POOL_SIZE".as_ptr(), (&raw mut v).cast()),
            SUCCESS
        );
        assert_eq!(v, big);
        // ulong range
        assert_eq!(
            cfg_set(c"io_capacity".as_ptr(), 5 as c_ulong),
            code(DbErr::InvalidInput)
        );
        // bool
        assert_eq!(cfg_set(c"doublewrite".as_ptr(), IB_FALSE), SUCCESS);
        let mut b: ib_bool_t = 7;
        assert_eq!(
            ib_cfg_get(c"doublewrite".as_ptr(), (&raw mut b).cast()),
            SUCCESS
        );
        assert_eq!(b, IB_FALSE);
        // text: the pointer is stable while the value does not change
        assert_eq!(
            cfg_set(c"file_format".as_ptr(), c"Barracuda".as_ptr()),
            SUCCESS
        );
        let mut p1: *const c_char = null();
        let mut p2: *const c_char = null();
        assert_eq!(
            ib_cfg_get(c"file_format".as_ptr(), (&raw mut p1).cast()),
            SUCCESS
        );
        assert_eq!(
            ib_cfg_get(c"file_format".as_ptr(), (&raw mut p2).cast()),
            SUCCESS
        );
        assert_eq!(p1, p2);
        assert_eq!(CStr::from_ptr(p1).to_bytes(), b"Barracuda");
        assert_eq!(
            cfg_set(c"file_format".as_ptr(), null::<c_char>()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            cfg_set(c"file_format".as_ptr(), c"Zebra".as_ptr()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_cfg_get(c"version".as_ptr(), null_mut()),
            code(DbErr::InvalidInput)
        );
        // callback
        unsafe extern "C" fn hook() {}
        let f: unsafe extern "C" fn() = hook;
        assert_eq!(cfg_set(c"pre_rollback_hook".as_ptr(), f), SUCCESS);
        let mut cb: ib_cb_t = None;
        assert_eq!(
            ib_cfg_get(c"pre_rollback_hook".as_ptr(), (&raw mut cb).cast()),
            SUCCESS
        );
        assert_eq!(cb.map(|f| f as usize), Some(hook as *const () as usize));
        assert_eq!(
            cfg_set(c"pre_rollback_hook".as_ptr(), null::<c_void>()),
            SUCCESS
        );
        assert_eq!(
            ib_cfg_get(c"pre_rollback_hook".as_ptr(), (&raw mut cb).cast()),
            SUCCESS
        );
        assert!(cb.is_none());

        let mut names: *mut *const c_char = null_mut();
        let mut n = 0u32;
        assert_eq!(ib_cfg_get_all(&mut names, &mut n), SUCCESS);
        assert_eq!(n, 36);
        assert_eq!(CStr::from_ptr(*names.add(9)).to_bytes(), b"file_format");
        libc_free(names.cast());

        // The extensions, which are not among the names.
        let page_format = c"page_format".as_ptr();
        let mut text: *const c_char = null();
        for format in [c"prefix", c"truncated"] {
            assert_eq!(cfg_set(page_format, format.as_ptr()), SUCCESS);
            let r = ib_cfg_get(page_format, (&raw mut text).cast());
            assert_eq!(r, SUCCESS);
            assert_eq!(CStr::from_ptr(text), format);
        }
        assert_eq!(
            cfg_set(page_format, c"new".as_ptr()),
            code(DbErr::InvalidInput)
        );
        let kind = c"buffer_pool_impl".as_ptr();
        assert_eq!(cfg_set(kind, c"vmcache".as_ptr()), SUCCESS);
        let max = c"buffer_pool_size_max".as_ptr();
        assert_eq!(ib_cfg_get(max, (&raw mut v).cast()), SUCCESS);
        assert_eq!(v, big);
        assert_eq!(cfg_set(max, 2 * big), SUCCESS);
        assert_eq!(ib_cfg_get(max, (&raw mut v).cast()), SUCCESS);
        assert_eq!(v, 2 * big);
        let io = c"io_backend".as_ptr();
        assert_eq!(ib_cfg_get(io, (&raw mut text).cast()), SUCCESS);
        assert_eq!(CStr::from_ptr(text), c"std");
        assert_eq!(cfg_set(io, c"io_uring".as_ptr()), SUCCESS);
        assert_eq!(ib_cfg_get(io, (&raw mut text).cast()), SUCCESS);
        assert_eq!(CStr::from_ptr(text), c"io_uring");
        assert_eq!(cfg_set(io, c"uring".as_ptr()), code(DbErr::InvalidInput));

        // ib_cfg_init resets to the defaults.
        assert_eq!(ib_cfg_init(), SUCCESS);
        assert_eq!(
            ib_cfg_get(c"buffer_pool_size".as_ptr(), (&raw mut v).cast()),
            SUCCESS
        );
        assert_eq!(v, 8 << 20);

        // Startup: an unknown format is DB_UNSUPPORTED and logged.
        LOGGED.store(0, Ordering::SeqCst);
        ib_logger_set(count_logger_ptr(), null_mut());
        assert_eq!(ib_startup(c"Zebra".as_ptr()), code(DbErr::Unsupported));
        assert!(LOGGED.load(Ordering::SeqCst) >= 1);
        assert!(ib_trx_begin(2).is_null());
        assert_eq!(ib_trx_begin(17), null_mut());
        assert_eq!(exec_sql(c"x".as_ptr(), 0), code(DbErr::Unsupported));
        assert_eq!(
            exec_ddl_sql(c"x".as_ptr(), 2, 1 as c_int, 2 as c_int),
            code(DbErr::Unsupported)
        );
        assert_eq!(exec_sql(null(), 0), code(DbErr::InvalidInput));
        let mut i = 0i64;
        assert_eq!(
            ib_status_get_i64(c"nope".as_ptr(), &mut i),
            code(DbErr::NotFound)
        );
        assert_eq!(
            ib_status_get_i64(c"page_size".as_ptr(), &mut i),
            code(DbErr::Unsupported)
        );
        assert_eq!(ib_database_create(c"a/b".as_ptr()), IB_FALSE);
        assert_eq!(ib_database_drop(c"".as_ptr()), code(DbErr::InvalidInput));
        let mut id: ib_id_t = 9;
        // 1.0.6 does not check the name (a name without '/' is simply
        // not found); without a started engine the call is unsupported.
        assert_eq!(
            ib_table_truncate(c"x".as_ptr(), &mut id),
            code(DbErr::Unsupported)
        );
        assert_eq!(id, 0);
        assert_eq!(
            ib_table_get_id(c"db/t".as_ptr(), &mut id),
            code(DbErr::Unsupported)
        );
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"db/t".as_ptr(), null_mut(), &mut crsr),
            code(DbErr::Unsupported)
        );
        assert!(crsr.is_null());

        // Startup on files in a temporary directory.
        let dir = tempfile::tempdir().unwrap();
        let home =
            std::ffi::CString::new(format!("{}/", dir.path().display()))
                .unwrap();
        for var in [c"data_home_dir", c"log_group_home_dir"] {
            assert_eq!(cfg_set(var.as_ptr(), home.as_ptr()), SUCCESS);
        }
        assert_eq!(
            cfg_set(c"log_file_size".as_ptr(), (4 << 20) as c_ulong),
            SUCCESS
        );
        assert_eq!(ib_startup(null()), SUCCESS);
        assert_eq!(ib_startup(null()), code(DbErr::Error));
        assert_eq!(ib_status_get_i64(c"page_size".as_ptr(), &mut i), SUCCESS);
        assert_eq!(i, 16384);
        assert!(dir.path().join("ibdata1").exists());

        ib_logger_set(None, null_mut());
        assert_eq!(ib_shutdown(7), code(DbErr::InvalidInput));
        assert_eq!(ib_shutdown(0), SUCCESS);
        assert_eq!(
            cfg_set(c"buffer_pool_size".as_ptr(), big),
            code(DbErr::Error)
        );
    }
}

unsafe extern "C" {
    #[link_name = "free"]
    fn libc_free(p: *mut c_void);
}

/// `ib_buffer_pool_resize` while another one waits, and an `ib_shutdown`
/// that ends that one.
#[test]
fn a_shrink_meets_other_calls() {
    let _g = SERIAL.lock();
    const MB: u64 = 1 << 20;
    // SAFETY: it takes no pointers.
    let resize = |bytes| unsafe { ib_buffer_pool_resize(bytes) };
    let dir = tempfile::tempdir().unwrap();
    let home = format!("{}/", dir.path().display());
    let home = std::ffi::CString::new(home).unwrap();
    // SAFETY: valid C strings.
    unsafe {
        assert_eq!(ib_init(), SUCCESS);
        for var in [c"data_home_dir", c"log_group_home_dir"] {
            assert_eq!(cfg_set(var.as_ptr(), home.as_ptr()), SUCCESS);
        }
        let kind = c"buffer_pool_impl".as_ptr();
        assert_eq!(cfg_set(kind, c"vmcache".as_ptr()), SUCCESS);
        assert_eq!(ib_startup(null()), SUCCESS);
    }
    // Pages that nobody else needs. Of the 512, 192 would have to go.
    let (rt, engine) = state::current().unwrap();
    let stack = engine.srv().unwrap().stack.clone();
    let mut held = Vec::new();
    for page_no in 1000..1400 {
        let id = PageId { space_id: 0, page_no };
        let page = stack.pool.get(id, LatchMode::Shared, GetMode::Always);
        held.push(state::block_on(&rt, page).unwrap().unwrap());
    }
    let shrink = std::thread::spawn(move || resize(5 * MB));
    while resize(0) != code(DbErr::Fail) {
        std::thread::yield_now();
    }
    // SAFETY: no pointers.
    assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS);
    assert_eq!(shrink.join().unwrap(), code(DbErr::Interrupted));
    assert_eq!(resize(5 * MB), code(DbErr::Error));
}

/// A schema `test/t1 (c1 u32 PK, c2 varchar(10), c3 int8, c4 float)` with
/// a secondary index on c2, and a detached cursor on it.
unsafe fn fixture() -> (ib_tbl_sch_t, ib_crsr_t) {
    // SAFETY: valid arguments throughout.
    unsafe {
        let mut sch: ib_tbl_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_create(c"test/t1".as_ptr(), &mut sch, 1, 0),
            SUCCESS
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"c1".as_ptr(), 6, 2, 0, 4),
            SUCCESS
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"c2".as_ptr(), 1, 0, 0, 10),
            SUCCESS
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"c3".as_ptr(), 6, 0, 0, 1),
            SUCCESS
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"c4".as_ptr(), 9, 0, 0, 4),
            SUCCESS
        );
        let mut pk: ib_idx_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_add_index(sch, c"PRIMARY".as_ptr(), &mut pk),
            SUCCESS
        );
        assert_eq!(ib_index_schema_add_col(pk, c"c1".as_ptr(), 0), SUCCESS);
        assert_eq!(ib_index_schema_set_clustered(pk), SUCCESS);
        let mut sec: ib_idx_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_add_index(sch, c"sec".as_ptr(), &mut sec),
            SUCCESS
        );
        assert_eq!(ib_index_schema_add_col(sec, c"c2".as_ptr(), 0), SUCCESS);
        assert_eq!(ib_index_schema_set_unique(sec), SUCCESS);
        let cur = Cursor::detached(
            &Engine::detached(Default::default()),
            TableId(5),
            (*sch).schema.clone(),
        );
        let rt = state::current().unwrap().0;
        let crsr =
            Box::into_raw(Box::new(ib_crsr_struct { cur, trx: None, rt }));
        (sch, crsr)
    }
}

#[test]
fn schema_errors() {
    // Compressed tables depend on the configuration.
    let _g = SERIAL.lock();
    // SAFETY: valid or deliberately NULL arguments.
    unsafe {
        let mut sch: ib_tbl_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_create(c"t".as_ptr(), &mut sch, 1, 0),
            code(DbErr::DataMismatch)
        );
        assert!(sch.is_null());
        assert_eq!(
            ib_table_schema_create(c"d/t".as_ptr(), &mut sch, 3, 8),
            code(DbErr::Unsupported)
        );
        assert_eq!(
            ib_table_schema_create(c"d/t".as_ptr(), &mut sch, 9, 0),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_table_schema_create(null(), &mut sch, 1, 0),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_table_schema_create(c"d/t".as_ptr(), null_mut(), 1, 0),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_table_schema_add_col(null_mut(), c"c".as_ptr(), 6, 0, 0, 4),
            code(DbErr::InvalidInput)
        );

        let (sch, crsr) = fixture();
        assert_eq!(
            ib_table_schema_add_col(sch, c"C2".as_ptr(), 1, 0, 0, 3),
            code(DbErr::DuplicateKey)
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"x".as_ptr(), 9, 0, 0, 8),
            code(DbErr::Error)
        );
        assert_eq!(
            ib_table_schema_add_col(sch, c"x".as_ptr(), 77, 0, 0, 8),
            code(DbErr::InvalidInput)
        );
        let mut idx: ib_idx_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_add_index(
                sch,
                c"gen_clust_index".as_ptr(),
                &mut idx
            ),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_table_schema_add_index(sch, c"x".as_ptr(), &mut idx),
            SUCCESS
        );
        assert_eq!(
            ib_index_schema_add_col(idx, c"c3".as_ptr(), 2),
            code(DbErr::SchemaError)
        );
        assert_eq!(
            ib_index_schema_add_col(idx, c"zz".as_ptr(), 0),
            code(DbErr::NotFound)
        );
        // An index of a table schema: delete is a no-op, create has no
        // transaction.
        ib_index_schema_delete(idx);
        let mut iid: ib_id_t = 0;
        assert_eq!(
            ib_index_create(idx, &mut iid),
            code(DbErr::SchemaNotLocked)
        );
        assert_eq!(ib_index_schema_add_col(idx, c"c2".as_ptr(), 0), SUCCESS);
        assert_eq!(
            ib_index_schema_set_clustered(null_mut()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_table_create(null_mut(), sch, &mut iid),
            code(DbErr::InvalidInput)
        );
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        ib_table_schema_delete(sch);
        ib_table_schema_delete(null_mut());
    }
}

#[test]
fn tuples() {
    let _serial = SERIAL.lock();
    // SAFETY: handles from the fixture; buffers sized as passed.
    unsafe {
        let (sch, crsr) = fixture();
        let row = ib_clust_read_tuple_create(crsr);
        assert_eq!(ib_tuple_get_n_user_cols(row), 4);
        assert_eq!(ib_tuple_get_n_cols(row), 7);

        assert_eq!(ib_tuple_write_u32(row, 0, 0xFFFF_FFFF), SUCCESS);
        let mut u = 0u32;
        assert_eq!(ib_tuple_read_u32(row, 0, &mut u), SUCCESS);
        assert_eq!(u, 0xFFFF_FFFF);
        assert_eq!(ib_tuple_write_u32(row, -1, 1), code(DbErr::InvalidInput));
        assert_eq!(ib_tuple_write_u32(row, 99, 1), code(DbErr::InvalidInput));
        assert_eq!(ib_tuple_write_i8(row, 2, -3), SUCCESS);
        let mut i = 0i8;
        assert_eq!(ib_tuple_read_i8(row, 2, &mut i), SUCCESS);
        assert_eq!(i, -3);
        assert_eq!(
            ib_tuple_read_u8(row, 2, null_mut()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(ib_tuple_write_float(row, 3, 1.25), SUCCESS);
        let mut f = 0f32;
        assert_eq!(ib_tuple_read_float(row, 3, &mut f), SUCCESS);
        assert_eq!(f, 1.25);
        let mut d = 0f64;
        assert_eq!(
            ib_tuple_read_double(row, 3, &mut d),
            code(DbErr::DataMismatch)
        );

        // INT in host order through ib_col_set_value; the stored bytes are
        // big-endian with the sign bit flipped for UNSIGNED.
        let v: u32 = 1;
        assert_eq!(
            ib_col_set_value(row, 0, (&raw const v).cast(), 4),
            SUCCESS
        );
        let p = ib_col_get_value(row, 0).cast::<u8>();
        assert_eq!(std::slice::from_raw_parts(p, 4), &[0x80, 0, 0, 1]);
        assert_eq!(
            ib_col_set_value(row, 0, (&raw const v).cast(), 2),
            code(DbErr::DataMismatch)
        );
        let mut out = 0u32;
        assert_eq!(ib_col_copy_value(row, 0, (&raw mut out).cast(), 4), 4);
        assert_eq!(out, 1);
        assert_eq!(ib_col_copy_value(row, 0, (&raw mut out).cast(), 2), 0);
        assert_eq!(
            ib_col_set_value(row, 1, null(), 3),
            code(DbErr::InvalidInput)
        );
        assert_eq!(ib_col_set_value(row, 1, c"".as_ptr().cast(), 0), SUCCESS);
        assert_eq!(ib_col_get_len(row, 1), 0);
        // A column can be set to a part of its own value, and the pointer to
        // it stays valid while other columns change.
        let s = c"abcdef".as_ptr();
        assert_eq!(ib_col_set_value(row, 1, s.cast(), 6), SUCCESS);
        let p = ib_col_get_value(row, 1).cast::<u8>();
        assert_eq!(ib_col_set_value(row, 1, p.add(2).cast(), 3), SUCCESS);
        let p = ib_col_get_value(row, 1).cast::<u8>();
        assert_eq!(
            ib_col_set_value(row, 0, (&raw const v).cast(), 4),
            SUCCESS
        );
        assert_eq!(std::slice::from_raw_parts(p, 3), b"cde");
        // Also to the value of another one, which is in the tuple itself.
        let p = ib_col_get_value(row, 3);
        assert_eq!(ib_col_set_value(row, 0, p, 4), SUCCESS);
        assert_eq!(ib_tuple_read_u32(row, 0, &mut u), SUCCESS);
        assert_eq!(u, 1.25f32.to_bits());
        assert_eq!(ib_col_get_len(row, 99), IB_SQL_NULL);
        assert!(ib_col_get_value(row, 99).is_null());

        let mut m = std::mem::zeroed::<ib_col_meta_t>();
        assert_eq!(ib_col_get_meta(row, 1, &mut m), 3);
        assert_eq!((m.type_, m.type_len), (1, 10));
        assert_eq!(ib_col_get_meta(row, 4, &mut m), IB_SQL_NULL);
        assert_eq!((m.type_, m.attr, m.type_len), (8, 1, 6));
        assert!(m.charset.is_null());

        let same = ib_tuple_clear(row);
        assert_eq!(same, row);
        assert_eq!(ib_col_get_len(row, 0), IB_SQL_NULL);
        assert!(ib_tuple_clear(null_mut()).is_null());

        // Secondary unique index on c2: search tuple holds c2 only.
        let mut sec: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_index_using_name(crsr, c"SEC".as_ptr(), &mut sec),
            SUCCESS
        );
        let skey = ib_sec_search_tuple_create(sec);
        assert_eq!(ib_tuple_get_n_cols(skey), 1);
        let srow = ib_sec_read_tuple_create(sec);
        assert_eq!(ib_tuple_get_n_cols(srow), 2);
        let mut ckey: ib_tpl_t = null_mut();
        // The clustered key cannot come from a clustered tuple.
        let ckey_src = ib_clust_search_tuple_create(crsr);
        assert_eq!(
            ib_tuple_get_cluster_key(crsr, &mut ckey, ckey_src),
            code(DbErr::Error)
        );
        assert_eq!(ib_tuple_get_cluster_key(crsr, &mut ckey, skey), SUCCESS);
        assert_eq!(ib_tuple_get_n_cols(ckey), 1);
        assert_eq!(ib_tuple_copy(ckey, ckey_src), SUCCESS);
        assert_eq!(ib_tuple_copy(ckey, skey), code(DbErr::DataMismatch));
        assert_eq!(ib_tuple_copy(ckey, ckey), SUCCESS);

        // Cursor state and row operations.
        assert_eq!(ib_cursor_is_positioned(crsr), IB_FALSE);
        assert_eq!(ib_cursor_is_positioned(null_mut()), IB_FALSE);
        ib_cursor_set_match_mode(crsr, 2);
        ib_cursor_set_match_mode(crsr, 42);
        ib_cursor_set_simple_select(crsr);
        ib_cursor_set_cluster_access(sec);
        ib_cursor_stmt_begin(null_mut());
        assert_eq!(ib_cursor_insert_row(crsr, row), code(DbErr::Error));
        assert_eq!(ib_cursor_update_row(sec, srow, srow), code(DbErr::Error));
        assert_eq!(ib_cursor_reset(crsr), SUCCESS);
        // A test-hook cursor has no storage behind it.
        assert_eq!(ib_cursor_next(crsr), code(DbErr::Unsupported));
        let mut res: c_int = 0;
        assert_eq!(
            ib_cursor_moveto(crsr, row, 2, &mut res),
            code(DbErr::DataMismatch)
        );
        assert_eq!(
            ib_cursor_moveto(crsr, ckey_src, 2, &mut res),
            code(DbErr::Unsupported)
        );
        assert_eq!(
            ib_cursor_moveto(crsr, ckey_src, 9, &mut res),
            code(DbErr::InvalidInput)
        );
        assert_eq!(ib_cursor_lock(crsr, 1), code(DbErr::Error));
        let mut tid: ib_id_t = 1;
        let mut tmp = sec;
        assert_eq!(ib_cursor_truncate(&mut tmp, &mut tid), code(DbErr::Error));
        assert!(tmp.is_null());
        assert_eq!(tid, 0);

        for t in [row, skey, srow, ckey, ckey_src] {
            ib_tuple_delete(t);
        }
        ib_tuple_delete(null_mut());
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        ib_table_schema_delete(sch);
    }
}

#[test]
fn null_handles() {
    // SAFETY: NULL handles are accepted everywhere.
    unsafe {
        assert_eq!(ib_trx_state(null_mut()), 0);
        assert_eq!(ib_trx_release(null_mut()), code(DbErr::InvalidInput));
        assert_eq!(ib_trx_rollback(null_mut()), code(DbErr::InvalidInput));
        assert_eq!(ib_trx_start(null_mut(), 0), code(DbErr::InvalidInput));
        assert_eq!(ib_schema_lock_is_shared(null_mut()), IB_FALSE);
        assert_eq!(ib_schema_lock_is_exclusive(null_mut()), IB_FALSE);
        assert_eq!(ib_schema_unlock(null_mut()), code(DbErr::InvalidInput));
        assert_eq!(ib_table_lock(null_mut(), 1, 0), code(DbErr::InvalidInput));
        assert_eq!(
            ib_savepoint_release(null_mut(), null(), 0),
            code(DbErr::InvalidInput)
        );
        ib_savepoint_take(null_mut(), null(), 0);
        ib_cursor_attach_trx(null_mut(), null_mut());
        assert_eq!(
            ib_table_drop(null_mut(), c"a/b".as_ptr()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(
            ib_schema_tables_iterate(null_mut(), None, null_mut()),
            code(DbErr::InvalidInput)
        );
        assert!(ib_sec_read_tuple_create(null_mut()).is_null());
        assert_eq!(
            ib_tuple_read_u64(null_mut(), 0, null_mut()),
            code(DbErr::InvalidInput)
        );
        assert_eq!(ib_col_copy_value(null_mut(), 0, null_mut(), 0), 0);
        let mut c: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_truncate(&mut c, null_mut()),
            code(DbErr::InvalidInput)
        );
    }
}

/// Sets the files of the next start.
fn set_dir(dir: &str) {
    let dir = std::ffi::CString::new(dir).unwrap();
    // SAFETY: valid arguments throughout.
    unsafe {
        for var in [c"data_home_dir", c"log_group_home_dir"] {
            assert_eq!(cfg_set(var.as_ptr(), dir.as_ptr()), SUCCESS);
        }
        assert_eq!(
            cfg_set(c"log_file_size".as_ptr(), (4 << 20) as c_ulong),
            SUCCESS
        );
    }
}

/// The status variable `name`.
fn status(name: &CStr) -> i64 {
    let mut v = 0;
    // SAFETY: valid arguments.
    let e = unsafe { ib_status_get_i64(name.as_ptr(), &mut v) };
    assert_eq!(e, SUCCESS);
    v
}

/// `autoextend_increment` and `max_dirty_pages_pct` count at once.
#[test]
fn settings_work_while_the_engine_runs() {
    let _serial = SERIAL.lock();
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        assert_eq!(ib_init(), SUCCESS);
        set_dir(&format!("{}/", dir.path().display()));
        let file = c"ibdata1:10M:autoextend";
        assert_eq!(
            cfg_set(c"data_file_path".as_ptr(), file.as_ptr()),
            SUCCESS
        );
        // The table goes into `ibdata1`.
        assert_eq!(cfg_set(c"file_per_table".as_ptr(), IB_FALSE), SUCCESS);
        let set = |name: &CStr, v: c_ulong| {
            assert_eq!(cfg_set(name.as_ptr(), v), SUCCESS);
        };
        set(c"autoextend_increment", 1);
        set(c"max_dirty_pages_pct", 100);
        assert_eq!(ib_startup(null()), SUCCESS);
        assert_eq!(ib_database_create(c"test".as_ptr()), IB_TRUE);
        let mut sch: ib_tbl_sch_t = null_mut();
        let mut pk: ib_idx_sch_t = null_mut();
        let mut id: ib_id_t = 0;
        let (t, c1, c2) = (c"test/t".as_ptr(), c"c1".as_ptr(), c"c2".as_ptr());
        let trx = ib_trx_begin(2);
        for e in [
            ib_table_schema_create(t, &mut sch, 1, 0),
            ib_table_schema_add_col(sch, c1, 6, 2, 0, 4),
            ib_table_schema_add_col(sch, c2, 4, 0, 0, 7000),
            ib_table_schema_add_index(sch, c"PRIMARY".as_ptr(), &mut pk),
            ib_index_schema_add_col(pk, c1, 0),
            ib_index_schema_set_clustered(pk),
            ib_schema_lock_exclusive(trx),
            ib_table_create(trx, sch, &mut id),
            ib_trx_commit(trx),
        ] {
            assert_eq!(e, SUCCESS);
        }
        ib_table_schema_delete(sch);

        let mut n = 0;
        // The rows are short enough to stay in their leaves in each page format.
        // Then new pages come from splits, which look for free extents first.
        // The pages of long values take extents without that, and the next split
        // could have to make the file longer twice.
        let row = [b'x'; 3000];
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(ib_cursor_open_table(t, trx, &mut crsr), SUCCESS);
        assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        // Inserts rows until `ibdata1` grows, and returns by how many MiB.
        let mut growth = || {
            let ibdata1 = dir.path().join("ibdata1");
            let size = || std::fs::metadata(&ibdata1).unwrap().len();
            let old = size();
            while size() == old {
                n += 1;
                assert!(n < 10_000, "ibdata1 doesn't grow");
                assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
                let v = row.as_ptr().cast();
                assert_eq!(ib_col_set_value(tpl, 1, v, 3000), SUCCESS);
                assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
            }
            (size() - old) >> 20
        };
        assert_eq!([growth(), growth()], [1, 1]);
        set(c"autoextend_increment", 3);
        assert_eq!([growth(), growth()], [3, 3]);
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);

        let limit = status(c"buffer_pool_total_pages") / 100;
        let dirty = || status(c"buffer_pool_dirty_pages");
        let second = std::time::Duration::from_secs(1);
        std::thread::sleep(2 * second);
        assert!(dirty() > 4 * limit, "{} dirty pages", dirty());
        set(c"max_dirty_pages_pct", 1);
        let end = std::time::Instant::now() + 20 * second;
        while dirty() > limit {
            assert!(std::time::Instant::now() < end, "{} dirty", dirty());
            std::thread::sleep(second / 10);
        }
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// The status variables about lock waits. As in 1.0.6, their times are
/// milliseconds, although their names say seconds.
#[test]
fn lock_waits_are_counted() {
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let ms = std::time::Duration::from_millis;
    assert_eq!(status(c"lock_row_waits"), 0);
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let (trx, crsr, tpl) = open_and_insert();
        let mut n = 0;
        assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
        let other = std::thread::spawn(move || insert_one(n));
        while status(c"lock_row_waiting") == 0 {
            std::thread::sleep(ms(1));
        }
        std::thread::sleep(ms(300));
        assert_eq!(status(c"lock_row_waits"), 1);
        assert_eq!(status(c"lock_total_wait_time_in_secs"), 0);
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_rollback(trx), SUCCESS);
        assert_eq!(other.join().unwrap(), SUCCESS);
        // The insert can have to wait again until the rollback has ended.
        let waits = status(c"lock_row_waits");
        assert!((1..=2).contains(&waits), "{waits}");
        assert_eq!(status(c"lock_row_waiting"), 0);
        let total = status(c"lock_total_wait_time_in_secs");
        assert_eq!(status(c"lock_wait_time_avg_in_secs"), total / waits);
        for t in [total, status(c"lock_max_wait_time_in_secs")] {
            assert!((300..60_000).contains(&t), "{t}");
        }
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// A second `ib_startup` while the first one runs is refused, also for
/// another database (tables G1). The callback of the first one makes it, as
/// it runs in the middle of the start of an existing database.
#[test]
fn startup_during_a_startup_is_refused() {
    static SECOND: AtomicUsize = AtomicUsize::new(0);
    static OTHER: Mutex<String> = Mutex::new(String::new());
    unsafe extern "C" fn start_other() {
        let r = std::thread::spawn(|| {
            set_dir(&OTHER.lock());
            // SAFETY: NULL is a valid format.
            unsafe { ib_startup(null()) }
        });
        SECOND.store(r.join().unwrap() as usize, Ordering::SeqCst);
    }
    let _serial = SERIAL.lock();
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let [dir, other] =
        dirs.each_ref().map(|d| format!("{}/", d.path().display()));
    *OTHER.lock() = other;
    // SAFETY: valid arguments throughout.
    unsafe {
        assert_eq!(ib_init(), SUCCESS);
        set_dir(&dir);
        assert_eq!(ib_startup(null()), SUCCESS);
        assert_eq!(ib_shutdown(0), SUCCESS);

        assert_eq!(ib_init(), SUCCESS);
        set_dir(&dir);
        let hook: unsafe extern "C" fn() = start_other;
        assert_eq!(cfg_set(c"pre_rollback_hook".as_ptr(), hook), SUCCESS);
        assert_eq!(ib_startup(null()), SUCCESS);
        assert_eq!(SECOND.load(Ordering::SeqCst), code(DbErr::Error) as usize);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// `ib_shutdown` while `ib_startup` runs is refused (tables G2). The engine
/// works afterwards.
#[test]
fn shutdown_during_a_startup_is_refused() {
    static DOWN: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn shut_down() {
        // SAFETY: no arguments that point to anything.
        let r = std::thread::spawn(|| unsafe { ib_shutdown(0) });
        DOWN.store(r.join().unwrap() as usize, Ordering::SeqCst);
    }
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    let home = format!("{}/", dir.path().display());
    // SAFETY: valid arguments throughout.
    unsafe {
        assert_eq!(ib_shutdown(0), SUCCESS);
        assert_eq!(ib_init(), SUCCESS);
        set_dir(&home);
        let hook: unsafe extern "C" fn() = shut_down;
        assert_eq!(cfg_set(c"pre_rollback_hook".as_ptr(), hook), SUCCESS);
        assert_eq!(ib_startup(null()), SUCCESS);
        assert_eq!(DOWN.load(Ordering::SeqCst), code(DbErr::Error) as usize);
        assert_eq!(insert_one(1), SUCCESS);
        assert_eq!(all_rows(), [1]);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// Handles that are used after `ib_shutdown`, and after the next
/// `ib_startup` (tables G4). They get errors, closing them works, and
/// nothing of it reaches the files or the new engine.
#[test]
fn handles_outlive_the_engine() {
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    let home = format!("{}/", dir.path().display());
    let files = || {
        let mut files: Vec<_> = walk(dir.path())
            .into_iter()
            .map(|f| (std::fs::read(&f).unwrap(), f))
            .collect();
        files.sort_by(|a, b| a.1.cmp(&b.1));
        files
    };
    // SAFETY: valid arguments; each handle is freed once.
    unsafe {
        assert_eq!(insert_one(1), SUCCESS);
        let handles = [(); 2].map(|()| open_and_insert());
        assert_eq!(ib_shutdown(0), SUCCESS);
        let before = files();
        use_old_handles(handles[0], false);
        assert!(files() == before, "a file has changed");

        assert_eq!(ib_init(), SUCCESS);
        set_dir(&home);
        assert_eq!(ib_startup(null()), SUCCESS);
        use_old_handles(handles[1], true);
        assert_eq!(all_rows(), [1]);
        assert_eq!(insert_one(2), SUCCESS);
        assert_eq!(all_rows(), [1, 2]);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// All files below `dir`.
fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// A transaction, a cursor on `test/t` and a tuple. The transaction has
/// inserted a row of its own and is open.
unsafe fn open_and_insert() -> (ib_trx_t, ib_crsr_t, ib_tpl_t) {
    static NEXT: AtomicUsize = AtomicUsize::new(100);
    let n = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"test/t".as_ptr(), trx, &mut crsr),
            SUCCESS
        );
        assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
        assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        (trx, crsr, tpl)
    }
}

/// Reads, writes and commits with handles whose engine is gone.
/// `running` says whether another engine runs.
unsafe fn use_old_handles(
    (trx, crsr, tpl): (ib_trx_t, ib_crsr_t, ib_tpl_t),
    running: bool,
) {
    let error = code(DbErr::Error);
    // SAFETY: the handles are live, and freed here.
    unsafe {
        assert_eq!(ib_cursor_first(crsr), error);
        assert_eq!(ib_tuple_write_u32(tpl, 0, 7), SUCCESS);
        assert_eq!(ib_cursor_insert_row(crsr, tpl), error);
        let mut new: ib_crsr_t = null_mut();
        let t = c"test/t".as_ptr();
        assert_ne!(ib_cursor_open_table(t, trx, &mut new), SUCCESS);
        if running {
            // A cursor of the new engine with the old transaction.
            assert_eq!(ib_cursor_open_table(t, null_mut(), &mut new), SUCCESS);
            ib_cursor_attach_trx(new, trx);
            assert_eq!(ib_cursor_insert_row(new, tpl), error);
            assert_eq!(ib_cursor_close(new), SUCCESS);
        }
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), error);
        ib_tuple_delete(tpl);
    }
}

/// Inserts a row into `test/t` and commits.
unsafe fn insert_one(n: u32) -> ib_err_t {
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"test/t".as_ptr(), trx, &mut crsr),
            SUCCESS
        );
        assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
        assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        ib_trx_commit(trx)
    }
}

/// The rows of `test/t`.
unsafe fn all_rows() -> Vec<u32> {
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"test/t".as_ptr(), trx, &mut crsr),
            SUCCESS
        );
        let tpl = ib_clust_read_tuple_create(crsr);
        let mut rows = Vec::new();
        let mut err = ib_cursor_first(crsr);
        while err == SUCCESS {
            assert_eq!(ib_cursor_read_row(crsr, tpl), SUCCESS);
            let mut v = 0u32;
            assert_eq!(ib_tuple_read_u32(tpl, 0, &mut v), SUCCESS);
            rows.push(v);
            err = ib_cursor_next(crsr);
        }
        assert_eq!(err, code(DbErr::EndOfIndex));
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        rows
    }
}

/// Starts the engine on a new directory, with the table
/// `test/t (c1 INT UNSIGNED PRIMARY KEY)`.
fn start_with_table() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        assert_eq!(ib_init(), SUCCESS);
        let home =
            std::ffi::CString::new(format!("{}/", dir.path().display()))
                .unwrap();
        for var in [c"data_home_dir", c"log_group_home_dir"] {
            assert_eq!(cfg_set(var.as_ptr(), home.as_ptr()), SUCCESS);
        }
        assert_eq!(
            cfg_set(c"log_file_size".as_ptr(), (4 << 20) as c_ulong),
            SUCCESS
        );
        assert_eq!(ib_startup(c"Barracuda".as_ptr()), SUCCESS);
        assert_eq!(ib_database_create(c"test".as_ptr()), IB_TRUE);

        let mut sch: ib_tbl_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_create(c"test/t".as_ptr(), &mut sch, 1, 0),
            SUCCESS
        );
        for col in [c"c1", c"c2"] {
            let added = ib_table_schema_add_col(sch, col.as_ptr(), 6, 2, 0, 4);
            assert_eq!(added, SUCCESS);
        }
        let mut pk: ib_idx_sch_t = null_mut();
        assert_eq!(
            ib_table_schema_add_index(sch, c"PRIMARY".as_ptr(), &mut pk),
            SUCCESS
        );
        assert_eq!(ib_index_schema_add_col(pk, c"c1".as_ptr(), 0), SUCCESS);
        assert_eq!(ib_index_schema_set_clustered(pk), SUCCESS);
        let trx = ib_trx_begin(2);
        assert!(!trx.is_null());
        assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
        let mut id: ib_id_t = 0;
        assert_eq!(ib_table_create(trx, sch, &mut id), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        ib_table_schema_delete(sch);
    }
    dir
}

/// A scan with `force_recovery` comes to a row whose key is damaged, the last
/// one of its page (`up`) or the first, and the next page has to be read. It
/// goes on there and finds all rows.
fn a_scan_passes_a_wrong_key(up: bool) {
    const ROWS: u32 = 3000;
    /// The second column of row `n`.
    fn mark(n: u32) -> u32 {
        0xABCD_0000 + n
    }
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        let name = c"test/t".as_ptr();
        assert_eq!(ib_cursor_open_table(name, trx, &mut crsr), SUCCESS);
        assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        for n in 0..ROWS {
            assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
            assert_eq!(ib_tuple_write_u32(tpl, 1, mark(n)), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        }
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }

    let files = walk(dir.path()).into_iter();
    let mut damaged = 0;
    for path in files.filter(|p| p.extension().is_some_and(|e| e == "ibd")) {
        let mut data = std::fs::read(&path).unwrap();
        for page in data.chunks_mut(16 << 10) {
            // The type of an index page, and the level of a leaf.
            if page[24..26] != 17855u16.to_be_bytes() || page[64..66] != [0, 0]
            {
                continue;
            }
            // The columns have a sign, whose bit is stored inverted. The
            // transaction id and the roll pointer are in between.
            let at = |n: u32| {
                let [key, mark] =
                    [n, mark(n)].map(|v| (v ^ (1 << 31)).to_be_bytes());
                (94..page.len() - 21).find(|&i| {
                    page[i..i + 4] == key && page[i + 17..i + 21] == mark
                })
            };
            let found: Vec<_> = (0..ROWS).filter_map(at).collect();
            if at(0).is_none() && at(ROWS - 1).is_none() && damaged == 0 {
                let i = if up { found[found.len() - 1] } else { found[0] };
                page[i..i + 4].fill(0xFF);
                damaged += 1;
            }
        }
        std::fs::write(&path, data).unwrap();
    }
    assert_eq!(damaged, 1);

    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        assert_eq!(ib_init(), SUCCESS);
        let home = format!("{}/", dir.path().display());
        let home = std::ffi::CString::new(home).unwrap();
        for var in [c"data_home_dir", c"log_group_home_dir"] {
            assert_eq!(cfg_set(var.as_ptr(), home.as_ptr()), SUCCESS);
        }
        let size = (4 << 20) as c_ulong;
        assert_eq!(cfg_set(c"log_file_size".as_ptr(), size), SUCCESS);
        let level = c"force_recovery".as_ptr();
        assert_eq!(cfg_set(level, 1 as c_ulong), SUCCESS);
        assert_eq!(ib_startup(c"Barracuda".as_ptr()), SUCCESS);
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        let name = c"test/t".as_ptr();
        assert_eq!(ib_cursor_open_table(name, trx, &mut crsr), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        let mut rows = Vec::new();
        let mut err =
            if up { ib_cursor_first(crsr) } else { ib_cursor_last(crsr) };
        while err == SUCCESS {
            assert_eq!(ib_cursor_read_row(crsr, tpl), SUCCESS);
            let mut v = 0u32;
            assert_eq!(ib_tuple_read_u32(tpl, 1, &mut v), SUCCESS);
            rows.push(v);
            assert!(rows.len() <= ROWS as usize, "rows come again");
            err = if up { ib_cursor_next(crsr) } else { ib_cursor_prev(crsr) };
        }
        assert_eq!(err, code(DbErr::EndOfIndex));
        if !up {
            rows.reverse();
        }
        assert_eq!(rows.len(), ROWS as usize);
        assert!(rows.into_iter().eq((0..ROWS).map(mark)));
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

#[test]
fn a_scan_forward_passes_a_wrong_key() {
    a_scan_passes_a_wrong_key(true);
}

#[test]
fn a_scan_backward_passes_a_wrong_key() {
    a_scan_passes_a_wrong_key(false);
}

/// If a change fails after its undo record is written, the call undoes it, and
/// the transaction goes on.
#[test]
fn a_failed_change_is_undone() {
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let (trx, crsr, tpl) = open_and_insert();
        // The short way needs a root that isn't a leaf.
        for v in 1_000..3_000 {
            assert_eq!(ib_tuple_write_u32(tpl, 0, v), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        }
        assert_eq!(ib_tuple_write_u32(tpl, 0, 5_000), SUCCESS);
        assert_eq!(ib_tuple_write_u32(tpl, 1, 1), SUCCESS);
        innodb::tests::plant_change_fails(true);
        let failed = ib_cursor_insert_row(crsr, tpl);
        innodb::tests::plant_change_fails(false);
        assert_eq!(failed, code(DbErr::Corruption));
        // The row isn't there, so it isn't a duplicate now.
        assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        let duplicate = code(DbErr::DuplicateKey);
        assert_eq!(ib_cursor_insert_row(crsr, tpl), duplicate);

        // The same for an update and a delete of that row.
        assert_eq!(ib_cursor_set_lock_mode(crsr, 3), SUCCESS);
        let key = ib_clust_search_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(key, 0, 5_000), SUCCESS);
        let mut res = 1;
        assert_eq!(ib_cursor_moveto(crsr, key, 2, &mut res), SUCCESS);
        assert_eq!(res, 0);
        let new = ib_clust_read_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(new, 0, 5_000), SUCCESS);
        assert_eq!(ib_tuple_write_u32(new, 1, 2), SUCCESS);
        let update = || ib_cursor_update_row(crsr, tpl, new);
        let delete = || ib_cursor_delete_row(crsr);
        // The first one gets the transaction its undo log for updates.
        assert_eq!(update(), SUCCESS);
        // A call that finds the log buffer half full takes the ordinary way,
        // which starts to write it. The next one doesn't.
        innodb::tests::plant_change_fails(true);
        let failed = [update(), update()].contains(&code(DbErr::Corruption));
        let failed_delete = delete();
        innodb::tests::plant_change_fails(false);
        assert!(failed);
        assert_eq!(failed_delete, code(DbErr::Corruption));
        assert_eq!([update(), delete()], [SUCCESS; 2]);
        assert_eq!(delete(), code(DbErr::RecordNotFound));
        ib_tuple_delete(key);
        ib_tuple_delete(new);
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// `ib_cursor_reset` keeps the cursor's position, as 1.0.6's
/// `row_prebuilt_reset` does: `ib_perf1` copies a table in batches, one
/// transaction each, with a cursor that it resets and re-attaches between
/// batches and never repositions.
#[test]
fn cursor_reset_keeps_position() {
    const ROWS: u32 = 250;
    const BATCH: u32 = 100;
    let _serial = SERIAL.lock();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let _dir = start_with_table();

        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"test/t".as_ptr(), trx, &mut crsr),
            SUCCESS
        );
        assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
        let tpl = ib_clust_read_tuple_create(crsr);
        for i in 0..ROWS {
            assert_eq!(ib_tuple_write_u32(tpl, 0, i), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        }
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);

        // Read it back in batches, as ib_perf1's copy_table does.
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table(c"test/t".as_ptr(), null_mut(), &mut crsr),
            SUCCESS
        );
        let tpl = ib_clust_read_tuple_create(crsr);
        let mut seen = Vec::new();
        let mut positioned = false;
        let mut done = false;
        while !done {
            let trx = ib_trx_begin(2);
            ib_cursor_attach_trx(crsr, trx);
            assert_eq!(ib_cursor_lock(crsr, 0), SUCCESS);
            if !positioned {
                assert_eq!(ib_cursor_first(crsr), SUCCESS);
                positioned = true;
            }
            for _ in 0..BATCH {
                assert_eq!(ib_cursor_read_row(crsr, tpl), SUCCESS);
                let mut v = 0u32;
                assert_eq!(ib_tuple_read_u32(tpl, 0, &mut v), SUCCESS);
                seen.push(v);
                let err = ib_cursor_next(crsr);
                if err == code(DbErr::EndOfIndex) {
                    done = true;
                    break;
                }
                assert_eq!(err, SUCCESS);
            }
            assert_eq!(ib_cursor_reset(crsr), SUCCESS);
            assert_eq!(ib_trx_commit(trx), SUCCESS);
        }
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(seen, (0..ROWS).collect::<Vec<_>>());
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// A row's and an index's life through the calls that nothing else here
/// uses.
#[test]
fn rows_indexes_and_savepoints() {
    unsafe extern "C" fn count_index(
        arg: *mut c_void,
        name: *const c_char,
        _clustered: ib_bool_t,
        _unique: ib_bool_t,
        _n_cols: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Vec<String>`, and names are C strings.
        unsafe {
            let names = &mut *arg.cast::<Vec<String>>();
            names.push(CStr::from_ptr(name).to_str().unwrap().into());
        }
        0
    }
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let (mut table, mut index): (ib_id_t, ib_id_t) = (0, 0);
        let name = c"test/t".as_ptr();
        assert_eq!(ib_table_get_id(name, &mut table), SUCCESS);
        assert_eq!(ib_table_lock(trx, table, 1), SUCCESS);
        let mut crsr: ib_crsr_t = null_mut();
        assert_eq!(
            ib_cursor_open_table_using_id(table, trx, &mut crsr),
            SUCCESS
        );
        assert_eq!(ib_cursor_set_lock_mode(crsr, 3), SUCCESS);
        let row = ib_clust_read_tuple_create(crsr);
        let insert = |v: u32| {
            assert_eq!(ib_tuple_write_u32(row, 0, v), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, row), SUCCESS);
        };
        let read = |crsr| {
            let mut v = 0u32;
            assert_eq!(ib_cursor_read_row(crsr, row), SUCCESS);
            assert_eq!(ib_tuple_read_u32(row, 0, &mut v), SUCCESS);
            v
        };
        insert(10);
        insert(20);
        ib_savepoint_take(trx, c"s".as_ptr().cast(), 1);
        insert(30);
        assert_eq!(ib_cursor_last(crsr), SUCCESS);
        assert_eq!(read(crsr), 30);
        assert_eq!(
            ib_savepoint_rollback(trx, c"s".as_ptr().cast(), 1),
            SUCCESS
        );
        assert_eq!(
            ib_savepoint_rollback(trx, c"x".as_ptr().cast(), 1),
            code(DbErr::NoSavepoint)
        );
        assert_eq!(ib_cursor_last(crsr), SUCCESS);
        assert_eq!(read(crsr), 20);
        assert_eq!(ib_cursor_prev(crsr), SUCCESS);
        assert_eq!(read(crsr), 10);

        // The smallest row that isn't below 11.
        let key = ib_clust_search_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(key, 0, 11), SUCCESS);
        let mut res = 0;
        assert_eq!(ib_cursor_moveto(crsr, key, 2, &mut res), SUCCESS);
        assert!(res < 0, "{res}");
        assert_eq!(read(crsr), 20);
        assert_eq!(ib_cursor_delete_row(crsr), SUCCESS);
        ib_tuple_delete(key);
        ib_tuple_delete(row);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);

        // An index is made, used by its id, shown and dropped.
        let trx = ib_trx_begin(2);
        assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
        let mut sch: ib_idx_sch_t = null_mut();
        let by_c1 = c"by_c1".as_ptr();
        assert_eq!(
            ib_index_schema_create(trx, by_c1, name, &mut sch),
            SUCCESS
        );
        assert_eq!(ib_index_schema_add_col(sch, c"c1".as_ptr(), 0), SUCCESS);
        assert_eq!(ib_index_schema_set_unique(sch), SUCCESS);
        let mut id: ib_id_t = 0;
        assert_eq!(ib_index_create(sch, &mut id), SUCCESS);
        ib_index_schema_delete(sch);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        assert_eq!(ib_index_get_id(name, by_c1, &mut index), SUCCESS);
        assert_eq!(index, id);

        let indexes = |trx| {
            let mut names = Vec::<String>::new();
            let visitor = ib_schema_visitor_t {
                version: 3, // IB_SCHEMA_VISITOR_TABLE_AND_INDEX
                table: None,
                table_col: None,
                index: Some(count_index),
                index_col: None,
            };
            let arg = (&raw mut names).cast();
            assert_eq!(
                ib_table_schema_visit(trx, name, &visitor, arg),
                SUCCESS
            );
            names
        };
        let trx = ib_trx_begin(2);
        assert_eq!(ib_cursor_open_index_using_id(id, trx, &mut crsr), SUCCESS);
        let row = ib_sec_read_tuple_create(crsr);
        assert_eq!(ib_cursor_first(crsr), SUCCESS);
        let mut v = 0u32;
        assert_eq!(ib_cursor_read_row(crsr, row), SUCCESS);
        assert_eq!(ib_tuple_read_u32(row, 0, &mut v), SUCCESS);
        assert_eq!(v, 10);
        assert_eq!(ib_cursor_next(crsr), code(DbErr::EndOfIndex));
        ib_tuple_delete(row);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_schema_lock_is_shared(trx), IB_FALSE);
        assert_eq!(ib_schema_lock_shared(trx), SUCCESS);
        assert_eq!(ib_schema_lock_is_shared(trx), IB_TRUE);
        assert_eq!(ib_schema_unlock(trx), SUCCESS);
        assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
        assert_eq!(indexes(trx), ["PRIMARY", "by_c1"]);
        assert_eq!(ib_index_drop(trx, id), SUCCESS);
        assert_eq!(indexes(trx), ["PRIMARY"]);
        assert_eq!(ib_table_rename(trx, name, c"test/u".as_ptr()), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        let mut renamed: ib_id_t = 0;
        assert_eq!(ib_table_get_id(c"test/u".as_ptr(), &mut renamed), SUCCESS);
        assert_eq!(renamed, table);
        assert_eq!(ib_database_drop(c"test".as_ptr()), SUCCESS);
        assert_eq!(
            ib_table_get_id(c"test/u".as_ptr(), &mut renamed),
            code(DbErr::TableNotFound)
        );
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// A call without enough stack doesn't take its short way, and the tests
/// wouldn't reach that. `.cargo/config.toml` gives them enough.
#[test]
fn tests_have_the_stack_of_a_call() {
    assert!(state::has_stack(), "RUST_MIN_STACK is too small");
}

/// Runs `f` on a new thread with a stack of 256 KiB, half of what a second
/// thread has on macOS.
fn on_small_stack<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| {
        let small = std::thread::Builder::new().stack_size(256 << 10);
        small.spawn_scoped(s, f).unwrap().join().unwrap()
    })
}

/// Compares `v` with the first row of `test/t` that isn't below it.
fn search_row(v: u32) -> c_int {
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        let mut crsr: ib_crsr_t = null_mut();
        let name = c"test/t".as_ptr();
        assert_eq!(ib_cursor_open_table(name, trx, &mut crsr), SUCCESS);
        let key = ib_clust_search_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(key, 0, v), SUCCESS);
        let mut res = 1;
        assert_eq!(ib_cursor_moveto(crsr, key, 2, &mut res), SUCCESS);
        ib_tuple_delete(key);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        res
    }
}

/// A search that has to read a page returns the same comparison as one that
/// finds all pages in the pool.
#[test]
fn a_search_reads_its_page() {
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let (trx, crsr, tpl) = open_and_insert();
        // Enough even numbers for several leaves.
        for v in (1_000..5_000).step_by(2) {
            assert_eq!(ib_tuple_write_u32(tpl, 0, v), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
        }
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        for (v, res) in [(3_000, 0), (3_001, -1)] {
            // After a start, the pool has no leaf.
            assert_eq!(ib_shutdown(0), SUCCESS);
            assert_eq!(ib_init(), SUCCESS);
            set_dir(&format!("{}/", dir.path().display()));
            assert_eq!(ib_startup(null()), SUCCESS);
            assert_eq!([search_row(v), search_row(v)], [res; 2], "{v}");
        }
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// Inserts a row of `test/t` in a transaction of its own.
fn insert_row(v: u32) {
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let trx = ib_trx_begin(2);
        assert!(!trx.is_null());
        let mut crsr: ib_crsr_t = null_mut();
        let name = c"test/t".as_ptr();
        assert_eq!(ib_cursor_open_table(name, trx, &mut crsr), SUCCESS);
        let row = ib_clust_read_tuple_create(crsr);
        assert_eq!(ib_tuple_write_u32(row, 0, v), SUCCESS);
        assert_eq!(ib_cursor_insert_row(crsr, row), SUCCESS);
        ib_tuple_delete(row);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
    }
}

/// The library can be called from threads with small stacks, and from
/// threads that belong to another Tokio runtime.
#[test]
fn calls_from_all_kinds_of_threads() {
    let _serial = SERIAL.lock();
    let _dir = on_small_stack(start_with_table);
    std::thread::scope(|s| {
        for t in 0..8 {
            s.spawn(move || {
                on_small_stack(|| (0..20).for_each(|i| insert_row(t * 20 + i)))
            });
        }
    });
    let one = tokio::runtime::Builder::new_current_thread().build().unwrap();
    one.block_on(async { insert_row(1000) });
    let many = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    many.block_on(async { tokio::spawn(async { insert_row(1001) }).await })
        .unwrap();
    // SAFETY: a valid flag.
    on_small_stack(|| assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS));
}

/// Callbacks run on the thread that made the call, and can call the library.
#[test]
fn callbacks_run_on_the_callers_thread() {
    struct Seen {
        trx: ib_trx_t,
        threads: Vec<std::thread::ThreadId>,
    }
    unsafe extern "C" fn inner(
        arg: *mut c_void,
        _name: *const c_char,
        _format: ib_tbl_fmt_t,
        _page_size: ib_ulint_t,
        _n_cols: c_int,
        _n_indexes: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Seen`.
        let seen = unsafe { &mut *arg.cast::<Seen>() };
        seen.threads.push(std::thread::current().id());
        0
    }
    unsafe extern "C" fn outer(
        arg: *mut c_void,
        name: *const c_char,
        _len: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Seen` with a live transaction.
        unsafe {
            let seen = &mut *arg.cast::<Seen>();
            if CStr::from_ptr(name) != c"test/t" {
                return 0;
            }
            seen.threads.push(std::thread::current().id());
            let visitor = ib_schema_visitor_t {
                version: 1, // IB_SCHEMA_VISITOR_TABLE
                table: Some(inner),
                table_col: None,
                index: None,
                index_col: None,
            };
            let trx = seen.trx;
            let r =
                ib_table_schema_visit(trx, c"test/t".as_ptr(), &visitor, arg);
            assert_eq!(r, SUCCESS);
        }
        0
    }
    let visit = || {
        // SAFETY: valid arguments and live handles throughout.
        unsafe {
            let trx = ib_trx_begin(2);
            assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
            let mut seen = Seen { trx, threads: vec![] };
            let arg = (&raw mut seen).cast();
            assert_eq!(
                ib_schema_tables_iterate(trx, Some(outer), arg),
                SUCCESS
            );
            assert_eq!(ib_trx_commit(trx), SUCCESS);
            assert_eq!(seen.threads, [std::thread::current().id(); 2]);
        }
    };
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    visit();
    on_small_stack(visit);
    // SAFETY: a valid flag.
    assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS);
}

/// A panic in a call doesn't cross the C boundary, also if the call has a
/// stack of its own, and the thread can go on calling the library.
#[test]
fn a_panic_in_a_call_is_an_error() {
    let _serial = SERIAL.lock();
    let calls = || {
        let ours = state::runtime().unwrap();
        let r = state::err_guard("test", || {
            state::block_on(&ours, async { panic!("boom") })
        });
        assert_eq!(r, code(DbErr::Error));
        // In another runtime, this would fail if the thread were still
        // marked as one that runs a call.
        let rt = tokio::runtime::Builder::new_current_thread().build();
        let r = rt
            .unwrap()
            .block_on(async { state::block_on(&ours, async { 7 }) });
        assert_eq!(r.unwrap(), 7);
    };
    calls();
    on_small_stack(calls);
}

/// A handle that is used in another thread.
#[derive(Clone, Copy)]
struct Moved<T>(T);

// SAFETY: the tests say which handles may be used by several threads.
unsafe impl<T> Send for Moved<T> {}

impl<T: Copy> Moved<T> {
    fn get(self) -> T {
        self.0
    }
}

type End = unsafe extern "C" fn(ib_trx_t) -> ib_err_t;

/// A transaction ends while cursors and an index schema still have it (tables
/// G6 and G7). 1.0.6 then used freed memory. Their calls get errors and begin
/// no new transaction, and the cursors work again with another one.
#[test]
fn a_transaction_ends_before_its_cursors() {
    let error = code(DbErr::Error);
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let ends: [(End, bool); 3] = [
        (ib_trx_commit, true),
        (ib_trx_rollback, false),
        (ib_trx_release, false),
    ];
    let mut rows = Vec::new();
    // SAFETY: valid arguments. The handles are live, except for the
    // transaction, which only the library still uses.
    unsafe {
        for (end, commits) in ends {
            let (trx, crsr, tpl) = open_and_insert();
            let mut n = 0;
            assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
            let mut second: ib_crsr_t = null_mut();
            let pk = c"PRIMARY".as_ptr();
            assert_eq!(
                ib_cursor_open_index_using_name(crsr, pk, &mut second),
                SUCCESS
            );
            assert_eq!(ib_cursor_first(second), SUCCESS);
            assert_eq!(end(trx), SUCCESS);
            rows.extend(commits.then_some(n));

            assert_eq!(ib_tuple_write_u32(tpl, 0, 7), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), error);
            assert_eq!(ib_cursor_lock(crsr, 1), error);
            for c in [crsr, second] {
                assert_eq!(ib_cursor_first(c), error);
                assert_eq!(ib_cursor_read_row(c, tpl), error);
                assert_eq!(ib_cursor_delete_row(c), error);
            }
            assert_eq!(ib_cursor_close(second), SUCCESS);
            // Nothing is locked.
            assert_eq!(all_rows(), rows);
            rows.insert(0, n - 100);
            assert_eq!(insert_one(n - 100), SUCCESS);
            rows.sort();

            assert_eq!(ib_cursor_reset(crsr), SUCCESS);
            let trx = ib_trx_begin(2);
            ib_cursor_attach_trx(crsr, trx);
            assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
            assert_eq!(ib_tuple_write_u32(tpl, 0, n + 1000), SUCCESS);
            assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
            rows.push(n + 1000);
            assert_eq!(ib_trx_commit(trx), SUCCESS);
            assert_eq!(ib_cursor_close(crsr), SUCCESS);
            ib_tuple_delete(tpl);
            assert_eq!(all_rows(), rows);

            let trx = ib_trx_begin(2);
            assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
            let mut idx: ib_idx_sch_t = null_mut();
            let (name, table) = (c"i".as_ptr(), c"test/t".as_ptr());
            assert_eq!(
                ib_index_schema_create(trx, name, table, &mut idx),
                SUCCESS
            );
            assert_eq!(
                ib_index_schema_add_col(idx, c"c1".as_ptr(), 0),
                SUCCESS
            );
            assert_eq!(end(trx), SUCCESS);
            let mut id = 0;
            assert_eq!(ib_index_create(idx, &mut id), error);
            ib_index_schema_delete(idx);
        }
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// Another thread commits a transaction while a cursor waits for a row lock
/// in it (tables G6). The commit waits for the statement, and has its row.
#[test]
fn a_commit_waits_for_the_statement_of_another_thread() {
    let ms = std::time::Duration::from_millis;
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    // SAFETY: valid arguments and live handles. The cursor uses the
    // transaction in one thread while another one ends it: that is the test.
    unsafe {
        let (first, first_crsr, tpl) = open_and_insert();
        let mut n = 0;
        assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
        let (trx, crsr, row) = open_and_insert();
        assert_eq!(ib_tuple_write_u32(row, 0, n), SUCCESS);
        let handles = Moved((crsr, row));
        let insert = std::thread::spawn(move || {
            let (crsr, row) = handles.get();
            ib_cursor_insert_row(crsr, row)
        });
        while status(c"lock_row_waiting") == 0 {
            std::thread::sleep(ms(1));
        }
        let trx = Moved(trx);
        let commit = std::thread::spawn(move || ib_trx_commit(trx.get()));
        std::thread::sleep(ms(300));
        assert!(!commit.is_finished() && !insert.is_finished());
        assert_eq!(ib_trx_rollback(first), SUCCESS);
        assert_eq!(insert.join().unwrap(), SUCCESS);
        assert_eq!(commit.join().unwrap(), SUCCESS);
        for c in [first_crsr, crsr] {
            assert_eq!(ib_cursor_close(c), SUCCESS);
        }
        ib_tuple_delete(tpl);
        ib_tuple_delete(row);
        assert_eq!(all_rows(), [n, n + 1]);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// How many threads the runtime of the library has.
#[cfg(target_os = "linux")]
fn n_runtime_threads() -> usize {
    let tasks = std::fs::read_dir("/proc/self/task").unwrap();
    tasks
        .filter_map(|t| std::fs::read(t.ok()?.path().join("comm")).ok())
        .filter(|name| name == b"innodb-capi\n")
        .count()
}

#[cfg(not(target_os = "linux"))]
fn n_runtime_threads() -> usize {
    0
}

/// Waits until the runtime of the library has ended. The system can still list
/// a thread for a moment after it was joined.
fn runtime_ends() {
    for _ in 0..1000 {
        if n_runtime_threads() == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the runtime still runs");
}

/// `ib_shutdown` while other threads insert rows, and one waits for a row lock
/// (tables G3). Their calls end with errors, what was committed is there after
/// the next start, and the threads of the runtime end.
#[test]
fn a_shutdown_meets_calls_of_other_threads() {
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    let home = format!("{}/", dir.path().display());
    // The rows from here on, until a call fails.
    let insert_until_error = |from: u32| {
        // SAFETY: valid arguments and live handles throughout.
        unsafe {
            for n in from.. {
                let trx = ib_trx_begin(2);
                if trx.is_null() {
                    return from..n;
                }
                let mut crsr: ib_crsr_t = null_mut();
                let name = c"test/t".as_ptr();
                let mut r = ib_cursor_open_table(name, trx, &mut crsr);
                if r == SUCCESS {
                    let tpl = ib_clust_read_tuple_create(crsr);
                    assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
                    r = ib_cursor_insert_row(crsr, tpl);
                    ib_tuple_delete(tpl);
                    assert_eq!(ib_cursor_close(crsr), SUCCESS);
                }
                if r != SUCCESS {
                    ib_trx_rollback(trx);
                    return from..n;
                }
                if ib_trx_commit(trx) != SUCCESS {
                    return from..n;
                }
            }
        }
        unreachable!()
    };
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let (trx, crsr, tpl) = open_and_insert();
        let (waiting, waiting_crsr, row) = open_and_insert();
        let mut n = 0;
        assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
        assert_eq!(ib_tuple_write_u32(row, 0, n), SUCCESS);
        let handles = Moved((waiting_crsr, row));
        let committed = std::thread::scope(|s| {
            let wait = s.spawn(move || {
                let (crsr, row) = handles.get();
                ib_cursor_insert_row(crsr, row)
            });
            let others = [1, 2, 3]
                .map(|t| s.spawn(move || insert_until_error(t * 1_000_000)));
            while status(c"lock_row_waiting") == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            let began = std::time::Instant::now();
            assert_eq!(ib_shutdown(0), SUCCESS);
            assert_ne!(wait.join().unwrap(), SUCCESS);
            // Much less than `lock_wait_timeout`.
            assert!(began.elapsed().as_secs() < 30);
            others.map(|t| t.join().unwrap())
        });
        for (trx, crsr, tpl) in
            [(trx, crsr, tpl), (waiting, waiting_crsr, row)]
        {
            assert_eq!(ib_cursor_close(crsr), SUCCESS);
            ib_tuple_delete(tpl);
            ib_trx_rollback(trx);
        }
        // Calls after the shutdown can have made another one.
        assert_eq!(ib_shutdown(0), SUCCESS);
        runtime_ends();

        assert_eq!(ib_init(), SUCCESS);
        set_dir(&home);
        assert_eq!(ib_startup(null()), SUCCESS);
        let rows = all_rows();
        for r in &committed {
            assert!(!r.is_empty(), "this thread has inserted nothing");
        }
        // An error of the last commit doesn't say what has become of it.
        let known =
            |n: &u32| committed.iter().any(|r| r.contains(n) || r.end == *n);
        assert!(rows.iter().all(known));
        for n in committed.into_iter().flatten() {
            assert!(rows.binary_search(&n).is_ok(), "row {n} is lost");
        }
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// The last user of the runtime ends it, also in a thread that belongs to
/// another Tokio runtime (tables G3): `ib_shutdown`, or a call that ends after
/// it.
#[test]
fn the_last_call_ends_the_runtime() {
    let _serial = SERIAL.lock();
    let other = tokio::runtime::Builder::new_current_thread().build().unwrap();
    // SAFETY: a valid flag.
    let shut_down = || unsafe { ib_shutdown(0) };

    let _dir = start_with_table();
    other.block_on(async { assert_eq!(shut_down(), SUCCESS) });
    runtime_ends();

    for in_other in [false, true] {
        let _dir = start_with_table();
        let call = state::runtime().unwrap();
        assert_eq!(shut_down(), SUCCESS);
        if cfg!(target_os = "linux") {
            assert!(n_runtime_threads() > 0);
        }
        if in_other {
            other.block_on(async { drop(call) });
        } else {
            drop(call);
        }
        runtime_ends();
    }
}

/// A transaction, a cursor and an index schema that are still open after
/// `ib_shutdown` keep the runtime they began with, also when the engine starts
/// again (tables G4). The last of them ends it, also in a thread that belongs
/// to another Tokio runtime.
#[test]
fn handles_keep_their_runtime() {
    let _serial = SERIAL.lock();
    let other = tokio::runtime::Builder::new_current_thread().build().unwrap();
    for (last, in_other) in (0..3).flat_map(|l| [(l, false), (l, true)]) {
        let dir = start_with_table();
        // SAFETY: valid arguments; each handle is freed once.
        unsafe {
            let (trx, crsr, tpl) = open_and_insert();
            ib_tuple_delete(tpl);
            let ddl = ib_trx_begin(2);
            assert_eq!(ib_schema_lock_exclusive(ddl), SUCCESS);
            let mut idx: ib_idx_sch_t = null_mut();
            let (name, table) = (c"i".as_ptr(), c"test/t".as_ptr());
            assert_eq!(
                ib_index_schema_create(ddl, name, table, &mut idx),
                SUCCESS
            );
            assert_eq!(ib_trx_rollback(ddl), SUCCESS);

            let old = Arc::downgrade(&state::runtime().unwrap());
            assert_eq!(ib_shutdown(0), SUCCESS);
            let error = code(DbErr::Error);
            let mut id = 0;
            assert_eq!(ib_cursor_first(crsr), error);
            assert_ne!(ib_trx_start(trx, 2), SUCCESS);
            assert_ne!(ib_index_create(idx, &mut id), SUCCESS);
            let new = state::GLOBAL.lock().runtime.is_some();
            assert!(!new, "a call with an old handle has made a runtime");

            assert_eq!(ib_init(), SUCCESS);
            set_dir(&format!("{}/", dir.path().display()));
            assert_eq!(ib_startup(null()), SUCCESS);
            assert_eq!(ib_cursor_first(crsr), error);
            let close = |handle| match handle {
                0 => assert_eq!(ib_trx_commit(trx), error),
                1 => assert_eq!(ib_cursor_close(crsr), SUCCESS),
                _ => ib_index_schema_delete(idx),
            };
            for handle in (0..3).filter(|h| *h != last) {
                close(handle);
                assert!(old.upgrade().is_some());
            }
            if in_other {
                other.block_on(async { close(last) });
            } else {
                close(last);
            }
            assert!(old.upgrade().is_none(), "nobody has ended the runtime");
            assert_eq!(insert_one(1), SUCCESS);
            assert_eq!(all_rows(), [1]);
            assert_eq!(ib_shutdown(0), SUCCESS);
        }
        runtime_ends();
    }
}

/// Calls with a transaction or a cursor don't ask the state that all threads
/// share: with many threads, they would mostly wait for its mutex (#750).
#[test]
fn calls_with_handles_need_no_global_lock() {
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let handles = Moved(open_and_insert());
        let (done, is_done) = std::sync::mpsc::channel();
        let (go, may_go) = std::sync::mpsc::channel();
        let calls = std::thread::spawn(move || {
            let (trx, crsr, row) = handles.get();
            assert_eq!(ib_trx_commit(ib_trx_begin(2)), SUCCESS);
            done.send(()).unwrap();
            may_go.recv().unwrap();
            // Only the first one of a thread asks.
            assert_eq!(ib_trx_commit(ib_trx_begin(2)), SUCCESS);
            assert_eq!(ib_cursor_first(crsr), SUCCESS);
            assert_eq!(ib_cursor_read_row(crsr, row), SUCCESS);
            let name = c"s".as_ptr().cast();
            ib_savepoint_take(trx, name, 1);
            assert_eq!(ib_savepoint_rollback(trx, name, 1), SUCCESS);
            assert_eq!(ib_cursor_reset(crsr), SUCCESS);
            ib_cursor_attach_trx(crsr, trx);
            assert_eq!(ib_cursor_reset(crsr), SUCCESS);
            assert_eq!(ib_trx_commit(trx), SUCCESS);
            assert_eq!(ib_cursor_close(crsr), SUCCESS);
            ib_tuple_delete(row);
            done.send(()).unwrap();
        });
        is_done.recv().unwrap();
        let global = state::GLOBAL.lock();
        go.send(()).unwrap();
        let r = is_done.recv_timeout(Duration::from_secs(20));
        drop(global);
        calls.join().unwrap();
        assert!(r.is_ok(), "a call has waited for the global state");
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// The transactions and cursors of two threads count in different places, not
/// at the runtime or the engine that all threads have (#890).
#[test]
fn threads_count_their_handles_apart() {
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let (rt, _) = state::current().unwrap();
    let runtime = state::runtime().unwrap();
    let engine = state::GLOBAL.lock().engine.clone().unwrap();
    let srv = engine.srv().unwrap();
    let shared = || (Arc::strong_count(&runtime), Arc::strong_count(srv));
    let before = (shared(), Arc::strong_count(&rt));
    // SAFETY: valid arguments and live handles.
    let (trx, crsr, tpl) = unsafe { open_and_insert() };
    assert_eq!(shared(), before.0);
    assert_eq!(Arc::strong_count(&rt), before.1 + 2);
    std::thread::spawn(move || {
        let (other, _) = state::current().unwrap();
        assert!(!Arc::ptr_eq(&rt, &other));
    })
    .join()
    .unwrap();
    // Its slot has its own references, one of each.
    assert_eq!(shared(), (before.0.0 + 1, before.0.1 + 1));
    // SAFETY: each handle is freed once.
    unsafe {
        ib_tuple_delete(tpl);
        assert_eq!(ib_cursor_close(crsr), SUCCESS);
        assert_eq!(ib_trx_commit(trx), SUCCESS);
        drop(runtime);
        drop(engine);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// A call that has nothing to wait for doesn't enter the runtime, where all
/// threads would count at the same place. One that waits is in it.
#[test]
fn a_call_enters_the_runtime_when_it_waits() {
    let _serial = SERIAL.lock();
    let rt = state::runtime().unwrap();
    let is_in = || tokio::runtime::Handle::try_current().is_ok();
    let at_once = state::block_on_if_it_waits(&rt, async { is_in() });
    assert!(!at_once.unwrap());
    let waits = async {
        let first = is_in();
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        (first, is_in())
    };
    assert_eq!(
        state::block_on_if_it_waits(&rt, waits).unwrap(),
        (false, true)
    );
    drop(rt);
    state::shutdown_runtime();
}

/// Threads that have used the engine keep neither it nor the runtime after
/// `ib_shutdown`, and use the new engine after the next start. There are more
/// of them than slots.
#[test]
fn no_thread_keeps_an_old_engine() {
    const N: u32 = 100;
    let _serial = SERIAL.lock();
    let dir = start_with_table();
    std::thread::scope(|s| {
        // Both sides go on if the other one has panicked.
        let (ready, are_ready) = std::sync::mpsc::channel::<()>();
        let threads = Vec::from_iter((0..N).map(|n| {
            let (go, may_go) = std::sync::mpsc::channel();
            let ready = ready.clone();
            let t = s.spawn(move || {
                // SAFETY: the engine runs.
                let first = unsafe { insert_one(n) };
                drop(ready);
                may_go.recv().unwrap();
                // SAFETY: another engine runs.
                (first, unsafe { insert_one(N + n) })
            });
            (go, t)
        }));
        drop(ready);
        assert!(are_ready.recv().is_err());
        let old = Arc::downgrade(&state::runtime().unwrap());
        // SAFETY: valid arguments.
        unsafe {
            assert_eq!(ib_shutdown(0), SUCCESS);
            assert!(old.upgrade().is_none(), "a thread keeps the runtime");
            assert_eq!(ib_init(), SUCCESS);
            set_dir(&format!("{}/", dir.path().display()));
            assert_eq!(ib_startup(null()), SUCCESS);
        }
        for (go, _) in &threads {
            go.send(()).unwrap();
        }
        for (_, t) in threads {
            assert_eq!(t.join().unwrap(), (SUCCESS, SUCCESS));
        }
    });
    // SAFETY: the engine runs, and a valid flag.
    unsafe {
        assert_eq!(all_rows(), Vec::from_iter(0..2 * N));
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
    runtime_ends();
}

/// A call sees that it was woken also if other code on its thread, like a
/// callback, has used up the `unpark`. And it ends in a task of another
/// runtime that has no budget left.
#[test]
fn a_call_misses_no_wakeup() {
    let _serial = SERIAL.lock();
    let (done, is_done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = state::runtime().unwrap();
        let mut woken = false;
        state::wait_for(
            &rt,
            false,
            std::future::poll_fn(|cx| {
                if woken {
                    return std::task::Poll::Ready(());
                }
                woken = true;
                cx.waker().wake_by_ref();
                std::thread::park();
                std::task::Poll::Pending
            }),
        );
        done.send(()).unwrap();
        let other =
            tokio::runtime::Builder::new_current_thread().build().unwrap();
        let lock = tokio::sync::Mutex::new(());
        let task = async {
            state::wait_for(&rt, false, async {
                for _ in 0..1000 {
                    drop(lock.lock().await);
                }
            })
        };
        other.block_on(task);
        done.send(()).unwrap();
    });
    for what in ["woken", "without a budget"] {
        let r = is_done.recv_timeout(Duration::from_secs(20));
        assert!(r.is_ok(), "the call hangs: {what}");
    }
    // SAFETY: a valid flag.
    assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS);
}

/// Only the outermost call of a C thread may wait for the disk on that thread.
/// Callbacks and the calls that they make may not, because a callback can have
/// a runtime on the thread. On a thread of a runtime, the helper thread may.
#[test]
fn only_the_outermost_call_waits_for_the_disk() {
    static SEEN: Mutex<Vec<(&str, bool)>> = Mutex::new(Vec::new());
    fn see(what: &'static str) {
        SEEN.lock().push((what, is_own_thread()));
        // A call from the callback, and a task of its own runtime.
        let rt = state::runtime().unwrap();
        let nested = state::block_on(&rt, async { is_own_thread() }).unwrap();
        SEEN.lock().push(("nested", nested));
        let own = tokio::runtime::Builder::new_current_thread().build();
        let task = async { tokio::spawn(async { is_own_thread() }).await };
        let task = own.unwrap().block_on(task).unwrap();
        SEEN.lock().push(("task", task));
    }
    unsafe extern "C" fn logger(
        _stream: ib_msg_stream_t,
        _fmt: *const c_char,
    ) -> c_int {
        see("logger");
        0
    }
    unsafe extern "C" fn hook() {
        see("hook");
    }
    unsafe extern "C" fn visitor(
        _arg: *mut c_void,
        _name: *const c_char,
        _len: c_int,
    ) -> c_int {
        see("visitor");
        1
    }
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let rt = state::runtime().unwrap();
    let here = std::thread::current().id();
    let own = || (is_own_thread(), std::thread::current().id() == here);
    assert_eq!(own(), (false, true));
    let twice = async {
        let first = own();
        tokio::task::yield_now().await;
        (first, own())
    };
    let marked = (true, true);
    assert_eq!(state::block_on(&rt, twice).unwrap(), (marked, marked));
    let task = async { tokio::spawn(async { is_own_thread() }).await };
    assert!(!state::block_on(&rt, task).unwrap().unwrap());
    let first = async { own() };
    let first = state::block_on_if_it_waits(&rt, first).unwrap();
    assert_eq!(first, (false, true));

    let panics = async { panic!("planned") };
    let r = state::err_guard("test", || state::block_on(&rt, panics));
    assert_eq!(r, code(DbErr::Error));
    assert_eq!(own(), (false, true));

    // In a runtime of the program.
    let other = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let r = other.block_on(async {
        (state::block_on(&rt, async { own() }).unwrap(), own())
    });
    assert_eq!(r, ((true, false), (false, true)));

    // SAFETY: valid arguments and a live handle. The callbacks read only their
    // named arguments.
    unsafe {
        let f: unsafe extern "C" fn(ib_msg_stream_t, *const c_char) -> c_int =
            logger;
        let f = std::mem::transmute::<
            unsafe extern "C" fn(ib_msg_stream_t, *const c_char) -> c_int,
            unsafe extern "C" fn(ib_msg_stream_t, *const c_char, ...) -> c_int,
        >(f);
        ib_logger_set(Some(f), null_mut());
        state::block_on(&rt, async { state::log("a message") }).unwrap();
        ib_logger_set(None, null_mut());
        let f: unsafe extern "C" fn() = hook;
        assert_eq!(cfg_set(c"pre_rollback_hook".as_ptr(), f), SUCCESS);
        let call = async { crate::cfg::pre_rollback_hook_trampoline() };
        state::block_on(&rt, call).unwrap();
        let none = null::<c_void>();
        assert_eq!(cfg_set(c"pre_rollback_hook".as_ptr(), none), SUCCESS);
        let trx = ib_trx_begin(2);
        assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
        let r = ib_schema_tables_iterate(trx, Some(visitor), null_mut());
        assert_eq!(r, SUCCESS);
        assert_eq!(ib_trx_rollback(trx), SUCCESS);
        drop(rt);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
    let seen = std::mem::take(&mut *SEEN.lock());
    let want = ["logger", "hook", "visitor"]
        .into_iter()
        .flat_map(|c| [(c, false), ("nested", false), ("task", false)]);
    assert_eq!(seen, Vec::from_iter(want));
}

/// The last call of a transaction needs a thread, and there is none (tables
/// G9). It is an error, and the transaction is rolled back.
#[test]
fn a_transaction_ends_without_a_thread() {
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let other = tokio::runtime::Builder::new_current_thread().build().unwrap();
    // SAFETY: valid arguments and live handles throughout.
    unsafe {
        let ends: [End; 3] = [ib_trx_commit, ib_trx_rollback, ib_trx_release];
        let mut rows = Vec::new();
        for (end, attached) in ends.into_iter().zip([false, true, false]) {
            let (trx, crsr, tpl) = open_and_insert();
            let mut n = 0;
            assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
            ib_tuple_delete(tpl);
            if !attached {
                assert_eq!(ib_cursor_close(crsr), SUCCESS);
            }
            state::NO_THREADS.store(true, Ordering::SeqCst);
            let r = other.block_on(async { end(trx) });
            state::NO_THREADS.store(false, Ordering::SeqCst);
            assert_eq!(r, code(DbErr::Error));
            if attached {
                assert_eq!(ib_cursor_close(crsr), SUCCESS);
            }
            // This waits for the rollback, and there is no such row any more.
            assert_eq!(insert_one(n), SUCCESS);
            rows.push(n);
        }
        assert_eq!(all_rows(), rows);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// An insert has its row in the clustered index and waits for a lock at the
/// second one. In a thread of another runtime, a helper thread waits. If there
/// is none, the call is an error and the row is taken back.
#[test]
fn an_insert_waits_at_the_second_index() {
    let ms = std::time::Duration::from_millis;
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    // SAFETY: valid arguments and live handles. Only one thread uses them at a
    // time.
    unsafe {
        let trx = ib_trx_begin(2);
        assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
        let mut idx: ib_idx_sch_t = null_mut();
        let (name, by_c2) = (c"test/t".as_ptr(), c"by_c2".as_ptr());
        let created = ib_index_schema_create(trx, by_c2, name, &mut idx);
        assert_eq!(created, SUCCESS);
        assert_eq!(ib_index_schema_add_col(idx, c"c2".as_ptr(), 0), SUCCESS);
        let mut id: ib_id_t = 0;
        assert_eq!(ib_index_create(idx, &mut id), SUCCESS);
        ib_index_schema_delete(idx);
        assert_eq!(ib_trx_commit(trx), SUCCESS);

        // Opens the index for a transaction and reads all of it.
        let read_index = |trx, lock| {
            let (mut c, mut sec) = (null_mut(), null_mut());
            assert_eq!(ib_cursor_open_table(name, trx, &mut c), SUCCESS);
            let opened = ib_cursor_open_index_using_name(c, by_c2, &mut sec);
            assert_eq!(opened, SUCCESS);
            if lock {
                assert_eq!(ib_cursor_set_lock_mode(sec, 2), SUCCESS);
            }
            let mut n = 0;
            let mut r = ib_cursor_first(sec);
            while r == SUCCESS {
                n += 1;
                r = ib_cursor_next(sec);
            }
            assert_eq!(r, code(DbErr::EndOfIndex));
            assert_eq!(ib_cursor_close(sec), SUCCESS);
            assert_eq!(ib_cursor_close(c), SUCCESS);
            n
        };
        let in_runtime = |f: &dyn Fn() -> ib_err_t| {
            let rt = tokio::runtime::Builder::new_current_thread();
            { rt }.build().unwrap().block_on(async { f() })
        };
        let mut want = Vec::new();
        for (other_runtime, no_threads) in
            [(false, false), (true, false), (true, true)]
        {
            let (trx, crsr, tpl) = open_and_insert();
            let mut n = 0;
            assert_eq!(ib_tuple_read_u32(tpl, 0, &mut n), SUCCESS);
            want.push(n);
            assert_eq!(ib_cursor_close(crsr), SUCCESS);
            assert_eq!(ib_trx_commit(trx), SUCCESS);

            let holder = ib_trx_begin(2);
            assert_eq!(read_index(holder, true), want.len());
            let trx = ib_trx_begin(2);
            let mut crsr: ib_crsr_t = null_mut();
            assert_eq!(ib_cursor_open_table(name, trx, &mut crsr), SUCCESS);
            assert_eq!(ib_cursor_lock(crsr, 1), SUCCESS);
            n += 1000;
            assert_eq!(ib_tuple_write_u32(tpl, 0, n), SUCCESS);
            let handles = Moved((crsr, tpl));
            let insert = move || {
                let (crsr, tpl) = handles.get();
                ib_cursor_insert_row(crsr, tpl)
            };
            if no_threads {
                state::NO_THREADS.store(true, Ordering::SeqCst);
                let r = in_runtime(&insert);
                state::NO_THREADS.store(false, Ordering::SeqCst);
                assert_eq!(r, code(DbErr::Error));
            } else {
                let insert = std::thread::spawn(move || match other_runtime {
                    true => in_runtime(&insert),
                    false => insert(),
                });
                while status(c"lock_row_waiting") == 0 {
                    assert!(!insert.is_finished());
                    std::thread::sleep(ms(1));
                }
                want.push(n);
                assert_eq!(ib_trx_commit(holder), SUCCESS);
                assert_eq!(insert.join().unwrap(), SUCCESS);
            }
            // This waits for the rollback, which doesn't wait for the lock.
            ib_tuple_delete(tpl);
            assert_eq!(ib_cursor_close(crsr), SUCCESS);
            assert_eq!(ib_trx_commit(trx), SUCCESS);
            if no_threads {
                assert_eq!(ib_trx_commit(holder), SUCCESS);
            }
            let trx = ib_trx_begin(2);
            assert_eq!(read_index(trx, false), want.len());
            assert_eq!(ib_trx_commit(trx), SUCCESS);
        }
        want.sort();
        assert_eq!(all_rows(), want);
        assert_eq!(ib_shutdown(0), SUCCESS);
    }
}

/// A visitor calls the library with no transaction or with another one, while
/// that of the visit has the exclusive schema latch (tables G8). It waits for
/// itself, as `API.md` says, and `ib_shutdown` in another thread ends that.
#[test]
fn a_shutdown_ends_a_callback_that_waits_for_itself() {
    struct Calls {
        other: ib_trx_t,
        results: Vec<ib_err_t>,
    }
    static IN_CALLBACK: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn visitor(
        arg: *mut c_void,
        _name: *const c_char,
        _len: c_int,
    ) -> c_int {
        // SAFETY: the test passes `Calls` with a live transaction.
        unsafe {
            let calls = &mut *arg.cast::<Calls>();
            IN_CALLBACK.store(1, Ordering::SeqCst);
            let r = if calls.other.is_null() {
                let mut crsr: ib_crsr_t = null_mut();
                let name = c"test/t".as_ptr();
                ib_cursor_open_table(name, null_mut(), &mut crsr)
            } else {
                ib_schema_lock_shared(calls.other)
            };
            calls.results.push(r);
        }
        1
    }
    let _serial = SERIAL.lock();
    for with_other in [false, true] {
        let _dir = start_with_table();
        IN_CALLBACK.store(0, Ordering::SeqCst);
        let visit = std::thread::spawn(move || {
            // SAFETY: valid arguments and live handles throughout.
            unsafe {
                let trx = ib_trx_begin(2);
                let other = match with_other {
                    true => ib_trx_begin(2),
                    false => null_mut(),
                };
                assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
                let mut calls = Calls { other, results: vec![] };
                let arg = (&raw mut calls).cast();
                ib_schema_tables_iterate(trx, Some(visitor), arg);
                ib_trx_release(trx);
                if with_other {
                    ib_trx_release(other);
                }
                calls.results
            }
        });
        while IN_CALLBACK.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!visit.is_finished(), "it doesn't wait");
        // SAFETY: a valid flag.
        assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS);
        assert_eq!(visit.join().unwrap(), [code(DbErr::Interrupted)]);
        runtime_ends();
    }
}

/// Another thread ends a transaction while a call with its handle waits for a
/// table lock or for the schema latch, and one more call waits for that one
/// (tables G12). The end waits for both, or they use freed memory, and what
/// they get is never given back.
#[test]
fn a_transaction_ends_during_a_call_with_its_handle() {
    let ms = std::time::Duration::from_millis;
    let _serial = SERIAL.lock();
    let ends: [End; 3] = [ib_trx_commit, ib_trx_rollback, ib_trx_release];
    for (end, latch) in ends.into_iter().flat_map(|e| [(e, false), (e, true)])
    {
        let _dir = start_with_table();
        // SAFETY: valid arguments and live handles. One thread ends the
        // transaction after the calls of the others have begun.
        unsafe {
            let mut id: ib_id_t = 0;
            let name = c"test/t".as_ptr();
            assert_eq!(ib_table_get_id(name, &mut id), SUCCESS);
            let lock_all = |trx| {
                let mut c: ib_crsr_t = null_mut();
                assert_eq!(ib_cursor_open_table(name, trx, &mut c), SUCCESS);
                let r = ib_cursor_lock(c, 3); // IB_LOCK_X
                assert_eq!(ib_cursor_close(c), SUCCESS);
                r
            };
            let holder = ib_trx_begin(2);
            assert_eq!(
                match latch {
                    true => ib_schema_lock_exclusive(holder),
                    false => lock_all(holder),
                },
                SUCCESS
            );
            let trx = ib_trx_begin(2);
            let shared = std::sync::Arc::downgrade(&(*trx).trx);
            let trx = Moved(trx);
            let wait = std::thread::spawn(move || match latch {
                true => ib_schema_lock_exclusive(trx.get()),
                false => ib_table_lock(trx.get(), id, 1), // IB_LOCK_IX
            });
            std::thread::sleep(ms(200));
            let next = std::thread::spawn(move || {
                ib_savepoint_release(trx.get(), c"s".as_ptr().cast(), 1)
            });
            std::thread::sleep(ms(200));
            let ended = std::thread::spawn(move || end(trx.get()));
            std::thread::sleep(ms(200));
            assert!(!wait.is_finished() && !next.is_finished());
            assert!(!ended.is_finished(), "it ends under a call");
            assert!(shared.strong_count() > 0);

            assert_eq!(ib_trx_commit(holder), SUCCESS);
            assert_eq!(wait.join().unwrap(), SUCCESS);
            assert_eq!(next.join().unwrap(), code(DbErr::NoSavepoint));
            assert_eq!(ended.join().unwrap(), SUCCESS);
            assert_eq!(shared.strong_count(), 0);
            // Nobody has a lock or the latch any more.
            let v = 1 as c_ulong;
            assert_eq!(cfg_set(c"lock_wait_timeout".as_ptr(), v), SUCCESS);
            let other = ib_trx_begin(2);
            assert_eq!(lock_all(other), SUCCESS);
            assert_eq!(ib_schema_lock_exclusive(other), SUCCESS);
            assert_eq!(ib_trx_commit(other), SUCCESS);
            assert_eq!(ib_shutdown(0), SUCCESS);
        }
    }
}

/// A schema visitor ends the transaction of its visit (tables G12). This
/// doesn't wait for the visit, which goes on without the transaction.
#[test]
fn a_visitor_ends_the_transaction_of_its_visit() {
    struct Visit {
        trx: ib_trx_t,
        end: End,
        ended: Vec<ib_err_t>,
        seen: usize,
    }
    impl Visit {
        /// # Safety
        ///
        /// The transaction is live before the first call.
        unsafe fn step(&mut self) -> c_int {
            self.seen += 1;
            if !self.trx.is_null() {
                let trx = std::mem::replace(&mut self.trx, null_mut());
                // SAFETY: as documented; this is its last use.
                self.ended.push(unsafe { (self.end)(trx) });
            }
            0
        }
    }
    unsafe extern "C" fn name(
        arg: *mut c_void,
        _name: *const c_char,
        _len: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Visit`.
        unsafe { (*arg.cast::<Visit>()).step() }
    }
    unsafe extern "C" fn table(
        arg: *mut c_void,
        _name: *const c_char,
        _format: ib_tbl_fmt_t,
        _page_size: ib_ulint_t,
        _n_cols: c_int,
        _n_indexes: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Visit`.
        unsafe { (*arg.cast::<Visit>()).step() }
    }
    unsafe extern "C" fn column(
        arg: *mut c_void,
        _name: *const c_char,
        _type: ib_col_type_t,
        _len: ib_ulint_t,
        _attr: ib_col_attr_t,
    ) -> c_int {
        // SAFETY: the test passes a `Visit`.
        unsafe { (*arg.cast::<Visit>()).step() }
    }
    let _serial = SERIAL.lock();
    let _dir = start_with_table();
    let ends: [End; 3] = [ib_trx_commit, ib_trx_rollback, ib_trx_release];
    for (end, all) in ends.into_iter().flat_map(|e| [(e, false), (e, true)]) {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: valid arguments and live handles throughout.
            unsafe {
                let trx = ib_trx_begin(2);
                assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
                let mut v = Visit { trx, end, ended: vec![], seen: 0 };
                let arg = (&raw mut v).cast();
                let visitor = ib_schema_visitor_t {
                    version: 2, // IB_SCHEMA_VISITOR_TABLE_COL
                    table: Some(table),
                    table_col: Some(column),
                    index: None,
                    index_col: None,
                };
                let r = match all {
                    true => ib_schema_tables_iterate(trx, Some(name), arg),
                    false => ib_table_schema_visit(
                        trx,
                        c"test/t".as_ptr(),
                        &visitor,
                        arg,
                    ),
                };
                assert_eq!(v.ended, [SUCCESS]);
                assert!(v.seen > 1, "the visit has ended");
                assert_eq!(r, SUCCESS);
                // The latch is free.
                let trx = ib_trx_begin(2);
                assert_eq!(ib_schema_lock_exclusive(trx), SUCCESS);
                assert_eq!(ib_trx_commit(trx), SUCCESS);
            }
            done.send(()).unwrap();
        });
        wait.recv_timeout(std::time::Duration::from_secs(20))
            .expect("it hangs or has failed");
    }
    // SAFETY: a valid flag.
    assert_eq!(unsafe { ib_shutdown(0) }, SUCCESS);
}

/// A cursor moves to another transaction while a call with the first one runs:
/// one of another thread that waits for a lock, or the visit from whose
/// callback the cursor is moved. Its changes belong to the new transaction.
#[test]
fn a_cursor_moves_to_another_transaction_during_a_call() {
    struct Move {
        crsr: ib_crsr_t,
        tpl: ib_tpl_t,
        n: u32,
        to: ib_trx_t,
        done: Vec<ib_err_t>,
    }
    /// # Safety
    ///
    /// All handles are live.
    unsafe fn move_cursor(m: &mut Move) {
        // SAFETY: as documented.
        unsafe {
            m.done.push(ib_cursor_reset(m.crsr));
            ib_cursor_attach_trx(m.crsr, m.to);
            m.done.push(ib_cursor_lock(m.crsr, 1)); // IB_LOCK_IX
            m.done.push(ib_tuple_write_u32(m.tpl, 0, m.n));
            m.done.push(ib_cursor_insert_row(m.crsr, m.tpl));
        }
    }
    unsafe extern "C" fn name(
        arg: *mut c_void,
        _name: *const c_char,
        _len: c_int,
    ) -> c_int {
        // SAFETY: the test passes a `Move`.
        unsafe {
            let m = &mut *arg.cast::<Move>();
            if m.done.is_empty() {
                move_cursor(m);
            }
        }
        0
    }
    let ms = std::time::Duration::from_millis;
    let _serial = SERIAL.lock();
    for visit in [false, true] {
        for commit_first in [false, true] {
            let _dir = start_with_table();
            // SAFETY: valid arguments and live handles throughout.
            unsafe {
                let (first, crsr, tpl) = open_and_insert();
                let mut old = 0;
                assert_eq!(ib_tuple_read_u32(tpl, 0, &mut old), SUCCESS);
                let to = ib_trx_begin(2);
                let n = old + 1000;
                let mut m = Move { crsr, tpl, n, to, done: vec![] };
                if visit {
                    // The cursor needs no latch, so the visit can go on.
                    assert_eq!(ib_schema_lock_exclusive(first), SUCCESS);
                    let arg = (&raw mut m).cast();
                    let r = ib_schema_tables_iterate(first, Some(name), arg);
                    assert_eq!(r, SUCCESS);
                } else {
                    let holder = ib_trx_begin(2);
                    assert_eq!(ib_schema_lock_exclusive(holder), SUCCESS);
                    let trx = Moved(first);
                    let wait = std::thread::spawn(move || {
                        ib_schema_lock_exclusive(trx.get())
                    });
                    std::thread::sleep(ms(200));
                    assert!(!wait.is_finished());
                    move_cursor(&mut m);
                    assert!(!wait.is_finished());
                    assert_eq!(ib_trx_commit(holder), SUCCESS);
                    assert_eq!(wait.join().unwrap(), SUCCESS);
                }
                assert_eq!(m.done, [SUCCESS; 4]);
                // The cursor stays usable when its first transaction ends.
                if commit_first {
                    assert_eq!(ib_trx_commit(first), SUCCESS);
                    assert_eq!(ib_tuple_write_u32(tpl, 0, n + 1), SUCCESS);
                    assert_eq!(ib_cursor_insert_row(crsr, tpl), SUCCESS);
                    assert_eq!(ib_cursor_close(crsr), SUCCESS);
                    assert_eq!(ib_trx_rollback(to), SUCCESS);
                    assert_eq!(all_rows(), [old]);
                } else {
                    assert_eq!(ib_trx_commit(to), SUCCESS);
                    assert_eq!(ib_cursor_close(crsr), SUCCESS);
                    assert_eq!(ib_trx_rollback(first), SUCCESS);
                    assert_eq!(all_rows(), [n]);
                }
                ib_tuple_delete(tpl);
                assert_eq!(ib_shutdown(0), SUCCESS);
            }
        }
    }
}
