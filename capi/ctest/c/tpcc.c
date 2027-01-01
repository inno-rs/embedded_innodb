/*
 * tpcc.c: a faithful-core TPC-C workload driver for embedded InnoDB,
 * written against innodb.h and run by the `tpcc` bin of innodb-capi-ctest.
 *
 * It builds the nine TPC-C tables (WAREHOUSE, DISTRICT, CUSTOMER, HISTORY,
 * NEW_ORDER, ORDER, ORDER_LINE, ITEM, STOCK) with their clustered primary
 * keys and the two secondary indexes (CUST_LAST, ORDER_CUST), loads W
 * warehouses, then runs the five transactions (New-Order, Payment,
 * Order-Status, Delivery, Stock-Level) in the standard weighted mix from
 * --threads terminals, with retry on lock-wait / deadlock, and reports a
 * tpmC-style summary.
 *
 * There is no terminal/RTE emulation, no think-time and no ACID audit: the
 * aim is a correct, representative in-engine workload that runs to
 * completion and reports numbers.
 */

#include <unistd.h>

#include <math.h>

#include "workload.h"

#define TPCC_DB "tpcc"

/* ------------------------------------------------------------------ */
/* Column indices (table order).                                       */
/* ------------------------------------------------------------------ */

/* WAREHOUSE */
enum { W_ID, W_NAME, W_STREET1, W_STREET2, W_CITY, W_STATE, W_ZIP, W_TAX,
       W_YTD };
/* DISTRICT */
enum { D_WID, D_ID, D_NAME, D_STREET1, D_STREET2, D_CITY, D_STATE, D_ZIP,
       D_TAX, D_YTD, D_NEXT_OID };
/* CUSTOMER */
enum { C_WID, C_DID, C_ID, C_FIRST, C_MIDDLE, C_LAST, C_STREET1, C_STREET2,
       C_CITY, C_STATE, C_ZIP, C_PHONE, C_SINCE, C_CREDIT, C_CREDIT_LIM,
       C_DISCOUNT, C_BALANCE, C_YTD_PAYMENT, C_PAYMENT_CNT, C_DELIVERY_CNT,
       C_DATA };
/* HISTORY */
enum { H_ID, H_CID, H_CDID, H_CWID, H_DID, H_WID, H_DATE, H_AMOUNT, H_DATA };
/* NEW_ORDER */
enum { NO_WID, NO_DID, NO_OID };
/* ORDER */
enum { O_WID, O_DID, O_ID, O_CID, O_ENTRY_D, O_CARRIER, O_OL_CNT,
       O_ALL_LOCAL };
/* ORDER_LINE */
enum { OL_WID, OL_DID, OL_OID, OL_NUMBER, OL_IID, OL_SUPPLY_WID,
       OL_DELIVERY_D, OL_QUANTITY, OL_AMOUNT, OL_DIST_INFO };
/* ITEM */
enum { I_ID, I_IM_ID, I_NAME, I_PRICE, I_DATA };
/* STOCK: S_DIST_01..10 are 3..12 */
enum { S_WID, S_IID, S_QUANTITY, S_DIST_BASE, S_YTD = 13, S_ORDER_CNT = 14,
       S_REMOTE_CNT = 15, S_DATA = 16 };

/* ------------------------------------------------------------------ */
/* Scale / run configuration (set in tpcc_run).                        */
/* ------------------------------------------------------------------ */

static int    g_warehouses = 1;
static int    g_items = 100000;     /* scaled ITEM / STOCK count */
static int    g_cust_per_dist = 3000;
static int    g_orders_per_dist = 3000;
static int    g_dist_per_wh = 10;

static volatile int g_stop = 0;

static uint64_t g_hist_id = 0;      /* synthetic HISTORY PK, atomic */

static uint64_t next_hist_id(void)
{
	return __atomic_add_fetch(&g_hist_id, 1, __ATOMIC_RELAXED);
}

/* ------------------------------------------------------------------ */
/* Random value helpers.                                               */
/* ------------------------------------------------------------------ */

static const char* const LAST_SYL[10] = {
	"BAR", "OUGHT", "ABLE", "PRI", "PRES",
	"ESE", "ANTI", "CALLY", "ATION", "EING"
};

/* TPC-C C_LAST name from a number 0..999. buf must hold >= 17 bytes. */
static void
last_name(int num, char* buf)
{
	num %= 1000;
	snprintf(buf, 17, "%s%s%s",
		 LAST_SYL[num / 100], LAST_SYL[(num / 10) % 10],
		 LAST_SYL[num % 10]);
}

/* NURand(A, x, y) with a fixed run-time constant C per the spec's ranges. */
static int
nurand(wl_rng_t* r, int a, int x, int y, int c)
{
	int lo = (int) wl_rand_range(r, 0, (uint64_t) a);
	int hi = (int) wl_rand_range(r, (uint64_t) x, (uint64_t) y);
	return (((lo | hi) + c) % (y - x + 1)) + x;
}

/* Random alphabetic string of length [lo, hi]; NUL-terminated. */
static int
rand_astr(wl_rng_t* r, char* buf, int lo, int hi)
{
	int len = (int) wl_rand_range(r, (uint64_t) lo, (uint64_t) hi);
	int i;
	for (i = 0; i < len; ++i) {
		buf[i] = (char) ('a' + wl_rand_range(r, 0, 25));
	}
	buf[len] = '\0';
	return len;
}

/* Random numeric string of exactly `len` digits; NUL-terminated. */
static void
rand_nstr(wl_rng_t* r, char* buf, int len)
{
	int i;
	for (i = 0; i < len; ++i) {
		buf[i] = (char) ('0' + wl_rand_range(r, 0, 9));
	}
	buf[len] = '\0';
}

/* ------------------------------------------------------------------ */
/* Tuple column helpers.                                               */
/* ------------------------------------------------------------------ */

/* Set a VARCHAR column to a C string (its strlen bytes). */
static void
set_vc(ib_tpl_t tpl, int col, const char* s)
{
	WL_OK(ib_col_set_value(tpl, (ib_ulint_t) col, s, (ib_ulint_t) strlen(s)));
}

/* Set a fixed CHAR(len) column, space-padded. */
static void
set_ch(ib_tpl_t tpl, int col, const char* s, int len)
{
	char tmp[64];
	int sl = (int) strlen(s);
	int i;
	if (sl > len) {
		sl = len;
	}
	memcpy(tmp, s, (size_t) sl);
	for (i = sl; i < len; ++i) {
		tmp[i] = ' ';
	}
	WL_OK(ib_col_set_value(tpl, (ib_ulint_t) col, tmp, (ib_ulint_t) len));
}

static int
is_retry(ib_err_t e)
{
	return e == DB_LOCK_WAIT || e == DB_DEADLOCK || e == DB_LOCK_WAIT_TIMEOUT;
}

/*
 * Seek the first clustered row whose key begins with `n` (<= 3) u32 columns
 * that aren't below these. `*res` is 0 if they are its whole key.
 */
static ib_err_t
ge_seek_u32(ib_crsr_t crsr, int n, ib_u32_t a, ib_u32_t b, ib_u32_t c,
	    int* res)
{
	ib_tpl_t key = ib_clust_search_tuple_create(crsr);
	ib_err_t err;

	WL_OK(ib_tuple_write_u32(key, 0, a));
	if (n > 1) {
		WL_OK(ib_tuple_write_u32(key, 1, b));
	}
	if (n > 2) {
		WL_OK(ib_tuple_write_u32(key, 2, c));
	}
	ib_cursor_set_match_mode(crsr, IB_CLOSEST_MATCH);
	err = ib_cursor_moveto(crsr, key, IB_CUR_GE, res);
	ib_tuple_delete(key);

	/* GE past the last row: the key simply does not exist. */
	return err == DB_END_OF_INDEX ? DB_RECORD_NOT_FOUND : err;
}

/*
 * Seek a clustered row by an all-u32 primary key of arity `n` (<= 3).
 * Returns DB_SUCCESS positioned on the exact row, DB_RECORD_NOT_FOUND, or a
 * retryable lock error.
 */
static ib_err_t
pk_seek_u32(ib_crsr_t crsr, int n, ib_u32_t a, ib_u32_t b, ib_u32_t c)
{
	int res = 0;
	ib_err_t err = ge_seek_u32(crsr, n, a, b, c, &res);

	return (err == DB_SUCCESS && res != 0) ? DB_RECORD_NOT_FOUND : err;
}

/*
 * Seek the first line of an order. These are three of the four columns of the
 * key, and such a search never says that it has found the key exactly. Every
 * order has lines, so without one this aborts. Returns DB_SUCCESS or a
 * retryable lock error.
 */
static ib_err_t
seek_order_lines(ib_crsr_t olc, int w, int d, int o_id)
{
	ib_u32_t ow = 0, od = 0, oid = 0;
	int res = 0;
	ib_err_t err = ge_seek_u32(olc, 3, (ib_u32_t) w, (ib_u32_t) d,
				   (ib_u32_t) o_id, &res);

	if (err == DB_SUCCESS) {
		ib_tpl_t t = ib_clust_read_tuple_create(olc);
		err = ib_cursor_read_row(olc, t);
		if (err == DB_SUCCESS) {
			WL_OK(ib_tuple_read_u32(t, OL_WID, &ow));
			WL_OK(ib_tuple_read_u32(t, OL_DID, &od));
			WL_OK(ib_tuple_read_u32(t, OL_OID, &oid));
		}
		ib_tuple_delete(t);
	}
	if (err == DB_RECORD_NOT_FOUND ||
	    (err == DB_SUCCESS && (ow != (ib_u32_t) w || od != (ib_u32_t) d ||
				   oid != (ib_u32_t) o_id))) {
		fprintf(stderr, "tpcc: order %d/%d/%d has no lines\n",
			w, d, o_id);
		abort();
	}
	return err;
}

/* ------------------------------------------------------------------ */
/* Schema.                                                             */
/* ------------------------------------------------------------------ */

static void
add_col(ib_tbl_sch_t s, const char* name, ib_col_type_t t, ib_col_attr_t a,
	int len)
{
	WL_OK(ib_table_schema_add_col(s, name, t, a, 0, (ib_ulint_t) len));
}

static void
create_table(const char* name, void (*cols)(ib_tbl_sch_t),
	     const char* pk[], int npk,
	     const char* sec_name, const char* sec[], int nsec)
{
	ib_tbl_sch_t sch = NULL;
	ib_idx_sch_t idx = NULL;
	ib_trx_t trx;
	ib_id_t tid = 0;
	int i;

	WL_OK(ib_table_schema_create(name, &sch, IB_TBL_COMPACT, 0));
	cols(sch);

	WL_OK(ib_table_schema_add_index(sch, "PRIMARY", &idx));
	for (i = 0; i < npk; ++i) {
		WL_OK(ib_index_schema_add_col(idx, pk[i], 0));
	}
	WL_OK(ib_index_schema_set_clustered(idx));

	if (sec_name != NULL) {
		ib_idx_sch_t sidx = NULL;
		WL_OK(ib_table_schema_add_index(sch, sec_name, &sidx));
		for (i = 0; i < nsec; ++i) {
			WL_OK(ib_index_schema_add_col(sidx, sec[i], 0));
		}
	}

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, sch, &tid));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(sch);
}

