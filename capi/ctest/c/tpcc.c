/*
 * tpcc.c: a faithful-core TPC-C workload driver for embedded InnoDB,
 * written against innodb.h and run by the `tpcc` bin of innodb-capi-ctest.
 *
 * SCAFFOLD STUB: this proves the build/link/run seam end to end (start the
 * engine, create a table, insert, read back, shut down). The full driver
 * (the nine TPC-C tables with their secondary indexes, a loader for W
 * warehouses, the five transactions with NURand distributions and the
 * standard mix, threaded terminals, tpmC-style reporting) replaces the body
 * of tpcc_run() below.
 */

#include "workload.h"

#define TPCC_DB		"tpcc"
#define TPCC_TABLE	"tpcc/item"

int tpcc_run(const char* data_dir, int argc, char** argv);

static void
create_item_table(void)
{
	ib_tbl_sch_t	sch = NULL;
	ib_idx_sch_t	pk = NULL;
	ib_trx_t	trx;
	ib_id_t		tid = 0;

	/* ITEM(i_id PK, i_name VARCHAR(24), i_price DOUBLE) -- a subset,
	   enough to prove the seam; the full schema lands with the driver. */
	WL_OK(ib_table_schema_create(TPCC_TABLE, &sch, IB_TBL_COMPACT, 0));
	WL_OK(ib_tbl_sch_add_u32_col(sch, "i_id"));
	WL_OK(ib_tbl_sch_add_varchar_col(sch, "i_name", 24));
	WL_OK(ib_table_schema_add_col(sch, "i_price", IB_DOUBLE,
				      IB_COL_NONE, 0, 8));
	WL_OK(ib_table_schema_add_index(sch, "PRIMARY", &pk));
	WL_OK(ib_index_schema_add_col(pk, "i_id", 0));
	WL_OK(ib_index_schema_set_clustered(pk));

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, sch, &tid));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(sch);
}

int
tpcc_run(const char* data_dir, int argc, char** argv)
{
	ib_trx_t	trx;
	ib_crsr_t	crsr = NULL;
	ib_tpl_t	tpl;
	ib_tpl_t	key;
	ib_u32_t	id = 0;
	double		price = 0.0;
	int		res = 0;

	(void) argc;
	(void) argv;

	printf("[tpcc] starting engine in %s\n", data_dir);
	wl_startup(data_dir);
	wl_create_database(TPCC_DB);
	create_item_table();

	/* Insert one item. */
	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table(TPCC_TABLE, trx, &crsr));
	WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));
	tpl = ib_clust_read_tuple_create(crsr);
	WL_OK(ib_tuple_write_u32(tpl, 0, 1u));
	WL_OK(ib_col_set_value(tpl, 1, "widget", 6));
	WL_OK(ib_tuple_write_double(tpl, 2, 9.99));
	WL_OK(ib_cursor_insert_row(crsr, tpl));
	ib_tuple_delete(tpl);
	WL_OK(ib_trx_commit(trx));
	WL_OK(ib_cursor_close(crsr));

	/* Read it back by primary key. */
	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_cursor_open_table(TPCC_TABLE, trx, &crsr));
	key = ib_clust_search_tuple_create(crsr);
	WL_OK(ib_tuple_write_u32(key, 0, 1u));
	WL_OK(ib_cursor_moveto(crsr, key, IB_CUR_GE, &res));
	tpl = ib_clust_read_tuple_create(crsr);
	WL_OK(ib_cursor_read_row(crsr, tpl));
	WL_OK(ib_tuple_read_u32(tpl, 0, &id));
	WL_OK(ib_tuple_read_double(tpl, 2, &price));
	ib_tuple_delete(tpl);
	ib_tuple_delete(key);
	WL_OK(ib_cursor_close(crsr));
	WL_OK(ib_trx_commit(trx));

	printf("[tpcc] read item i_id=%u i_price=%.2f\n", id, price);

	wl_shutdown();
	printf("[tpcc] stub OK\n");
	return (id == 1u && price == 9.99) ? 0 : 1;
}
