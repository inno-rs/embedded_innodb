/*
 * innodb.h: public C interface of the Rust port of Embedded InnoDB.
 *
 * Source-compatible with the innodb.h of Embedded InnoDB 1.0.6: the same
 * type names, enum values, error codes, macros and function prototypes, so
 * programs written against 1.0.6 compile unchanged and link against
 * libinnodb built by the `innodb-capi` crate of this repository.
 *
 * This file was written for this project. It reproduces the interface
 * (declarations and constant values), not the text, of the original
 * header. Per-function documentation: docs/compat/API.md and the book
 * chapter "C ABI".
 *
 * Status: every function exists; those that need storage (startup,
 * transactions, DDL, cursors on real tables) currently return
 * DB_UNSUPPORTED. See the book chapter for the list.
 */

#ifndef INNODB_H
#define INNODB_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stdio.h>
#include <stdint.h>

/* ---------------------------------------------------------------------
 * Error codes (enum db_err of 1.0.6, with the same values).
 * ------------------------------------------------------------------- */

enum db_err {
	DB_SUCCESS = 10,
	DB_ERROR,
	DB_INTERRUPTED,
	DB_OUT_OF_MEMORY,
	DB_OUT_OF_FILE_SPACE,
	DB_LOCK_WAIT,
	DB_DEADLOCK,
	DB_ROLLBACK,
	DB_DUPLICATE_KEY,
	DB_QUE_THR_SUSPENDED,
	DB_MISSING_HISTORY,
	DB_CLUSTER_NOT_FOUND = 30,
	DB_TABLE_NOT_FOUND,
	DB_MUST_GET_MORE_FILE_SPACE,
	DB_TABLE_IS_BEING_USED,
	DB_TOO_BIG_RECORD,
	DB_LOCK_WAIT_TIMEOUT,
	DB_NO_REFERENCED_ROW,
	DB_ROW_IS_REFERENCED,
	DB_CANNOT_ADD_CONSTRAINT,
	DB_CORRUPTION,
	DB_COL_APPEARS_TWICE_IN_INDEX,
	DB_CANNOT_DROP_CONSTRAINT,
	DB_NO_SAVEPOINT,
	DB_TABLESPACE_ALREADY_EXISTS,
	DB_TABLESPACE_DELETED,
	DB_LOCK_TABLE_FULL,
	DB_FOREIGN_DUPLICATE_KEY,
	DB_TOO_MANY_CONCURRENT_TRXS,
	DB_UNSUPPORTED,
	DB_PRIMARY_KEY_IS_NULL,
	DB_FATAL,

	/* Partial failure codes. */
	DB_FAIL = 1000,
	DB_OVERFLOW,
	DB_UNDERFLOW,
	DB_STRONG_FAIL,
	DB_ZIP_OVERFLOW,
	DB_RECORD_NOT_FOUND = 1500,
	DB_END_OF_INDEX,

	/* API-only codes. */
	DB_SCHEMA_ERROR = 2000,
	DB_DATA_MISMATCH,
	DB_SCHEMA_NOT_LOCKED,
	DB_NOT_FOUND,
	DB_READONLY,
	DB_INVALID_INPUT
};

#ifdef _MSC_VER
#define strncasecmp		_strnicmp
#define strcasecmp		_stricmp
#endif

#if defined(__GNUC__) && (__GNUC__ > 2) && !defined(__INTEL_COMPILER)
#define UNIV_NO_IGNORE		__attribute__ ((warn_unused_result))
#else
#define UNIV_NO_IGNORE
#endif

/* ---------------------------------------------------------------------
 * Basic types.
 * ------------------------------------------------------------------- */

#define IB_TRUE			0x1UL
#define IB_FALSE		0x0UL

typedef enum db_err		ib_err_t;
typedef unsigned char		ib_byte_t;
typedef unsigned long int	ib_ulint_t;
typedef void*			ib_opaque_t;
typedef ib_ulint_t		ib_bool_t;
typedef ib_opaque_t		ib_charset_t;

typedef int8_t			ib_i8_t;
typedef uint8_t			ib_u8_t;
typedef int16_t			ib_i16_t;
typedef uint16_t		ib_u16_t;
typedef int32_t			ib_i32_t;
typedef uint32_t		ib_u32_t;
typedef int64_t			ib_i64_t;
typedef uint64_t		ib_u64_t;

