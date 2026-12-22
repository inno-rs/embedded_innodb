/*
 * ycsb.c: a YCSB-core workload driver for embedded InnoDB, written against
 * innodb.h and run by the `ycsb` bin of innodb-capi-ctest.
 *
 * SCAFFOLD STUB: this proves the build/link/run seam end to end (start the
 * engine, create a table, insert, scan, shut down). The full YCSB driver
 * (load phase, the six core operations, A-F presets, uniform and Zipfian
 * key distributions, threads, latency/throughput reporting) replaces the
 * body of ycsb_run() below.
 */

#include "workload.h"

#define YCSB_DB		"ycsb"
#define YCSB_TABLE	"ycsb/usertable"

int ycsb_run(const char* data_dir, int argc, char** argv);

static void
create_table(void)
{
	ib_tbl_sch_t	sch = NULL;
	ib_idx_sch_t	pk = NULL;
	ib_trx_t	trx;
	ib_id_t		tid = 0;

	WL_OK(ib_table_schema_create(YCSB_TABLE, &sch, IB_TBL_COMPACT, 0));
	WL_OK(ib_tbl_sch_add_u64_col(sch, "ykey"));
	WL_OK(ib_tbl_sch_add_varchar_col(sch, "field0", 100));
	WL_OK(ib_table_schema_add_index(sch, "PRIMARY", &pk));
	WL_OK(ib_index_schema_add_col(pk, "ykey", 0));
	WL_OK(ib_index_schema_set_clustered(pk));

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, sch, &tid));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(sch);
}

static int
count_rows(void)
{
	ib_trx_t	trx;
	ib_crsr_t	crsr = NULL;
	ib_tpl_t	tpl;
	ib_err_t	err;
	int		n = 0;

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table(YCSB_TABLE, trx, &crsr));
	tpl = ib_clust_read_tuple_create(crsr);

	err = ib_cursor_first(crsr);
	while (err == DB_SUCCESS) {
		err = ib_cursor_read_row(crsr, tpl);
		if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
			break;
		}
		assert(err == DB_SUCCESS);
		++n;
		tpl = ib_tuple_clear(tpl);
		err = ib_cursor_next(crsr);
	}

	ib_tuple_delete(tpl);
	WL_OK(ib_cursor_close(crsr));
	WL_OK(ib_trx_commit(trx));
	return n;
}

int
ycsb_run(const char* data_dir, int argc, char** argv)
{
	ib_trx_t	trx;
	ib_crsr_t	crsr = NULL;
	ib_tpl_t	tpl;
	int		i;
	int		n;

	(void) argc;
	(void) argv;

	printf("[ycsb] starting engine in %s\n", data_dir);
	wl_startup(data_dir);
	wl_create_database(YCSB_DB);
	create_table();

	/* Insert three rows. */
	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table(YCSB_TABLE, trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);
	for (i = 0; i < 3; ++i) {
		char buf[16];
		snprintf(buf, sizeof(buf), "val-%d", i);
		WL_OK(ib_tuple_write_u64(tpl, 0, (ib_u64_t) i));
		WL_OK(ib_col_set_value(tpl, 1, buf, strlen(buf)));
		WL_OK(ib_cursor_insert_row(crsr, tpl));
		tpl = ib_tuple_clear(tpl);
	}
	ib_tuple_delete(tpl);
	WL_OK(ib_cursor_close(crsr));
	WL_OK(ib_trx_commit(trx));

	n = count_rows();
	printf("[ycsb] inserted 3 rows, scan counted %d\n", n);

	wl_shutdown();
	printf("[ycsb] stub OK\n");
	return n == 3 ? 0 : 1;
}
