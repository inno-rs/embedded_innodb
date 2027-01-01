/* The ib_* API differential test program: one source, compiled against the
original Embedded InnoDB 1.0.6 C library and against our C ABI
(tests/api_diff.rs builds and runs both). Usage: api_diff <scenario>; with
no argument it lists the scenarios. Each scenario runs in a fresh, empty
current directory and prints only what the API returns (error codes, ids,
values, tuple layouts), so the two outputs must be identical.

Steps on which the C library crashes (assertion, segfault), hangs or has
undefined behaviour are wrapped in C_UB(...): they run only when the
environment variable API_DIFF_UB is set (to exercise our side by hand);
tests/api_diff.rs (EXCLUDED) documents each one and what we do instead. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "innodb.h"

ib_err_t ib_exec_sql(const char* sql, ib_ulint_t n_args, ...);
ib_err_t ib_exec_ddl_sql(const char* sql, ib_ulint_t n_args, ...);

#define E(label, expr) do { ib_err_t _e = (expr); \
	printf("%-48s = %d %s\n", label, (int) _e, ib_strerror(_e)); \
	fflush(stdout); } while (0)
/* A step on which the C library crashes, hangs or has undefined behaviour:
skipped unless API_DIFF_UB is set. See EXCLUDED in tests/api_diff.rs. */
#define C_UB(stmt) do { if (getenv("API_DIFF_UB")) { stmt; } } while (0)
#define P(...) do { printf(__VA_ARGS__); fflush(stdout); } while (0)

static void hex(const void* p, ib_ulint_t len)
{
	ib_ulint_t i;
	if (p == NULL || len == IB_SQL_NULL) { P("NULL"); return; }
	for (i = 0; i < len && i < 32; i++) P("%02x", ((const unsigned char*) p)[i]);
}

static void dump_tpl(const char* label, ib_tpl_t t)
{
	ib_ulint_t i, n = ib_tuple_get_n_cols(t);
	P("%s: n_cols=%lu n_user=%lu\n", label, (unsigned long) n,
	  (unsigned long) ib_tuple_get_n_user_cols(t));
	for (i = 0; i < n; i++) {
		ib_col_meta_t m;
		ib_ulint_t len = ib_col_get_meta(t, i, &m);
		P("  col%lu type=%d len=%lu attr=%d ctype=%d data_len=%ld val=",
		  (unsigned long) i, (int) m.type, (unsigned long) m.type_len,
		  (int) m.attr, (int) m.client_type,
		  len == IB_SQL_NULL ? -1L : (long) len);
		hex(ib_col_get_value(t, i), len);
		P("\n");
	}
}

static void start(void)
{
	E("ib_init", ib_init());
	E("cfg data_home_dir", ib_cfg_set_text("data_home_dir", "./"));
	E("cfg log_group_home_dir", ib_cfg_set_text("log_group_home_dir", "./"));
	E("cfg log_file_size", ib_cfg_set_int("log_file_size", 4 * 1024 * 1024));
	E("cfg file_per_table", ib_cfg_set_bool_on("file_per_table"));
	E("cfg lock_wait_timeout", ib_cfg_set_int("lock_wait_timeout", 3));
	E("ib_startup", ib_startup("barracuda"));
	P("ib_database_create(test) = %d\n", (int) ib_database_create("test"));
}

static void stop(void)
{
	E("ib_shutdown", ib_shutdown(IB_SHUTDOWN_NORMAL));
}

static ib_trx_t xtrx(void)
{
	ib_trx_t t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_err_t e = ib_schema_lock_exclusive(t);
	if (e != DB_SUCCESS) P("xlock failed %d\n", (int) e);
	return t;
}

/* test/t1: c1 INT4 NOT NULL (PK "PRIMARY"), c2 VARCHAR(10), c3 INT4;
secondary index i2(c2). */
static ib_id_t create_t1(const char* name)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_id_t id = 0; ib_trx_t t;
	ib_table_schema_create(name, &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "c1", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_col(s, "c2", IB_VARCHAR, IB_COL_NONE, 0, 10);
	ib_table_schema_add_col(s, "c3", IB_INT, IB_COL_NONE, 0, 4);
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "c1", 0);
	ib_index_schema_set_clustered(i);
	ib_table_schema_add_index(s, "i2", &i);
	ib_index_schema_add_col(i, "c2", 0);
	t = xtrx();
	E("create_t1 ib_table_create", ib_table_create(t, s, &id));
	E("create_t1 commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	return id;
}

static void ins_t1(const char* name, int c1, const char* c2, int c3)
{
	ib_trx_t t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_crsr_t c; ib_tpl_t r;
	ib_err_t e = ib_cursor_open_table(name, t, &c);
	if (e != DB_SUCCESS) { P("ins open %d\n", (int) e); return; }
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, c1);
	if (c2) ib_col_set_value(r, 1, c2, strlen(c2));
	ib_tuple_write_i32(r, 2, c3);
	e = ib_cursor_insert_row(c, r);
	if (e != DB_SUCCESS) P("insert(%d) = %d %s\n", c1, (int) e, ib_strerror(e));
	ib_tuple_delete(r);
	ib_cursor_close(c);
	ib_trx_commit(t);
}

static void t1_rows(void)
{
	create_t1("test/t1");
	ins_t1("test/t1", 1, "bb", 10);
	ins_t1("test/t1", 2, "aa", 20);
	ins_t1("test/t1", 3, "cc", 30);
}

/* ---------------------------------------------------------------- */

static void t_sec_read(void)
{
	ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t1", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	r = ib_sec_read_tuple_create(ic);
	dump_tpl("sec_read fresh", r);
	E("first", ib_cursor_first(ic));
	E("read_row", ib_cursor_read_row(ic, r));
	dump_tpl("sec_read after read", r);
	ib_tuple_delete(r);
	r = ib_sec_search_tuple_create(ic);
	dump_tpl("sec_search", r);
	ib_tuple_delete(r);
	r = ib_clust_search_tuple_create(ic);
	dump_tpl("clust_search via sec cursor", r);
	ib_tuple_delete(r);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

/* Each way to read a number, on each column: the error, and what it writes. */
static void read_all(const char* what, ib_tpl_t t)
{
	int i, n = ib_tuple_get_n_user_cols(t);
	P("-- read all, %s\n", what);
	for (i = 0; i < n; i++) {
#define R(name, type) do { \
	type v; ib_err_t e; \
	memset(&v, 0x5a, sizeof v); \
	e = ib_tuple_read_##name(t, i, &v); \
	P("col %d " #name " %s ", i, ib_strerror(e)); hex(&v, sizeof v); P("\n"); \
} while (0)
		R(i8, ib_i8_t); R(u8, ib_u8_t); R(i16, ib_i16_t); R(u16, ib_u16_t);
		R(i32, ib_i32_t); R(u32, ib_u32_t); R(i64, ib_i64_t); R(u64, ib_u64_t);
		R(float, float); R(double, double);
#undef R
	}
}

/* Each way to write a number, on each column of a number or a VARCHAR, over a
longer value, a number or SQL NULL: the error, and what is stored. */
static void write_all(ib_tpl_t t)
{
	int i, n = ib_tuple_get_n_user_cols(t), before;
	P("-- write all\n");
	for (i = 0; i < n; i++) {
		ib_col_meta_t m;
		ib_col_get_meta(t, i, &m);
		if (m.type != IB_INT && m.type != IB_FLOAT && m.type != IB_DOUBLE
		    && m.type != IB_VARCHAR) continue;
		for (before = 0; before < 3; before++) {
#define W(name, val) do { \
	if (before == 0) ib_col_set_value(t, i, NULL, IB_SQL_NULL); \
	if (before == 1) ib_col_set_value(t, i, "abcdefgh", m.type == IB_VARCHAR ? 8 : m.type_len); \
	P("col %d " #name " %s ", i, ib_strerror(ib_tuple_write_##name(t, i, val))); \
	hex(ib_col_get_value(t, i), ib_col_get_len(t, i)); P("\n"); \
} while (0)
			W(i8, -3); W(u8, 200); W(i16, -300); W(u16, 60000);
			W(i32, -70000); W(u32, 4000000000u); W(i64, -5000000000ll); W(u64, ~0ull);
			W(float, 1.25f); W(double, -2.5);
#undef W
		}
	}
}

static ib_id_t create_t2(void)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_id_t id = 0; ib_trx_t t;
	E("schema t2", ib_table_schema_create("test/t2", &s, IB_TBL_COMPACT, 0));
	E("add a", ib_table_schema_add_col(s, "a", IB_INT, IB_COL_NOT_NULL, 0, 4));
	E("add ch", ib_table_schema_add_col(s, "ch", IB_CHAR, IB_COL_NONE, 0, 6));
	E("add cha", ib_table_schema_add_col(s, "cha", IB_CHAR_ANYCHARSET, IB_COL_NONE, 0, 6));
	E("add vc", ib_table_schema_add_col(s, "vc", IB_VARCHAR, IB_COL_NONE, 0, 4));
	E("add bin", ib_table_schema_add_col(s, "bin", IB_BINARY, IB_COL_NONE, 0, 4));
	E("add vb", ib_table_schema_add_col(s, "vb", IB_VARBINARY, IB_COL_NONE, 0, 4));
	E("add bl", ib_table_schema_add_col(s, "bl", IB_BLOB, IB_COL_NONE, 0, 0));
	E("add dec", ib_table_schema_add_col(s, "dec", IB_DECIMAL, IB_COL_NONE, 0, 4));
	E("add u", ib_table_schema_add_col(s, "u", IB_INT, IB_COL_UNSIGNED, 0, 4));
	E("add f", ib_table_schema_add_col(s, "f", IB_FLOAT, IB_COL_NONE, 0, 4));
	E("add d", ib_table_schema_add_col(s, "d", IB_DOUBLE, IB_COL_NONE, 0, 8));
	E("add ct", ib_table_schema_add_col(s, "ct", IB_INT, IB_COL_CUSTOM1, 7, 2));
	E("add vca", ib_table_schema_add_col(s, "vca", IB_VARCHAR_ANYCHARSET, IB_COL_NONE, 0, 4));
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "a", 0);
	ib_index_schema_set_clustered(i);
	t = xtrx();
	E("create t2", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	return id;
}