/* Table id, or packed index id ((table id << 32) | index id). */
typedef ib_u64_t		ib_id_t;

/* ---------------------------------------------------------------------
 * Enumerations.
 * ------------------------------------------------------------------- */

/* Type of a configuration variable (ib_cfg_var_get_type()). */
typedef enum {
	IB_CFG_IBOOL,			/* ib_bool_t */
	IB_CFG_ULINT,			/* ib_ulint_t */
	IB_CFG_ULONG,			/* unsigned long */
	IB_CFG_TEXT,			/* const char* */
	IB_CFG_CB			/* ib_cb_t */
} ib_cfg_type_t;

/* Column main type. */
typedef enum {
	IB_VARCHAR = 1,
	IB_CHAR = 2,
	IB_BINARY = 3,
	IB_VARBINARY = 4,
	IB_BLOB = 5,
	IB_INT = 6,
	IB_SYS = 8,
	IB_FLOAT = 9,
	IB_DOUBLE = 10,
	IB_DECIMAL = 11,
	IB_VARCHAR_ANYCHARSET = 12,
	IB_CHAR_ANYCHARSET = 13
} ib_col_type_t;

/* Table row format. */
typedef enum {
	IB_TBL_REDUNDANT,
	IB_TBL_COMPACT,
	IB_TBL_DYNAMIC,
	IB_TBL_COMPRESSED
} ib_tbl_fmt_t;

/* Column attribute flags (may be or-ed). */
typedef enum {
	IB_COL_NONE = 0,
	IB_COL_NOT_NULL = 1,
	IB_COL_UNSIGNED = 2,
	IB_COL_NOT_USED = 4,
	IB_COL_CUSTOM1 = 8,
	IB_COL_CUSTOM2 = 16,
	IB_COL_CUSTOM3 = 32
} ib_col_attr_t;

/* Lock modes. */
typedef enum {
	IB_LOCK_IS = 0,
	IB_LOCK_IX,
	IB_LOCK_S,
	IB_LOCK_X,
	IB_LOCK_NOT_USED,
	IB_LOCK_NONE,
	IB_LOCK_NUM = IB_LOCK_NONE
} ib_lck_mode_t;

/* Search modes of ib_cursor_moveto(). */
typedef enum {
	IB_CUR_G = 1,
	IB_CUR_GE = 2,
	IB_CUR_L = 3,
	IB_CUR_LE = 4
} ib_srch_mode_t;

/* Key matching of ib_cursor_moveto(). */
typedef enum {
	IB_CLOSEST_MATCH,
	IB_EXACT_MATCH,
	IB_EXACT_PREFIX
} ib_match_mode_t;

/* Column metadata (ib_col_get_meta()). */
typedef struct {
	ib_col_type_t	type;
	ib_col_attr_t	attr;
	ib_u32_t	type_len;
	ib_u16_t	client_type;
	ib_charset_t*	charset;
} ib_col_meta_t;

/* Transaction state (ib_trx_state()). */
typedef enum {
	IB_TRX_NOT_STARTED,
	IB_TRX_ACTIVE,
	IB_TRX_COMMITTED_IN_MEMORY,
	IB_TRX_PREPARED
} ib_trx_state_t;

/* Transaction isolation level. */
typedef enum {
	IB_TRX_READ_UNCOMMITTED = 0,
	IB_TRX_READ_COMMITTED = 1,
	IB_TRX_REPEATABLE_READ = 2,
	IB_TRX_SERIALIZABLE = 3
} ib_trx_level_t;

/* Shutdown mode (ib_shutdown()). */
typedef enum {
	IB_SHUTDOWN_NORMAL,
	IB_SHUTDOWN_NO_IBUFMERGE_PURGE,
	IB_SHUTDOWN_NO_BUFPOOL_FLUSH
} ib_shutdown_t;

/* ---------------------------------------------------------------------
 * Callbacks and handles.
 * ------------------------------------------------------------------- */

/* Generic callback stored in an IB_CFG_CB configuration variable. */
typedef void (*ib_cb_t)(void);

/* Stream handed to the logger; treat it as opaque. Default: stderr. */
typedef FILE* ib_msg_stream_t;

/* Logger with fprintf(3) semantics (ib_logger_set()). */
typedef int (*ib_msg_log_t)(ib_msg_stream_t, const char*, ...);

