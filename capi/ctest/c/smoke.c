/*
 * Smoke test of the innodb-capi C ABI, written in C against our innodb.h.
 *
 * capi_c_smoke() returns 0 when every check passes, otherwise the line
 * number of the first failed check. It covers the calls that work today
 * (version, error strings, configuration of every type, logger, table and
 * index schemas, tuples) and pins the calls that need storage to their
 * current result.
 *
 * TEMPORARY: the checks marked "TEMPORARY" expect DB_UNSUPPORTED (or a NULL
 * handle) because the storage layers are not ported yet. Change them when
 * ib_startup() starts working.
 */

#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

#include "innodb.h"

/* Test hook of innodb-capi-abi (feature "test-hooks"), not part of 1.0.6:
a cursor on a table that exists only as a schema, to reach the tuple
functions before tables can be opened. */
ib_err_t innodb_capi_test_cursor_from_schema(
	ib_tbl_sch_t ib_tbl_sch, ib_id_t table_id, ib_crsr_t* ib_crsr);

int capi_c_smoke(const char* dir);

#define CHECK(expr) do { if (!(expr)) { return(__LINE__); } } while (0)
#define CHECK_ERR(expr, err) CHECK((expr) == (err))

static int	n_logged;
static char	last_log[512];

static int
test_logger(ib_msg_stream_t stream, const char* fmt, ...)
{
	(void) stream;
	(void) fmt;
	/* Our library always calls the logger as (stream, "%s", msg). */
	{
		va_list	ap;
		va_start(ap, fmt);
		strncpy(last_log, va_arg(ap, const char*), sizeof(last_log) - 1);
		va_end(ap);
	}
	++n_logged;
	return(0);
}

static void
test_hook(void)
{
}

static int
check_config(void)
{
	ib_cfg_type_t	type;
	ib_ulint_t	ulint_val = 0;
	unsigned long	ulong_val = 0;
	ib_bool_t	bool_val = 99;
	const char*	text_val = NULL;
	ib_cb_t		cb_val = NULL;
	const char**	names = NULL;
	ib_u32_t	n_names = 0;

	CHECK_ERR(ib_cfg_var_get_type("buffer_pool_size", &type), DB_SUCCESS);
	CHECK(type == IB_CFG_ULINT);
	CHECK_ERR(ib_cfg_var_get_type("flush_method", &type), DB_SUCCESS);
	CHECK(type == IB_CFG_TEXT);
	CHECK_ERR(ib_cfg_var_get_type("no_such_var", &type), DB_NOT_FOUND);

	/* ulint */
	CHECK_ERR(ib_cfg_get("buffer_pool_size", &ulint_val), DB_SUCCESS);
	CHECK(ulint_val == 8 * 1024 * 1024);
	CHECK_ERR(ib_cfg_set_int("buffer_pool_size", 16 * 1024 * 1024),
		  DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("buffer_pool_size", &ulint_val), DB_SUCCESS);
	CHECK(ulint_val == 16 * 1024 * 1024);
	CHECK_ERR(ib_cfg_set_int("buffer_pool_size", 1024), DB_INVALID_INPUT);

	/* ulong */
	CHECK_ERR(ib_cfg_set_int("flush_log_at_trx_commit", 2), DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("flush_log_at_trx_commit", &ulong_val),
		  DB_SUCCESS);
	CHECK(ulong_val == 2);
	CHECK_ERR(ib_cfg_set_int("flush_log_at_trx_commit", 7),
		  DB_INVALID_INPUT);

	/* bool */
	CHECK_ERR(ib_cfg_set_bool_off("checksums"), DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("checksums", &bool_val), DB_SUCCESS);
	CHECK(bool_val == IB_FALSE);
	CHECK_ERR(ib_cfg_set_bool_on("checksums"), DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("checksums", &bool_val), DB_SUCCESS);
	CHECK(bool_val == IB_TRUE);

	/* text */
	CHECK_ERR(ib_cfg_set_text("data_home_dir", "/tmp/innodb/"),
		  DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("data_home_dir", &text_val), DB_SUCCESS);
	CHECK(text_val != NULL && strcmp(text_val, "/tmp/innodb/") == 0);
	CHECK_ERR(ib_cfg_set_text("data_home_dir", "no_slash"),
		  DB_INVALID_INPUT);
	CHECK_ERR(ib_cfg_set_text("flush_method", "O_DIRECT"), DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("flush_method", &text_val), DB_SUCCESS);
	CHECK(strcmp(text_val, "O_DIRECT") == 0);
	CHECK_ERR(ib_cfg_set_text("version", "9.9"), DB_READONLY);
	CHECK_ERR(ib_cfg_get("version", &text_val), DB_SUCCESS);
	CHECK(strcmp(text_val, "1.0.6.6750") == 0);

	/* callback */
	CHECK_ERR(ib_cfg_get("pre_rollback_hook", &cb_val), DB_SUCCESS);
	CHECK(cb_val == NULL);
	CHECK_ERR(ib_cfg_set_callback("pre_rollback_hook", test_hook),
		  DB_SUCCESS);
	CHECK_ERR(ib_cfg_get("pre_rollback_hook", &cb_val), DB_SUCCESS);
	CHECK(cb_val == test_hook);

	CHECK_ERR(ib_cfg_set_int("no_such_var", 1), DB_NOT_FOUND);

	CHECK_ERR(ib_cfg_get_all(&names, &n_names), DB_SUCCESS);
	CHECK(n_names == 36);
	CHECK(strcmp(names[0], "adaptive_hash_index") == 0);
	CHECK(strcmp(names[35], "version") == 0);
	free(names);

	return(0);
}

