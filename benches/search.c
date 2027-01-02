/* Single rows by their primary key from C, for the step `builds` of round.py:
one thread, everything in memory, all in one transaction. */
#include "workload.h"

enum { ROWS = 200000, VALUE = 100 };

static uint64_t next_key(uint64_t *x)
{
	*x ^= *x << 13;
	*x ^= *x >> 7;
	*x ^= *x << 17;
	return *x % ROWS;
}

static void create_table(void)
{
	ib_tbl_sch_t table = NULL;
	ib_idx_sch_t key = NULL;
	ib_id_t id = 0;
	ib_trx_t trx = ib_trx_begin(IB_TRX_SERIALIZABLE);

	WL_OK(ib_table_schema_create("bench/search", &table, IB_TBL_COMPACT, 0));
	WL_OK(ib_table_schema_add_col(table, "k", IB_INT,
				      IB_COL_UNSIGNED | IB_COL_NOT_NULL, 0, 8));
	WL_OK(ib_table_schema_add_col(table, "v", IB_VARBINARY, IB_COL_NONE, 0,
				      VALUE));
	WL_OK(ib_table_schema_add_index(table, "PRIMARY", &key));
	WL_OK(ib_index_schema_add_col(key, "k", 0));
	WL_OK(ib_index_schema_set_clustered(key));
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, table, &id));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(table);
}

/* search closest|exact SEARCHES */
int search_run(const char *dir, int argc, char **argv)
{
	static char value[VALUE];
	uint64_t x = 88172645463325252ull, i, n = strtoull(argv[2], NULL, 10);
	double begin = 0;
	ib_crsr_t c;
	ib_tpl_t key, row;
	ib_trx_t trx;

	(void) argc;
	wl_startup(dir);
	wl_create_database("bench");
	create_table();

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("bench/search", trx, &c));
	WL_OK(ib_cursor_lock(c, IB_LOCK_IX));
	row = ib_clust_read_tuple_create(c);
	for (i = 0; i < ROWS; i++) {
		WL_OK(ib_tuple_write_u64(row, 0, i));
		WL_OK(ib_col_set_value(row, 1, value, VALUE));
		WL_OK(ib_cursor_insert_row(c, row));
		row = ib_tuple_clear(row);
	}
	ib_tuple_delete(row);
	WL_OK(ib_cursor_close(c));
	WL_OK(ib_trx_commit(trx));

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table("bench/search", trx, &c));
	if (strcmp(argv[1], "exact") == 0) {
		ib_cursor_set_match_mode(c, IB_EXACT_MATCH);
	}
	key = ib_clust_search_tuple_create(c);
	row = ib_clust_read_tuple_create(c);
	/* 1.0.6 first has to build its hash index. */
	for (i = 0; i < 5 * ROWS + n; i++) {
		int found = 1;

		if (i == 5 * ROWS) {
			begin = wl_now();
		}
		WL_OK(ib_tuple_write_u64(key, 0, next_key(&x)));
		WL_OK(ib_cursor_moveto(c, key, IB_CUR_GE, &found));
		if (found != 0) {
			abort();
		}
		WL_OK(ib_cursor_read_row(c, row));
	}
	/* round.py ends the process after this line. */
	printf("throughput : %.0f\n", n / (wl_now() - begin));
	fflush(stdout);
	return 0;
}