/* Opaque handles. Ownership rules: see the book chapter "C ABI". */
typedef struct ib_tpl_struct*		ib_tpl_t;
typedef struct ib_trx_struct*		ib_trx_t;
typedef struct ib_crsr_struct*		ib_crsr_t;
typedef struct ib_tbl_sch_struct*	ib_tbl_sch_t;
typedef struct ib_idx_sch_struct*	ib_idx_sch_t;

/* Which callbacks of an ib_schema_visitor_t are called. */
typedef enum {
	IB_SCHEMA_VISITOR_TABLE = 1,
	IB_SCHEMA_VISITOR_TABLE_COL = 2,
	IB_SCHEMA_VISITOR_TABLE_AND_INDEX = 3,
	IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL = 4
} ib_schema_visitor_version_t;

/* Visitor callbacks return 0 to continue, non-zero to stop. */
typedef int (*ib_schema_visitor_table_all_t)(
	void*		arg,
	const char*	name,
	int		name_len);

typedef int (*ib_schema_visitor_table_t)(
	void*		arg,
	const char*	name,
	ib_tbl_fmt_t	tbl_fmt,
	ib_ulint_t	page_size,
	int		n_cols,
	int		n_indexes);

typedef int (*ib_schema_visitor_table_col_t)(
	void*		arg,
	const char*	name,
	ib_col_type_t	col_type,
	ib_ulint_t	len,
	ib_col_attr_t	attr);

typedef int (*ib_schema_visitor_index_t)(
	void*		arg,
	const char*	name,
	ib_bool_t	clustered,
	ib_bool_t	unique,
	int		n_cols);

typedef int (*ib_schema_visitor_index_col_t)(
	void*		arg,
	const char*	name,
	ib_ulint_t	prefix_len);

typedef struct {
	ib_schema_visitor_version_t	version;
	ib_schema_visitor_table_t	table;
	ib_schema_visitor_table_col_t	table_col;
	ib_schema_visitor_index_t	index;
	ib_schema_visitor_index_col_t	index_col;
} ib_schema_visitor_t;

/* ---------------------------------------------------------------------
 * Constants and convenience macros.
 * ------------------------------------------------------------------- */

#define IB_SQL_NULL		0xFFFFFFFF
#define IB_N_SYS_COLS		3
#define MAX_TEXT_LEN		4096
#define IB_MAX_COL_NAME_LEN	(64 * 3)
#define IB_MAX_TABLE_NAME_LEN	(64 * 3)

#define ib_tbl_sch_add_blob_col(s, n)					\
	ib_table_schema_add_col(s, n, IB_BLOB, IB_COL_NONE, 0, 0)

#define ib_tbl_sch_add_text_col(s, n)					\
	ib_table_schema_add_col(s, n, IB_VARCHAR, IB_COL_NONE, 0,	\
				MAX_TEXT_LEN)

#define ib_tbl_sch_add_varchar_col(s, n, l)				\
	ib_table_schema_add_col(s, n, IB_VARCHAR, IB_COL_NONE, 0, l)

#define ib_tbl_sch_add_u32_col(s, n)					\
	ib_table_schema_add_col(s, n, IB_INT, IB_COL_UNSIGNED, 0, 4)

#define ib_tbl_sch_add_u64_col(s, n)					\
	ib_table_schema_add_col(s, n, IB_INT, IB_COL_UNSIGNED, 0, 8)

#define ib_tbl_sch_add_u64_notnull_col(s, n)				\
	ib_table_schema_add_col(s, n, IB_INT,				\
				IB_COL_NOT_NULL | IB_COL_UNSIGNED, 0, 8)

#define ib_cfg_set_int(name, value)	ib_cfg_set(name, value)
#define ib_cfg_set_text(name, value)	ib_cfg_set(name, value)
#define ib_cfg_set_bool_on(name)	ib_cfg_set(name, IB_TRUE)
#define ib_cfg_set_bool_off(name)	ib_cfg_set(name, IB_FALSE)
#define ib_cfg_set_callback(name, value) ib_cfg_set(name, value)

/* ---------------------------------------------------------------------
 * Startup, shutdown and configuration.
 * ------------------------------------------------------------------- */

ib_u64_t ib_api_version(void) UNIV_NO_IGNORE;

ib_err_t ib_init(void) UNIV_NO_IGNORE;

ib_err_t ib_startup(const char* format) UNIV_NO_IGNORE;