static int
check_schema_and_tuples(void)
{
	ib_tbl_sch_t	sch = NULL;
	ib_tbl_sch_t	bad = NULL;
	ib_idx_sch_t	pk = NULL;
	ib_idx_sch_t	sec = NULL;
	ib_idx_sch_t	gen = NULL;
	ib_crsr_t	crsr = NULL;
	ib_crsr_t	sec_crsr = NULL;
	ib_crsr_t	no_crsr = NULL;
	ib_tpl_t	row;
	ib_tpl_t	row2;
	ib_tpl_t	key;
	ib_tpl_t	sec_key;
	ib_tpl_t	clust_key = NULL;
	ib_col_meta_t	meta;
	ib_u32_t	u32 = 0;
	ib_i32_t	i32 = 0;
	ib_i64_t	i64 = 0;
	double		d = 0;
	char		buf[32];

	CHECK_ERR(ib_table_schema_create("bad", &bad, IB_TBL_COMPACT, 0),
		  DB_DATA_MISMATCH);
	CHECK_ERR(ib_table_schema_create("test/t1", &sch, IB_TBL_COMPACT, 0),
		  DB_SUCCESS);

	CHECK_ERR(ib_tbl_sch_add_u32_col(sch, "c1"), DB_SUCCESS);
	CHECK_ERR(ib_tbl_sch_add_varchar_col(sch, "c2", 10), DB_SUCCESS);
	CHECK_ERR(ib_table_schema_add_col(sch, "c3", IB_INT, IB_COL_NONE, 0, 8),
		  DB_SUCCESS);
	CHECK_ERR(ib_table_schema_add_col(sch, "c4", IB_DOUBLE, IB_COL_NONE,
					  0, 8), DB_SUCCESS);
	CHECK_ERR(ib_tbl_sch_add_blob_col(sch, "c5"), DB_SUCCESS);
	CHECK_ERR(ib_tbl_sch_add_u32_col(sch, "C1"), DB_DUPLICATE_KEY);
	CHECK_ERR(ib_table_schema_add_col(sch, "c6", IB_INT, IB_COL_NONE, 0, 3),
		  DB_ERROR);

	CHECK_ERR(ib_table_schema_add_index(sch, "PRIMARY", &pk), DB_SUCCESS);
	CHECK_ERR(ib_index_schema_add_col(pk, "c1", 0), DB_SUCCESS);
	CHECK_ERR(ib_index_schema_add_col(pk, "c1", 0),
		  DB_COL_APPEARS_TWICE_IN_INDEX);
	CHECK_ERR(ib_index_schema_add_col(pk, "nope", 0), DB_NOT_FOUND);
	CHECK_ERR(ib_index_schema_add_col(pk, "c3", 4), DB_SCHEMA_ERROR);
	CHECK_ERR(ib_index_schema_set_clustered(pk), DB_SUCCESS);
	CHECK_ERR(ib_table_schema_add_index(sch, "PRIMARY", &gen),
		  DB_DUPLICATE_KEY);
	CHECK_ERR(ib_table_schema_add_index(sch, "GEN_CLUST_INDEX", &gen),
		  DB_INVALID_INPUT);
	CHECK_ERR(ib_table_schema_add_index(sch, "c2_idx", &sec), DB_SUCCESS);
	CHECK_ERR(ib_index_schema_add_col(sec, "c2", 5), DB_SUCCESS);
	/* Owned by the table schema: a no-op. */
	ib_index_schema_delete(sec);

	CHECK_ERR(innodb_capi_test_cursor_from_schema(sch, 42, &crsr),
		  DB_SUCCESS);

	/* Clustered row tuple: 5 user columns + 3 system columns. */
	row = ib_clust_read_tuple_create(crsr);
	CHECK(row != NULL);
	CHECK(ib_tuple_get_n_user_cols(row) == 5);
	CHECK(ib_tuple_get_n_cols(row) == 5 + IB_N_SYS_COLS);

	CHECK_ERR(ib_tuple_write_u32(row, 0, 4000000000U), DB_SUCCESS);
	CHECK_ERR(ib_tuple_read_u32(row, 0, &u32), DB_SUCCESS);
	CHECK(u32 == 4000000000U);
	CHECK_ERR(ib_tuple_read_i32(row, 0, &i32), DB_DATA_MISMATCH);
	CHECK_ERR(ib_tuple_write_i64(row, 2, -5), DB_SUCCESS);
	CHECK_ERR(ib_tuple_read_i64(row, 2, &i64), DB_SUCCESS);
	CHECK(i64 == -5);
	CHECK_ERR(ib_tuple_write_double(row, 3, 3.5), DB_SUCCESS);
	CHECK_ERR(ib_tuple_read_double(row, 3, &d), DB_SUCCESS);
	CHECK(d == 3.5);
	CHECK_ERR(ib_tuple_write_float(row, 3, 1.0f), DB_DATA_MISMATCH);

	/* VARCHAR(10) is capped at 10 bytes. */
	CHECK_ERR(ib_col_set_value(row, 1, "hello world!", 12), DB_SUCCESS);
	CHECK(ib_col_get_len(row, 1) == 10);
	CHECK(memcmp(ib_col_get_value(row, 1), "hello worl", 10) == 0);
	CHECK(ib_col_copy_value(row, 1, buf, 5) == 5);
	CHECK(memcmp(buf, "hello", 5) == 0);

	/* SQL NULL. */
	CHECK(ib_col_get_len(row, 4) == IB_SQL_NULL);
	CHECK(ib_col_get_value(row, 4) == NULL);
	CHECK_ERR(ib_col_set_value(row, 1, NULL, IB_SQL_NULL), DB_SUCCESS);
	CHECK(ib_col_get_len(row, 1) == IB_SQL_NULL);

	CHECK(ib_col_get_meta(row, 2, &meta) == 8);
	CHECK(meta.type == IB_INT && meta.type_len == 8);
	CHECK(meta.attr == IB_COL_NONE);
	CHECK(ib_col_get_meta(row, 0, &meta) == 4);
	CHECK(meta.attr == IB_COL_UNSIGNED);
	CHECK(ib_col_get_meta(row, 5, &meta) == IB_SQL_NULL);
	CHECK(meta.type == IB_SYS);

	row2 = ib_clust_read_tuple_create(crsr);
	CHECK_ERR(ib_tuple_copy(row2, row), DB_SUCCESS);
	CHECK_ERR(ib_tuple_read_u32(row2, 0, &u32), DB_SUCCESS);
	CHECK(u32 == 4000000000U);
	row2 = ib_tuple_clear(row2);
	CHECK(row2 != NULL);
	CHECK(ib_col_get_len(row2, 0) == IB_SQL_NULL);

	key = ib_clust_search_tuple_create(crsr);
	CHECK(key != NULL && ib_tuple_get_n_cols(key) == 1);
	CHECK_ERR(ib_tuple_copy(key, row), DB_DATA_MISMATCH);

	/* Secondary index on c2: key is c2 followed by the primary key c1. */
	CHECK_ERR(ib_cursor_open_index_using_name(crsr, "c2_idx", &sec_crsr),
		  DB_SUCCESS);
	CHECK_ERR(ib_cursor_open_index_using_name(crsr, "nope", &no_crsr),
		  DB_TABLE_NOT_FOUND);
	CHECK(no_crsr == NULL);
	sec_key = ib_sec_search_tuple_create(sec_crsr);
	CHECK(sec_key != NULL);
	CHECK(ib_tuple_get_n_user_cols(sec_key) == 1);
	CHECK(ib_tuple_get_n_cols(sec_key) == 2);
	CHECK_ERR(ib_tuple_write_u32(sec_key, 1, 7), DB_SUCCESS);
	CHECK_ERR(ib_tuple_get_cluster_key(crsr, &clust_key, sec_key),
		  DB_SUCCESS);
	CHECK_ERR(ib_tuple_read_u32(clust_key, 0, &u32), DB_SUCCESS);
	CHECK(u32 == 7);

	CHECK(ib_cursor_is_positioned(crsr) == IB_FALSE);
	ib_cursor_set_match_mode(crsr, IB_EXACT_MATCH);
	ib_cursor_set_cluster_access(sec_crsr);
	ib_cursor_stmt_begin(crsr);
	/* No transaction attached (1.0.6 asserts). */
	CHECK_ERR(ib_cursor_insert_row(crsr, row), DB_ERROR);
	/* TEMPORARY: row operations need storage. */
	CHECK_ERR(ib_cursor_first(crsr), DB_UNSUPPORTED);

	/* NULL handles. */
	CHECK(ib_tuple_get_n_cols(NULL) == 0);
	CHECK(ib_clust_read_tuple_create(NULL) == NULL);
	CHECK_ERR(ib_cursor_close(NULL), DB_INVALID_INPUT);
	CHECK_ERR(ib_col_set_value(NULL, 0, "x", 1), DB_INVALID_INPUT);

	ib_tuple_delete(clust_key);
	ib_tuple_delete(sec_key);
	ib_tuple_delete(key);
	ib_tuple_delete(row2);
	ib_tuple_delete(row);
	CHECK_ERR(ib_cursor_close(sec_crsr), DB_SUCCESS);
	CHECK_ERR(ib_cursor_close(crsr), DB_SUCCESS);
	ib_table_schema_delete(sch);

	return(0);
}