static void cols_warehouse(ib_tbl_sch_t s)
{
	add_col(s, "w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "w_name", IB_VARCHAR, IB_COL_NONE, 10);
	add_col(s, "w_street_1", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "w_street_2", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "w_city", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "w_state", IB_CHAR, IB_COL_NONE, 2);
	add_col(s, "w_zip", IB_CHAR, IB_COL_NONE, 9);
	add_col(s, "w_tax", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "w_ytd", IB_DOUBLE, IB_COL_NONE, 8);
}

static void cols_district(ib_tbl_sch_t s)
{
	add_col(s, "d_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "d_name", IB_VARCHAR, IB_COL_NONE, 10);
	add_col(s, "d_street_1", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "d_street_2", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "d_city", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "d_state", IB_CHAR, IB_COL_NONE, 2);
	add_col(s, "d_zip", IB_CHAR, IB_COL_NONE, 9);
	add_col(s, "d_tax", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "d_ytd", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "d_next_o_id", IB_INT, IB_COL_UNSIGNED, 4);
}

static void cols_customer(ib_tbl_sch_t s)
{
	add_col(s, "c_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "c_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "c_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "c_first", IB_VARCHAR, IB_COL_NONE, 16);
	add_col(s, "c_middle", IB_CHAR, IB_COL_NONE, 2);
	add_col(s, "c_last", IB_VARCHAR, IB_COL_NONE, 16);
	add_col(s, "c_street_1", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "c_street_2", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "c_city", IB_VARCHAR, IB_COL_NONE, 20);
	add_col(s, "c_state", IB_CHAR, IB_COL_NONE, 2);
	add_col(s, "c_zip", IB_CHAR, IB_COL_NONE, 9);
	add_col(s, "c_phone", IB_CHAR, IB_COL_NONE, 16);
	add_col(s, "c_since", IB_INT, IB_COL_UNSIGNED, 8);
	add_col(s, "c_credit", IB_CHAR, IB_COL_NONE, 2);
	add_col(s, "c_credit_lim", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "c_discount", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "c_balance", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "c_ytd_payment", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "c_payment_cnt", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "c_delivery_cnt", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "c_data", IB_VARCHAR, IB_COL_NONE, 500);
}

static void cols_history(ib_tbl_sch_t s)
{
	add_col(s, "h_id", IB_INT, IB_COL_UNSIGNED, 8);
	add_col(s, "h_c_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "h_c_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "h_c_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "h_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "h_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "h_date", IB_INT, IB_COL_UNSIGNED, 8);
	add_col(s, "h_amount", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "h_data", IB_VARCHAR, IB_COL_NONE, 24);
}

static void cols_new_order(ib_tbl_sch_t s)
{
	add_col(s, "no_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "no_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "no_o_id", IB_INT, IB_COL_UNSIGNED, 4);
}

static void cols_order(ib_tbl_sch_t s)
{
	add_col(s, "o_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_c_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_entry_d", IB_INT, IB_COL_UNSIGNED, 8);
	add_col(s, "o_carrier_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_ol_cnt", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "o_all_local", IB_INT, IB_COL_UNSIGNED, 4);
}

static void cols_order_line(ib_tbl_sch_t s)
{
	add_col(s, "ol_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_d_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_o_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_number", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_i_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_supply_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_delivery_d", IB_INT, IB_COL_UNSIGNED, 8);
	add_col(s, "ol_quantity", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "ol_amount", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "ol_dist_info", IB_CHAR, IB_COL_NONE, 24);
}

static void cols_item(ib_tbl_sch_t s)
{
	add_col(s, "i_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "i_im_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "i_name", IB_VARCHAR, IB_COL_NONE, 24);
	add_col(s, "i_price", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "i_data", IB_VARCHAR, IB_COL_NONE, 50);
}

static void cols_stock(ib_tbl_sch_t s)
{
	char nm[16];
	int i;
	add_col(s, "s_w_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "s_i_id", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "s_quantity", IB_INT, IB_COL_UNSIGNED, 4);
	for (i = 1; i <= 10; ++i) {
		snprintf(nm, sizeof(nm), "s_dist_%02d", i);
		add_col(s, nm, IB_CHAR, IB_COL_NONE, 24);
	}
	add_col(s, "s_ytd", IB_DOUBLE, IB_COL_NONE, 8);
	add_col(s, "s_order_cnt", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "s_remote_cnt", IB_INT, IB_COL_UNSIGNED, 4);
	add_col(s, "s_data", IB_VARCHAR, IB_COL_NONE, 50);
}

static void
create_all_tables(void)
{
	const char* pk_w[] = { "w_id" };
	const char* pk_d[] = { "d_w_id", "d_id" };
	const char* pk_c[] = { "c_w_id", "c_d_id", "c_id" };
	const char* sec_c[] = { "c_w_id", "c_d_id", "c_last", "c_first" };
	const char* pk_h[] = { "h_id" };
	const char* pk_no[] = { "no_w_id", "no_d_id", "no_o_id" };
	const char* pk_o[] = { "o_w_id", "o_d_id", "o_id" };
	const char* sec_o[] = { "o_w_id", "o_d_id", "o_c_id", "o_id" };
	const char* pk_ol[] = { "ol_w_id", "ol_d_id", "ol_o_id", "ol_number" };
	const char* pk_i[] = { "i_id" };
	const char* pk_s[] = { "s_w_id", "s_i_id" };

	create_table("tpcc/warehouse", cols_warehouse, pk_w, 1, NULL, NULL, 0);
	create_table("tpcc/district", cols_district, pk_d, 2, NULL, NULL, 0);
	create_table("tpcc/customer", cols_customer, pk_c, 3,
		     "CUST_LAST", sec_c, 4);
	create_table("tpcc/history", cols_history, pk_h, 1, NULL, NULL, 0);
	create_table("tpcc/new_order", cols_new_order, pk_no, 3, NULL, NULL, 0);
	create_table("tpcc/order", cols_order, pk_o, 3,
		     "ORDER_CUST", sec_o, 4);
	create_table("tpcc/order_line", cols_order_line, pk_ol, 4,
		     NULL, NULL, 0);
	create_table("tpcc/item", cols_item, pk_i, 1, NULL, NULL, 0);
	create_table("tpcc/stock", cols_stock, pk_s, 2, NULL, NULL, 0);
}

/* ------------------------------------------------------------------ */
/* Loader.                                                             */
/* ------------------------------------------------------------------ */

static void
load_items(wl_rng_t* r)
{
	ib_trx_t trx = NULL;
	ib_crsr_t crsr = NULL;
	ib_tpl_t tpl = NULL;
	char name[32], data[64];
	int i;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/item", trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);

	for (i = 1; i <= g_items; ++i) {
		rand_astr(r, name, 14, 24);
		rand_astr(r, data, 26, 50);
		WL_OK(ib_tuple_write_u32(tpl, I_ID, (ib_u32_t) i));
		WL_OK(ib_tuple_write_u32(tpl, I_IM_ID,
			(ib_u32_t) wl_rand_range(r, 1, 10000)));
		set_vc(tpl, I_NAME, name);
		WL_OK(ib_tuple_write_double(tpl, I_PRICE,
			1.0 + wl_rand_double(r) * 99.0));
		set_vc(tpl, I_DATA, data);
		WL_OK(ib_cursor_insert_row(crsr, tpl));
		tpl = ib_tuple_clear(tpl);

		if ((i % 5000) == 0) {
			WL_OK(ib_trx_commit(trx));
			WL_OK(ib_cursor_close(crsr));
			trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
			WL_OK(ib_cursor_open_table("tpcc/item", trx, &crsr));
			WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
		}
	}
	ib_tuple_delete(tpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(crsr));
}

static void
load_stock(wl_rng_t* r, int w)
{
	ib_trx_t trx;
	ib_crsr_t crsr = NULL;
	ib_tpl_t tpl;
	char dist[25], data[64];
	int i, k;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/stock", trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);

	for (i = 1; i <= g_items; ++i) {
		WL_OK(ib_tuple_write_u32(tpl, S_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(tpl, S_IID, (ib_u32_t) i));
		WL_OK(ib_tuple_write_u32(tpl, S_QUANTITY,
			(ib_u32_t) wl_rand_range(r, 10, 100)));
		for (k = 0; k < 10; ++k) {
			rand_astr(r, dist, 24, 24);
			set_ch(tpl, S_DIST_BASE + k, dist, 24);
		}
		WL_OK(ib_tuple_write_double(tpl, S_YTD, 0.0));
		WL_OK(ib_tuple_write_u32(tpl, S_ORDER_CNT, 0));
		WL_OK(ib_tuple_write_u32(tpl, S_REMOTE_CNT, 0));
		rand_astr(r, data, 26, 50);
		set_vc(tpl, S_DATA, data);
		WL_OK(ib_cursor_insert_row(crsr, tpl));
		tpl = ib_tuple_clear(tpl);

		if ((i % 5000) == 0) {
			WL_OK(ib_trx_commit(trx));
			WL_OK(ib_cursor_close(crsr));
			trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
			WL_OK(ib_cursor_open_table("tpcc/stock", trx, &crsr));
			WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
		}
	}
	ib_tuple_delete(tpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(crsr));
}

static void
load_warehouse(wl_rng_t* r, int w)
{
	ib_trx_t trx;
	ib_crsr_t crsr = NULL;
	ib_tpl_t tpl;
	char s[32];

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/warehouse", trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);

	WL_OK(ib_tuple_write_u32(tpl, W_ID, (ib_u32_t) w));
	rand_astr(r, s, 6, 10); set_vc(tpl, W_NAME, s);
	rand_astr(r, s, 10, 20); set_vc(tpl, W_STREET1, s);
	rand_astr(r, s, 10, 20); set_vc(tpl, W_STREET2, s);
	rand_astr(r, s, 10, 20); set_vc(tpl, W_CITY, s);
	rand_astr(r, s, 2, 2); set_ch(tpl, W_STATE, s, 2);
	rand_nstr(r, s, 4); strcat(s, "11111"); set_ch(tpl, W_ZIP, s, 9);
	WL_OK(ib_tuple_write_double(tpl, W_TAX, wl_rand_double(r) * 0.2));
	WL_OK(ib_tuple_write_double(tpl, W_YTD, 300000.0));
	WL_OK(ib_cursor_insert_row(crsr, tpl));

	ib_tuple_delete(tpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(crsr));
}

static void
load_districts(wl_rng_t* r, int w)
{
	ib_trx_t trx;
	ib_crsr_t crsr = NULL;
	ib_tpl_t tpl;
	char s[32];
	int d;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/district", trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);

	for (d = 1; d <= g_dist_per_wh; ++d) {
		WL_OK(ib_tuple_write_u32(tpl, D_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(tpl, D_ID, (ib_u32_t) d));
		rand_astr(r, s, 6, 10); set_vc(tpl, D_NAME, s);
		rand_astr(r, s, 10, 20); set_vc(tpl, D_STREET1, s);
		rand_astr(r, s, 10, 20); set_vc(tpl, D_STREET2, s);
		rand_astr(r, s, 10, 20); set_vc(tpl, D_CITY, s);
		rand_astr(r, s, 2, 2); set_ch(tpl, D_STATE, s, 2);
		rand_nstr(r, s, 4); strcat(s, "11111"); set_ch(tpl, D_ZIP, s, 9);
		WL_OK(ib_tuple_write_double(tpl, D_TAX, wl_rand_double(r) * 0.2));
		WL_OK(ib_tuple_write_double(tpl, D_YTD, 30000.0));
		WL_OK(ib_tuple_write_u32(tpl, D_NEXT_OID,
			(ib_u32_t) (g_orders_per_dist + 1)));
		WL_OK(ib_cursor_insert_row(crsr, tpl));
		tpl = ib_tuple_clear(tpl);
	}
	ib_tuple_delete(tpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(crsr));
}

static void
load_customers(wl_rng_t* r, int w, int d)
{
	ib_trx_t trx;
	ib_crsr_t ccrsr = NULL, hcrsr = NULL;
	ib_tpl_t ctpl, htpl;
	char first[32], last[32], s[32], data[520];
	int c;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/customer", trx, &ccrsr));
	WL_OK(ib_cursor_lock(ccrsr, IB_LOCK_IX));
	WL_OK(ib_cursor_open_table("tpcc/history", trx, &hcrsr));
	WL_OK(ib_cursor_lock(hcrsr, IB_LOCK_IX));
	ctpl = ib_clust_read_tuple_create(ccrsr);
	htpl = ib_clust_read_tuple_create(hcrsr);

	for (c = 1; c <= g_cust_per_dist; ++c) {
		int num = (c <= 1000) ? (c - 1) : nurand(r, 255, 0, 999, 173);
		last_name(num, last);
		rand_astr(r, first, 8, 16);

		WL_OK(ib_tuple_write_u32(ctpl, C_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(ctpl, C_DID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(ctpl, C_ID, (ib_u32_t) c));
		set_vc(ctpl, C_FIRST, first);
		set_ch(ctpl, C_MIDDLE, "OE", 2);
		set_vc(ctpl, C_LAST, last);
		rand_astr(r, s, 10, 20); set_vc(ctpl, C_STREET1, s);
		rand_astr(r, s, 10, 20); set_vc(ctpl, C_STREET2, s);
		rand_astr(r, s, 10, 20); set_vc(ctpl, C_CITY, s);
		rand_astr(r, s, 2, 2); set_ch(ctpl, C_STATE, s, 2);
		rand_nstr(r, s, 4); strcat(s, "11111"); set_ch(ctpl, C_ZIP, s, 9);
		rand_nstr(r, s, 16); set_ch(ctpl, C_PHONE, s, 16);
		WL_OK(ib_tuple_write_u64(ctpl, C_SINCE,
			(ib_u64_t) (wl_now() * 1000.0)));
		set_ch(ctpl, C_CREDIT,
		       (wl_rand_double(r) < 0.1) ? "BC" : "GC", 2);
		WL_OK(ib_tuple_write_double(ctpl, C_CREDIT_LIM, 50000.0));
		WL_OK(ib_tuple_write_double(ctpl, C_DISCOUNT,
			wl_rand_double(r) * 0.5));
		WL_OK(ib_tuple_write_double(ctpl, C_BALANCE, -10.0));
		WL_OK(ib_tuple_write_double(ctpl, C_YTD_PAYMENT, 10.0));
		WL_OK(ib_tuple_write_u32(ctpl, C_PAYMENT_CNT, 1));
		WL_OK(ib_tuple_write_u32(ctpl, C_DELIVERY_CNT, 0));
		rand_astr(r, data, 100, 300); set_vc(ctpl, C_DATA, data);
		WL_OK(ib_cursor_insert_row(ccrsr, ctpl));
		ctpl = ib_tuple_clear(ctpl);

		/* One HISTORY row per customer. */
		WL_OK(ib_tuple_write_u64(htpl, H_ID, next_hist_id()));
		WL_OK(ib_tuple_write_u32(htpl, H_CID, (ib_u32_t) c));
		WL_OK(ib_tuple_write_u32(htpl, H_CDID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(htpl, H_CWID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(htpl, H_DID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(htpl, H_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u64(htpl, H_DATE,
			(ib_u64_t) (wl_now() * 1000.0)));
		WL_OK(ib_tuple_write_double(htpl, H_AMOUNT, 10.0));
		rand_astr(r, s, 12, 24); set_vc(htpl, H_DATA, s);
		WL_OK(ib_cursor_insert_row(hcrsr, htpl));
		htpl = ib_tuple_clear(htpl);

		if ((c % 1000) == 0) {
			WL_OK(ib_trx_commit(trx));
			WL_OK(ib_cursor_close(ccrsr));
			WL_OK(ib_cursor_close(hcrsr));
			trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
			WL_OK(ib_cursor_open_table("tpcc/customer", trx, &ccrsr));
			WL_OK(ib_cursor_lock(ccrsr, IB_LOCK_IX));
			WL_OK(ib_cursor_open_table("tpcc/history", trx, &hcrsr));
			WL_OK(ib_cursor_lock(hcrsr, IB_LOCK_IX));
		}
	}
	ib_tuple_delete(ctpl);
	ib_tuple_delete(htpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(ccrsr));
	WL_OK(ib_cursor_close(hcrsr));
}

/* Fisher-Yates shuffle of 1..n into perm[0..n-1]. */
static void
shuffle_ids(wl_rng_t* r, int* perm, int n)
{
	int i, j, t;
	for (i = 0; i < n; ++i) {
		perm[i] = i + 1;
	}
	for (i = n - 1; i > 0; --i) {
		j = (int) wl_rand_range(r, 0, (uint64_t) i);
		t = perm[i]; perm[i] = perm[j]; perm[j] = t;
	}
}

static void
load_orders(wl_rng_t* r, int w, int d)
{
	ib_trx_t trx;
	ib_crsr_t ocrsr = NULL, olcrsr = NULL, nocrsr = NULL;
	ib_tpl_t otpl, oltpl, notpl;
	int* perm;
	int o, no_start;
	uint64_t now = (uint64_t) (wl_now() * 1000.0);

	perm = (int*) malloc(sizeof(int) * (size_t) g_orders_per_dist);
	shuffle_ids(r, perm, g_orders_per_dist);
	no_start = g_orders_per_dist - (g_orders_per_dist * 3) / 10 + 1;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("tpcc/order", trx, &ocrsr));
	WL_OK(ib_cursor_lock(ocrsr, IB_LOCK_IX));
	WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olcrsr));
	WL_OK(ib_cursor_lock(olcrsr, IB_LOCK_IX));
	WL_OK(ib_cursor_open_table("tpcc/new_order", trx, &nocrsr));
	WL_OK(ib_cursor_lock(nocrsr, IB_LOCK_IX));
	otpl = ib_clust_read_tuple_create(ocrsr);
	oltpl = ib_clust_read_tuple_create(olcrsr);
	notpl = ib_clust_read_tuple_create(nocrsr);

	for (o = 1; o <= g_orders_per_dist; ++o) {
		int ol_cnt = (int) wl_rand_range(r, 5, 15);
		int carrier = (o < no_start) ? (int) wl_rand_range(r, 1, 10) : 0;
		int ln;

		WL_OK(ib_tuple_write_u32(otpl, O_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(otpl, O_DID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(otpl, O_ID, (ib_u32_t) o));
		WL_OK(ib_tuple_write_u32(otpl, O_CID, (ib_u32_t) perm[o - 1]));
		WL_OK(ib_tuple_write_u64(otpl, O_ENTRY_D, now));
		WL_OK(ib_tuple_write_u32(otpl, O_CARRIER, (ib_u32_t) carrier));
		WL_OK(ib_tuple_write_u32(otpl, O_OL_CNT, (ib_u32_t) ol_cnt));
		WL_OK(ib_tuple_write_u32(otpl, O_ALL_LOCAL, 1));
		WL_OK(ib_cursor_insert_row(ocrsr, otpl));
		otpl = ib_tuple_clear(otpl);

		for (ln = 1; ln <= ol_cnt; ++ln) {
			char dist[25];
			int delivered = (o < no_start);
			rand_astr(r, dist, 24, 24);
			WL_OK(ib_tuple_write_u32(oltpl, OL_WID, (ib_u32_t) w));
			WL_OK(ib_tuple_write_u32(oltpl, OL_DID, (ib_u32_t) d));
			WL_OK(ib_tuple_write_u32(oltpl, OL_OID, (ib_u32_t) o));
			WL_OK(ib_tuple_write_u32(oltpl, OL_NUMBER, (ib_u32_t) ln));
			WL_OK(ib_tuple_write_u32(oltpl, OL_IID,
				(ib_u32_t) wl_rand_range(r, 1, (uint64_t) g_items)));
			WL_OK(ib_tuple_write_u32(oltpl, OL_SUPPLY_WID, (ib_u32_t) w));
			WL_OK(ib_tuple_write_u64(oltpl, OL_DELIVERY_D,
				delivered ? now : 0));
			WL_OK(ib_tuple_write_u32(oltpl, OL_QUANTITY, 5));
			WL_OK(ib_tuple_write_double(oltpl, OL_AMOUNT,
				delivered ? 0.0 : wl_rand_double(r) * 9999.99));
			set_ch(oltpl, OL_DIST_INFO, dist, 24);
			WL_OK(ib_cursor_insert_row(olcrsr, oltpl));
			oltpl = ib_tuple_clear(oltpl);
		}

		if (o >= no_start) {
			WL_OK(ib_tuple_write_u32(notpl, NO_WID, (ib_u32_t) w));
			WL_OK(ib_tuple_write_u32(notpl, NO_DID, (ib_u32_t) d));
			WL_OK(ib_tuple_write_u32(notpl, NO_OID, (ib_u32_t) o));
			WL_OK(ib_cursor_insert_row(nocrsr, notpl));
			notpl = ib_tuple_clear(notpl);
		}

		if ((o % 500) == 0) {
			WL_OK(ib_trx_commit(trx));
			WL_OK(ib_cursor_close(ocrsr));
			WL_OK(ib_cursor_close(olcrsr));
			WL_OK(ib_cursor_close(nocrsr));
			trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
			WL_OK(ib_cursor_open_table("tpcc/order", trx, &ocrsr));
			WL_OK(ib_cursor_lock(ocrsr, IB_LOCK_IX));
			WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olcrsr));
			WL_OK(ib_cursor_lock(olcrsr, IB_LOCK_IX));
			WL_OK(ib_cursor_open_table("tpcc/new_order", trx, &nocrsr));
			WL_OK(ib_cursor_lock(nocrsr, IB_LOCK_IX));
		}
	}
	ib_tuple_delete(otpl);
	ib_tuple_delete(oltpl);
	ib_tuple_delete(notpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(ocrsr));
	WL_OK(ib_cursor_close(olcrsr));
	WL_OK(ib_cursor_close(nocrsr));
	free(perm);
}

static void
load_all(void)
{
	wl_rng_t r;
	int w, d;
	double t0 = wl_now();

	wl_rng_seed(&r, 0x7071CC, 1);

	printf("[tpcc] loading: %d warehouses, %d items, %d cust/dist, "
	       "%d orders/dist ...\n",
	       g_warehouses, g_items, g_cust_per_dist, g_orders_per_dist);
	fflush(stdout);

	load_items(&r);
	printf("[tpcc]   items done (%.1fs)\n", wl_now() - t0);
	fflush(stdout);

	for (w = 1; w <= g_warehouses; ++w) {
		load_warehouse(&r, w);
		load_stock(&r, w);
		load_districts(&r, w);
		for (d = 1; d <= g_dist_per_wh; ++d) {
			load_customers(&r, w, d);
			load_orders(&r, w, d);
		}
		printf("[tpcc]   warehouse %d done (%.1fs)\n", w, wl_now() - t0);
		fflush(stdout);
	}
	printf("[tpcc] load complete in %.1fs\n", wl_now() - t0);
	fflush(stdout);
}

/* ------------------------------------------------------------------ */
/* Transactions.                                                       */
/* ------------------------------------------------------------------ */

enum { TX_NEW_ORDER, TX_PAYMENT, TX_ORDER_STATUS, TX_DELIVERY,
       TX_STOCK_LEVEL, TX_N };

/*
 * Find customers in (w, d) with the given last name via CUST_LAST.
 * Fills out_cids[] (capacity max) with their c_id in index (c_first) order
 * and returns the count found.
 */
static ib_err_t
find_by_last(ib_crsr_t cust, int w, int d, const char* last,
	     int* out_cids, int max, int* out_n)
{
	ib_crsr_t sec = NULL;
	ib_tpl_t key = NULL, row = NULL;
	ib_err_t err;
	int n = 0;
	int res = 0;
	size_t ll = strlen(last);

	err = ib_cursor_open_index_using_name(cust, "CUST_LAST", &sec);
	if (err != DB_SUCCESS) {
		return err;
	}
	ib_cursor_set_cluster_access(sec);
	ib_cursor_set_match_mode(sec, IB_CLOSEST_MATCH);

	key = ib_sec_search_tuple_create(sec);
	WL_OK(ib_tuple_write_u32(key, 0, (ib_u32_t) w));
	WL_OK(ib_tuple_write_u32(key, 1, (ib_u32_t) d));
	WL_OK(ib_col_set_value(key, 2, last, (ib_ulint_t) ll));

	err = ib_cursor_moveto(sec, key, IB_CUR_GE, &res);
	ib_tuple_delete(key);
	if (err != DB_SUCCESS) {
		/* No matching record at all is normal. */
		if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
			err = DB_SUCCESS;
		}
		ib_cursor_close(sec);
		*out_n = 0;
		return err;
	}

	row = ib_clust_read_tuple_create(sec);
	while (err == DB_SUCCESS) {
		ib_u32_t cw, cd, cid;
		const char* cl;
		ib_ulint_t cllen;

		err = ib_cursor_read_row(sec, row);
		if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
			err = DB_SUCCESS;
			break;
		}
		if (err != DB_SUCCESS) {
			break;
		}
		WL_OK(ib_tuple_read_u32(row, C_WID, &cw));
		WL_OK(ib_tuple_read_u32(row, C_DID, &cd));
		cl = (const char*) ib_col_get_value(row, C_LAST);
		cllen = ib_col_get_len(row, C_LAST);
		if (cw != (ib_u32_t) w || cd != (ib_u32_t) d) {
			break;
		}
		if (cllen != ll || memcmp(cl, last, ll) != 0) {
			/* Passed the last-name group: done. */
			break;
		}
		WL_OK(ib_tuple_read_u32(row, C_ID, &cid));
		if (n < max) {
			out_cids[n] = (int) cid;
		}
		++n;

		err = ib_cursor_next(sec);
		if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
			err = DB_SUCCESS;
			break;
		}
		row = ib_tuple_clear(row);
	}
	ib_tuple_delete(row);
	ib_cursor_close(sec);

	*out_n = (n > max) ? max : n;
	return err;
}

/* Pick a customer by c_id (40%) or by last name middle match (60%). */
static ib_err_t
pick_customer(ib_crsr_t cust, wl_rng_t* r, int w, int d, int* out_cid)
{
	if (wl_rand_double(r) < 0.6) {
		char last[32];
		int cids[1024];
		int n = 0;
		ib_err_t err;
		last_name(nurand(r, 255, 0, 999, 173), last);
		err = find_by_last(cust, w, d, last, cids, 1024, &n);
		if (err != DB_SUCCESS) {
			return err;
		}
		if (n == 0) {
			/* No one by that name: fall back to a random id. */
			*out_cid = (int) wl_rand_range(r, 1,
				(uint64_t) g_cust_per_dist);
		} else {
			*out_cid = cids[(n + 1) / 2 - 1];
		}
	} else {
		*out_cid = nurand(r, 1023, 1, g_cust_per_dist, 234);
	}
	return DB_SUCCESS;
}

static ib_err_t
tx_new_order(ib_trx_t trx, wl_rng_t* r, int* user_rollback)
{
	ib_crsr_t wc = NULL, dc = NULL, cc = NULL, oc = NULL, noc = NULL,
		  olc = NULL, ic = NULL, sc = NULL;
	ib_tpl_t t = NULL, told = NULL, tnew = NULL;
	ib_err_t err = DB_SUCCESS;
	int w = (int) wl_rand_range(r, 1, (uint64_t) g_warehouses);
	int d = (int) wl_rand_range(r, 1, (uint64_t) g_dist_per_wh);
	int c = nurand(r, 1023, 1, g_cust_per_dist, 234);
	int ol_cnt = (int) wl_rand_range(r, 5, 15);
	int rbk = ((int) wl_rand_range(r, 1, 100) == 1);
	uint64_t now = (uint64_t) (wl_now() * 1000.0);
	int o_id = 0, all_local = 1, ln;
	double w_tax = 0, d_tax = 0, c_disc = 0;

	*user_rollback = 0;

	WL_OK(ib_cursor_open_table("tpcc/warehouse", trx, &wc));
	WL_OK(ib_cursor_open_table("tpcc/district", trx, &dc));
	WL_OK(ib_cursor_open_table("tpcc/customer", trx, &cc));
	WL_OK(ib_cursor_open_table("tpcc/order", trx, &oc));
	WL_OK(ib_cursor_open_table("tpcc/new_order", trx, &noc));
	WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olc));
	WL_OK(ib_cursor_open_table("tpcc/item", trx, &ic));
	WL_OK(ib_cursor_open_table("tpcc/stock", trx, &sc));
	/* d_next_o_id allocation and the stock RMW must be locking reads so
	   concurrent New-Orders serialize instead of colliding. */
	if ((err = ib_cursor_set_lock_mode(dc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_lock(oc, IB_LOCK_IX)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_lock(noc, IB_LOCK_IX)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_lock(olc, IB_LOCK_IX)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(sc, IB_LOCK_X)) != DB_SUCCESS) goto done;

	/* WAREHOUSE tax. */
	if ((err = pk_seek_u32(wc, 1, (ib_u32_t) w, 0, 0)) != DB_SUCCESS) goto done;
	t = ib_clust_read_tuple_create(wc);
	if ((err = ib_cursor_read_row(wc, t)) != DB_SUCCESS) goto done;
	WL_OK(ib_tuple_read_double(t, W_TAX, &w_tax));
	ib_tuple_delete(t); t = NULL;

	/* DISTRICT: read tax and next order id, then bump it. */
	if ((err = pk_seek_u32(dc, 2, (ib_u32_t) w, (ib_u32_t) d, 0))
	    != DB_SUCCESS) goto done;
	told = ib_clust_read_tuple_create(dc);
	if ((err = ib_cursor_read_row(dc, told)) != DB_SUCCESS) goto done;
	{
		ib_u32_t next = 0;
		WL_OK(ib_tuple_read_double(told, D_TAX, &d_tax));
		WL_OK(ib_tuple_read_u32(told, D_NEXT_OID, &next));
		o_id = (int) next;
		tnew = ib_clust_read_tuple_create(dc);
		WL_OK(ib_tuple_copy(tnew, told));
		WL_OK(ib_tuple_write_u32(tnew, D_NEXT_OID, next + 1));
		if ((err = ib_cursor_update_row(dc, told, tnew)) != DB_SUCCESS)
			goto done;
	}
	ib_tuple_delete(told); told = NULL;
	ib_tuple_delete(tnew); tnew = NULL;

	/* CUSTOMER discount. */
	if ((err = pk_seek_u32(cc, 3, (ib_u32_t) w, (ib_u32_t) d,
			       (ib_u32_t) c)) != DB_SUCCESS) goto done;
	t = ib_clust_read_tuple_create(cc);
	if ((err = ib_cursor_read_row(cc, t)) != DB_SUCCESS) goto done;
	WL_OK(ib_tuple_read_double(t, C_DISCOUNT, &c_disc));
	ib_tuple_delete(t); t = NULL;

	/* Decide item ids / suppliers up front so we can detect the invalid
	   item (the last line, 1% of the time) before any writes land. */
	{
		int items[16], supply[16], qty[16];
		for (ln = 0; ln < ol_cnt; ++ln) {
			items[ln] = nurand(r, 8191, 1, g_items, 1234);
			qty[ln] = (int) wl_rand_range(r, 1, 10);
			if (g_warehouses > 1 && wl_rand_range(r, 1, 100) == 1) {
				int sw;
				do {
					sw = (int) wl_rand_range(r, 1,
						(uint64_t) g_warehouses);
				} while (sw == w);
				supply[ln] = sw;
				all_local = 0;
			} else {
				supply[ln] = w;
			}
		}
		if (rbk) {
			items[ol_cnt - 1] = g_items + 1; /* unused id */
		}

		/* Insert the ORDER and NEW_ORDER headers. */
		t = ib_clust_read_tuple_create(oc);
		WL_OK(ib_tuple_write_u32(t, O_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(t, O_DID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(t, O_ID, (ib_u32_t) o_id));
		WL_OK(ib_tuple_write_u32(t, O_CID, (ib_u32_t) c));
		WL_OK(ib_tuple_write_u64(t, O_ENTRY_D, now));
		WL_OK(ib_tuple_write_u32(t, O_CARRIER, 0));
		WL_OK(ib_tuple_write_u32(t, O_OL_CNT, (ib_u32_t) ol_cnt));
		WL_OK(ib_tuple_write_u32(t, O_ALL_LOCAL, (ib_u32_t) all_local));
		if ((err = ib_cursor_insert_row(oc, t)) != DB_SUCCESS) goto done;
		ib_tuple_delete(t); t = NULL;

		t = ib_clust_read_tuple_create(noc);
		WL_OK(ib_tuple_write_u32(t, NO_WID, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(t, NO_DID, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(t, NO_OID, (ib_u32_t) o_id));
		if ((err = ib_cursor_insert_row(noc, t)) != DB_SUCCESS) goto done;
		ib_tuple_delete(t); t = NULL;

		for (ln = 0; ln < ol_cnt; ++ln) {
			double i_price = 0, amount;
			char dist_info[24];
			ib_u32_t s_qty = 0;

			/* ITEM. */
			err = pk_seek_u32(ic, 1, (ib_u32_t) items[ln], 0, 0);
			if (err == DB_RECORD_NOT_FOUND) {
				/* The injected invalid item: roll back. */
				*user_rollback = 1;
				err = DB_SUCCESS;
				goto done;
			}
			if (err != DB_SUCCESS) goto done;
			t = ib_clust_read_tuple_create(ic);
			if ((err = ib_cursor_read_row(ic, t)) != DB_SUCCESS)
				goto done;
			WL_OK(ib_tuple_read_double(t, I_PRICE, &i_price));
			ib_tuple_delete(t); t = NULL;

			/* STOCK: read + update. */
			err = pk_seek_u32(sc, 2, (ib_u32_t) supply[ln],
					  (ib_u32_t) items[ln], 0);
			if (err != DB_SUCCESS) goto done;
			told = ib_clust_read_tuple_create(sc);
			if ((err = ib_cursor_read_row(sc, told)) != DB_SUCCESS)
				goto done;
			WL_OK(ib_tuple_read_u32(told, S_QUANTITY, &s_qty));
			{
				const char* di = (const char*) ib_col_get_value(
					told, S_DIST_BASE + (d - 1));
				ib_ulint_t dl = ib_col_get_len(told,
					S_DIST_BASE + (d - 1));
				if (di != NULL && dl > 0) {
					memcpy(dist_info, di,
					       dl < 24 ? dl : 24);
					if (dl < 24) {
						memset(dist_info + dl, ' ',
						       24 - dl);
					}
				} else {
					memset(dist_info, ' ', 24);
				}
			}
			{
				ib_u32_t newq;
				ib_u32_t ocnt = 0, rcnt = 0;
				double sytd = 0;
				if ((int) s_qty - qty[ln] >= 10) {
					newq = s_qty - (ib_u32_t) qty[ln];
				} else {
					newq = s_qty - (ib_u32_t) qty[ln] + 91;
				}
				WL_OK(ib_tuple_read_u32(told, S_ORDER_CNT, &ocnt));
				WL_OK(ib_tuple_read_u32(told, S_REMOTE_CNT, &rcnt));
				WL_OK(ib_tuple_read_double(told, S_YTD, &sytd));
				tnew = ib_clust_read_tuple_create(sc);
				WL_OK(ib_tuple_copy(tnew, told));
				WL_OK(ib_tuple_write_u32(tnew, S_QUANTITY, newq));
				WL_OK(ib_tuple_write_double(tnew, S_YTD,
					sytd + qty[ln]));
				WL_OK(ib_tuple_write_u32(tnew, S_ORDER_CNT,
					ocnt + 1));
				WL_OK(ib_tuple_write_u32(tnew, S_REMOTE_CNT,
					rcnt + (supply[ln] != w ? 1 : 0)));
				if ((err = ib_cursor_update_row(sc, told, tnew))
				    != DB_SUCCESS) goto done;
			}
			ib_tuple_delete(told); told = NULL;
			ib_tuple_delete(tnew); tnew = NULL;

			/* ORDER_LINE insert. */
			amount = qty[ln] * i_price;
			t = ib_clust_read_tuple_create(olc);
			WL_OK(ib_tuple_write_u32(t, OL_WID, (ib_u32_t) w));
			WL_OK(ib_tuple_write_u32(t, OL_DID, (ib_u32_t) d));
			WL_OK(ib_tuple_write_u32(t, OL_OID, (ib_u32_t) o_id));
			WL_OK(ib_tuple_write_u32(t, OL_NUMBER,
				(ib_u32_t) (ln + 1)));
			WL_OK(ib_tuple_write_u32(t, OL_IID,
				(ib_u32_t) items[ln]));
			WL_OK(ib_tuple_write_u32(t, OL_SUPPLY_WID,
				(ib_u32_t) supply[ln]));
			WL_OK(ib_tuple_write_u64(t, OL_DELIVERY_D, 0));
			WL_OK(ib_tuple_write_u32(t, OL_QUANTITY,
				(ib_u32_t) qty[ln]));
			WL_OK(ib_tuple_write_double(t, OL_AMOUNT, amount));
			set_ch(t, OL_DIST_INFO, dist_info, 24);
			if ((err = ib_cursor_insert_row(olc, t)) != DB_SUCCESS)
				goto done;
			ib_tuple_delete(t); t = NULL;
		}
	}

	(void) w_tax; (void) d_tax; (void) c_disc;

done:
	if (t) ib_tuple_delete(t);
	if (told) ib_tuple_delete(told);
	if (tnew) ib_tuple_delete(tnew);
	if (wc) ib_cursor_close(wc);
	if (dc) ib_cursor_close(dc);
	if (cc) ib_cursor_close(cc);
	if (oc) ib_cursor_close(oc);
	if (noc) ib_cursor_close(noc);
	if (olc) ib_cursor_close(olc);
	if (ic) ib_cursor_close(ic);
	if (sc) ib_cursor_close(sc);
	return err;
}

static ib_err_t
tx_payment(ib_trx_t trx, wl_rng_t* r)
{
	ib_crsr_t wc = NULL, dc = NULL, cc = NULL, hc = NULL;
	ib_tpl_t t = NULL, told = NULL, tnew = NULL;
	ib_err_t err = DB_SUCCESS;
	int w = (int) wl_rand_range(r, 1, (uint64_t) g_warehouses);
	int d = (int) wl_rand_range(r, 1, (uint64_t) g_dist_per_wh);
	int cw = w, cd = d, c = 0;
	double amount = 1.0 + wl_rand_double(r) * 4999.0;
	uint64_t now = (uint64_t) (wl_now() * 1000.0);
	char w_name[16] = "", d_name[16] = "", hdata[32];

	/* 15% remote district (same warehouse when only one). */
	if (wl_rand_double(r) < 0.15) {
		cd = (int) wl_rand_range(r, 1, (uint64_t) g_dist_per_wh);
		if (g_warehouses > 1) {
			do {
				cw = (int) wl_rand_range(r, 1,
					(uint64_t) g_warehouses);
			} while (cw == w);
		}
	}

	WL_OK(ib_cursor_open_table("tpcc/warehouse", trx, &wc));
	WL_OK(ib_cursor_open_table("tpcc/district", trx, &dc));
	WL_OK(ib_cursor_open_table("tpcc/customer", trx, &cc));
	WL_OK(ib_cursor_open_table("tpcc/history", trx, &hc));
	if ((err = ib_cursor_set_lock_mode(wc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(dc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(cc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_lock(hc, IB_LOCK_IX)) != DB_SUCCESS) goto done;

	/* WAREHOUSE ytd += amount. */
	if ((err = pk_seek_u32(wc, 1, (ib_u32_t) w, 0, 0)) != DB_SUCCESS) goto done;
	told = ib_clust_read_tuple_create(wc);
	if ((err = ib_cursor_read_row(wc, told)) != DB_SUCCESS) goto done;
	{
		double ytd = 0;
		const char* p = (const char*) ib_col_get_value(told, W_NAME);
		ib_ulint_t pl = ib_col_get_len(told, W_NAME);
		if (p) { memcpy(w_name, p, pl < 15 ? pl : 15); }
		WL_OK(ib_tuple_read_double(told, W_YTD, &ytd));
		tnew = ib_clust_read_tuple_create(wc);
		WL_OK(ib_tuple_copy(tnew, told));
		WL_OK(ib_tuple_write_double(tnew, W_YTD, ytd + amount));
		if ((err = ib_cursor_update_row(wc, told, tnew)) != DB_SUCCESS)
			goto done;
	}
	ib_tuple_delete(told); told = NULL;
	ib_tuple_delete(tnew); tnew = NULL;

	/* DISTRICT ytd += amount. */
	if ((err = pk_seek_u32(dc, 2, (ib_u32_t) w, (ib_u32_t) d, 0))
	    != DB_SUCCESS) goto done;
	told = ib_clust_read_tuple_create(dc);
	if ((err = ib_cursor_read_row(dc, told)) != DB_SUCCESS) goto done;
	{
		double ytd = 0;
		const char* p = (const char*) ib_col_get_value(told, D_NAME);
		ib_ulint_t pl = ib_col_get_len(told, D_NAME);
		if (p) { memcpy(d_name, p, pl < 15 ? pl : 15); }
		WL_OK(ib_tuple_read_double(told, D_YTD, &ytd));
		tnew = ib_clust_read_tuple_create(dc);
		WL_OK(ib_tuple_copy(tnew, told));
		WL_OK(ib_tuple_write_double(tnew, D_YTD, ytd + amount));
		if ((err = ib_cursor_update_row(dc, told, tnew)) != DB_SUCCESS)
			goto done;
	}
	ib_tuple_delete(told); told = NULL;
	ib_tuple_delete(tnew); tnew = NULL;

	/* Select the customer. */
	if ((err = pick_customer(cc, r, cw, cd, &c)) != DB_SUCCESS) goto done;

	/* CUSTOMER: balance -= amount, ytd += amount, payment_cnt++. */
	if ((err = pk_seek_u32(cc, 3, (ib_u32_t) cw, (ib_u32_t) cd,
			       (ib_u32_t) c)) != DB_SUCCESS) goto done;
	told = ib_clust_read_tuple_create(cc);
	if ((err = ib_cursor_read_row(cc, told)) != DB_SUCCESS) goto done;
	{
		double bal = 0, ytdp = 0;
		ib_u32_t pcnt = 0;
		WL_OK(ib_tuple_read_double(told, C_BALANCE, &bal));
		WL_OK(ib_tuple_read_double(told, C_YTD_PAYMENT, &ytdp));
		WL_OK(ib_tuple_read_u32(told, C_PAYMENT_CNT, &pcnt));
		tnew = ib_clust_read_tuple_create(cc);
		WL_OK(ib_tuple_copy(tnew, told));
		WL_OK(ib_tuple_write_double(tnew, C_BALANCE, bal - amount));
		WL_OK(ib_tuple_write_double(tnew, C_YTD_PAYMENT, ytdp + amount));
		WL_OK(ib_tuple_write_u32(tnew, C_PAYMENT_CNT, pcnt + 1));
		if ((err = ib_cursor_update_row(cc, told, tnew)) != DB_SUCCESS)
			goto done;
	}
	ib_tuple_delete(told); told = NULL;
	ib_tuple_delete(tnew); tnew = NULL;

	/* HISTORY insert. */
	w_name[15] = 0; d_name[15] = 0;
	snprintf(hdata, sizeof(hdata), "%.10s %.10s", w_name, d_name);
	t = ib_clust_read_tuple_create(hc);
	WL_OK(ib_tuple_write_u64(t, H_ID, next_hist_id()));
	WL_OK(ib_tuple_write_u32(t, H_CID, (ib_u32_t) c));
	WL_OK(ib_tuple_write_u32(t, H_CDID, (ib_u32_t) cd));
	WL_OK(ib_tuple_write_u32(t, H_CWID, (ib_u32_t) cw));
	WL_OK(ib_tuple_write_u32(t, H_DID, (ib_u32_t) d));
	WL_OK(ib_tuple_write_u32(t, H_WID, (ib_u32_t) w));
	WL_OK(ib_tuple_write_u64(t, H_DATE, now));
	WL_OK(ib_tuple_write_double(t, H_AMOUNT, amount));
	set_vc(t, H_DATA, hdata);
	if ((err = ib_cursor_insert_row(hc, t)) != DB_SUCCESS) goto done;
	ib_tuple_delete(t); t = NULL;

done:
	if (t) ib_tuple_delete(t);
	if (told) ib_tuple_delete(told);
	if (tnew) ib_tuple_delete(tnew);
	if (wc) ib_cursor_close(wc);
	if (dc) ib_cursor_close(dc);
	if (cc) ib_cursor_close(cc);
	if (hc) ib_cursor_close(hc);
	return err;
}

static ib_err_t
tx_order_status(ib_trx_t trx, wl_rng_t* r)
{
	ib_crsr_t cc = NULL, oc = NULL, sec = NULL, olc = NULL;
	ib_tpl_t t = NULL;
	ib_err_t err = DB_SUCCESS;
	int w = (int) wl_rand_range(r, 1, (uint64_t) g_warehouses);
	int d = (int) wl_rand_range(r, 1, (uint64_t) g_dist_per_wh);
	int c = 0, last_oid = -1, res = 0, lines = 0;
	double bal = 0;

	WL_OK(ib_cursor_open_table("tpcc/customer", trx, &cc));
	WL_OK(ib_cursor_open_table("tpcc/order", trx, &oc));
	WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olc));

	if ((err = pick_customer(cc, r, w, d, &c)) != DB_SUCCESS) goto done;

	/* Customer balance. */
	if ((err = pk_seek_u32(cc, 3, (ib_u32_t) w, (ib_u32_t) d,
			       (ib_u32_t) c)) != DB_SUCCESS) goto done;
	t = ib_clust_read_tuple_create(cc);
	if ((err = ib_cursor_read_row(cc, t)) != DB_SUCCESS) goto done;
	WL_OK(ib_tuple_read_double(t, C_BALANCE, &bal));
	ib_tuple_delete(t); t = NULL;

	/* Most recent order via ORDER_CUST: scan (w,d,c) and keep max o_id. */
	if ((err = ib_cursor_open_index_using_name(oc, "ORDER_CUST", &sec))
	    != DB_SUCCESS) goto done;
	ib_cursor_set_cluster_access(sec);
	ib_cursor_set_match_mode(sec, IB_CLOSEST_MATCH);
	{
		ib_tpl_t key = ib_sec_search_tuple_create(sec);
		WL_OK(ib_tuple_write_u32(key, 0, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(key, 1, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(key, 2, (ib_u32_t) c));
		err = ib_cursor_moveto(sec, key, IB_CUR_GE, &res);
		ib_tuple_delete(key);
	}
	if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
		err = DB_SUCCESS;
	} else if (err == DB_SUCCESS) {
		t = ib_clust_read_tuple_create(sec);
		while (err == DB_SUCCESS) {
			ib_u32_t ow, od, oc_id, oid;
			err = ib_cursor_read_row(sec, t);
			if (err == DB_END_OF_INDEX ||
			    err == DB_RECORD_NOT_FOUND) {
				err = DB_SUCCESS;
				break;
			}
			if (err != DB_SUCCESS) goto done;
			WL_OK(ib_tuple_read_u32(t, O_WID, &ow));
			WL_OK(ib_tuple_read_u32(t, O_DID, &od));
			WL_OK(ib_tuple_read_u32(t, O_CID, &oc_id));
			WL_OK(ib_tuple_read_u32(t, O_ID, &oid));
			if (ow != (ib_u32_t) w || od != (ib_u32_t) d ||
			    oc_id != (ib_u32_t) c) {
				break;
			}
			if ((int) oid > last_oid) {
				last_oid = (int) oid;
			}
			err = ib_cursor_next(sec);
			if (err == DB_END_OF_INDEX ||
			    err == DB_RECORD_NOT_FOUND) {
				err = DB_SUCCESS;
				break;
			}
			t = ib_tuple_clear(t);
		}
		ib_tuple_delete(t); t = NULL;
	} else {
		goto done;
	}

	/* The order's lines. */
	if (last_oid >= 0) {
		if ((err = seek_order_lines(olc, w, d, last_oid))
		    != DB_SUCCESS) goto done;
		{
			t = ib_clust_read_tuple_create(olc);
			while (err == DB_SUCCESS) {
				ib_u32_t ow, od, oid;
				err = ib_cursor_read_row(olc, t);
				if (err == DB_END_OF_INDEX ||
				    err == DB_RECORD_NOT_FOUND) {
					err = DB_SUCCESS;
					break;
				}
				if (err != DB_SUCCESS) goto done;
				WL_OK(ib_tuple_read_u32(t, OL_WID, &ow));
				WL_OK(ib_tuple_read_u32(t, OL_DID, &od));
				WL_OK(ib_tuple_read_u32(t, OL_OID, &oid));
				if (ow != (ib_u32_t) w || od != (ib_u32_t) d ||
				    oid != (ib_u32_t) last_oid) {
					break;
				}
				++lines;
				err = ib_cursor_next(olc);
				if (err == DB_END_OF_INDEX ||
				    err == DB_RECORD_NOT_FOUND) {
					err = DB_SUCCESS;
					break;
				}
				t = ib_tuple_clear(t);
			}
			ib_tuple_delete(t); t = NULL;
		}
	}

	(void) bal; (void) lines;

done:
	if (t) ib_tuple_delete(t);
	if (sec) ib_cursor_close(sec);
	if (cc) ib_cursor_close(cc);
	if (oc) ib_cursor_close(oc);
	if (olc) ib_cursor_close(olc);
	return err;
}

static ib_err_t
tx_delivery(ib_trx_t trx, wl_rng_t* r)
{
	ib_crsr_t noc = NULL, oc = NULL, olc = NULL, cc = NULL;
	ib_tpl_t t = NULL, told = NULL, tnew = NULL;
	ib_err_t err = DB_SUCCESS;
	int w = (int) wl_rand_range(r, 1, (uint64_t) g_warehouses);
	int carrier = (int) wl_rand_range(r, 1, 10);
	uint64_t now = (uint64_t) (wl_now() * 1000.0);
	int d;

	WL_OK(ib_cursor_open_table("tpcc/new_order", trx, &noc));
	WL_OK(ib_cursor_open_table("tpcc/order", trx, &oc));
	WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olc));
	WL_OK(ib_cursor_open_table("tpcc/customer", trx, &cc));
	if ((err = ib_cursor_set_lock_mode(noc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(oc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(olc, IB_LOCK_X)) != DB_SUCCESS) goto done;
	if ((err = ib_cursor_set_lock_mode(cc, IB_LOCK_X)) != DB_SUCCESS) goto done;

	for (d = 1; d <= g_dist_per_wh; ++d) {
		int o_id = -1, c_id = -1, res = 0;
		double sum = 0;
		ib_tpl_t key;

		/* Oldest NEW_ORDER for (w, d): first row >= (w,d,0). */
		ib_cursor_set_match_mode(noc, IB_CLOSEST_MATCH);
		key = ib_clust_search_tuple_create(noc);
		WL_OK(ib_tuple_write_u32(key, 0, (ib_u32_t) w));
		WL_OK(ib_tuple_write_u32(key, 1, (ib_u32_t) d));
		WL_OK(ib_tuple_write_u32(key, 2, 0));
		err = ib_cursor_moveto(noc, key, IB_CUR_GE, &res);
		ib_tuple_delete(key);
		if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
			err = DB_SUCCESS;
			continue;
		}
		if (err != DB_SUCCESS) goto done;

		t = ib_clust_read_tuple_create(noc);
		err = ib_cursor_read_row(noc, t);
		if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
			ib_tuple_delete(t); t = NULL;
			err = DB_SUCCESS;
			continue;
		}
		if (err != DB_SUCCESS) goto done;
		{
			ib_u32_t nw, nd, no;
			WL_OK(ib_tuple_read_u32(t, NO_WID, &nw));
			WL_OK(ib_tuple_read_u32(t, NO_DID, &nd));
			WL_OK(ib_tuple_read_u32(t, NO_OID, &no));
			ib_tuple_delete(t); t = NULL;
			if (nw != (ib_u32_t) w || nd != (ib_u32_t) d) {
				/* No new order in this district. */
				continue;
			}
			o_id = (int) no;
		}

		/* Delete the NEW_ORDER (cursor is still positioned on it). */
		if ((err = ib_cursor_delete_row(noc)) != DB_SUCCESS) goto done;

		/* ORDER: read o_c_id, set carrier. */
		if ((err = pk_seek_u32(oc, 3, (ib_u32_t) w, (ib_u32_t) d,
				       (ib_u32_t) o_id)) != DB_SUCCESS) goto done;
		told = ib_clust_read_tuple_create(oc);
		if ((err = ib_cursor_read_row(oc, told)) != DB_SUCCESS) goto done;
		{
			ib_u32_t cid = 0;
			WL_OK(ib_tuple_read_u32(told, O_CID, &cid));
			c_id = (int) cid;
			tnew = ib_clust_read_tuple_create(oc);
			WL_OK(ib_tuple_copy(tnew, told));
			WL_OK(ib_tuple_write_u32(tnew, O_CARRIER,
				(ib_u32_t) carrier));
			if ((err = ib_cursor_update_row(oc, told, tnew))
			    != DB_SUCCESS) goto done;
		}
		ib_tuple_delete(told); told = NULL;
		ib_tuple_delete(tnew); tnew = NULL;

		/* ORDER_LINE: set delivery date, sum amounts. */
		if ((err = seek_order_lines(olc, w, d, o_id))
		    != DB_SUCCESS) goto done;
		{
			told = ib_clust_read_tuple_create(olc);
			while (err == DB_SUCCESS) {
				ib_u32_t ow, od, oid;
				double amt = 0;
				err = ib_cursor_read_row(olc, told);
				if (err == DB_END_OF_INDEX ||
				    err == DB_RECORD_NOT_FOUND) {
					err = DB_SUCCESS;
					break;
				}
				if (err != DB_SUCCESS) goto done;
				WL_OK(ib_tuple_read_u32(told, OL_WID, &ow));
				WL_OK(ib_tuple_read_u32(told, OL_DID, &od));
				WL_OK(ib_tuple_read_u32(told, OL_OID, &oid));
				if (ow != (ib_u32_t) w || od != (ib_u32_t) d ||
				    oid != (ib_u32_t) o_id) {
					break;
				}
				WL_OK(ib_tuple_read_double(told, OL_AMOUNT, &amt));
				sum += amt;
				tnew = ib_clust_read_tuple_create(olc);
				WL_OK(ib_tuple_copy(tnew, told));
				WL_OK(ib_tuple_write_u64(tnew, OL_DELIVERY_D,
					now));
				if ((err = ib_cursor_update_row(olc, told, tnew))
				    != DB_SUCCESS) goto done;
				ib_tuple_delete(tnew); tnew = NULL;
				err = ib_cursor_next(olc);
				if (err == DB_END_OF_INDEX ||
				    err == DB_RECORD_NOT_FOUND) {
					err = DB_SUCCESS;
					break;
				}
				told = ib_tuple_clear(told);
			}
			ib_tuple_delete(told); told = NULL;
		}

		/* CUSTOMER: balance += sum, delivery_cnt++. */
		if (c_id >= 0) {
			if ((err = pk_seek_u32(cc, 3, (ib_u32_t) w,
				(ib_u32_t) d, (ib_u32_t) c_id)) != DB_SUCCESS)
				goto done;
			told = ib_clust_read_tuple_create(cc);
			if ((err = ib_cursor_read_row(cc, told)) != DB_SUCCESS)
				goto done;
			{
				double bal = 0;
				ib_u32_t dcnt = 0;
				WL_OK(ib_tuple_read_double(told, C_BALANCE, &bal));
				WL_OK(ib_tuple_read_u32(told, C_DELIVERY_CNT,
					&dcnt));
				tnew = ib_clust_read_tuple_create(cc);
				WL_OK(ib_tuple_copy(tnew, told));
				WL_OK(ib_tuple_write_double(tnew, C_BALANCE,
					bal + sum));
				WL_OK(ib_tuple_write_u32(tnew, C_DELIVERY_CNT,
					dcnt + 1));
				if ((err = ib_cursor_update_row(cc, told, tnew))
				    != DB_SUCCESS) goto done;
			}
			ib_tuple_delete(told); told = NULL;
			ib_tuple_delete(tnew); tnew = NULL;
		}
	}

done:
	if (t) ib_tuple_delete(t);
	if (told) ib_tuple_delete(told);
	if (tnew) ib_tuple_delete(tnew);
	if (noc) ib_cursor_close(noc);
	if (oc) ib_cursor_close(oc);
	if (olc) ib_cursor_close(olc);
	if (cc) ib_cursor_close(cc);
	return err;
}

static ib_err_t
tx_stock_level(ib_trx_t trx, wl_rng_t* r)
{
	ib_crsr_t dc = NULL, olc = NULL, sc = NULL;
	ib_tpl_t t = NULL;
	ib_err_t err = DB_SUCCESS;
	int w = (int) wl_rand_range(r, 1, (uint64_t) g_warehouses);
	int d = (int) wl_rand_range(r, 1, (uint64_t) g_dist_per_wh);
	int threshold = (int) wl_rand_range(r, 10, 20);
	int next_oid = 0, lo, oid, low_stock = 0;
	int* seen;
	int nseen = 0;
	int cap = 20 * 16;

	WL_OK(ib_cursor_open_table("tpcc/district", trx, &dc));
	WL_OK(ib_cursor_open_table("tpcc/order_line", trx, &olc));
	WL_OK(ib_cursor_open_table("tpcc/stock", trx, &sc));

	if ((err = pk_seek_u32(dc, 2, (ib_u32_t) w, (ib_u32_t) d, 0))
	    != DB_SUCCESS) goto done;
	t = ib_clust_read_tuple_create(dc);
	if ((err = ib_cursor_read_row(dc, t)) != DB_SUCCESS) goto done;
	{
		ib_u32_t n = 0;
		WL_OK(ib_tuple_read_u32(t, D_NEXT_OID, &n));
		next_oid = (int) n;
	}
	ib_tuple_delete(t); t = NULL;

	seen = (int*) malloc(sizeof(int) * (size_t) cap);
	lo = next_oid - 20;
	if (lo < 1) {
		lo = 1;
	}

	/* Collect the distinct item ids in the last 20 orders. */
	for (oid = lo; oid < next_oid; ++oid) {
		if ((err = seek_order_lines(olc, w, d, oid))
		    != DB_SUCCESS) goto done;
		t = ib_clust_read_tuple_create(olc);
		while (err == DB_SUCCESS) {
			ib_u32_t ow, od, oo, iid;
			int i, dup = 0;
			err = ib_cursor_read_row(olc, t);
			if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
				err = DB_SUCCESS;
				break;
			}
			if (err != DB_SUCCESS) goto done;
			WL_OK(ib_tuple_read_u32(t, OL_WID, &ow));
			WL_OK(ib_tuple_read_u32(t, OL_DID, &od));
			WL_OK(ib_tuple_read_u32(t, OL_OID, &oo));
			if (ow != (ib_u32_t) w || od != (ib_u32_t) d ||
			    oo != (ib_u32_t) oid) {
				break;
			}
			WL_OK(ib_tuple_read_u32(t, OL_IID, &iid));
			for (i = 0; i < nseen; ++i) {
				if (seen[i] == (int) iid) { dup = 1; break; }
			}
			if (!dup && nseen < cap) {
				seen[nseen++] = (int) iid;
			}
			err = ib_cursor_next(olc);
			if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
				err = DB_SUCCESS;
				break;
			}
			t = ib_tuple_clear(t);
		}
		ib_tuple_delete(t); t = NULL;
	}

	/* Count distinct items whose stock is below the threshold. */
	{
		int i;
		for (i = 0; i < nseen; ++i) {
			ib_u32_t qty = 0;
			err = pk_seek_u32(sc, 2, (ib_u32_t) w,
					  (ib_u32_t) seen[i], 0);
			if (err == DB_RECORD_NOT_FOUND) {
				err = DB_SUCCESS;
				continue;
			}
			if (err != DB_SUCCESS) { free(seen); goto done; }
			t = ib_clust_read_tuple_create(sc);
			if ((err = ib_cursor_read_row(sc, t)) != DB_SUCCESS) {
				free(seen);
				goto done;
			}
			WL_OK(ib_tuple_read_u32(t, S_QUANTITY, &qty));
			ib_tuple_delete(t); t = NULL;
			if ((int) qty < threshold) {
				++low_stock;
			}
		}
	}
	free(seen);
	(void) low_stock;

done:
	if (t) ib_tuple_delete(t);
	if (dc) ib_cursor_close(dc);
	if (olc) ib_cursor_close(olc);
	if (sc) ib_cursor_close(sc);
	return err;
}

/* ------------------------------------------------------------------ */
/* Terminal threads.                                                   */
/* ------------------------------------------------------------------ */

#define MAX_RETRY 50

typedef struct {
	int		id;
	uint64_t	seed;
	long		max_txns;    /* per-thread cap, 0 = run until g_stop */
	uint64_t	committed[TX_N];
	uint64_t	aborted;
} term_arg_t;

static ib_err_t
run_one(int type, ib_trx_t trx, wl_rng_t* r, int* user_rollback)
{
	*user_rollback = 0;
	switch (type) {
	case TX_NEW_ORDER:   return tx_new_order(trx, r, user_rollback);
	case TX_PAYMENT:     return tx_payment(trx, r);
	case TX_ORDER_STATUS:return tx_order_status(trx, r);
	case TX_DELIVERY:    return tx_delivery(trx, r);
	default:             return tx_stock_level(trx, r);
	}
}

static int
pick_type(wl_rng_t* r)
{
	int x = (int) wl_rand_range(r, 1, 100);
	if (x <= 45) return TX_NEW_ORDER;
	if (x <= 88) return TX_PAYMENT;
	if (x <= 92) return TX_ORDER_STATUS;
	if (x <= 96) return TX_DELIVERY;
	return TX_STOCK_LEVEL;
}

static void*
terminal(void* arg)
{
	term_arg_t* ta = (term_arg_t*) arg;
	wl_rng_t r;
	long n = 0;

	wl_rng_seed(&r, ta->seed, (uint64_t) ta->id + 1);

	while (!g_stop) {
		int type = pick_type(&r);
		int attempt;
		int committed = 0;

		if (ta->max_txns > 0 && n >= ta->max_txns) {
			break;
		}

		for (attempt = 0; attempt < MAX_RETRY; ++attempt) {
			ib_trx_t trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
			int rbk = 0;
			ib_err_t err = run_one(type, trx, &r, &rbk);

			if (err == DB_SUCCESS) {
				if (rbk) {
					/* Intended New-Order rollback: still a
					   completed transaction. */
					ib_trx_rollback(trx);
				} else {
					ib_err_t ce = ib_trx_commit(trx);
					if (ce != DB_SUCCESS) {
						if (is_retry(ce)) {
							continue;
						}
						fprintf(stderr,
							"commit failed: %s\n",
							ib_strerror(ce));
						abort();
					}
				}
				committed = 1;
				break;
			}

			ib_trx_rollback(trx);
			if (is_retry(err)) {
				continue;   /* retry the whole transaction */
			}
			fprintf(stderr, "tx type %d failed: %s\n", type,
				ib_strerror(err));
			abort();
		}

		if (committed) {
			/* The main thread reads it after the warm-up. */
			__atomic_fetch_add(&ta->committed[type], 1,
					   __ATOMIC_RELAXED);
		} else {
			++ta->aborted;
		}
		++n;
	}
	return NULL;
}

/* ------------------------------------------------------------------ */
/* Entry point.                                                        */
/* ------------------------------------------------------------------ */

/* ------------------------------------------------------------------ */
/* The check after a run: what must hold between the tables.           */
/* ------------------------------------------------------------------ */

/* What the rows of a district say. */
typedef struct {
	double ytd, paid;
	uint32_t next, orders, last, fresh, first_fresh, last_fresh;
	uint64_t wanted, lines;
} sums_t;

static sums_t*	g_sums;		/* of all districts */
static double*	g_w_ytd;	/* of all warehouses */
static uint64_t	g_last_loaded;	/* H_ID of the last payment of the load */

static uint32_t
get_u32(ib_tpl_t t, int col)
{
	ib_u32_t v = 0;
	WL_OK(ib_tuple_read_u32(t, col, &v));
	return v;
}

static double
get_double(ib_tpl_t t, int col)
{
	double v = 0;
	WL_OK(ib_tuple_read_double(t, col, &v));
	return v;
}

static sums_t*
sums_of(uint32_t w, uint32_t d)
{
	if (w < 1 || w > (uint32_t) g_warehouses || d < 1
	    || d > (uint32_t) g_dist_per_wh) {
		printf("WRONG: a row of warehouse %u, district %u\n", w, d);
		exit(1);
	}
	return &g_sums[(w - 1) * (uint32_t) g_dist_per_wh + d - 1];
}

static void check_warehouse(ib_tpl_t t)
{
	uint32_t w = get_u32(t, W_ID);
	(void) sums_of(w, 1);
	g_w_ytd[w - 1] = get_double(t, W_YTD);
}

static void check_district(ib_tpl_t t)
{
	sums_t* s = sums_of(get_u32(t, D_WID), get_u32(t, D_ID));
	s->ytd = get_double(t, D_YTD);
	s->next = get_u32(t, D_NEXT_OID);
}

static void check_history(ib_tpl_t t)
{
	ib_u64_t id = 0;
	WL_OK(ib_tuple_read_u64(t, H_ID, &id));
	if (id > g_last_loaded) {	/* not from the load */
		sums_of(get_u32(t, H_WID), get_u32(t, H_DID))->paid
			+= get_double(t, H_AMOUNT);
	}
}

static void check_new_order(ib_tpl_t t)
{
	sums_t* s = sums_of(get_u32(t, NO_WID), get_u32(t, NO_DID));
	s->last_fresh = get_u32(t, NO_OID);
	if (s->fresh++ == 0) {
		s->first_fresh = s->last_fresh;
	}
}

static void check_order(ib_tpl_t t)
{
	sums_t* s = sums_of(get_u32(t, O_WID), get_u32(t, O_DID));
	s->last = get_u32(t, O_ID);
	s->wanted += get_u32(t, O_OL_CNT);
	++s->orders;
}

static void check_order_line(ib_tpl_t t)
{
	++sums_of(get_u32(t, OL_WID), get_u32(t, OL_DID))->lines;
}

/* Gives all rows of a table to `row`, in the order of the primary key. */
static void
check_table(ib_trx_t trx, const char* table, void (*row)(ib_tpl_t))
{
	ib_crsr_t crsr = NULL;
	ib_tpl_t t;
	ib_err_t err;

	WL_OK(ib_cursor_open_table(table, trx, &crsr));
	t = ib_clust_read_tuple_create(crsr);
	for (err = ib_cursor_first(crsr); err == DB_SUCCESS;
	     err = ib_cursor_next(crsr)) {
		WL_OK(ib_cursor_read_row(crsr, t));
		row(t);
		t = ib_tuple_clear(t);
	}
	WL_EXPECT(err, DB_END_OF_INDEX);
	ib_tuple_delete(t);
	WL_OK(ib_cursor_close(crsr));
}

/* Conditions 1 to 4 and 8 to 10 of the TPC-C standard, as far as they are
about warehouses and districts. The amounts are at least 1, and adding them
up is not exact. */
static void
check_all(void)
{
	ib_trx_t trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	int w, d, wrong = 0;
	double t0 = wl_now();

	g_sums = (sums_t*) calloc((size_t) (g_warehouses * g_dist_per_wh),
				  sizeof(sums_t));
	g_w_ytd = (double*) calloc((size_t) g_warehouses, sizeof(double));
	check_table(trx, "tpcc/warehouse", check_warehouse);
	check_table(trx, "tpcc/district", check_district);
	check_table(trx, "tpcc/history", check_history);
	check_table(trx, "tpcc/new_order", check_new_order);
	check_table(trx, "tpcc/order", check_order);
	check_table(trx, "tpcc/order_line", check_order_line);
	WL_OK(ib_trx_commit(trx));
	for (w = 1; w <= g_warehouses; ++w) {
		double sum = 0;
		for (d = 1; d <= g_dist_per_wh; ++d) {
			sums_t* s = sums_of((uint32_t) w, (uint32_t) d);
			sum += s->ytd;
			if (fabs(s->ytd - 30000.0 - s->paid) > 0.5
			    || s->last != s->next - 1
			    || s->orders != s->next - 1
			    || s->lines != s->wanted
			    || (s->fresh
				&& (s->last_fresh != s->last
				    || s->last_fresh - s->first_fresh + 1
				       != s->fresh))) {
				printf("WRONG: district %d,%d: ytd %f, paid "
				       "%f, next order %u, %u orders up to %u, "
				       "%u new ones from %u to %u, %llu of "
				       "%llu lines\n", w, d, s->ytd, s->paid,
				       s->next, s->orders, s->last, s->fresh,
				       s->first_fresh, s->last_fresh,
				       (unsigned long long) s->lines,
				       (unsigned long long) s->wanted);
				wrong = 1;
			}
		}
		if (fabs(g_w_ytd[w - 1] - sum) > 0.5) {
			printf("WRONG: warehouse %d: ytd %f, districts %f\n",
			       w, g_w_ytd[w - 1], sum);
			wrong = 1;
		}
	}
	if (wrong) {
		exit(1);
	}
	printf("CHECKED: all tables fit together (%.1f s)\n", wl_now() - t0);
	fflush(stdout);
	free(g_sums);
	free(g_w_ytd);
}

int tpcc_run(const char* data_dir, int argc, char** argv);

static long
opt_long(int argc, char** argv, const char* name, long dflt)
{
	int i;
	for (i = 1; i < argc - 1; ++i) {
		if (strcmp(argv[i], name) == 0) {
			return strtol(argv[i + 1], NULL, 10);
		}
	}
	return dflt;
}

int
tpcc_run(const char* data_dir, int argc, char** argv)
{
	int threads = (int) opt_long(argc, argv, "--threads", 4);
	int duration = (int) opt_long(argc, argv, "--duration", 30);
	int warmup = (int) opt_long(argc, argv, "--warmup", 0);
	long txns = opt_long(argc, argv, "--txns", 0);
	double scale;
	const char* sc_env = getenv("TPCC_LOAD_SCALE");
	term_arg_t* targs;
	pthread_t* tids;
	double t0, elapsed, cpu;
	/* Leading subcommand: load | run, or both. */
	int do_load = argc < 2 || strcmp(argv[1], "run") != 0;
	int do_run = argc < 2 || strcmp(argv[1], "load") != 0;
	uint64_t total = 0, committed[TX_N], aborted = 0;
	uint64_t warm[TX_N] = {0};
	int i, k;

	g_warehouses = (int) opt_long(argc, argv, "--warehouses", 1);
	if (g_warehouses < 1) {
		g_warehouses = 1;
	}
	scale = (sc_env && *sc_env) ? strtod(sc_env, NULL) : 1.0;
	if (scale <= 0) {
		scale = 1.0;
	}
	g_items = (int) (100000 * scale);
	if (g_items < 1) {
		g_items = 1;
	}
	g_cust_per_dist = (int) (3000 * scale);
	if (g_cust_per_dist < 1) {
		g_cust_per_dist = 1;
	}
	g_orders_per_dist = g_cust_per_dist;
	if (threads < 1) {
		threads = 1;
	}

	printf("[tpcc] starting engine in %s\n", data_dir);
	printf("[tpcc] config: warehouses=%d threads=%d scale=%.3f "
	       "items=%d cust/dist=%d\n",
	       g_warehouses, threads, scale, g_items, g_cust_per_dist);
	fflush(stdout);

	wl_startup(data_dir);
	wl_create_database(TPCC_DB);
	if (do_load) {
		create_all_tables();
		load_all();
	} else {
		/* Above all ids of the load phase. */
		g_hist_id = (uint64_t) 1 << 40;
	}
	if (!do_run) {
		wl_shutdown();
		return 0;
	}

	/* Run phase. */
	g_last_loaded = g_hist_id;
	for (k = 0; k < TX_N; ++k) {
		committed[k] = 0;
	}
	targs = (term_arg_t*) calloc((size_t) threads, sizeof(term_arg_t));
	tids = (pthread_t*) calloc((size_t) threads, sizeof(pthread_t));

	if (txns > 0) {
		printf("[tpcc] running %ld txns across %d threads ...\n",
		       txns, threads);
	} else {
		printf("[tpcc] running %d threads for %d s ...\n",
		       threads, duration);
	}
	fflush(stdout);

	g_stop = 0;
	t0 = wl_now();
	cpu = wl_cpu();
	for (i = 0; i < threads; ++i) {
		targs[i].id = i;
		targs[i].seed = 0xC0FFEEULL + (uint64_t) i * 2654435761ULL;
		targs[i].max_txns = (txns > 0) ? (txns / threads) : 0;
		pthread_create(&tids[i], NULL, terminal, &targs[i]);
	}

	if (txns <= 0) {
		if (warmup > 0) {
			sleep((unsigned) warmup);
			for (i = 0; i < threads; ++i) {
				for (k = 0; k < TX_N; ++k) {
					warm[k] += __atomic_load_n(
						&targs[i].committed[k],
						__ATOMIC_RELAXED);
				}
			}
			t0 = wl_now();
			cpu = wl_cpu();
		}
		/* Duration mode: wait, then signal stop. */
		while (wl_now() - t0 < (double) duration) {
			usleep(100000);
		}
		g_stop = 1;
	}

	for (i = 0; i < threads; ++i) {
		pthread_join(tids[i], NULL);
	}
	elapsed = wl_now() - t0;
	cpu = wl_cpu() - cpu;
	g_stop = 1;

	for (i = 0; i < threads; ++i) {
		for (k = 0; k < TX_N; ++k) {
			committed[k] += targs[i].committed[k];
		}
		aborted += targs[i].aborted;
	}
	for (k = 0; k < TX_N; ++k) {
		committed[k] -= warm[k];
		total += committed[k];
	}

	printf("\n==================== TPC-C results ====================\n");
	printf("warehouses        : %d\n", g_warehouses);
	printf("threads           : %d\n", threads);
	printf("elapsed           : %.2f s\n", elapsed);
	printf("New-Order   commits: %llu\n",
	       (unsigned long long) committed[TX_NEW_ORDER]);
	printf("Payment     commits: %llu\n",
	       (unsigned long long) committed[TX_PAYMENT]);
	printf("Order-Status commits: %llu\n",
	       (unsigned long long) committed[TX_ORDER_STATUS]);
	printf("Delivery    commits: %llu\n",
	       (unsigned long long) committed[TX_DELIVERY]);
	printf("Stock-Level commits: %llu\n",
	       (unsigned long long) committed[TX_STOCK_LEVEL]);
	printf("total commits     : %llu\n", (unsigned long long) total);
	printf("CPU time          : %.3f us/commit\n",
	       total ? cpu * 1e6 / (double) total : 0.0);
	printf("aborted (retries exhausted): %llu\n",
	       (unsigned long long) aborted);
	if (elapsed > 0) {
		printf("tpmC (New-Order/min): %.1f\n",
		       committed[TX_NEW_ORDER] / elapsed * 60.0);
		printf("tpmTOTAL            : %.1f\n",
		       total / elapsed * 60.0);
	}
	printf("=======================================================\n");
	fflush(stdout);

	free(targs);
	free(tids);

	if (opt_long(argc, argv, "--check", 0)) {
		check_all();
	}
	wl_shutdown();
	return (total > 0) ? 0 : 1;
}