ib_err_t ib_shutdown(ib_shutdown_t flag) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Transactions.
 * ------------------------------------------------------------------- */

ib_err_t ib_trx_start(
	ib_trx_t	ib_trx,
	ib_trx_level_t	ib_trx_level) UNIV_NO_IGNORE;

ib_trx_t ib_trx_begin(ib_trx_level_t ib_trx_level) UNIV_NO_IGNORE;

ib_trx_state_t ib_trx_state(ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_err_t ib_trx_release(ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_err_t ib_trx_commit(ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_err_t ib_trx_rollback(ib_trx_t ib_trx) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Table and index schemas.
 * ------------------------------------------------------------------- */

ib_err_t ib_table_schema_add_col(
	ib_tbl_sch_t	ib_tbl_sch,
	const char*	name,
	ib_col_type_t	ib_col_type,
	ib_col_attr_t	ib_col_attr,
	ib_u16_t	client_type,
	ib_ulint_t	len) UNIV_NO_IGNORE;

ib_err_t ib_table_schema_add_index(
	ib_tbl_sch_t	ib_tbl_sch,
	const char*	name,
	ib_idx_sch_t*	ib_idx_sch) UNIV_NO_IGNORE;

void ib_table_schema_delete(ib_tbl_sch_t ib_tbl_sch);

ib_err_t ib_table_schema_create(
	const char*	name,
	ib_tbl_sch_t*	ib_tbl_sch,
	ib_tbl_fmt_t	ib_tbl_fmt,
	ib_ulint_t	page_size) UNIV_NO_IGNORE;

ib_err_t ib_index_schema_add_col(
	ib_idx_sch_t	ib_idx_sch,
	const char*	name,
	ib_ulint_t	prefix_len) UNIV_NO_IGNORE;

ib_err_t ib_index_schema_create(
	ib_trx_t	ib_usr_trx,
	const char*	name,
	const char*	table_name,
	ib_idx_sch_t*	ib_idx_sch) UNIV_NO_IGNORE;

ib_err_t ib_index_schema_set_clustered(ib_idx_sch_t ib_idx_sch)
	UNIV_NO_IGNORE;

void ib_cursor_set_simple_select(ib_crsr_t ib_crsr);

ib_err_t ib_index_schema_set_unique(ib_idx_sch_t ib_idx_sch) UNIV_NO_IGNORE;

void ib_index_schema_delete(ib_idx_sch_t ib_idx_sch);

/* ---------------------------------------------------------------------
 * DDL.
 * ------------------------------------------------------------------- */

ib_err_t ib_table_create(
	ib_trx_t		ib_trx,
	const ib_tbl_sch_t	ib_tbl_sch,
	ib_id_t*		id) UNIV_NO_IGNORE;

ib_err_t ib_table_rename(
	ib_trx_t	ib_trx,
	const char*	old_name,
	const char*	new_name) UNIV_NO_IGNORE;

ib_err_t ib_index_create(
	ib_idx_sch_t	ib_idx_sch,
	ib_id_t*	index_id) UNIV_NO_IGNORE;

ib_err_t ib_table_drop(
	ib_trx_t	trx,
	const char*	name) UNIV_NO_IGNORE;

ib_err_t ib_index_drop(
	ib_trx_t	trx,
	ib_id_t		index_id) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Cursors.
 * ------------------------------------------------------------------- */

ib_err_t ib_cursor_open_table_using_id(
	ib_id_t		table_id,
	ib_trx_t	ib_trx,
	ib_crsr_t*	ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_open_index_using_id(
	ib_id_t		index_id,
	ib_trx_t	ib_trx,
	ib_crsr_t*	ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_open_index_using_name(
	ib_crsr_t	ib_open_crsr,
	const char*	index_name,
	ib_crsr_t*	ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_open_table(
	const char*	name,
	ib_trx_t	ib_trx,
	ib_crsr_t*	ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_reset(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_close(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_insert_row(
	ib_crsr_t	ib_crsr,
	const ib_tpl_t	ib_tpl) UNIV_NO_IGNORE;

ib_err_t ib_cursor_update_row(
	ib_crsr_t	ib_crsr,
	const ib_tpl_t	ib_old_tpl,
	const ib_tpl_t	ib_new_tpl) UNIV_NO_IGNORE;

ib_err_t ib_cursor_delete_row(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_read_row(
	ib_crsr_t	ib_crsr,
	ib_tpl_t	ib_tpl) UNIV_NO_IGNORE;

ib_err_t ib_cursor_prev(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_next(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_first(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_last(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_err_t ib_cursor_moveto(
	ib_crsr_t	ib_crsr,
	ib_tpl_t	ib_tpl,
	ib_srch_mode_t	ib_srch_mode,
	int*		result) UNIV_NO_IGNORE;

void ib_cursor_attach_trx(
	ib_crsr_t	ib_crsr,
	ib_trx_t	ib_trx);

void ib_cursor_set_match_mode(
	ib_crsr_t	ib_crsr,
	ib_match_mode_t	match_mode);

/* ---------------------------------------------------------------------
 * Tuples and columns.
 * ------------------------------------------------------------------- */

ib_err_t ib_col_set_value(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	col_no,
	const void*	src,
	ib_ulint_t	len) UNIV_NO_IGNORE;

ib_ulint_t ib_col_get_len(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	i) UNIV_NO_IGNORE;

ib_ulint_t ib_col_copy_value(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	i,
	void*		dst,
	ib_ulint_t	len);

ib_err_t ib_tuple_read_i8(ib_tpl_t ib_tpl, ib_ulint_t i, ib_i8_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_u8(ib_tpl_t ib_tpl, ib_ulint_t i, ib_u8_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_i16(ib_tpl_t ib_tpl, ib_ulint_t i, ib_i16_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_u16(ib_tpl_t ib_tpl, ib_ulint_t i, ib_u16_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_i32(ib_tpl_t ib_tpl, ib_ulint_t i, ib_i32_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_u32(ib_tpl_t ib_tpl, ib_ulint_t i, ib_u32_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_i64(ib_tpl_t ib_tpl, ib_ulint_t i, ib_i64_t* ival)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_read_u64(ib_tpl_t ib_tpl, ib_ulint_t i, ib_u64_t* ival)
	UNIV_NO_IGNORE;

const void* ib_col_get_value(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	i) UNIV_NO_IGNORE;

ib_ulint_t ib_col_get_meta(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	i,
	ib_col_meta_t*	ib_col_meta);

ib_tpl_t ib_tuple_clear(ib_tpl_t ib_tpl) UNIV_NO_IGNORE;

ib_err_t ib_tuple_get_cluster_key(
	ib_crsr_t	ib_crsr,
	ib_tpl_t*	ib_dst_tpl,
	const ib_tpl_t	ib_src_tpl) UNIV_NO_IGNORE;

ib_err_t ib_tuple_copy(
	ib_tpl_t	ib_dst_tpl,
	const ib_tpl_t	ib_src_tpl) UNIV_NO_IGNORE;

ib_tpl_t ib_sec_search_tuple_create(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_tpl_t ib_sec_read_tuple_create(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_tpl_t ib_clust_search_tuple_create(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_tpl_t ib_clust_read_tuple_create(ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

ib_ulint_t ib_tuple_get_n_user_cols(const ib_tpl_t ib_tpl) UNIV_NO_IGNORE;

ib_ulint_t ib_tuple_get_n_cols(const ib_tpl_t ib_tpl) UNIV_NO_IGNORE;

void ib_tuple_delete(ib_tpl_t ib_tpl);

/* ---------------------------------------------------------------------
 * Truncate, ids, databases.
 * ------------------------------------------------------------------- */

ib_err_t ib_cursor_truncate(
	ib_crsr_t*	ib_crsr,
	ib_id_t*	table_id) UNIV_NO_IGNORE;

ib_err_t ib_table_truncate(
	const char*	table_name,
	ib_id_t*	table_id) UNIV_NO_IGNORE;

ib_err_t ib_table_get_id(
	const char*	table_name,
	ib_id_t*	table_id) UNIV_NO_IGNORE;

ib_err_t ib_index_get_id(
	const char*	table_name,
	const char*	index_name,
	ib_id_t*	index_id) UNIV_NO_IGNORE;

ib_bool_t ib_database_create(const char* dbname) UNIV_NO_IGNORE;

ib_err_t ib_database_drop(const char* dbname) UNIV_NO_IGNORE;

ib_bool_t ib_cursor_is_positioned(const ib_crsr_t ib_crsr) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Schema latch and locks.
 * ------------------------------------------------------------------- */

ib_err_t ib_schema_lock_shared(ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_err_t ib_schema_lock_exclusive(ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_bool_t ib_schema_lock_is_exclusive(const ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_bool_t ib_schema_lock_is_shared(const ib_trx_t ib_trx) UNIV_NO_IGNORE;

ib_err_t ib_schema_unlock(ib_trx_t ib_trx);

ib_err_t ib_cursor_lock(
	ib_crsr_t	ib_crsr,
	ib_lck_mode_t	ib_lck_mode) UNIV_NO_IGNORE;

ib_err_t ib_table_lock(
	ib_trx_t	ib_trx,
	ib_id_t		table_id,
	ib_lck_mode_t	ib_lck_mode) UNIV_NO_IGNORE;

ib_err_t ib_cursor_set_lock_mode(
	ib_crsr_t	ib_crsr,
	ib_lck_mode_t	ib_lck_mode) UNIV_NO_IGNORE;

void ib_cursor_set_cluster_access(ib_crsr_t ib_crsr);

/* ---------------------------------------------------------------------
 * Schema introspection.
 * ------------------------------------------------------------------- */

ib_err_t ib_table_schema_visit(
	ib_trx_t			ib_trx,
	const char*			name,
	const ib_schema_visitor_t*	visitor,
	void*				arg) UNIV_NO_IGNORE;

ib_err_t ib_schema_tables_iterate(
	ib_trx_t			ib_trx,
	ib_schema_visitor_table_all_t	visitor,
	void*				arg) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Configuration variables.
 * ------------------------------------------------------------------- */

ib_err_t ib_cfg_var_get_type(
	const char*	name,
	ib_cfg_type_t*	type) UNIV_NO_IGNORE;

/* The single variadic argument must have the variable's C type:
ib_bool_t, ib_ulint_t, unsigned long, const char* or ib_cb_t. */
ib_err_t ib_cfg_set(const char* name, ...) UNIV_NO_IGNORE;

/* value points to storage of the variable's C type. A text value stays
valid until the variable is set again or the library is shut down. */
ib_err_t ib_cfg_get(
	const char*	name,
	void*		value) UNIV_NO_IGNORE;

/* *names is allocated with malloc(); release it with free(). The strings
themselves are static. */
ib_err_t ib_cfg_get_all(
	const char***	names,
	ib_u32_t*	names_num) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Savepoints.
 * ------------------------------------------------------------------- */

void ib_savepoint_take(
	ib_trx_t	ib_trx,
	const void*	name,
	ib_ulint_t	name_len);

ib_err_t ib_savepoint_release(
	ib_trx_t	ib_trx,
	const void*	name,
	ib_ulint_t	name_len) UNIV_NO_IGNORE;

ib_err_t ib_savepoint_rollback(
	ib_trx_t	ib_trx,
	const void*	name,
	ib_ulint_t	name_len) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Typed column access.
 * ------------------------------------------------------------------- */

ib_err_t ib_tuple_write_i8(ib_tpl_t ib_tpl, int col_no, ib_i8_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_i16(ib_tpl_t ib_tpl, int col_no, ib_i16_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_i32(ib_tpl_t ib_tpl, int col_no, ib_i32_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_i64(ib_tpl_t ib_tpl, int col_no, ib_i64_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_u8(ib_tpl_t ib_tpl, int col_no, ib_u8_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_u16(ib_tpl_t ib_tpl, int col_no, ib_u16_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_u32(ib_tpl_t ib_tpl, int col_no, ib_u32_t val)
	UNIV_NO_IGNORE;
ib_err_t ib_tuple_write_u64(ib_tpl_t ib_tpl, int col_no, ib_u64_t val)
	UNIV_NO_IGNORE;

void ib_cursor_stmt_begin(ib_crsr_t ib_crsr);

ib_err_t ib_tuple_write_double(ib_tpl_t ib_tpl, int col_no, double val)
	UNIV_NO_IGNORE;

ib_err_t ib_tuple_read_double(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	col_no,
	double*		dval) UNIV_NO_IGNORE;

ib_err_t ib_tuple_write_float(ib_tpl_t ib_tpl, int col_no, float val)
	UNIV_NO_IGNORE;

ib_err_t ib_tuple_read_float(
	ib_tpl_t	ib_tpl,
	ib_ulint_t	col_no,
	float*		fval) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Logging, errors, status.
 * ------------------------------------------------------------------- */

/* Routes the library's messages to ib_msg_log(ib_msg_stream, ...).
NULL ib_msg_log discards them. */
void ib_logger_set(
	ib_msg_log_t	ib_msg_log,
	ib_msg_stream_t	ib_msg_stream);

const char* ib_strerror(ib_err_t db_errno) UNIV_NO_IGNORE;

ib_err_t ib_status_get_i64(
	const char*	name,
	ib_i64_t*	dst) UNIV_NO_IGNORE;

/* ---------------------------------------------------------------------
 * Declared in 1.0.6's internal api0api.h rather than innodb.h; exported
 * by this library too so that all 110 ib_* symbols exist.
 * ------------------------------------------------------------------- */

/* Internal SQL; not ported, always DB_UNSUPPORTED. */
ib_err_t ib_exec_sql(const char* sql, ib_ulint_t n_args, ...);
ib_err_t ib_exec_ddl_sql(const char* sql, ib_ulint_t n_args, ...);

/* ib_init() and ib_shutdown() call these; they reset / drop the
configuration only. */
ib_err_t ib_cfg_init(void);
ib_err_t ib_cfg_shutdown(void);

/* ---------------------------------------------------------------------
 * Extensions, not in 1.0.6: reads as of a past LSN. An LSN is only valid
 * until ib_shutdown().
 * ------------------------------------------------------------------- */

/* Commits like ib_trx_commit() and sets *lsn to the commit LSN, or to 0 if
the transaction wrote nothing. */
ib_err_t ib_trx_commit_with_lsn(
	ib_trx_t	ib_trx,
	ib_u64_t*	lsn) UNIV_NO_IGNORE;

/* Starts a read-only transaction that sees the transactions committed at or
below lsn. DB_MISSING_HISTORY if their history is gone, DB_INVALID_INPUT if
lsn is above the current LSN. Writes, locks and DDL give DB_READONLY. */
ib_err_t ib_trx_begin_at_lsn(
	ib_u64_t	lsn,
	ib_trx_t*	ib_trx) UNIV_NO_IGNORE;

/* The oldest LSN that can be read at now, and the current one. */
ib_err_t ib_lsn_readable(
	ib_u64_t*	oldest,
	ib_u64_t*	current) UNIV_NO_IGNORE;

/* For ib_history_set_retention(): keep all until ib_history_trim(). */
#define IB_HISTORY_KEEP_ALL	((ib_u64_t) -1)

/* Keeps the history of the last log_bytes bytes of log. The default is 0:
none that no open transaction needs. */
ib_err_t ib_history_set_retention(ib_u64_t log_bytes) UNIV_NO_IGNORE;

/* Removes the history that only reads as of an LSN before lsn need, but
nothing that an open transaction needs. */
ib_err_t ib_history_trim(ib_u64_t lsn) UNIV_NO_IGNORE;

/* ----------------------------------------------------------------------
 * Extensions, not in 1.0.6: the size of the buffer pool. It can change
 * while the engine runs if the variable buffer_pool_impl is "vmcache", up
 * to buffer_pool_size_max. Both are set before ib_startup().
 * ------------------------------------------------------------------- */

/* Makes the buffer pool bytes large. A part of a page (16 KiB) at the end
doesn't count, as with buffer_pool_size, which is bytes afterwards. After an
error the pool has its old size:
DB_UNSUPPORTED		this kind of pool has a fixed size
DB_ERROR		no engine is started: before the end of ib_startup(), or
			after ib_shutdown() has begun
DB_INTERRUPTED		ib_shutdown() has begun during the call
DB_FAIL			another resize is running
DB_INVALID_INPUT	bytes is not within ib_buffer_pool_limits()
DB_LOCK_WAIT_TIMEOUT	too many pages stayed in use
others			a changed page could not be written; an I/O error is
			DB_ERROR, too */
ib_err_t ib_buffer_pool_resize(ib_u64_t bytes) UNIV_NO_IGNORE;

/* The sizes in bytes that ib_buffer_pool_resize() accepts. DB_UNSUPPORTED,
DB_ERROR and DB_INTERRUPTED as above. */
ib_err_t ib_buffer_pool_limits(
	ib_u64_t*	min,
	ib_u64_t*	max) UNIV_NO_IGNORE;

#ifdef __cplusplus
}
#endif

#endif /* INNODB_H */