static void t_tuple_types(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	ib_i32_t i32 = 777; ib_u32_t u32 = 777; float fl = 1.5f; double db = 2.5;
	char buf[16]; ib_ulint_t n;
	start(); create_t2();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t2", t, &c));
	r = ib_clust_read_tuple_create(c);
	dump_tpl("t2 clust_read fresh", r);
	/* C copies the column length (6) from a 3-byte source. */
	C_UB(E("set ch abc", ib_col_set_value(r, 1, "abc", 3)));
	E("set ch 'abc   '", ib_col_set_value(r, 1, "abc   ", 6));
	E("set cha abc", ib_col_set_value(r, 2, "abc", 3));
	E("set vc abcdefgh", ib_col_set_value(r, 3, "abcdefgh", 8));
	E("set bin ab", ib_col_set_value(r, 4, "ab", 2));
	E("set vb abcdefgh", ib_col_set_value(r, 5, "abcdefgh", 8));
	E("set bl xyz", ib_col_set_value(r, 6, "xyz", 3));
	E("set dec abcdefgh", ib_col_set_value(r, 7, "abcdefgh", 8));
	E("set vca abcdefgh", ib_col_set_value(r, 12, "abcdefgh", 8));
	E("set ct (int2) len 4", ib_col_set_value(r, 11, "abcd", 4));
	E("set ct (int2) len 2", ib_col_set_value(r, 11, "ab", 2));
	E("set f len 8", ib_col_set_value(r, 9, &db, 8));
	E("set d len 4", ib_col_set_value(r, 10, &fl, 4));
	dump_tpl("t2 after sets", r);
	E("write_i32 on vc", ib_tuple_write_i32(r, 3, 0x41424344));
	P("vc len %lu\n", (unsigned long) ib_col_get_len(r, 3));
	E("write_i8 on a(int4)", ib_tuple_write_i8(r, 0, 5));
	E("write_u32 on a(int4 signed)", ib_tuple_write_u32(r, 0, 5));
	E("write_i32 on u(int4 unsigned)", ib_tuple_write_i32(r, 8, -1));
	E("read_i32 on u (unsigned)", ib_tuple_read_i32(r, 8, &i32));
	E("read_u32 on u", ib_tuple_read_u32(r, 8, &u32)); P("u32=%u\n", u32);
	E("read_u32 on a (signed)", ib_tuple_read_u32(r, 0, &u32)); P("u32=%u\n", u32);
	E("read_i16 on a (int4)", ib_tuple_read_i16(r, 0, (ib_i16_t*) &i32));
	E("read_i32 on vc", ib_tuple_read_i32(r, 3, &i32));
	E("set a NULL", ib_col_set_value(r, 0, NULL, IB_SQL_NULL));
	i32 = 777;
	E("read_i32 on NULL a", ib_tuple_read_i32(r, 0, &i32)); P("i32=%d\n", i32);
	E("write_float on d", ib_tuple_write_float(r, 10, 1.0f));
	E("write_double on f", ib_tuple_write_double(r, 9, 1.0));
	E("write_float on f", ib_tuple_write_float(r, 9, 1.25f));
	E("write_double on d", ib_tuple_write_double(r, 10, 2.25));
	fl = 0; db = 0;
	E("read_float on f", ib_tuple_read_float(r, 9, &fl)); P("f=%g\n", fl);
	E("read_double on d", ib_tuple_read_double(r, 10, &db)); P("d=%g\n", db);
	E("read_double on f", ib_tuple_read_double(r, 9, &db));
	P("copy f len8 -> %lu\n", (unsigned long) ib_col_copy_value(r, 9, buf, 8));
	P("copy d len4 -> %lu\n", (unsigned long) ib_col_copy_value(r, 10, buf, 4));
	P("copy vc len2 -> %lu\n", (unsigned long) ib_col_copy_value(r, 3, buf, 2));
	P("copy NULL a -> %ld\n", (long) ib_col_copy_value(r, 0, buf, 4) == (long) IB_SQL_NULL ? -1L : 0L);
	read_all("with values", r);
	write_all(r);
	n = ib_tuple_get_n_user_cols(r);
	E("set sys col n_user", ib_col_set_value(r, n, "abcdef", 6));
	E("set sys col n_user NULL", ib_col_set_value(r, n, NULL, IB_SQL_NULL));
	E("set vc len 0", ib_col_set_value(r, 3, "", 0));
	P("vc len %lu val=%p\n", (unsigned long) ib_col_get_len(r, 3), ib_col_get_value(r, 3) == NULL ? (void*) 0 : (void*) 1);
	E("insert with NULL in NOT NULL a", ib_cursor_insert_row(c, r));
	r = ib_tuple_clear(r);
	P("clear -> %s\n", r ? "tuple" : "NULL");
	read_all("all NULL", r);
	dump_tpl("after clear", r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

/* Insert CHAR/CHAR_ANYCHARSET short values and read them back. */
static void t_char_roundtrip(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); create_t2();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t2", t, &c));
	r = ib_clust_read_tuple_create(c);
	E("write a", ib_tuple_write_i32(r, 0, 1));
	/* C copies the column length (6) from a 3-byte source. */
	C_UB(E("set ch abc", ib_col_set_value(r, 1, "abc", 3)));
	E("set ch 'abc   '", ib_col_set_value(r, 1, "abc   ", 6));
	E("set vc ab", ib_col_set_value(r, 3, "ab", 2));
	E("insert", ib_cursor_insert_row(c, r));
	r = ib_tuple_clear(r);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	dump_tpl("readback", r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_char_any_insert(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); create_t2();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t2", t, &c));
	r = ib_clust_read_tuple_create(c);
	E("write a", ib_tuple_write_i32(r, 0, 1));
	E("set cha abc", ib_col_set_value(r, 2, "abc", 3));
	E("insert", ib_cursor_insert_row(c, r));
	r = ib_tuple_clear(r);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	dump_tpl("readback", r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_gen_clust(void)
{
	ib_tbl_sch_t s; ib_id_t id; ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start();
	ib_table_schema_create("test/t3", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "c1", IB_INT, IB_COL_NONE, 0, 4);
	ib_table_schema_add_col(s, "c2", IB_INT, IB_COL_NONE, 0, 4);
	t = xtrx();
	E("create t3", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t3", ib_cursor_open_table("test/t3", t, &c));
	r = ib_clust_search_tuple_create(c);
	dump_tpl("gen clust_search", r);
	ib_tuple_delete(r);
	r = ib_clust_read_tuple_create(c);
	dump_tpl("gen clust_read", r);
	ib_tuple_write_i32(r, 0, 5);
	E("insert", ib_cursor_insert_row(c, r));
	E("insert again (no pk)", ib_cursor_insert_row(c, r));
	ib_tuple_delete(r);
	r = ib_sec_search_tuple_create(c);
	dump_tpl("gen sec_search on clust", r);
	ib_tuple_delete(r);
	r = ib_sec_read_tuple_create(c);
	dump_tpl("gen sec_read on clust", r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_idx_schema(void)
{
	ib_trx_t t; ib_idx_sch_t i; ib_id_t iid = 0;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("idx create no xlock", ib_index_schema_create(t, "i3", "test/t1", &i));
	E("xlock", ib_schema_lock_exclusive(t));
	E("idx create gen_clust_index", ib_index_schema_create(t, "gen_clust_index", "test/t1", &i));
	E("idx create on missing table", ib_index_schema_create(t, "i3", "test/nope", &i));
	E("idx create dup i2", ib_index_schema_create(t, "i2", "test/t1", &i));
	E("idx create dup I2 (case)", ib_index_schema_create(t, "I2", "test/t1", &i));
	E("idx create i3 normalized x/test/t1", ib_index_schema_create(t, "i3", "x/test/t1", &i));
	E("idx create i3", ib_index_schema_create(t, "i3", "test/t1", &i));
	E("add_col C3 (case)", ib_index_schema_add_col(i, "C3", 0));
	E("add_col c3", ib_index_schema_add_col(i, "c3", 0));
	E("add_col c3 again", ib_index_schema_add_col(i, "c3", 0));
	E("add_col C3 again", ib_index_schema_add_col(i, "C3", 0));
	E("add_col c1 prefix 2 (INT)", ib_index_schema_add_col(i, "c1", 2));
	E("add_col nosuch", ib_index_schema_add_col(i, "nosuch", 0));
	E("add_col c2 prefix 50", ib_index_schema_add_col(i, "c2", 50));
	E("index_create i3", ib_index_create(i, &iid));
	P("i3 id nonzero=%d high=%lu\n", iid != 0, (unsigned long) (iid >> 32));
	P("lock is exclusive after create=%d\n", (int) ib_schema_lock_is_exclusive(t));
	ib_index_schema_delete(i);
	E("commit", ib_trx_commit(t));
	{
		ib_id_t x = 0;
		E("index_get_id i3", ib_index_get_id("test/t1", "i3", &x));
		P("same=%d\n", x == iid);
	}
	stop();
}

static void t_unique_dup(void)
{
	ib_trx_t t; ib_idx_sch_t i; ib_id_t iid = 0, x = 0;
	start(); create_t1("test/t1");
	ins_t1("test/t1", 1, "aa", 10);
	ins_t1("test/t1", 2, "aa", 10);
	t = xtrx();
	E("idx create u3", ib_index_schema_create(t, "u3", "test/t1", &i));
	E("add_col c3", ib_index_schema_add_col(i, "c3", 0));
	E("set_unique", ib_index_schema_set_unique(i));
	E("index_create unique on dups", ib_index_create(i, &iid));
	P("iid nonzero=%d\n", iid != 0);
	ib_index_schema_delete(i);
	E("trx state", (ib_err_t) ib_trx_state(t));
	E("commit", ib_trx_commit(t));
	E("index_get_id u3", ib_index_get_id("test/t1", "u3", &x));
	/* What the index holds: 1.0.6 found the duplicate while sorting,
	before inserting anything. */
	{
		ib_crsr_t c, ic; int n = 0;
		t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
		E("open", ib_cursor_open_table("test/t1", t, &c));
		E("open u3", ib_cursor_open_index_using_name(c, "u3", &ic));
		if (ib_cursor_first(ic) == DB_SUCCESS) do n++; while (ib_cursor_next(ic) == DB_SUCCESS);
		P("u3 entries=%d\n", n);
		ib_cursor_close(ic); ib_cursor_close(c);
		E("commit", ib_trx_commit(t));
		ins_t1("test/t1", 3, "bb", 10);
		ins_t1("test/t1", 4, "cc", 10);
		t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
		ib_cursor_open_table("test/t1", t, &c);
		ib_cursor_open_index_using_name(c, "u3", &ic);
		n = 0;
		if (ib_cursor_first(ic) == DB_SUCCESS) do n++; while (ib_cursor_next(ic) == DB_SUCCESS);
		P("u3 entries after inserts=%d\n", n);
		ib_cursor_close(ic); ib_cursor_close(c);
		E("commit", ib_trx_commit(t));
	}
	stop();
}

static void t_clustered_index_create(void)
{
	ib_trx_t t; ib_idx_sch_t i; ib_id_t iid = 0;
	ib_tbl_sch_t s; ib_id_t id;
	start();
	ib_table_schema_create("test/t3", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "c1", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_col(s, "c2", IB_INT, IB_COL_NONE, 0, 4);
	t = xtrx();
	E("create t3", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	t = xtrx();
	E("idx create pk", ib_index_schema_create(t, "PK", "test/t3", &i));
	E("add_col c1", ib_index_schema_add_col(i, "c1", 0));
	E("set_clustered", ib_index_schema_set_clustered(i));
	C_UB(E("index_create clustered", ib_index_create(i, &iid)));
	ib_index_schema_delete(i);
	E("commit", ib_trx_commit(t));
	stop();
}

static ib_err_t ins_long(ib_trx_t t, int a, int byte)
{
	static char big[40000];
	ib_crsr_t c; ib_tpl_t r; ib_err_t e;
	e = ib_cursor_open_table("test/l", t, &c);
	if (e != DB_SUCCESS) return e;
	memset(big, byte, sizeof(big));
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, a);
	ib_col_set_value(r, 1, big, sizeof(big));
	e = ib_cursor_insert_row(c, r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	return e;
}

/* A cursor is on a row whose insert is rolled back, and the pages of its long
column go to another row. */
static void read_undone(ib_trx_level_t level, int own)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_id_t id = 0; ib_trx_t t, w, o;
	ib_crsr_t c; ib_tpl_t k, r; ib_err_t e; int res = 0;
	start();
	ib_table_schema_create("test/l", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "a", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_col(s, "v", IB_BLOB, IB_COL_NONE, 0, 0);
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "a", 0);
	ib_index_schema_set_clustered(i);
	t = xtrx();
	E("create", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	t = ib_trx_begin(level);
	w = own ? t : ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_savepoint_take(w, "s", 1);
	E("insert 9", ins_long(w, 9, 'a'));
	E("open", ib_cursor_open_table("test/l", t, &c));
	k = ib_clust_search_tuple_create(c);
	ib_tuple_write_i32(k, 0, 9);
	ib_cursor_set_match_mode(c, IB_EXACT_MATCH);
	E("moveto 9", ib_cursor_moveto(c, k, IB_CUR_GE, &res));
	E("undo", ib_savepoint_rollback(w, "s", 1));
	o = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("insert 10", ins_long(o, 10, 'b'));
	E("commit", ib_trx_commit(o));
	r = ib_clust_read_tuple_create(c);
	e = ib_cursor_read_row(c, r);
	E("read_row", e);
	/* The first bytes are in the row itself. */
	if (e == DB_SUCCESS) {
		const char* v = ib_col_get_value(r, 1);
		P("value: %c to %c\n", v[0], v[ib_col_get_len(r, 1) - 1]);
	}
	ib_tuple_delete(k); ib_tuple_delete(r);
	ib_cursor_close(c);
	if (!own) E("rollback w", ib_trx_rollback(w));
	E("rollback t", ib_trx_rollback(t));
	stop();
}

static void ins_ab(ib_trx_t t, int a, int b)
{
	ib_crsr_t c; ib_tpl_t r;
	E("open", ib_cursor_open_table("test/s", t, &c));
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, a);
	ib_tuple_write_i32(r, 1, b);
	E("insert", ib_cursor_insert_row(c, r));
	ib_tuple_delete(r);
	ib_cursor_close(c);
}

/* A row that an exact search without a lock has found, or a read through a
secondary index: ours can delete it. */
static void t_delete_found(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t k, r; int res = 99;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	k = ib_clust_search_tuple_create(c);
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(k, 0, 2);
	ib_cursor_set_match_mode(c, IB_EXACT_MATCH);
	E("exact 2", ib_cursor_moveto(c, k, IB_CUR_GE, &res));
	E("read", ib_cursor_read_row(c, r));
	E("delete after exact", ib_cursor_delete_row(c));
	ib_tuple_delete(k); ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_delete_found_sec(void)
{
	ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t k, r; int res = 99;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	ib_cursor_set_cluster_access(ic);
	k = ib_sec_search_tuple_create(ic);
	r = ib_clust_read_tuple_create(c);
	ib_col_set_value(k, 0, "bb", 2);
	E("moveto bb", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("read via sec", ib_cursor_read_row(ic, r));
	E("delete via sec", ib_cursor_delete_row(ic));
	ib_tuple_delete(k); ib_tuple_delete(r);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

/* A row that the transaction itself has deleted: ours doesn't find it. */
static void t_delete_twice(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	ib_cursor_set_lock_mode(c, IB_LOCK_X);
	r = ib_clust_read_tuple_create(c);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	E("delete", ib_cursor_delete_row(c));
	E("delete again", ib_cursor_delete_row(c));
	ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

/* An update of a row that the transaction itself has deleted: ours doesn't
find the row. */
static void t_update_deleted(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r, r2;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	ib_cursor_set_lock_mode(c, IB_LOCK_X);
	r = ib_clust_read_tuple_create(c); r2 = ib_clust_read_tuple_create(c);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	E("copy", ib_tuple_copy(r2, r));
	ib_tuple_write_i32(r2, 2, 7);
	E("delete", ib_cursor_delete_row(c));
	E("update deleted row", ib_cursor_update_row(c, r, r2));
	ib_tuple_delete(r); ib_tuple_delete(r2); ib_cursor_close(c);
	E("rollback", ib_trx_rollback(t));
	stop();
}

/* An exact search that finds one row, and the moves after it. */
static void t_scan_end(void)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_id_t id = 0; ib_trx_t t;
	ib_crsr_t c, x; ib_tpl_t k, r; ib_err_t e; int res = 0, n; ib_i32_t a, b;
	start();
	ib_table_schema_create("test/s", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "a", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_col(s, "b", IB_INT, IB_COL_NONE, 0, 4);
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "a", 0);
	ib_index_schema_set_clustered(i);
	ib_table_schema_add_index(s, "by_b", &i);
	ib_index_schema_add_col(i, "b", 0);
	t = xtrx();
	E("create", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ins_ab(t, 0, 50);
	for (n = 100; n < 104; n++) ins_ab(t, n, 60);
	E("commit", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ins_ab(t, 500, 900);
	E("open", ib_cursor_open_table("test/s", t, &c));
	E("index", ib_cursor_open_index_using_name(c, "by_b", &x));
	ib_cursor_set_cluster_access(x);
	k = ib_sec_search_tuple_create(x);
	ib_tuple_write_i32(k, 0, 50);
	ib_cursor_set_match_mode(x, IB_EXACT_MATCH);
	e = ib_cursor_moveto(x, k, IB_CUR_GE, &res);
	E("moveto 50", e);
	for (n = 0; e == DB_SUCCESS && n < 20; n++) {
		r = ib_clust_read_tuple_create(x);
		E("read_row", ib_cursor_read_row(x, r));
		ib_tuple_read_i32(r, 0, &a);
		ib_tuple_read_i32(r, 1, &b);
		P("row: %d %d\n", (int) a, (int) b);
		ib_tuple_delete(r);
		e = ib_cursor_next(x);
	}
	E("end", e);
	ib_tuple_delete(k);
	ib_cursor_close(x); ib_cursor_close(c);
	E("rollback", ib_trx_rollback(t));
	stop();
}

static void t_read_undone(void) { read_undone(IB_TRX_REPEATABLE_READ, 1); }
static void t_read_undone_dirty(void) { read_undone(IB_TRX_READ_UNCOMMITTED, 0); }

static void t_reset_attach(void)
{
	ib_trx_t t, t2; ib_crsr_t c, ic; ib_tpl_t r, r2; ib_i32_t v = -1;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t1", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	ib_cursor_set_cluster_access(ic);
	r = ib_clust_read_tuple_create(ic);
	E("first", ib_cursor_first(ic));
	E("read clust via sec", ib_cursor_read_row(ic, r));
	ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v);
	E("reset", ib_cursor_reset(ic));
	P("positioned after reset=%d\n", (int) ib_cursor_is_positioned(ic));
	E("commit t", ib_trx_commit(t));
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(ic, t2);
	P("positioned after attach=%d\n", (int) ib_cursor_is_positioned(ic));
	r = ib_tuple_clear(r);
	E("read after attach (no move)", ib_cursor_read_row(ic, r));
	v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v);
	E("next", ib_cursor_next(ic));
	r = ib_tuple_clear(r);
	/* The reset dropped the cluster access: C decodes the secondary
	record with the clustered index's layout. */
	C_UB(E("read after next", ib_cursor_read_row(ic, r));
	v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v));
	r2 = ib_clust_read_tuple_create(ic);
	ib_tuple_copy(r2, r);
	ib_tuple_write_i32(r2, 2, 99);
	E("update via sec after reset+attach", ib_cursor_update_row(ic, r, r2));
	E("delete via sec after reset+attach", ib_cursor_delete_row(ic));
	ib_tuple_delete(r); ib_tuple_delete(r2);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("rollback t2", ib_trx_rollback(t2));
	stop();
}

static void t_table_create(void)
{
	ib_trx_t t; ib_tbl_sch_t s; ib_idx_sch_t i, j; ib_id_t id1 = 0, id2 = 0;
	start();
	id1 = create_t1("test/t1");
	ib_table_schema_create("test/t1", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NONE, 0, 4);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("create no lock", ib_table_create(t, s, &id2));
	E("slock", ib_schema_lock_shared(t));
	E("create shared lock", ib_table_create(t, s, &id2));
	E("unlock", ib_schema_unlock(t));
	E("xlock", ib_schema_lock_exclusive(t));
	id2 = 12345;
	E("create existing", ib_table_create(t, s, &id2));
	P("id same as existing=%d\n", id1 == id2);
	ib_table_schema_delete(s);
	ib_table_schema_create("test/t0", &s, IB_TBL_COMPACT, 0);
	E("create 0 cols", ib_table_create(t, s, &id2));
	ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NONE, 0, 4);
	ib_table_schema_add_index(s, "e", &i);
	E("create idx 0 cols", ib_table_create(t, s, &id2));
	ib_table_schema_delete(s);
	ib_table_schema_create("test/t4", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_col(s, "y", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_index(s, "a", &i);
	ib_index_schema_add_col(i, "x", 0);
	E("set_clustered a", ib_index_schema_set_clustered(i));
	ib_table_schema_add_index(s, "b", &j);
	ib_index_schema_add_col(j, "y", 0);
	E("set_clustered b", ib_index_schema_set_clustered(j));
	E("create two set_clustered", ib_table_create(t, s, &id2));
	ib_table_schema_delete(s);
	/* prefix longer than column, varchar */
	ib_table_schema_create("test/t5", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "x", IB_VARCHAR, IB_COL_NONE, 0, 4);
	ib_table_schema_add_index(s, "a", &i);
	E("prefix 10 > len 4", ib_index_schema_add_col(i, "x", 10));
	E("create prefix>len", ib_table_create(t, s, &id2));
	ib_table_schema_delete(s);
	/* unique non clustered only */
	ib_table_schema_create("test/t6", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NONE, 0, 4);
	ib_table_schema_add_index(s, "a", &i);
	ib_index_schema_add_col(i, "x", 0);
	ib_index_schema_set_unique(i);
	E("create unique-only nullable", ib_table_create(t, s, &id2));
	ib_table_schema_delete(s);
	/* many columns */
	{
		int k; char nm[16];
		ib_table_schema_create("test/t7", &s, IB_TBL_COMPACT, 0);
		for (k = 0; k < 1020; k++) {
			sprintf(nm, "c%d", k);
			ib_table_schema_add_col(s, nm, IB_INT, IB_COL_NONE, 0, 4);
		}
		E("create 1020 cols", ib_table_create(t, s, &id2));
		ib_table_schema_delete(s);
	}
	/* redundant + dynamic */
	ib_table_schema_create("test/t8", &s, IB_TBL_DYNAMIC, 0);
	ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NONE, 0, 4);
	E("create dynamic", ib_table_create(t, s, &id2));
	ib_table_schema_delete(s);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_compressed(void)
{
	ib_tbl_sch_t s; ib_trx_t t; ib_id_t id = 0;
	start();
	E("compressed ps 0", ib_table_schema_create("test/z0", &s, IB_TBL_COMPRESSED, 0));
	E("compressed ps 3", ib_table_schema_create("test/z3", &s, IB_TBL_COMPRESSED, 3));
	E("compressed ps 8", ib_table_schema_create("test/z8", &s, IB_TBL_COMPRESSED, 8));
	if (ib_table_schema_create("test/z4", &s, IB_TBL_COMPRESSED, 4) == DB_SUCCESS) {
		ib_table_schema_add_col(s, "x", IB_INT, IB_COL_NONE, 0, 4);
		t = xtrx();
		E("create compressed 4K", ib_table_create(t, s, &id));
		E("commit", ib_trx_commit(t));
		ib_table_schema_delete(s);
	}
	E("compact ps 7 (ignored?)", ib_table_schema_create("test/c7", &s, IB_TBL_COMPACT, 7));
	stop();
}

static void t_names(void)
{
	static const char* names[] = { "", "a", "ab", "/ab", "ab/", "a/b/c",
		"./ab", "../a/b", "db/t", "a/", ".//", "d\\t", "d/t\\u", 0 };
	int k; ib_tbl_sch_t s; ib_idx_sch_t i;
	char longn[300];
	E("ib_init", ib_init());
	for (k = 0; names[k]; k++) {
		char l[64]; sprintf(l, "schema_create '%s'", names[k]);
		E(l, ib_table_schema_create(names[k], &s, IB_TBL_COMPACT, 0));
	}
	E("schema_create test/t", ib_table_schema_create("test/t", &s, IB_TBL_COMPACT, 0));
	memset(longn, 'x', 192); longn[192] = 0;
	E("add_col 192-char name", ib_table_schema_add_col(s, longn, IB_INT, IB_COL_NONE, 0, 4));
	longn[192] = 'x'; longn[193] = 0;
	E("add_col 193-char name", ib_table_schema_add_col(s, longn, IB_INT, IB_COL_NONE, 0, 4));
	E("add_col varchar 0", ib_table_schema_add_col(s, "v0", IB_VARCHAR, IB_COL_NONE, 0, 0));
	E("add_col char 0", ib_table_schema_add_col(s, "c0", IB_CHAR, IB_COL_NONE, 0, 0));
	E("add_col binary 0", ib_table_schema_add_col(s, "b0", IB_BINARY, IB_COL_NONE, 0, 0));
	E("add_col varbinary 0", ib_table_schema_add_col(s, "vb0", IB_VARBINARY, IB_COL_NONE, 0, 0));
	E("add_col varchar_any 0", ib_table_schema_add_col(s, "va0", IB_VARCHAR_ANYCHARSET, IB_COL_NONE, 0, 0));
	E("add_col int 3", ib_table_schema_add_col(s, "i3", IB_INT, IB_COL_NONE, 0, 3));
	E("add_col int 0", ib_table_schema_add_col(s, "i0", IB_INT, IB_COL_NONE, 0, 0));
	E("add_col float 8", ib_table_schema_add_col(s, "f8", IB_FLOAT, IB_COL_NONE, 0, 8));
	E("add_col double 4", ib_table_schema_add_col(s, "d4", IB_DOUBLE, IB_COL_NONE, 0, 4));
	E("add_col sys type", ib_table_schema_add_col(s, "sy", IB_SYS, IB_COL_NONE, 0, 4));
	/* 1.0.6 accepts any type number here and stores it as the
	   column's mtype; ours rejects an unknown one (DB_INVALID_INPUT). */
	C_UB(E("add_col type 7", ib_table_schema_add_col(s, "t7", (ib_col_type_t) 7, IB_COL_NONE, 0, 4)));
	/* 1.0.6 accepts any type number here and stores it as the
	   column's mtype; ours rejects an unknown one (DB_INVALID_INPUT). */
	C_UB(E("add_col type 99", ib_table_schema_add_col(s, "t99", (ib_col_type_t) 99, IB_COL_NONE, 0, 4)));
	E("add_col ok", ib_table_schema_add_col(s, "Col", IB_INT, IB_COL_NONE, 0, 4));
	E("add_col dup COL", ib_table_schema_add_col(s, "COL", IB_INT, IB_COL_NONE, 0, 4));
	E("add_col dup COL bad type", ib_table_schema_add_col(s, "COL", IB_INT, IB_COL_NONE, 0, 3));
	E("add_col empty name", ib_table_schema_add_col(s, "", IB_INT, IB_COL_NONE, 0, 4));
	E("add_col v", ib_table_schema_add_col(s, "v", IB_VARCHAR, IB_COL_NONE, 0, 10));
	E("add_index GEN_CLUST_INDEX", ib_table_schema_add_index(s, "GEN_CLUST_INDEX", &i));
	E("add_index gen_clust_index", ib_table_schema_add_index(s, "gen_clust_index", &i));
	E("add_index idx", ib_table_schema_add_index(s, "idx", &i));
	E("add_index IDX dup", ib_table_schema_add_index(s, "IDX", &i));
	E("idx add_col col", ib_index_schema_add_col(i, "col", 0));
	E("idx add_col COL dup", ib_index_schema_add_col(i, "COL", 0));
	E("idx add_col Col prefix 4", ib_index_schema_add_col(i, "Col", 4));
	E("idx add_col v prefix 4", ib_index_schema_add_col(i, "v", 4));
	E("idx add_col missing", ib_index_schema_add_col(i, "zz", 0));
	E("add_index empty name", ib_table_schema_add_index(s, "", &i));
	ib_table_schema_delete(s);
}

static int n_vis;
static int vis_table(void* a, const char* name, ib_tbl_fmt_t f, ib_ulint_t ps, int nc, int ni)
{ P("  table %s fmt=%d ps=%lu ncols=%d nidx=%d\n", name, (int) f, (unsigned long) ps, nc, ni); return 0; }
static int vis_col(void* a, const char* name, ib_col_type_t t, ib_ulint_t len, ib_col_attr_t at)
{ P("  col %s type=%d len=%lu attr=%d\n", name, (int) t, (unsigned long) len, (int) at); return 0; }
static int vis_idx(void* a, const char* name, ib_bool_t cl, ib_bool_t un, int nc)
{ P("  index %s clustered_arg=%d unique_arg=%d ncols=%d\n", name, (int) cl, (int) un, nc); return 0; }
static int vis_icol(void* a, const char* name, ib_ulint_t pl)
{ P("  icol %s prefix=%lu\n", name, (unsigned long) pl); return 0; }
static int vis_stop(void* a, const char* name, ib_tbl_fmt_t f, ib_ulint_t ps, int nc, int ni)
{ return 1; }
static int vis_all(void* a, const char* name, int len)
{ P("  table_all '%.*s' len=%d\n", len, name, len); n_vis++; return 0; }
static int vis_all_stop(void* a, const char* name, int len)
{ n_vis++; return 1; }

static void t_visit(void)
{
	ib_trx_t t; ib_schema_visitor_t v;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	memset(&v, 0, sizeof(v));
	v.version = IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL;
	v.table = vis_table; v.table_col = vis_col; v.index = vis_idx; v.index_col = vis_icol;
	E("visit no lock", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("tables_iterate no lock", ib_schema_tables_iterate(t, vis_all, NULL));
	E("slock", ib_schema_lock_shared(t));
	E("visit shared lock", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("unlock", ib_schema_unlock(t));
	E("xlock", ib_schema_lock_exclusive(t));
	E("visit full", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("visit missing", ib_table_schema_visit(t, "test/nope", &v, NULL));
	E("visit x/test/t1 (normalize)", ib_table_schema_visit(t, "x/test/t1", &v, NULL));
	v.index = NULL;
	E("visit index=NULL index_col set", ib_table_schema_visit(t, "test/t1", &v, NULL));
	v.index = vis_idx;
	v.version = IB_SCHEMA_VISITOR_TABLE_COL;
	E("visit version TABLE_COL", ib_table_schema_visit(t, "test/t1", &v, NULL));
	v.version = IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL;
	v.table = vis_stop;
	E("visit table returns 1", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("visit SYS_TABLES", ib_table_schema_visit(t, "SYS_TABLES", &v, NULL));
	n_vis = 0;
	E("tables_iterate", ib_schema_tables_iterate(t, vis_all, NULL));
	n_vis = 0;
	E("tables_iterate stop", ib_schema_tables_iterate(t, vis_all_stop, NULL));
	P("n_vis=%d\n", n_vis);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_schema_lock(void)
{
	ib_trx_t t;
	start();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("unlock none", ib_schema_unlock(t));
	E("slock", ib_schema_lock_shared(t));
	P("is_shared=%d is_excl=%d\n", ib_schema_lock_is_shared(t), ib_schema_lock_is_exclusive(t));
	C_UB(E("slock again", ib_schema_lock_shared(t)));
	E("xlock while shared", ib_schema_lock_exclusive(t));
	E("unlock", ib_schema_unlock(t));
	P("is_shared=%d is_excl=%d\n", ib_schema_lock_is_shared(t), ib_schema_lock_is_exclusive(t));
	E("unlock again", ib_schema_unlock(t));
	E("xlock", ib_schema_lock_exclusive(t));
	C_UB(E("xlock again", ib_schema_lock_exclusive(t)));
	E("slock while excl", ib_schema_lock_shared(t));
	P("is_shared=%d is_excl=%d\n", ib_schema_lock_is_shared(t), ib_schema_lock_is_exclusive(t));
	E("unlock", ib_schema_unlock(t));
	P("is_shared=%d is_excl=%d\n", ib_schema_lock_is_shared(t), ib_schema_lock_is_exclusive(t));
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_trx(void)
{
	ib_trx_t t;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_READ_COMMITTED);
	P("state after begin=%d\n", (int) ib_trx_state(t));
	E("start on active", ib_trx_start(t, IB_TRX_SERIALIZABLE));
	E("sp release unknown", ib_savepoint_release(t, "x", 1));
	E("sp rollback NULL none", ib_savepoint_rollback(t, NULL, 0));
	ib_savepoint_take(t, "a", 1);
	ib_savepoint_take(t, "b", 1);
	ib_savepoint_take(t, "a", 1); /* replace: now order b, a */
	E("sp rollback b", ib_savepoint_rollback(t, "b", 1));
	E("sp release a (after b rollback)", ib_savepoint_release(t, "a", 1));
	E("sp release b", ib_savepoint_release(t, "b", 1));
	E("sp rollback b again", ib_savepoint_rollback(t, "b", 1));
	ib_savepoint_take(t, "ab", 2);
	E("sp release 'a' prefix", ib_savepoint_release(t, "ab", 1));
	E("sp rollback NULL (first)", ib_savepoint_rollback(t, NULL, 0));
	E("sp release ab", ib_savepoint_release(t, "ab", 2));
	E("commit", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	if (getenv("API_DIFF_UB")) E("release active trx", ib_trx_release(t));
	else E("rollback", ib_trx_rollback(t));
	stop();
}

static void t_savepoint_undo(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r; int n = 0;
	start(); create_t1("test/t1");
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_open_table("test/t1", t, &c);
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, 1); E("ins 1", ib_cursor_insert_row(c, r));
	ib_savepoint_take(t, "s", 1);
	r = ib_tuple_clear(r);
	ib_tuple_write_i32(r, 0, 2); E("ins 2", ib_cursor_insert_row(c, r));
	E("rollback to s", ib_savepoint_rollback(t, "s", 1));
	E("release s (should still exist)", ib_savepoint_release(t, "s", 1));
	r = ib_tuple_clear(r);
	if (ib_cursor_first(c) == DB_SUCCESS) {
		do { n++; } while (ib_cursor_next(c) == DB_SUCCESS);
	}
	P("rows=%d\n", n);
	ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_unpositioned(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	P("is_positioned=%d\n", (int) ib_cursor_is_positioned(c));
	r = ib_clust_read_tuple_create(c);
	E("read_row unpositioned", ib_cursor_read_row(c, r));
	E("delete_row unpositioned", ib_cursor_delete_row(c));
	E("last", ib_cursor_last(c));
	E("next at end", ib_cursor_next(c));
	P("is_positioned=%d\n", (int) ib_cursor_is_positioned(c));
	E("read_row after next past end", ib_cursor_read_row(c, r));
	E("next again", ib_cursor_next(c));
	E("prev after end", ib_cursor_prev(c));
	E("read_row", ib_cursor_read_row(c, r));
	{ ib_i32_t v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v); }
	E("first", ib_cursor_first(c));
	E("prev at start", ib_cursor_prev(c));
	P("is_positioned=%d\n", (int) ib_cursor_is_positioned(c));
	E("read_row after prev past start", ib_cursor_read_row(c, r));
	ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_next_unpositioned(void)
{
	ib_trx_t t; ib_crsr_t c;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	C_UB(E("next unpositioned", ib_cursor_next(c)));
	C_UB(E("prev unpositioned", ib_cursor_prev(c)));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_update_unpositioned(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r, r2;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	r = ib_clust_read_tuple_create(c); r2 = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, 1); ib_tuple_write_i32(r2, 0, 1); ib_tuple_write_i32(r2, 2, 5);
	C_UB(E("update unpositioned", ib_cursor_update_row(c, r, r2)));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_moveto(void)
{
	static const int keys[] = { 5, 15, 20, 35 };
	static const char* mname[] = { "", "G", "GE", "L", "LE" };
	ib_trx_t t; ib_crsr_t c; ib_tpl_t k, r; int a, m, mm, res;
	start(); create_t1("test/t1");
	ins_t1("test/t1", 10, "a", 1); ins_t1("test/t1", 20, "b", 2); ins_t1("test/t1", 30, "c", 3);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	k = ib_clust_search_tuple_create(c);
	r = ib_clust_read_tuple_create(c);
	for (mm = 0; mm < 3; mm++) {
		ib_cursor_set_match_mode(c, (ib_match_mode_t) mm);
		for (a = 0; a < 4; a++) for (m = 1; m <= 4; m++) {
			ib_err_t e, e2; ib_i32_t v = -1;
			ib_tuple_write_i32(k, 0, keys[a]);
			res = 99;
			e = ib_cursor_moveto(c, k, (ib_srch_mode_t) m, &res);
			r = ib_tuple_clear(r);
			e2 = ib_cursor_read_row(c, r);
			ib_tuple_read_i32(r, 0, &v);
			P("match=%d key=%d mode=%s -> %d %s res=%d | read %d %s c1=%d\n",
			  mm, keys[a], mname[m], (int) e, ib_strerror(e), res,
			  (int) e2, ib_strerror(e2), v);
		}
	}
	ib_cursor_set_match_mode(c, IB_EXACT_MATCH);
	ib_tuple_write_i32(k, 0, 20);
	E("exact moveto 20", ib_cursor_moveto(c, k, IB_CUR_GE, &res));
	C_UB(E("next after exact", ib_cursor_next(c)));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	{ ib_i32_t v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v); }
	ib_cursor_set_match_mode(c, IB_CLOSEST_MATCH);
	E("moveto NULL key", (k = ib_tuple_clear(k), ib_cursor_moveto(c, k, IB_CUR_GE, &res)));
	P("res=%d\n", res);
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	{ ib_i32_t v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v); }
	C_UB(E("moveto with row tuple?", ib_cursor_moveto(c, r, IB_CUR_GE, &res)));
	ib_tuple_delete(k); ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_moveto_sec(void)
{
	ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t k, r; int res = 99, mm;
	start(); t1_rows();
	ins_t1("test/t1", 4, "aa", 40);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	k = ib_sec_search_tuple_create(ic);
	r = ib_sec_read_tuple_create(ic);
	for (mm = 0; mm < 3; mm++) {
		ib_err_t e;
		ib_cursor_set_match_mode(ic, (ib_match_mode_t) mm);
		k = ib_tuple_clear(k);
		ib_col_set_value(k, 0, "aa", 2);
		res = 99;
		e = ib_cursor_moveto(ic, k, IB_CUR_GE, &res);
		P("match=%d moveto 'aa' GE -> %d %s res=%d\n", mm, (int) e, ib_strerror(e), res);
		r = ib_tuple_clear(r);
		E("read", ib_cursor_read_row(ic, r));
		dump_tpl("  row", r);
		E("next", ib_cursor_next(ic));
		r = ib_tuple_clear(r);
		E("read", ib_cursor_read_row(ic, r));
		dump_tpl("  row", r);
		k = ib_tuple_clear(k);
		ib_col_set_value(k, 0, "a", 1);
		res = 99;
		e = ib_cursor_moveto(ic, k, IB_CUR_GE, &res);
		P("match=%d moveto 'a' GE -> %d %s res=%d\n", mm, (int) e, ib_strerror(e), res);
	}
	ib_tuple_delete(k); ib_tuple_delete(r);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_empty(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t k; int res = 99;
	start(); create_t1("test/t1");
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first empty", ib_cursor_first(c));
	E("last empty", ib_cursor_last(c));
	k = ib_clust_search_tuple_create(c);
	ib_tuple_write_i32(k, 0, 1);
	E("moveto empty", ib_cursor_moveto(c, k, IB_CUR_GE, &res));
	P("res=%d\n", res);
	ib_tuple_delete(k); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_upd_del(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t r, r2; ib_i32_t v;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	r = ib_clust_read_tuple_create(c); r2 = ib_clust_read_tuple_create(c);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	E("copy", ib_tuple_copy(r2, r));
	E("update no change", ib_cursor_update_row(c, r, r2));
	E("set c1 NULL", ib_col_set_value(r2, 0, NULL, IB_SQL_NULL));
	E("update NOT NULL->NULL", ib_cursor_update_row(c, r, r2));
	E("copy", ib_tuple_copy(r2, r));
	ib_tuple_write_i32(r2, 0, 2);
	E("update pk to dup 2", ib_cursor_update_row(c, r, r2));
	ib_tuple_write_i32(r2, 0, 100);
	E("update pk to 100", ib_cursor_update_row(c, r, r2));
	r = ib_tuple_clear(r);
	E("read after pk update", ib_cursor_read_row(c, r));
	v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v);
	E("first", ib_cursor_first(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v);
	E("delete", ib_cursor_delete_row(c));
	r = ib_tuple_clear(r);
	E("read deleted", ib_cursor_read_row(c, r));
	E("next", ib_cursor_next(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v);
	r2 = ib_tuple_clear(r2);
	ib_tuple_write_i32(r2, 0, 3);
	E("insert dup pk 3", ib_cursor_insert_row(c, r2));
	ib_tuple_write_i32(r2, 0, 2);
	E("insert pk 2 (deleted in this trx?)", ib_cursor_insert_row(c, r2));
	ib_tuple_delete(r); ib_tuple_delete(r2); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_drop_open(void)
{
	ib_trx_t t, t2; ib_crsr_t c; ib_tpl_t r; ib_id_t id = 0;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first", ib_cursor_first(c));
	t2 = xtrx();
	E("drop while open", ib_table_drop(t2, "test/t1"));
	E("commit t2", ib_trx_commit(t2));
	E("get_id after drop", ib_table_get_id("test/t1", &id));
	r = ib_clust_read_tuple_create(c);
	E("read via old cursor", ib_cursor_read_row(c, r));
	E("next via old cursor", ib_cursor_next(c));
	ib_tuple_delete(r);
	E("close", ib_cursor_close(c));
	E("commit", ib_trx_commit(t));
	E("get_id after close", ib_table_get_id("test/t1", &id));
	t2 = xtrx();
	E("drop missing", ib_table_drop(t2, "test/t1"));
	C_UB(E("drop no-slash", ib_table_drop(t2, "noslash")));
	E("commit", ib_trx_commit(t2));
	stop();
}

static void t_drop_nolock(void)
{
	ib_trx_t t;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("drop no xlock", ib_table_drop(t, "test/t1"));
	E("rename no xlock", ib_table_rename(t, "test/t1", "test/t9"));
	P("is_excl after rename=%d\n", (int) ib_schema_lock_is_exclusive(t));
	E("commit", ib_trx_commit(t));
	{ ib_id_t id; E("get_id t9", ib_table_get_id("test/t9", &id)); }
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("slock", ib_schema_lock_shared(t));
	E("rename with shared lock", ib_table_rename(t, "test/t9", "test/t8"));
	E("commit", ib_trx_commit(t));
	t = xtrx();
	E("rename missing", ib_table_rename(t, "test/nope", "test/x"));
	E("rename to bad name", ib_table_rename(t, "test/t9", "bad"));
	E("rename normalize x/test/t9 -> y/test/t7", ib_table_rename(t, "x/test/t9", "y/test/t7"));
	E("commit", ib_trx_commit(t));
	{ ib_id_t id; E("get_id t7", ib_table_get_id("test/t7", &id)); }
	stop();
}

static void t_rename_open(void)
{
	ib_trx_t t, t2; ib_crsr_t c; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first", ib_cursor_first(c));
	t2 = xtrx();
	E("rename while open", ib_table_rename(t2, "test/t1", "test/t2"));
	E("commit t2", ib_trx_commit(t2));
	r = ib_clust_read_tuple_create(c);
	E("read via old cursor", ib_cursor_read_row(c, r));
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_ids(void)
{
	ib_id_t id = 7, iid = 7, x; ib_crsr_t c; ib_trx_t t;
	start(); t1_rows();
	E("get_id test/t1", ib_table_get_id("test/t1", &id));
	x = 7; E("get_id missing", ib_table_get_id("test/nope", &x)); P("x=%lu\n", (unsigned long) x);
	x = 7; E("get_id TEST/T1", ib_table_get_id("TEST/T1", &x));
	x = 7; E("get_id x/test/t1", ib_table_get_id("x/test/t1", &x));
	x = 7; E("get_id noslash", ib_table_get_id("noslash", &x));
	E("index_get_id i2", ib_index_get_id("test/t1", "i2", &iid));
	P("index high==table id: %d\n", (iid >> 32) == id);
	x = 7; E("index_get_id PRIMARY", ib_index_get_id("test/t1", "PRIMARY", &x));
	x = 7; E("index_get_id I2 (case)", ib_index_get_id("test/t1", "I2", &x));
	x = 7; E("index_get_id missing idx", ib_index_get_id("test/t1", "zz", &x)); P("x=%lu\n", (unsigned long) x);
	x = 7; E("index_get_id x/test/t1 (normalize)", ib_index_get_id("x/test/t1", "i2", &x));
	x = 7; E("index_get_id missing table", ib_index_get_id("test/nope", "i2", &x));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open_table x/test/t1 (normalize)", ib_cursor_open_table("x/test/t1", t, &c));
	E("open_table test\\t1 (backslash)", ib_cursor_open_table("test\\t1", t, &c));
	E("open_table TEST/T1", ib_cursor_open_table("TEST/T1", t, &c));
	E("open_table NULL trx", ib_cursor_open_table("test/t1", NULL, &c));
	E("close", ib_cursor_close(c));
	E("open_table_using_id", ib_cursor_open_table_using_id(id, t, &c));
	E("close", ib_cursor_close(c));
	E("open_table_using_id bad", ib_cursor_open_table_using_id(999999, t, &c));
	E("open_index_using_id", ib_cursor_open_index_using_id(iid, t, &c));
	{ ib_crsr_t c2;
	  E("open_index_using_name PRIMARY from sec", ib_cursor_open_index_using_name(c, "PRIMARY", &c2));
	  { ib_tpl_t r = ib_clust_read_tuple_create(c2); E("first", ib_cursor_first(c2));
	    E("read", ib_cursor_read_row(c2, r)); dump_tpl("primary row", r); ib_tuple_delete(r); }
	  ib_cursor_close(c2); }
	E("close", ib_cursor_close(c));
	E("open_index_using_id bad table", ib_cursor_open_index_using_id(((ib_id_t) 999999) << 32 | 1, t, &c));
	E("table_lock IS", ib_table_lock(t, id, IB_LOCK_IS));
	E("table_lock IX", ib_table_lock(t, id, IB_LOCK_IX));
	E("table_lock missing", ib_table_lock(t, 999999, IB_LOCK_IS));
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_lock(void)
{
	ib_trx_t t, t2; ib_crsr_t c, c2; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("cursor_lock IS", ib_cursor_lock(c, IB_LOCK_IS));
	E("cursor_lock S", ib_cursor_lock(c, IB_LOCK_S));
	E("cursor_lock X", ib_cursor_lock(c, IB_LOCK_X));
	E("cursor_lock NONE", ib_cursor_lock(c, IB_LOCK_NONE));
	E("set_lock_mode S", ib_cursor_set_lock_mode(c, IB_LOCK_S));
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t1", t2, &c2));
	E("t2 cursor_lock IS", ib_cursor_lock(c2, IB_LOCK_IS));
	E("t2 cursor_lock IX (conflicts X)", ib_cursor_lock(c2, IB_LOCK_IX));
	P("t2 state=%d\n", (int) ib_trx_state(t2));
	r = ib_clust_read_tuple_create(c2);
	C_UB(E("t2 first (consistent read)", ib_cursor_first(c2)));
	ib_tuple_delete(r);
	ib_cursor_close(c2);
	E("t2 rollback", ib_trx_rollback(t2));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_row_lock(void)
{
	ib_trx_t t, t2; ib_crsr_t c, c2; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("set_lock_mode X", ib_cursor_set_lock_mode(c, IB_LOCK_X));
	E("first (X row lock)", ib_cursor_first(c));
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t1", t2, &c2));
	E("t2 set_lock_mode S", ib_cursor_set_lock_mode(c2, IB_LOCK_S));
	E("t2 first (S on X-locked row)", ib_cursor_first(c2));
	P("t2 state=%d\n", (int) ib_trx_state(t2));
	ib_cursor_close(c2);
	E("t2 rollback", ib_trx_rollback(t2));
	/* after reset+attach, is lock mode kept? */
	E("reset", ib_cursor_reset(c));
	E("commit t", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(c, t);
	E("first after reattach", ib_cursor_first(c));
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open t2", ib_cursor_open_table("test/t1", t2, &c2));
	E("t2 set_lock_mode X", ib_cursor_set_lock_mode(c2, IB_LOCK_X));
	E("t2 first (X) after t reattached", ib_cursor_first(c2));
	ib_cursor_close(c2);
	E("t2 rollback", ib_trx_rollback(t2));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_truncate(void)
{
	ib_id_t id = 0, nid = 0; ib_trx_t t; ib_crsr_t c;
	start(); t1_rows();
	ib_table_get_id("test/t1", &id);
	nid = 7; E("table_truncate", ib_table_truncate("test/t1", &nid));
	P("new id differs=%d\n", nid != id && nid != 0);
	nid = 7; E("table_truncate noslash", ib_table_truncate("noslash", &nid)); P("nid=%lu\n", (unsigned long) nid);
	nid = 7; E("table_truncate missing", ib_table_truncate("test/nope", &nid)); P("nid=%lu\n", (unsigned long) nid);
	nid = 7; E("table_truncate x/test/t1", ib_table_truncate("x/test/t1", &nid));
	ins_t1("test/t1", 1, "a", 1);
	/* Not under the X latch: ib_table_get_id takes the dictionary mutex,
	which the C library's X latch holds (it self-deadlocks). */
	ib_table_get_id("test/t1", &id);
	t = xtrx();
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("cursor_truncate", ib_cursor_truncate(&c, &nid));
	P("crsr NULL=%d new id differs=%d\n", c == NULL, nid != id);
	P("trx state after truncate=%d excl=%d\n", (int) ib_trx_state(t), (int) ib_schema_lock_is_exclusive(t));
	/* ib_cursor_truncate committed t; committing it again asserts in C. */
	if (getenv("API_DIFF_UB")) {
		E("commit", ib_trx_commit(t));
	} else {
		E("unlock", ib_schema_unlock(t));
		E("release", ib_trx_release(t));
	}
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first after truncate", ib_cursor_first(c));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_truncate_open(void)
{
	ib_id_t nid = 0; ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first", ib_cursor_first(c));
	E("table_truncate while cursor open (other trx)", ib_table_truncate("test/t1", &nid));
	r = ib_clust_read_tuple_create(c);
	E("read old cursor", ib_cursor_read_row(c, r));
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void show(const char* l, ib_crsr_t c, ib_err_t e)
{
	ib_tpl_t r = ib_clust_read_tuple_create(c); ib_i32_t v = -1; ib_err_t e2;
	P("%s: move %d %s;", l, (int) e, ib_strerror(e));
	if (e != DB_SUCCESS) { P("\n"); ib_tuple_delete(r); return; }
	e2 = ib_cursor_read_row(c, r);
	if (e2 == DB_SUCCESS) ib_tuple_read_i32(r, 0, &v);
	P(" read %d %s c1=%d\n", (int) e2, ib_strerror(e2), (int) v);
	ib_tuple_delete(r);
}

/* Cursors from before a TRUNCATE by somebody else. */
static void truncate_cursor(ib_bool_t per_table, const char* index, int moves, int reuse)
{
	ib_id_t nid = 0; ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t k, r; int res = 9, i;
	ib_err_t e;
	P("--- file_per_table=%d index=%s moves=%d reuse=%d\n", (int) per_table, index, moves, reuse);
	E("cfg", ib_cfg_set("file_per_table", per_table));
	t1_rows(); create_t1("test/t9");
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &ic));
	E("open index", ib_cursor_open_index_using_name(ic, index, &c));
	ib_cursor_set_cluster_access(c);
	E("first", ib_cursor_first(c));
	for (i = 0; i < moves; i++) E("next", ib_cursor_next(c));
	E("truncate", ib_table_truncate("test/t1", &nid));
	if (reuse) for (i = 0; i < 300; i++) ins_t1("test/t9", 1000 + i, "zzzzzzzz", i);
	show("old position", c, DB_SUCCESS);
	show("first", c, ib_cursor_first(c));
	ins_t1("test/t1", 7, "x", 7);
	show("first, old view", c, ib_cursor_first(c));
	E("commit", ib_cursor_reset(c));
	E("commit", ib_cursor_reset(ic));
	E("commit", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(c, t); ib_cursor_attach_trx(ic, t);
	ib_cursor_set_cluster_access(c);
	show("first, new trx", c, ib_cursor_first(c));
	show("next, new trx", c, ib_cursor_next(c));
	show("last, new trx", c, ib_cursor_last(c));
	k = ib_clust_search_tuple_create(ic);
	ib_tuple_write_i32(k, 0, 7);
	show("moveto 7", ic, ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("lock IX", ib_cursor_lock(ic, IB_LOCK_IX));
	r = ib_clust_read_tuple_create(ic);
	ib_tuple_write_i32(r, 0, 8); ib_tuple_write_i32(r, 2, 8);
	E("insert 8", ib_cursor_insert_row(ic, r));
	E("set lock X", ib_cursor_set_lock_mode(ic, IB_LOCK_X));
	show("moveto 7 X", ic, ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("delete 7", ib_cursor_delete_row(ic));
	ib_tuple_delete(k); ib_tuple_delete(r);
	ib_cursor_close(c); ib_cursor_close(ic);
	E("commit", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	for (e = ib_cursor_first(c); e == DB_SUCCESS; e = ib_cursor_next(c)) show("row", c, e);
	P("end %d\n", (int) e);
	ib_cursor_close(c); ib_trx_commit(t);
	t = xtrx();
	E("drop", ib_table_drop(t, "test/t1")); E("drop", ib_table_drop(t, "test/t9"));
	E("commit", ib_trx_commit(t));
}

static void t_truncate_cursor(void)
{
	int f, m;
	start();
	for (f = 1; f >= 0; f--) for (m = 0; m < 6; m++)
		truncate_cursor(f ? IB_TRUE : IB_FALSE, m % 2 ? "i2" : "PRIMARY", m / 2 % 2, m / 4);
	stop();
}

/* A scan that was running at the TRUNCATE. */
static void t_truncate_next(void)
{
	ib_id_t nid = 0; ib_trx_t t; ib_crsr_t c;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("first", ib_cursor_first(c));
	E("truncate", ib_table_truncate("test/t1", &nid));
	E("next", ib_cursor_next(c));
	E("first", ib_cursor_first(c));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

/* The columns of the user. The system columns differ, as the numbers of the
transactions do. */
static void dump_user(const char* label, ib_tpl_t t)
{
	int i, n = (int) ib_tuple_get_n_user_cols(t);
	P("%s:", label);
	for (i = 0; i < n; i++) { P(" "); hex(ib_col_get_value(t, i), ib_col_get_len(t, i)); }
	P("\n");
}

/* A key tuple of i2 is turned into one of the clustered index. */
static void cluster_key(const char* label, ib_crsr_t c, ib_tpl_t skey)
{
	ib_tpl_t k = NULL; ib_i32_t v = -1;
	ib_err_t e = ib_tuple_get_cluster_key(c, &k, skey);
	P("%s: cluster key %d %s", label, (int) e, ib_strerror(e));
	if (e == DB_SUCCESS) { ib_tuple_read_i32(k, 0, &v); ib_tuple_delete(k); }
	P(" %d\n", (int) v);
}

/* Tuples and cursors with a lock mode from before a TRUNCATE by somebody
else are used after it. */
static void truncate_tuples(ib_bool_t per_table, ib_lck_mode_t mode)
{
	ib_id_t nid = 0; ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t row, key, skey, srow, row2, key2;
	int res = 9;
	P("--- file_per_table=%d mode=%d\n", (int) per_table, (int) mode);
	E("cfg", ib_cfg_set("file_per_table", per_table));
	t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	ib_cursor_set_cluster_access(ic);
	E("set mode", ib_cursor_set_lock_mode(c, mode));
	E("set mode", ib_cursor_set_lock_mode(ic, mode));
	row = ib_clust_read_tuple_create(c);
	key = ib_clust_search_tuple_create(c);
	skey = ib_sec_search_tuple_create(ic);
	srow = ib_sec_read_tuple_create(ic);
	ib_tuple_write_i32(key, 0, 2);
	ib_col_set_value(skey, 0, "bb", 2); ib_tuple_write_i32(skey, 1, 1);
	cluster_key("before", ic, skey);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, row));
	E("reset", ib_cursor_reset(c)); E("reset", ib_cursor_reset(ic));
	E("commit", ib_trx_commit(t));
	E("truncate", ib_table_truncate("test/t1", &nid));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(c, t); ib_cursor_attach_trx(ic, t);
	E("lock", ib_cursor_lock(c, IB_LOCK_IX));
	dump_user("row of before", row);
	E("insert the row of before", ib_cursor_insert_row(c, row));
	row = ib_tuple_clear(row);
	ib_tuple_write_i32(row, 0, 2); ib_col_set_value(row, 1, "x", 1); ib_tuple_write_i32(row, 2, 22);
	E("insert 2", ib_cursor_insert_row(c, row));
	E("insert 2 again", ib_cursor_insert_row(c, row));
	ib_cursor_set_cluster_access(ic);
	E("set mode", ib_cursor_set_lock_mode(c, mode));
	E("set mode", ib_cursor_set_lock_mode(ic, mode));
	show("moveto 2", c, ib_cursor_moveto(c, key, IB_CUR_GE, &res)); P("res=%d\n", res);
	E("read into the row", ib_cursor_read_row(c, row));
	dump_user("row", row);
	show("moveto bb", ic, ib_cursor_moveto(ic, skey, IB_CUR_GE, &res)); P("res=%d\n", res);
	E("read into the secondary row", ib_cursor_read_row(ic, srow));
	cluster_key("after", ic, skey);
	row2 = ib_clust_read_tuple_create(c);
	E("copy an old row", ib_tuple_copy(row2, row));
	dump_user("copy", row2);
	key2 = ib_sec_search_tuple_create(ic);
	E("copy a new key", ib_tuple_copy(key2, skey));
	cluster_key("copy", ic, key2);
	ib_tuple_delete(row2); ib_tuple_delete(key2);
	ib_tuple_delete(row); ib_tuple_delete(key); ib_tuple_delete(skey); ib_tuple_delete(srow);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	t = xtrx();
	E("drop", ib_table_drop(t, "test/t1"));
	E("commit", ib_trx_commit(t));
}

static void t_truncate_tuples(void)
{
	int f;
	start();
	for (f = 1; f >= 0; f--) {
		truncate_tuples(f ? IB_TRUE : IB_FALSE, IB_LOCK_S);
		truncate_tuples(f ? IB_TRUE : IB_FALSE, IB_LOCK_X);
	}
	stop();
}

/* Other cursors on the table of an ib_cursor_truncate: of its transaction,
and of another one. used: they are read before. */
static void truncate_others(ib_bool_t per_table, int used)
{
	ib_id_t nid = 0; ib_trx_t t, t2; ib_crsr_t c, own, sec, other; ib_tpl_t r;
	P("--- file_per_table=%d used=%d\n", (int) per_table, used);
	E("cfg", ib_cfg_set("file_per_table", per_table));
	t1_rows();
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open other", ib_cursor_open_table("test/t1", t2, &other));
	if (used) show("other", other, ib_cursor_first(other));
	t = xtrx();
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open own", ib_cursor_open_table("test/t1", t, &own));
	E("open i2", ib_cursor_open_index_using_name(own, "i2", &sec));
	ib_cursor_set_cluster_access(sec);
	if (used) { show("own", own, ib_cursor_first(own)); show("sec", sec, ib_cursor_first(sec)); }
	E("cursor_truncate", ib_cursor_truncate(&c, &nid));
	P("crsr NULL=%d id=%d\n", c == NULL, nid != 0);
	P("positioned %d %d\n", (int) ib_cursor_is_positioned(own), (int) ib_cursor_is_positioned(sec));
	E("reset own", ib_cursor_reset(own)); E("reset sec", ib_cursor_reset(sec));
	E("unlock", ib_schema_unlock(t));
	E("release", ib_trx_release(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(own, t); ib_cursor_attach_trx(sec, t);
	ib_cursor_set_cluster_access(sec);
	show("own", own, ib_cursor_first(own));
	E("lock own", ib_cursor_lock(own, IB_LOCK_IX));
	r = ib_clust_read_tuple_create(own);
	ib_tuple_write_i32(r, 0, 9); ib_col_set_value(r, 1, "nn", 2);
	E("insert own", ib_cursor_insert_row(own, r));
	ib_tuple_delete(r);
	show("own", own, ib_cursor_last(own));
	show("sec", sec, ib_cursor_first(sec));
	E("commit", ib_cursor_reset(own)); E("commit", ib_cursor_reset(sec));
	E("commit", ib_trx_commit(t));
	show("other", other, ib_cursor_first(other));
	E("lock other", ib_cursor_lock(other, IB_LOCK_IX));
	E("set lock X", ib_cursor_set_lock_mode(other, IB_LOCK_X));
	show("other", other, ib_cursor_first(other));
	E("delete other", ib_cursor_delete_row(other));
	E("reset other", ib_cursor_reset(other));
	E("rollback", ib_trx_rollback(t2));
	/* A second TRUNCATE. Two of the cursors are closed without any use. */
	E("truncate", ib_table_truncate("test/t1", &nid));
	E("close", ib_cursor_close(own)); E("close", ib_cursor_close(sec));
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(other, t2);
	show("other", other, ib_cursor_first(other));
	E("close", ib_cursor_close(other));
	E("commit", ib_trx_commit(t2));
	t = xtrx();
	E("drop", ib_table_drop(t, "test/t1"));
	E("commit", ib_trx_commit(t));
}

static void t_truncate_others(void)
{
	int f, u;
	start();
	for (f = 1; f >= 0; f--) for (u = 0; u < 2; u++)
		truncate_others(f ? IB_TRUE : IB_FALSE, u);
	stop();
}

/* A cursor of another transaction has locks, so the TRUNCATE fails. That
changes nothing for the cursor. */
static void t_truncate_locked(void)
{
	ib_id_t nid = 7; ib_trx_t t; ib_crsr_t c; ib_tpl_t r;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("set lock X", ib_cursor_set_lock_mode(c, IB_LOCK_X));
	show("first", c, ib_cursor_first(c));
	E("truncate", ib_table_truncate("test/t1", &nid));
	P("nid=%lu\n", (unsigned long) nid);
	show("next", c, ib_cursor_next(c));
	E("delete", ib_cursor_delete_row(c));
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_i32(r, 0, 5);
	E("insert", ib_cursor_insert_row(c, r));
	ib_tuple_delete(r);
	E("reset", ib_cursor_reset(c));
	E("commit", ib_trx_commit(t));
	E("truncate", ib_table_truncate("test/t1", &nid));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(c, t);
	show("first", c, ib_cursor_first(c));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_db(void)
{
	ib_trx_t t; ib_id_t id;
	start(); t1_rows();
	P("database_create test (exists) = %d\n", (int) ib_database_create("test"));
	P("database_create a/b = %d\n", (int) ib_database_create("a/b"));
	P("database_create x\\y = %d\n", (int) ib_database_create("x\\y"));
	P("database_create '' = %d\n", (int) ib_database_create(""));
	P("database_create db2 = %d\n", (int) ib_database_create("db2"));
	E("database_drop ''", ib_database_drop(""));
	E("database_drop nonexist", ib_database_drop("nonexist"));
	E("database_drop test/", ib_database_drop("test/"));
	E("get_id t1 after drop", ib_table_get_id("test/t1", &id));
	E("database_drop db2", ib_database_drop("db2"));
	stop();
}

static void t_status(void)
{
	static const char* names[] = { "read_req_pending", "write_req_pending",
		"fsync_req_pending", "write_req_done", "read_req_done",
		"fsync_req_done", "bytes_total_written", "bytes_total_read",
		"buffer_pool_current_size", "buffer_pool_data_pages",
		"buffer_pool_dirty_pages", "buffer_pool_misc_pages",
		"buffer_pool_free_pages", "buffer_pool_read_reqs",
		"buffer_pool_reads", "buffer_pool_waited_for_free",
		"buffer_pool_pages_flushed", "buffer_pool_write_reqs",
		"buffer_pool_total_pages", "buffer_pool_pages_read",
		"buffer_pool_pages_written", "double_write_pages_written",
		"double_write_invoked", "log_buffer_slot_waits",
		"log_write_reqs", "log_write_flush_count",
		"log_bytes_written", "log_fsync_req_pending",
		"log_write_req_pending", "log_fsync_req_done",
		"lock_row_waits", "lock_row_waiting", "lock_total_wait_time_in_secs",
		"lock_wait_time_avg_in_secs", "lock_max_wait_time_in_secs",
		"row_total_read", "row_total_inserted", "row_total_updated",
		"row_total_deleted", "page_size", "have_atomic_builtins",
		"BUFFER_POOL_TOTAL_PAGES", "nope", 0 };
	int k; ib_i64_t v;
	start(); t1_rows();
	for (k = 0; names[k]; k++) {
		ib_err_t e; v = -12345;
		e = ib_status_get_i64(names[k], &v);
		P("status %-32s -> %d %s%s\n", names[k], (int) e, ib_strerror(e),
		  v == -12345 ? " (untouched)" : "");
	}
	ib_status_get_i64("page_size", &v); P("page_size=%ld\n", (long) v);
	ib_status_get_i64("row_total_inserted", &v); P("row_total_inserted=%ld\n", (long) v);
	/* Build dependent, not compared: buffer_pool_total_pages (C: the
	frames left after its block descriptors, 183 of 512 for 8 MB on
	macOS) and have_atomic_builtins (how the C library was configured). */
	if (getenv("API_DIFF_UB")) {
		ib_status_get_i64("buffer_pool_total_pages", &v); P("buffer_pool_total_pages=%ld\n", (long) v);
		ib_status_get_i64("have_atomic_builtins", &v); P("have_atomic_builtins=%ld\n", (long) v);
	}
	stop();
}

static void cfg_dump(const char* when)
{
	const char** names; ib_u32_t n, k;
	E("cfg_get_all", ib_cfg_get_all(&names, &n));
	P("%s: %u vars\n", when, (unsigned) n);
	for (k = 0; k < n; k++) {
		ib_cfg_type_t ty; ib_err_t e;
		e = ib_cfg_var_get_type(names[k], &ty);
		P("  %-28s type=%d(%d) ", names[k], (int) ty, (int) e);
		switch (ty) {
		case IB_CFG_IBOOL: { ib_bool_t b = 99; e = ib_cfg_get(names[k], &b); P("get=%d val=%d", (int) e, (int) b); break; }
		case IB_CFG_ULINT: { ib_ulint_t u = 99; e = ib_cfg_get(names[k], &u); P("get=%d val=%lu", (int) e, (unsigned long) u); break; }
		case IB_CFG_ULONG: { unsigned long u = 99; e = ib_cfg_get(names[k], &u); P("get=%d val=%lu", (int) e, u); break; }
		case IB_CFG_TEXT: { const char* s = "<unset>"; e = ib_cfg_get(names[k], &s); P("get=%d val=%s", (int) e, s ? s : "(null)"); break; }
		case IB_CFG_CB: { ib_cb_t cb = (ib_cb_t) 1; e = ib_cfg_get(names[k], &cb); P("get=%d val=%s", (int) e, cb == NULL ? "NULL" : "set"); break; }
		}
		P("\n");
	}
	free(names);
}

static void t_cfg_pre(void)
{
	const char** names; ib_u32_t n, k;
	E("ib_init", ib_init());
	cfg_dump("after init");
	E("cfg_get_all", ib_cfg_get_all(&names, &n));
	for (k = 0; k < n; k++) {
		ib_cfg_type_t ty;
		ib_cfg_var_get_type(names[k], &ty);
		if (ty == IB_CFG_ULINT || ty == IB_CFG_ULONG) {
			ib_err_t e0, e1, e2, eb;
			ib_ulint_t save = 0;
			ib_cfg_get(names[k], &save);
			e0 = ty == IB_CFG_ULINT ? ib_cfg_set(names[k], (ib_ulint_t) 0) : ib_cfg_set(names[k], (unsigned long) 0);
			e1 = ty == IB_CFG_ULINT ? ib_cfg_set(names[k], (ib_ulint_t) 1) : ib_cfg_set(names[k], (unsigned long) 1);
			e2 = ty == IB_CFG_ULINT ? ib_cfg_set(names[k], (ib_ulint_t) 0xFFFFFFFFUL) : ib_cfg_set(names[k], (unsigned long) 0xFFFFFFFFUL);
			eb = ty == IB_CFG_ULINT ? ib_cfg_set(names[k], (ib_ulint_t) 100000) : ib_cfg_set(names[k], (unsigned long) 100000);
			P("  set %-28s 0->%d 1->%d max->%d 100000->%d\n", names[k], (int) e0, (int) e1, (int) e2, (int) eb);
		} else if (ty == IB_CFG_IBOOL) {
			P("  set %-28s true->%d 2->%d\n", names[k], (int) ib_cfg_set(names[k], IB_TRUE), (int) ib_cfg_set(names[k], (ib_bool_t) 2));
		}
	}
	free(names);
	E("set flush_method bogus", ib_cfg_set_text("flush_method", "bogus"));
	E("set flush_method O_DIRECT", ib_cfg_set_text("flush_method", "O_DIRECT"));
	E("set flush_method nosync", ib_cfg_set_text("flush_method", "nosync"));
	E("set flush_method bogus", ib_cfg_set_text("flush_method", "bogus"));
	E("set data_home_dir no slash", ib_cfg_set_text("data_home_dir", "abc"));
	E("set data_home_dir empty", ib_cfg_set_text("data_home_dir", ""));
	E("set data_file_path bad", ib_cfg_set_text("data_file_path", "ibdata1"));
	E("set data_file_path bad2", ib_cfg_set_text("data_file_path", "ibdata1:10Q"));
	E("set data_file_path ok", ib_cfg_set_text("data_file_path", "ibdata1:10M;ibdata2:5M:autoextend"));
	E("set file_format foo", ib_cfg_set_text("file_format", "foo"));
	E("set file_format barracuda", ib_cfg_set_text("file_format", "barracuda"));
	E("set file_format 1", ib_cfg_set_text("file_format", "1"));
	E("set version", ib_cfg_set_text("version", "x"));
	E("set unknown", ib_cfg_set_int("no_such_var", 1));
	E("set BUFFER_POOL_SIZE (case)", ib_cfg_set_int("BUFFER_POOL_SIZE", 16 * 1024 * 1024));
	E("set lru_old_blocks_pct 4", ib_cfg_set_int("lru_old_blocks_pct", 4));
	E("set lru_old_blocks_pct 5", ib_cfg_set_int("lru_old_blocks_pct", 5));
	E("set lru_old_blocks_pct 95", ib_cfg_set_int("lru_old_blocks_pct", 95));
	E("set lru_old_blocks_pct 96", ib_cfg_set_int("lru_old_blocks_pct", 96));
	cfg_dump("after sets");
}

static void t_cfg_post(void)
{
	const char** names; ib_u32_t n, k;
	start();
	cfg_dump("after startup");
	E("cfg_get_all", ib_cfg_get_all(&names, &n));
	for (k = 0; k < n; k++) {
		ib_cfg_type_t ty; ib_err_t e = -1;
		ib_cfg_var_get_type(names[k], &ty);
		switch (ty) {
		case IB_CFG_IBOOL: { ib_bool_t b; ib_cfg_get(names[k], &b); e = ib_cfg_set(names[k], b); break; }
		case IB_CFG_ULINT: { ib_ulint_t u; ib_cfg_get(names[k], &u); e = ib_cfg_set(names[k], u); break; }
		case IB_CFG_ULONG: { unsigned long u; ib_cfg_get(names[k], &u); e = ib_cfg_set(names[k], u); break; }
		case IB_CFG_TEXT: { const char* s; ib_cfg_get(names[k], &s); if (s) e = ib_cfg_set(names[k], s); break; }
		case IB_CFG_CB: { ib_cb_t cb; ib_cfg_get(names[k], &cb); e = ib_cfg_set(names[k], cb); break; }
		}
		P("  reset-after-startup %-28s -> %d %s\n", names[k], (int) e, e == (ib_err_t) -1 ? "skip" : ib_strerror(e));
	}
	free(names);
	stop();
}

static void t_startup(void)
{
	E("ib_init", ib_init());
	E("cfg data_home_dir", ib_cfg_set_text("data_home_dir", "./"));
	E("cfg log_file_size", ib_cfg_set_int("log_file_size", 4 * 1024 * 1024));
	E("startup bogus format", ib_startup("bogus"));
	E("startup Antelope", ib_startup("Antelope"));
	{ const char* s = NULL; E("cfg_get file_format", ib_cfg_get("file_format", &s)); P("file_format=%s\n", s ? s : "(null)"); }
	E("shutdown", ib_shutdown(IB_SHUTDOWN_NORMAL));
}

static void t_startup_twice(void)
{
	start();
	C_UB(E("startup again", ib_startup("barracuda")));
	stop();
}

static void t_exec_sql(void)
{
	start(); t1_rows();
	C_UB(E("exec_sql", ib_exec_sql("PROCEDURE P () IS\nBEGIN\nNULL;\nEND;", 0)));
	C_UB(E("exec_ddl_sql", ib_exec_ddl_sql("PROCEDURE P () IS\nBEGIN\nNULL;\nEND;", 0)));
	stop();
}

static void t_tuple_misc(void)
{
	ib_trx_t t; ib_crsr_t c, c2, ic; ib_tpl_t a, b, k, k2, ck = NULL;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open 2nd", ib_cursor_open_table("test/t1", t, &c2));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	a = ib_clust_read_tuple_create(c); b = ib_clust_read_tuple_create(c2);
	ib_tuple_write_i32(a, 0, 5);
	E("copy row across cursors same table", ib_tuple_copy(b, a));
	k = ib_clust_search_tuple_create(c);
	E("copy row->key", ib_tuple_copy(k, a));
	k2 = ib_sec_search_tuple_create(ic);
	E("copy clust key -> sec key", ib_tuple_copy(k2, k));
	ib_col_set_value(k2, 0, "bb", 2);
	ib_tuple_write_i32(k2, 1, 1);
	E("get_cluster_key from sec key", ib_tuple_get_cluster_key(ic, &ck, k2));
	if (ck) { dump_tpl("cluster key", ck); ib_tuple_delete(ck); ck = NULL; }
	E("get_cluster_key via clust cursor from sec key", ib_tuple_get_cluster_key(c, &ck, k2));
	if (ck) { dump_tpl("cluster key2", ck); ib_tuple_delete(ck); ck = NULL; }
	E("get_cluster_key from clust key", ib_tuple_get_cluster_key(ic, &ck, k));
	E("get_cluster_key from row", ib_tuple_get_cluster_key(ic, &ck, a));
	ib_tuple_delete(a); ib_tuple_delete(b); ib_tuple_delete(k); ib_tuple_delete(k2);
	ib_cursor_close(ic); ib_cursor_close(c2); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_sec_update(void)
{
	ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t r, r2, k; int res;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	r = ib_clust_read_tuple_create(c); r2 = ib_clust_read_tuple_create(c);
	k = ib_sec_search_tuple_create(ic);
	ib_col_set_value(k, 0, "bb", 2);
	E("moveto bb", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("update via sec without cluster access", ib_cursor_update_row(ic, r, r2));
	E("delete via sec without cluster access", ib_cursor_delete_row(ic));
	ib_cursor_set_cluster_access(ic);
	E("moveto bb", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("read clust row via sec", ib_cursor_read_row(ic, r));
	dump_tpl("row", r);
	ib_tuple_copy(r2, r);
	ib_col_set_value(r2, 1, "zz", 2);
	C_UB(E("update via sec with cluster access", ib_cursor_update_row(ic, r, r2)));
	E("first (clust)", ib_cursor_first(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	dump_tpl("row1", r);
	E("moveto bb again", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	P("res=%d\n", res);
	r = ib_tuple_clear(r);
	E("read via sec", ib_cursor_read_row(ic, r));
	dump_tpl("row", r);
	ib_tuple_delete(r); ib_tuple_delete(r2); ib_tuple_delete(k);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_index_drop(void)
{
	ib_trx_t t; ib_id_t iid = 0, pid = 0;
	start(); t1_rows();
	ib_index_get_id("test/t1", "i2", &iid);
	ib_index_get_id("test/t1", "PRIMARY", &pid);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("index_drop no lock", ib_index_drop(t, iid));
	E("xlock", ib_schema_lock_exclusive(t));
	C_UB(E("index_drop i2", ib_index_drop(t, iid)));
	C_UB(E("index_drop i2 again", ib_index_drop(t, iid)));
	C_UB(E("index_drop bad table", ib_index_drop(t, ((ib_id_t) 999999) << 32 | 1)));
	E("commit", ib_trx_commit(t));
	E("index_get_id i2 after drop", ib_index_get_id("test/t1", "i2", &iid));
	stop();
}

static void t_blob(void)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_trx_t t; ib_crsr_t c; ib_tpl_t r; ib_id_t id;
	static char big[40000]; int k;
	start();
	ib_table_schema_create("test/b", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "k", IB_INT, IB_COL_NOT_NULL | IB_COL_UNSIGNED, 0, 4);
	ib_table_schema_add_col(s, "b", IB_BLOB, IB_COL_NONE, 0, 0);
	ib_table_schema_add_col(s, "t", IB_VARCHAR, IB_COL_NONE, 0, 5000);
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "k", 0);
	ib_index_schema_set_clustered(i);
	ib_table_schema_add_index(s, "bi", &i);
	E("blob prefix index", ib_index_schema_add_col(i, "b", 10));
	t = xtrx();
	E("create", ib_table_create(t, s, &id));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(s);
	for (k = 0; k < (int) sizeof(big); k++) big[k] = 'a' + k % 26;
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/b", t, &c));
	r = ib_clust_read_tuple_create(c);
	ib_tuple_write_u32(r, 0, 1);
	E("set blob 40000", ib_col_set_value(r, 1, big, sizeof(big)));
	E("set varchar 6000 into 5000", ib_col_set_value(r, 2, big, 6000));
	P("lens %lu %lu\n", (unsigned long) ib_col_get_len(r, 1), (unsigned long) ib_col_get_len(r, 2));
	E("insert", ib_cursor_insert_row(c, r));
	r = ib_tuple_clear(r);
	E("first", ib_cursor_first(c));
	E("read", ib_cursor_read_row(c, r));
	P("lens %lu %lu same=%d\n", (unsigned long) ib_col_get_len(r, 1), (unsigned long) ib_col_get_len(r, 2),
	  memcmp(ib_col_get_value(r, 1), big, sizeof(big)) == 0);
	{ ib_u32_t u = 0; E("read_u32", ib_tuple_read_u32(r, 0, &u)); P("k=%u\n", u); }
	ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_signed_order(void)
{
	ib_tbl_sch_t s; ib_idx_sch_t i; ib_trx_t t; ib_crsr_t c; ib_tpl_t r; ib_id_t id;
	int vals[] = { -5, 3, 0, -1, 100 }; int k;
	start();
	ib_table_schema_create("test/s", &s, IB_TBL_COMPACT, 0);
	ib_table_schema_add_col(s, "k", IB_INT, IB_COL_NOT_NULL, 0, 4);
	ib_table_schema_add_index(s, "PRIMARY", &i);
	ib_index_schema_add_col(i, "k", 0);
	ib_index_schema_set_clustered(i);
	t = xtrx(); E("create", ib_table_create(t, s, &id)); ib_trx_commit(t);
	ib_table_schema_delete(s);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_open_table("test/s", t, &c);
	r = ib_clust_read_tuple_create(c);
	for (k = 0; k < 5; k++) { r = ib_tuple_clear(r); ib_tuple_write_i32(r, 0, vals[k]); E("ins", ib_cursor_insert_row(c, r)); }
	if (ib_cursor_first(c) == DB_SUCCESS) do {
		ib_i32_t v; r = ib_tuple_clear(r); ib_cursor_read_row(c, r); ib_tuple_read_i32(r, 0, &v); P("%d ", v);
		P("raw="); hex(ib_col_get_value(r, 0), 4); P("\n");
	} while (ib_cursor_next(c) == DB_SUCCESS);
	P("\n");
	ib_tuple_delete(r); ib_cursor_close(c); ib_trx_commit(t);
	stop();
}

static void t_cursor_no_trx(void)
{
	ib_crsr_t c; ib_trx_t t; ib_tpl_t r;
	start(); t1_rows();
	E("open no trx", ib_cursor_open_table("test/t1", NULL, &c));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_attach_trx(c, t);
	E("first", ib_cursor_first(c));
	r = ib_clust_read_tuple_create(c);
	E("read", ib_cursor_read_row(c, r));
	dump_tpl("row", r);
	ib_tuple_delete(r);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_isolation(void)
{
	ib_trx_t t1, t2; ib_crsr_t c1, c2; ib_tpl_t r; int n;
	start(); t1_rows();
	t1 = ib_trx_begin(IB_TRX_READ_UNCOMMITTED);
	t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_open_table("test/t1", t2, &c2);
	r = ib_clust_read_tuple_create(c2);
	ib_tuple_write_i32(r, 0, 50);
	E("t2 insert 50", ib_cursor_insert_row(c2, r));
	ib_cursor_open_table("test/t1", t1, &c1);
	n = 0; if (ib_cursor_first(c1) == DB_SUCCESS) do n++; while (ib_cursor_next(c1) == DB_SUCCESS);
	P("RU sees %d rows\n", n);
	ib_cursor_close(c1); ib_trx_commit(t1);
	t1 = ib_trx_begin(IB_TRX_READ_COMMITTED);
	ib_cursor_open_table("test/t1", t1, &c1);
	n = 0; if (ib_cursor_first(c1) == DB_SUCCESS) do n++; while (ib_cursor_next(c1) == DB_SUCCESS);
	P("RC sees %d rows\n", n);
	ib_cursor_close(c1); ib_trx_commit(t1);
	t1 = ib_trx_begin(IB_TRX_SERIALIZABLE);
	ib_cursor_open_table("test/t1", t1, &c1);
	E("SER first (waits on uncommitted insert? lock)", ib_cursor_first(c1));
	ib_cursor_close(c1); ib_trx_rollback(t1);
	ib_tuple_delete(r); ib_cursor_close(c2); ib_trx_commit(t2);
	stop();
}


/* ub_read: the index has a field whose column number is not below the
number of index fields, so ib_read_tuple writes past the end of the
ib_sec_read_tuple_create tuple in C. */
static void idx_variant_ub(const char* c1, ib_ulint_t p1, const char* c2, ib_ulint_t p2, int ub_read)
{
	ib_trx_t t; ib_idx_sch_t i; ib_id_t iid = 0;
	t = xtrx();
	ib_err_t e = ib_index_schema_create(t, "i3", "test/t1", &i);
	E("idx create i3", e);
	if (e != DB_SUCCESS) { E("commit", ib_trx_commit(t)); return; }
	E("add_col 1", ib_index_schema_add_col(i, c1, p1));
	if (c2) E("add_col 2", ib_index_schema_add_col(i, c2, p2));
	E("index_create", ib_index_create(i, &iid));
	ib_index_schema_delete(i);
	E("commit", ib_trx_commit(t));
	if (iid) {
		ib_trx_t t2 = ib_trx_begin(IB_TRX_REPEATABLE_READ); ib_crsr_t c, ic; ib_tpl_t r;
		E("open", ib_cursor_open_table("test/t1", t2, &c));
		E("open i3", ib_cursor_open_index_using_name(c, "i3", &ic));
		r = ib_sec_read_tuple_create(ic);
		E("first", ib_cursor_first(ic));
		if (!ub_read || getenv("API_DIFF_UB")) {
			E("read", ib_cursor_read_row(ic, r));
			dump_tpl("i3 row", r);
		}
		ib_tuple_delete(r); ib_cursor_close(ic); ib_cursor_close(c);
		ib_trx_commit(t2);
	}
}
static void idx_variant(const char* c1, ib_ulint_t p1, const char* c2, ib_ulint_t p2)
{
	idx_variant_ub(c1, p1, c2, p2, 0);
}
static void t_idx_upper(void) { start(); t1_rows(); idx_variant("C3", 0, NULL, 0); stop(); }
static void t_idx_prefix(void) { start(); t1_rows(); idx_variant("c3", 0, "c2", 50); stop(); }
static void t_idx_prefix_small(void) { start(); t1_rows(); idx_variant("c2", 1, NULL, 0); stop(); }

static void t_sec_update_locked(void)
{
	ib_trx_t t; ib_crsr_t c, ic; ib_tpl_t r, r2, k; int res;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("open i2", ib_cursor_open_index_using_name(c, "i2", &ic));
	E("set_lock_mode X", ib_cursor_set_lock_mode(ic, IB_LOCK_X));
	ib_cursor_set_cluster_access(ic);
	r = ib_clust_read_tuple_create(c); r2 = ib_clust_read_tuple_create(c);
	k = ib_sec_search_tuple_create(ic);
	ib_col_set_value(k, 0, "bb", 2);
	E("moveto bb", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("read clust row via sec", ib_cursor_read_row(ic, r));
	dump_tpl("row", r);
	ib_tuple_copy(r2, r);
	ib_col_set_value(r2, 1, "zz", 2);
	E("update via sec with cluster access", ib_cursor_update_row(ic, r, r2));
	E("first (clust)", ib_cursor_first(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	dump_tpl("row1", r);
	k = ib_tuple_clear(k);
	ib_col_set_value(k, 0, "cc", 2);
	E("moveto cc", ib_cursor_moveto(ic, k, IB_CUR_GE, &res));
	E("delete via sec", ib_cursor_delete_row(ic));
	{ int n = 0; if (ib_cursor_first(c) == DB_SUCCESS) do n++; while (ib_cursor_next(c) == DB_SUCCESS); P("rows=%d\n", n); }
	ib_tuple_delete(r); ib_tuple_delete(r2); ib_tuple_delete(k);
	ib_cursor_close(ic); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_schema_lock2(void)
{
	ib_trx_t t;
	start();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("slock", ib_schema_lock_shared(t));
	E("xlock while shared", ib_schema_lock_exclusive(t));
	E("unlock", ib_schema_unlock(t));
	E("unlock again", ib_schema_unlock(t));
	E("xlock", ib_schema_lock_exclusive(t));
	C_UB(E("xlock again", ib_schema_lock_exclusive(t)));
	P("is_shared=%d is_excl=%d\n", ib_schema_lock_is_shared(t), ib_schema_lock_is_exclusive(t));
	E("unlock", ib_schema_unlock(t));
	E("slock", ib_schema_lock_shared(t));
	E("commit (holding S latch)", ib_trx_commit(t));
	t = xtrx();
	E("rollback (holding X latch)", ib_trx_rollback(t));
	t = xtrx();
	E("commit (X latch)", ib_trx_commit(t));
	stop();
}

static void t_moveto2(void)
{
	ib_trx_t t; ib_crsr_t c; ib_tpl_t k, r; int res = 99;
	start(); create_t1("test/t1");
	ins_t1("test/t1", 10, "a", 1); ins_t1("test/t1", 20, "b", 2);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	k = ib_clust_search_tuple_create(c);
	r = ib_clust_read_tuple_create(c);
	E("moveto NULL key GE", ib_cursor_moveto(c, k, IB_CUR_GE, &res)); P("res=%d\n", res);
	E("read", ib_cursor_read_row(c, r));
	{ ib_i32_t v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v); }
	res = 99;
	E("moveto NULL key LE", ib_cursor_moveto(c, k, IB_CUR_LE, &res)); P("res=%d\n", res);
	ib_tuple_write_i32(k, 0, 10);
	ib_cursor_set_match_mode(c, IB_EXACT_MATCH);
	E("exact 10", ib_cursor_moveto(c, k, IB_CUR_GE, &res));
	P("positioned=%d\n", (int) ib_cursor_is_positioned(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	E("first", ib_cursor_first(c));
	r = ib_tuple_clear(r);
	E("read", ib_cursor_read_row(c, r));
	{ ib_i32_t v = -1; ib_tuple_read_i32(r, 0, &v); P("c1=%d\n", v); }
	ib_tuple_delete(k); ib_tuple_delete(r); ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_lock2(void)
{
	ib_trx_t t; ib_crsr_t c; ib_id_t id;
	start(); t1_rows();
	ib_table_get_id("test/t1", &id);
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("cursor_lock NONE", ib_cursor_lock(c, IB_LOCK_NONE));
	E("cursor_lock NOT_USED(AUTO_INC)", ib_cursor_lock(c, IB_LOCK_NOT_USED));
	E("set_lock_mode NONE", ib_cursor_set_lock_mode(c, IB_LOCK_NONE));
	E("set_lock_mode IX", ib_cursor_set_lock_mode(c, IB_LOCK_IX));
	E("first", ib_cursor_first(c));
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_cursor_truncate(void)
{
	ib_id_t id = 0, nid = 0; ib_trx_t t; ib_crsr_t c;
	start(); t1_rows();
	/* Not under the X latch: ib_table_get_id takes the dictionary mutex,
	which the C library's X latch holds (it self-deadlocks). */
	ib_table_get_id("test/t1", &id);
	t = xtrx();
	E("open", ib_cursor_open_table("test/t1", t, &c));
	E("cursor_truncate", ib_cursor_truncate(&c, &nid));
	P("crsr NULL=%d new id differs=%d\n", c == NULL, nid != id);
	P("trx state after truncate=%d excl=%d\n", (int) ib_trx_state(t), (int) ib_schema_lock_is_exclusive(t));
	/* ib_cursor_truncate committed t; committing it again asserts in C. */
	if (getenv("API_DIFF_UB")) {
		E("commit", ib_trx_commit(t));
	} else {
		E("unlock", ib_schema_unlock(t));
		E("release", ib_trx_release(t));
	}
	stop();
}

static void t_cursor_truncate_nolock(void)
{
	ib_id_t nid = 0; ib_trx_t t; ib_crsr_t c;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	C_UB(E("cursor_truncate without X latch", ib_cursor_truncate(&c, &nid));
	P("crsr NULL=%d\n", c == NULL));
	if (c) ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_index_drop2(void)
{
	ib_trx_t t; ib_id_t iid = 0;
	start(); t1_rows();
	ib_index_get_id("test/t1", "i2", &iid);
	t = xtrx();
	P("state=%d\n", (int) ib_trx_state(t));
	C_UB(E("index_drop i2", ib_index_drop(t, iid)));
	E("commit", ib_trx_commit(t));
	E("index_get_id i2 after drop", ib_index_get_id("test/t1", "i2", &iid));
	stop();
}

static void t_file_format(void)
{
	const char* s = NULL; ib_tbl_sch_t sc; ib_trx_t t; ib_id_t id;
	ib_schema_visitor_t v;
	start();
	E("cfg_get file_format", ib_cfg_get("file_format", &s)); P("file_format=%s\n", s ? s : "(null)");
	ib_table_schema_create("test/d", &sc, IB_TBL_DYNAMIC, 0);
	ib_table_schema_add_col(sc, "x", IB_INT, IB_COL_NONE, 0, 4);
	t = xtrx();
	E("create dynamic", ib_table_create(t, sc, &id));
	memset(&v, 0, sizeof(v)); v.version = IB_SCHEMA_VISITOR_TABLE; v.table = vis_table;
	E("visit", ib_table_schema_visit(t, "test/d", &v, NULL));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(sc);
	stop();
}

static void t_file_format_antelope(void)
{
	ib_tbl_sch_t sc; ib_trx_t t; ib_id_t id; ib_schema_visitor_t v;
	E("ib_init", ib_init());
	ib_cfg_set_text("data_home_dir", "./"); ib_cfg_set_text("log_group_home_dir", "./");
	ib_cfg_set_int("log_file_size", 4 * 1024 * 1024);
	E("cfg_set file_format barracuda", ib_cfg_set_text("file_format", "barracuda"));
	E("ib_startup(NULL)", ib_startup(NULL));
	{
		const char* f = NULL;
		E("cfg_get file_format", ib_cfg_get("file_format", &f));
		P("file_format after startup(NULL)=%s\n", f ? f : "(null)");
	}
	ib_database_create("test");
	ib_table_schema_create("test/d", &sc, IB_TBL_DYNAMIC, 0);
	ib_table_schema_add_col(sc, "x", IB_INT, IB_COL_NONE, 0, 4);
	t = xtrx();
	E("create dynamic on antelope", ib_table_create(t, sc, &id));
	memset(&v, 0, sizeof(v)); v.version = IB_SCHEMA_VISITOR_TABLE; v.table = vis_table;
	E("visit", ib_table_schema_visit(t, "test/d", &v, NULL));
	E("commit", ib_trx_commit(t));
	ib_table_schema_delete(sc);
	stop();
}

static void t_idx_upper_after(void)
{
	ib_id_t x = 0; ib_trx_t t; ib_schema_visitor_t v;
	start(); t1_rows();
	idx_variant("C3", 0, NULL, 0);
	E("index_get_id i3", ib_index_get_id("test/t1", "i3", &x));
	t = xtrx();
	memset(&v, 0, sizeof(v));
	v.version = IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL;
	v.table = vis_table; v.index = vis_idx; v.index_col = vis_icol;
	E("visit", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("commit", ib_trx_commit(t));
	idx_variant("c3", 0, NULL, 0);
	ins_t1("test/t1", 9, "zz", 90);
	stop();
	E("ib_init", ib_init());
	ib_cfg_set_text("data_home_dir", "./"); ib_cfg_set_text("log_group_home_dir", "./");
	ib_cfg_set_int("log_file_size", 4 * 1024 * 1024);
	E("restart", ib_startup("barracuda"));
	t = xtrx();
	E("visit after restart", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("commit", ib_trx_commit(t));
	ins_t1("test/t1", 10, "yy", 100);
	stop();
}

static void restart_check(void)
{
	ib_trx_t t; ib_schema_visitor_t v;
	E("ib_init", ib_init());
	ib_cfg_set_text("data_home_dir", "./"); ib_cfg_set_text("log_group_home_dir", "./");
	ib_cfg_set_int("log_file_size", 4 * 1024 * 1024);
	E("restart", ib_startup("barracuda"));
	memset(&v, 0, sizeof(v));
	v.version = IB_SCHEMA_VISITOR_TABLE_AND_INDEX_COL;
	v.table = vis_table; v.index = vis_idx; v.index_col = vis_icol;
	t = xtrx();
	E("visit after restart", ib_table_schema_visit(t, "test/t1", &v, NULL));
	E("commit", ib_trx_commit(t));
	ins_t1("test/t1", 10, "yy", 100);
	stop();
}
static void t_idx_control(void) { start(); t1_rows(); idx_variant_ub("c3", 0, NULL, 0, 1); stop(); restart_check(); }
static void t_idx_upper_only(void) { start(); t1_rows(); idx_variant("C3", 0, NULL, 0); stop(); restart_check(); }

/* An index created after a cursor was opened is found through that
   cursor (1.0.6 walks the cached table's current index list), and one
   dropped since is not. */
static void t_idx_after_open(void)
{
	ib_trx_t t, d; ib_crsr_t c, ic; ib_idx_sch_t i; ib_id_t iid = 0; int n = 0;
	start(); t1_rows();
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	E("open", ib_cursor_open_table("test/t1", t, &c));
	d = xtrx();
	E("idx create i3", ib_index_schema_create(d, "i3", "test/t1", &i));
	E("add_col", ib_index_schema_add_col(i, "c3", 0));
	E("index_create", ib_index_create(i, &iid));
	ib_index_schema_delete(i);
	E("commit ddl", ib_trx_commit(d));
	E("commit", ib_trx_commit(t));
	t = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_cursor_reset(c);
	ib_cursor_attach_trx(c, t);
	E("open i3 from old cursor", ib_cursor_open_index_using_name(c, "i3", &ic));
	if (ib_cursor_first(ic) == DB_SUCCESS) do n++; while (ib_cursor_next(ic) == DB_SUCCESS);
	P("i3 entries=%d\n", n);
	ib_cursor_close(ic);
	ib_cursor_close(c);
	E("commit", ib_trx_commit(t));
	stop();
}

static void t_misc(void)
{
	int k; ib_trx_t t;
	P("api_version=%llx\n", (unsigned long long) ib_api_version());
	for (k = 0; k < 2100; k++) { const char* m = ib_strerror((ib_err_t) k); if (strcmp(m, "Unknown error")) P("%d %s\n", k, m); }
	start();
	t = ib_trx_begin(IB_TRX_SERIALIZABLE);
	P("state=%d\n", (int) ib_trx_state(t));
	E("rollback", ib_trx_rollback(t));
	t = ib_trx_begin(IB_TRX_READ_UNCOMMITTED);
	E("commit fresh", ib_trx_commit(t));
	stop();
}

struct { const char* n; void (*f)(void); } tests[] = {
	{"misc", t_misc},
	{"idx_control", t_idx_control}, {"idx_after_open", t_idx_after_open}, {"idx_upper_only", t_idx_upper_only},
	{"idx_upper_after", t_idx_upper_after},
	{"idx_upper", t_idx_upper}, {"idx_prefix", t_idx_prefix}, {"idx_prefix_small", t_idx_prefix_small},
	{"sec_update_locked", t_sec_update_locked}, {"schema_lock2", t_schema_lock2}, {"moveto2", t_moveto2},
	{"lock2", t_lock2}, {"cursor_truncate", t_cursor_truncate}, {"cursor_truncate_nolock", t_cursor_truncate_nolock},
	{"index_drop2", t_index_drop2}, {"file_format", t_file_format}, {"file_format_antelope", t_file_format_antelope},
	{"sec_read", t_sec_read}, {"tuple_types", t_tuple_types},
	{"char_roundtrip", t_char_roundtrip}, {"char_any_insert", t_char_any_insert},
	{"gen_clust", t_gen_clust}, {"idx_schema", t_idx_schema},
	{"unique_dup", t_unique_dup}, {"clustered_index_create", t_clustered_index_create},
	{"reset_attach", t_reset_attach}, {"table_create", t_table_create},
	{"compressed", t_compressed}, {"names", t_names}, {"visit", t_visit},
	{"schema_lock", t_schema_lock}, {"trx", t_trx}, {"savepoint_undo", t_savepoint_undo},
	{"unpositioned", t_unpositioned}, {"next_unpositioned", t_next_unpositioned},
	{"update_unpositioned", t_update_unpositioned},
	{"moveto", t_moveto}, {"moveto_sec", t_moveto_sec}, {"empty", t_empty},
	{"upd_del", t_upd_del}, {"drop_open", t_drop_open}, {"drop_nolock", t_drop_nolock},
	{"rename_open", t_rename_open}, {"ids", t_ids}, {"lock", t_lock}, {"row_lock", t_row_lock},
	{"truncate", t_truncate}, {"truncate_open", t_truncate_open}, {"truncate_cursor", t_truncate_cursor}, {"truncate_next", t_truncate_next}, 
	{"truncate_tuples", t_truncate_tuples}, {"truncate_others", t_truncate_others},
	{"truncate_locked", t_truncate_locked}, {"db", t_db},
	{"status", t_status}, {"cfg_pre", t_cfg_pre}, {"cfg_post", t_cfg_post},
	{"startup", t_startup}, {"startup_twice", t_startup_twice}, {"exec_sql", t_exec_sql},
	{"tuple_misc", t_tuple_misc}, {"sec_update", t_sec_update}, {"index_drop", t_index_drop},
	{"blob", t_blob}, {"signed_order", t_signed_order}, {"cursor_no_trx", t_cursor_no_trx},
	{"isolation", t_isolation},
	{"scan_end", t_scan_end}, {"delete_found", t_delete_found},
	{"delete_found_sec", t_delete_found_sec}, {"delete_twice", t_delete_twice},
	{"update_deleted", t_update_deleted},
	{"read_undone", t_read_undone}, {"read_undone_dirty", t_read_undone_dirty},
	{0, 0}
};

int main(int argc, char** argv)
{
	int k;
	setvbuf(stdout, NULL, _IONBF, 0);
	if (argc < 2) { for (k = 0; tests[k].n; k++) printf("%s\n", tests[k].n); return 0; }
	for (k = 0; tests[k].n; k++) if (!strcmp(argv[1], tests[k].n)) { tests[k].f(); P("END\n"); return 0; }
	fprintf(stderr, "unknown test\n");
	return 2;
}
