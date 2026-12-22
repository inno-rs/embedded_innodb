/*
 * Links a C program against the built C library (libinnodb.a or
 * libinnodb.so/.dylib) the way an application would, and checks a few
 * calls, including the variadic ib_cfg_set(). Built and run by CI (job
 * "capi" in .github/workflows/rust.yml); exit status 0 on success.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>	/* mkdtemp() on macOS */

#include "innodb.h"

#define CHECK(expr) do { if (!(expr)) { \
	fprintf(stderr, "link_check.c:%d: %s\n", __LINE__, #expr); \
	return(1); } } while (0)

int
main(void)
{
	ib_ulint_t	size = 0;
	const char*	dir = NULL;
	ib_tbl_sch_t	sch = NULL;
	ib_trx_t	trx = NULL;
	char		home[] = "/tmp/link_check_XXXXXX";
	char		home_dir[64];

	CHECK(mkdtemp(home) != NULL);
	snprintf(home_dir, sizeof(home_dir), "%s/", home);

	CHECK(ib_api_version() == ((ib_u64_t) 3 << 32));
	CHECK(ib_init() == DB_SUCCESS);
	CHECK(ib_cfg_set_int("buffer_pool_size", 32 * 1024 * 1024)
	      == DB_SUCCESS);
	CHECK(ib_cfg_get("buffer_pool_size", &size) == DB_SUCCESS);
	CHECK(size == 32 * 1024 * 1024);
	CHECK(ib_cfg_set_text("data_home_dir", home_dir) == DB_SUCCESS);
	CHECK(ib_cfg_get("data_home_dir", &dir) == DB_SUCCESS);
	CHECK(strcmp(dir, home_dir) == 0);
	CHECK(ib_cfg_set_text("log_group_home_dir", home_dir) == DB_SUCCESS);
	CHECK(ib_cfg_set_int("log_file_size", 4 * 1024 * 1024)
	      == DB_SUCCESS);
	CHECK(ib_cfg_set_bool_off("checksums") == DB_SUCCESS);
	CHECK(ib_table_schema_create("db/t", &sch, IB_TBL_COMPACT, 0)
	      == DB_SUCCESS);
	CHECK(ib_tbl_sch_add_u32_col(sch, "c1") == DB_SUCCESS);
	ib_table_schema_delete(sch);
	CHECK(strcmp(ib_strerror(DB_UNSUPPORTED), "Unsupported") == 0);
	CHECK(ib_startup("Barracuda") == DB_SUCCESS);
	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	CHECK(trx != NULL);
	CHECK(ib_trx_commit(trx) == DB_SUCCESS);
	CHECK(ib_exec_sql("x", 0) == DB_UNSUPPORTED);
	CHECK(ib_shutdown(IB_SHUTDOWN_NORMAL) == DB_SUCCESS);
	printf("link_check: ok\n");
	return(0);
}