int
capi_c_smoke(const char* dir)
{
	int		line;
	ib_trx_t	trx;
	ib_i64_t	val = 0;

	CHECK(ib_api_version() == ((ib_u64_t) 3 << 32));
	CHECK(strcmp(ib_strerror(DB_DUPLICATE_KEY), "Duplicate key") == 0);
	CHECK(strcmp(ib_strerror(DB_SUCCESS), "Success") == 0);
	CHECK(strcmp(ib_strerror((ib_err_t) 12345), "Unknown error") == 0);

	CHECK_ERR(ib_init(), DB_SUCCESS);
	ib_logger_set(test_logger, stderr);

	if ((line = check_config()) != 0) {
		return(line);
	}

	/* An unknown file format is DB_UNSUPPORTED and is logged. */
	CHECK_ERR(ib_startup("NoSuchFormat"), DB_UNSUPPORTED);
	CHECK(n_logged > 0);
	CHECK(strstr(last_log, "NoSuchFormat") != NULL);

	/* The data and log files go to the test's directory. */
	CHECK_ERR(ib_cfg_set_text("data_home_dir", dir), DB_SUCCESS);
	CHECK_ERR(ib_cfg_set_text("log_group_home_dir", dir), DB_SUCCESS);
	CHECK_ERR(ib_cfg_set_text("flush_method", "fsync"), DB_SUCCESS);
	CHECK_ERR(ib_cfg_set_int("log_file_size", 4 * 1024 * 1024),
		  DB_SUCCESS);
	CHECK_ERR(ib_startup("Barracuda"), DB_SUCCESS);
	CHECK_ERR(ib_startup("Barracuda"), DB_ERROR);
	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	CHECK(trx != NULL);
	CHECK(ib_trx_state(trx) == IB_TRX_ACTIVE);
	CHECK_ERR(ib_schema_unlock(trx), DB_SCHEMA_NOT_LOCKED);
	CHECK_ERR(ib_schema_lock_exclusive(trx), DB_SUCCESS);
	CHECK(ib_schema_lock_is_exclusive(trx) == IB_TRUE);
	CHECK_ERR(ib_trx_commit(trx), DB_SUCCESS);
	CHECK(ib_trx_state(NULL) == IB_TRX_NOT_STARTED);
	CHECK_ERR(ib_trx_commit(NULL), DB_INVALID_INPUT);

	/* Validation before storage is real. */
	CHECK(ib_database_create("a/b") == IB_FALSE);
	CHECK_ERR(ib_status_get_i64("no_such_status", &val), DB_NOT_FOUND);
	CHECK_ERR(ib_table_truncate("bad", (ib_id_t*) &val), DB_DATA_MISMATCH);
	CHECK_ERR(ib_status_get_i64("page_size", &val), DB_SUCCESS);
	CHECK(val == 16384);
	CHECK_ERR(ib_status_get_i64("read_req_pending", &val), DB_SUCCESS);
	CHECK(ib_database_create("test") == IB_TRUE);
	CHECK_ERR(ib_table_get_id("test/none", (ib_id_t*) &val),
		  DB_TABLE_NOT_FOUND);
	/* No SQL parser, by decision. */
	CHECK_ERR(ib_exec_sql("PROCEDURE P() IS BEGIN NULL; END;", 0),
		  DB_UNSUPPORTED);
	CHECK_ERR(ib_exec_ddl_sql("x", 1, 42), DB_UNSUPPORTED);

	if ((line = check_schema_and_tuples()) != 0) {
		return(line);
	}

	CHECK_ERR(ib_shutdown(IB_SHUTDOWN_NORMAL), DB_SUCCESS);
	/* No engine started: shutdown is DB_SUCCESS, as in 1.0.6. */
	CHECK_ERR(ib_init(), DB_SUCCESS);
	CHECK_ERR(ib_shutdown(IB_SHUTDOWN_NORMAL), DB_SUCCESS);
	/* Configuration is gone after shutdown. */
	CHECK_ERR(ib_cfg_set_int("buffer_pool_size", 16 * 1024 * 1024),
		  DB_ERROR);
	ib_logger_set(NULL, NULL);

	return(0);
}
