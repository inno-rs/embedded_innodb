/*
 * ycsb.c: a YCSB-core workload driver for embedded InnoDB, written against
 * innodb.h and run by the `ycsb` bin of innodb-capi-ctest.
 *
 * TABLE ycsb/usertable: ykey (u64 clustered PRIMARY KEY) plus F VARCHAR
 * field columns field0..field(F-1), each FIELDLEN bytes (defaults F=10,
 * FIELDLEN=100 => ~1 KB rows, standard YCSB).
 *
 * Phases: LOAD inserts `records` rows with sequential keys (batched commits);
 * RUN performs `ops` operations spread over `threads` threads. Operation mix
 * is selected by the workload preset (A-F); the lookup-key distribution is
 * uniform or a standard YCSB Zipfian (theta 0.99). Each operation runs in its
 * own transaction and retries on DB_LOCK_WAIT/DB_DEADLOCK. Throughput and
 * per-operation latency (average plus p99 from a histogram) are printed to
 * stdout.
 */

#include <ctype.h>
#include <math.h>
#include <unistd.h>

#include "workload.h"

#define YCSB_DB		"ycsb"
#define YCSB_TABLE	"ycsb/usertable"

int ycsb_run(const char* data_dir, int argc, char** argv);

/* ------------------------------------------------------------------ */
/* Operation types and retry classification.                          */
/* ------------------------------------------------------------------ */

enum { OP_READ, OP_UPDATE, OP_INSERT, OP_SCAN, OP_RMW, N_OP };

static const char* const op_name[N_OP] = {
	"read", "update", "insert", "scan", "rmw"
};

#define RETRYABLE(e)							\
	((e) == DB_LOCK_WAIT || (e) == DB_DEADLOCK ||			\
	 (e) == DB_LOCK_WAIT_TIMEOUT)

#define MAX_RETRIES	10000

/* Latency histogram: 100 us per bucket, up to ~1 s, with a clamp bucket. */
#define HIST_BUCKETS	10000
#define HIST_US		100

/* ------------------------------------------------------------------ */
/* Configuration (set once in ycsb_run, read-only in worker threads).  */
/* ------------------------------------------------------------------ */

static uint64_t		g_records = 100000;
static uint64_t		g_ops = 100000;
static int		g_seconds = 0;		/* > 0: run by time */
static int		g_warmup = 0;		/* seconds, not counted */
static int		g_threads = 4;
static char		g_workload = 'a';
static int		g_fields = 10;
static int		g_fieldlen = 100;
static int		g_zipfian = 1;		/* 1 = zipfian, 0 = uniform */
static ib_trx_level_t	g_level = IB_TRX_REPEATABLE_READ;

/* Cumulative operation-selection thresholds in [0,1], indexed by OP_*. */
static double		g_cum[N_OP];

/* What the threads do in a run by time. */
enum { WARM_UP, MEASURE, STOP };
static int		g_phase = MEASURE;

/* Monotonically increasing source of fresh insert keys (records + n). */
static uint64_t		g_insert_counter = 0;

/* ------------------------------------------------------------------ */
/* Standard YCSB ZipfianGenerator (theta constant, base 0).            */
/* ------------------------------------------------------------------ */

typedef struct {
	uint64_t	n;
	double		theta;
	double		zetan;
	double		alpha;
	double		eta;
} zipf_t;

static zipf_t		g_zipf;

/* Sum_{i=1..n} 1 / i^theta. */
static double
zeta(uint64_t n, double theta)
{
	double	sum = 0.0;
	uint64_t i;

	for (i = 1; i <= n; ++i) {
		sum += 1.0 / pow((double) i, theta);
	}
	return sum;
}

static void
zipf_init(zipf_t* z, uint64_t n, double theta)
{
	double zeta2 = zeta(2, theta);

	z->n = n;
	z->theta = theta;
	z->zetan = zeta(n, theta);
	z->alpha = 1.0 / (1.0 - theta);
	z->eta = (1.0 - pow(2.0 / (double) n, 1.0 - theta))
		/ (1.0 - zeta2 / z->zetan);
}

/* Returns a value in [0, n). Hot keys cluster near 0. */
static uint64_t
zipf_next(const zipf_t* z, wl_rng_t* r)
{
	double	u = wl_rand_double(r);
	double	uz = u * z->zetan;
	uint64_t ret;

	if (uz < 1.0) {
		return 0;
	}
	if (uz < 1.0 + pow(0.5, z->theta)) {
		return 1;
	}
	ret = (uint64_t) ((double) z->n
			  * pow(z->eta * u - z->eta + 1.0, z->alpha));
	if (ret >= z->n) {
		ret = z->n - 1;
	}
	return ret;
}

/* ------------------------------------------------------------------ */
/* Per-thread state and statistics.                                    */
/* ------------------------------------------------------------------ */

typedef struct {
	uint64_t	count[N_OP];
	double		sum_lat[N_OP];		/* seconds */
	uint64_t*	hist[N_OP];		/* HIST_BUCKETS each */
} stats_t;

typedef struct {
	int		tid;
	uint64_t	ops;			/* ops this thread performs */
	wl_rng_t	rng;
	ib_crsr_t	crsr;
	ib_tpl_t	key_tpl;		/* search key (1 col) */
	ib_tpl_t	row_tpl;		/* existing row read into here */
	ib_tpl_t	wr_tpl;			/* row built for insert/update */
	char*		fieldbuf;		/* g_fieldlen bytes */
	uint64_t	sink;			/* defeats dead-read elimination */
	stats_t		stats;
} thr_t;

static void
stats_init(stats_t* s)
{
	int i;

	memset(s, 0, sizeof(*s));
	for (i = 0; i < N_OP; ++i) {
		s->hist[i] = (uint64_t*) calloc(HIST_BUCKETS, sizeof(uint64_t));
		assert(s->hist[i] != NULL);
	}
}

static void
stats_record(stats_t* s, int op, double sec)
{
	uint64_t bucket = (uint64_t) (sec * 1e6 / HIST_US);

	if (bucket >= HIST_BUCKETS) {
		bucket = HIST_BUCKETS - 1;
	}
	s->count[op]++;
	s->sum_lat[op] += sec;
	s->hist[op][bucket]++;
}

/* ------------------------------------------------------------------ */
/* Row helpers.                                                        */
/* ------------------------------------------------------------------ */

static void
fill_field(wl_rng_t* r, char* buf, int len)
{
	int i;

	for (i = 0; i < len; ++i) {
		/* Printable ASCII, '!' (33) .. '~' (126). */
		buf[i] = (char) (33 + wl_rng_u32(r) % 94);
	}
}

/* Read every field value so the engine really materialises the row. */
static void
touch_fields(thr_t* c)
{
	int f;
	uint64_t acc = 0;

	for (f = 0; f < g_fields; ++f) {
		const void*	v = ib_col_get_value(c->row_tpl, 1 + f);
		ib_ulint_t	l = ib_col_get_len(c->row_tpl, 1 + f);

		if (v != NULL && l != IB_SQL_NULL && l > 0) {
			acc += (uint64_t) ((const unsigned char*) v)[0] + l;
		}
	}
	c->sink += acc;
}

/* ------------------------------------------------------------------ */
/* Operation bodies. Each runs inside an open transaction with the     */
/* cursor attached; it returns a retryable error (to trigger rollback  */
/* + retry) or DB_SUCCESS, and aborts on a truly unexpected error.     */
/* ------------------------------------------------------------------ */

static void
fatal(const char* what, ib_err_t e)
{
	fprintf(stderr, "ycsb: %s: %s\n", what, ib_strerror(e));
	abort();
}

/* Position the cursor exactly on `key`; sets *found. */
static ib_err_t
seek_exact(thr_t* c, uint64_t key, int* found)
{
	ib_err_t	err;
	int		res = 1;

	*found = 0;
	c->key_tpl = ib_tuple_clear(c->key_tpl);
	err = ib_tuple_write_u64(c->key_tpl, 0, (ib_u64_t) key);
	if (err != DB_SUCCESS) {
		fatal("write key", err);
	}
	err = ib_cursor_moveto(c->crsr, c->key_tpl, IB_CUR_GE, &res);
	if (RETRYABLE(err)) {
		return err;
	}
	if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
		return DB_SUCCESS;		/* miss */
	}
	if (err != DB_SUCCESS) {
		fatal("moveto", err);
	}
	*found = (res == 0);
	return DB_SUCCESS;
}

static ib_err_t
op_read(thr_t* c, uint64_t key, uint64_t aux)
{
	ib_err_t	err;
	int		found;

	(void) aux;
	err = seek_exact(c, key, &found);
	if (RETRYABLE(err) || !found) {
		return err;
	}
	c->row_tpl = ib_tuple_clear(c->row_tpl);
	err = ib_cursor_read_row(c->crsr, c->row_tpl);
	if (RETRYABLE(err)) {
		return err;
	}
	if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
		return DB_SUCCESS;
	}
	if (err != DB_SUCCESS) {
		fatal("read_row", err);
	}
	touch_fields(c);
	return DB_SUCCESS;
}

/* Read a row then overwrite one random field; used for update and rmw. */
static ib_err_t
op_update(thr_t* c, uint64_t key, uint64_t aux)
{
	ib_err_t	err;
	int		found;
	int		col;

	(void) aux;
	err = seek_exact(c, key, &found);
	if (RETRYABLE(err) || !found) {
		return err;
	}
	c->row_tpl = ib_tuple_clear(c->row_tpl);
	err = ib_cursor_read_row(c->crsr, c->row_tpl);
	if (RETRYABLE(err)) {
		return err;
	}
	if (err == DB_RECORD_NOT_FOUND || err == DB_END_OF_INDEX) {
		return DB_SUCCESS;
	}
	if (err != DB_SUCCESS) {
		fatal("read_row(update)", err);
	}
	touch_fields(c);

	c->wr_tpl = ib_tuple_clear(c->wr_tpl);
	err = ib_tuple_copy(c->wr_tpl, c->row_tpl);
	if (err != DB_SUCCESS) {
		fatal("tuple_copy", err);
	}
	col = 1 + (int) wl_rand_range(&c->rng, 0, (uint64_t) g_fields - 1);
	fill_field(&c->rng, c->fieldbuf, g_fieldlen);
	err = ib_col_set_value(c->wr_tpl, (ib_ulint_t) col,
			       c->fieldbuf, (ib_ulint_t) g_fieldlen);
	if (err != DB_SUCCESS) {
		fatal("set field", err);
	}
	err = ib_cursor_update_row(c->crsr, c->row_tpl, c->wr_tpl);
	if (RETRYABLE(err)) {
		return err;
	}
	if (err != DB_SUCCESS) {
		fatal("update_row", err);
	}
	return DB_SUCCESS;
}

static ib_err_t
op_insert(thr_t* c, uint64_t key, uint64_t aux)
{
	ib_err_t	err;
	int		f;

	(void) aux;
	c->wr_tpl = ib_tuple_clear(c->wr_tpl);
	err = ib_tuple_write_u64(c->wr_tpl, 0, (ib_u64_t) key);
	if (err != DB_SUCCESS) {
		fatal("write insert key", err);
	}
	for (f = 0; f < g_fields; ++f) {
		fill_field(&c->rng, c->fieldbuf, g_fieldlen);
		err = ib_col_set_value(c->wr_tpl, (ib_ulint_t) (1 + f),
				       c->fieldbuf, (ib_ulint_t) g_fieldlen);
		if (err != DB_SUCCESS) {
			fatal("set insert field", err);
		}
	}
	err = ib_cursor_insert_row(c->crsr, c->wr_tpl);
	if (RETRYABLE(err)) {
		return err;
	}
	if (err != DB_SUCCESS && err != DB_DUPLICATE_KEY) {
		fatal("insert_row", err);
	}
	return DB_SUCCESS;
}

static ib_err_t
op_scan(thr_t* c, uint64_t key, uint64_t len)
{
	ib_err_t	err;
	int		found;
	uint64_t	n;

	err = seek_exact(c, key, &found);
	if (RETRYABLE(err)) {
		return err;
	}
	/* A scan reads forward from the first key >= `key`, so a non-exact
	landing position is fine; only a retryable error aborts the attempt. */
	for (n = 0; n < len; ++n) {
		c->row_tpl = ib_tuple_clear(c->row_tpl);
		err = ib_cursor_read_row(c->crsr, c->row_tpl);
		if (RETRYABLE(err)) {
			return err;
		}
		if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
			break;
		}
		if (err != DB_SUCCESS) {
			fatal("scan read_row", err);
		}
		touch_fields(c);

		err = ib_cursor_next(c->crsr);
		if (RETRYABLE(err)) {
			return err;
		}
		if (err == DB_END_OF_INDEX || err == DB_RECORD_NOT_FOUND) {
			break;
		}
		if (err != DB_SUCCESS) {
			fatal("scan next", err);
		}
	}
	return DB_SUCCESS;
}

typedef ib_err_t (*op_fn)(thr_t*, uint64_t, uint64_t);

/* Run one operation in its own transaction, retrying on lock conflicts. */
static void
run_txn(thr_t* c, int is_write, op_fn fn, uint64_t key, uint64_t aux)
{
	int attempts = 0;

	for (;;) {
		ib_trx_t	trx = ib_trx_begin(g_level);
		ib_err_t	err;

		ib_cursor_attach_trx(c->crsr, trx);

		if (is_write) {
			err = ib_cursor_lock(c->crsr, IB_LOCK_IX);
			if (RETRYABLE(err)) {
				ib_cursor_reset(c->crsr);
				ib_trx_rollback(trx);
				if (++attempts > MAX_RETRIES) {
					fatal("lock retries exhausted", err);
				}
				continue;
			}
			if (err != DB_SUCCESS) {
				fatal("cursor_lock", err);
			}
		}

		err = fn(c, key, aux);
		if (RETRYABLE(err)) {
			ib_cursor_reset(c->crsr);
			ib_trx_rollback(trx);
			if (++attempts > MAX_RETRIES) {
				fatal("op retries exhausted", err);
			}
			continue;
		}

		ib_cursor_reset(c->crsr);
		err = ib_trx_commit(trx);
		if (err != DB_SUCCESS) {
			fatal("trx_commit", err);
		}
		return;
	}
}

/* ------------------------------------------------------------------ */
/* Workload driver.                                                    */
/* ------------------------------------------------------------------ */

static int
pick_op(wl_rng_t* r)
{
	double	u = wl_rand_double(r);
	int	i;

	for (i = 0; i < N_OP; ++i) {
		if (u < g_cum[i]) {
			return i;
		}
	}
	return OP_READ;
}

static uint64_t
pick_key(wl_rng_t* r)
{
	if (g_zipfian) {
		return zipf_next(&g_zipf, r);
	}
	return wl_rand_range(r, 0, g_records - 1);
}

static void*
worker(void* arg)
{
	thr_t*		c = (thr_t*) arg;
	uint64_t	i;

	WL_OK(ib_cursor_open_table(YCSB_TABLE, NULL, &c->crsr));
	c->key_tpl = ib_clust_search_tuple_create(c->crsr);
	c->row_tpl = ib_clust_read_tuple_create(c->crsr);
	c->wr_tpl = ib_clust_read_tuple_create(c->crsr);
	c->fieldbuf = (char*) malloc((size_t) g_fieldlen);
	assert(c->key_tpl && c->row_tpl && c->wr_tpl && c->fieldbuf);

	for (i = 0; g_seconds > 0 || i < c->ops; ++i) {
		int		phase = __atomic_load_n(&g_phase,
							__ATOMIC_RELAXED);
		int		op = pick_op(&c->rng);
		uint64_t	key;
		uint64_t	aux = 0;
		int		is_write;
		op_fn		fn;
		double		t0, t1;

		if (phase == STOP) {
			break;
		}
		switch (op) {
		case OP_READ:
			fn = op_read; is_write = 0;
			key = pick_key(&c->rng);
			break;
		case OP_UPDATE:
			fn = op_update; is_write = 1;
			key = pick_key(&c->rng);
			break;
		case OP_RMW:
			fn = op_update; is_write = 1;
			key = pick_key(&c->rng);
			break;
		case OP_INSERT:
			fn = op_insert; is_write = 1;
			key = g_records + __atomic_fetch_add(
				&g_insert_counter, 1, __ATOMIC_RELAXED);
			break;
		case OP_SCAN:
			fn = op_scan; is_write = 0;
			key = pick_key(&c->rng);
			aux = wl_rand_range(&c->rng, 1, 100);	/* scan len */
			break;
		default:
			fn = op_read; is_write = 0;
			key = pick_key(&c->rng);
			break;
		}

		t0 = wl_now();
		run_txn(c, is_write, fn, key, aux);
		t1 = wl_now();
		/* Only what began and ended while it was measured. */
		if (phase == MEASURE
		    && __atomic_load_n(&g_phase, __ATOMIC_RELAXED)
		       == MEASURE) {
			stats_record(&c->stats, op, t1 - t0);
		}
	}

	ib_tuple_delete(c->key_tpl);
	ib_tuple_delete(c->row_tpl);
	ib_tuple_delete(c->wr_tpl);
	free(c->fieldbuf);
	WL_OK(ib_cursor_close(c->crsr));
	return NULL;
}

/* ------------------------------------------------------------------ */
/* Schema and load phase.                                              */
/* ------------------------------------------------------------------ */

static void
create_table(void)
{
	ib_tbl_sch_t	sch = NULL;
	ib_idx_sch_t	pk = NULL;
	ib_trx_t	trx;
	ib_id_t		tid = 0;
	char		name[32];
	int		f;

	WL_OK(ib_table_schema_create(YCSB_TABLE, &sch, IB_TBL_COMPACT, 0));
	WL_OK(ib_tbl_sch_add_u64_col(sch, "ykey"));
	for (f = 0; f < g_fields; ++f) {
		snprintf(name, sizeof(name), "field%d", f);
		WL_OK(ib_tbl_sch_add_varchar_col(sch, name, g_fieldlen));
	}
	WL_OK(ib_table_schema_add_index(sch, "PRIMARY", &pk));
	WL_OK(ib_index_schema_add_col(pk, "ykey", 0));
	WL_OK(ib_index_schema_set_clustered(pk));

	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, sch, &tid));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(sch);
}

static double
load_phase(void)
{
	const uint64_t	BATCH = 1000;
	ib_crsr_t	crsr = NULL;
	ib_tpl_t	tpl;
	char*		buf = (char*) malloc((size_t) g_fieldlen);
	wl_rng_t	r;
	uint64_t	base;
	double		start;

	assert(buf != NULL);
	wl_rng_seed(&r, 0x10ad5eedULL, 1);

	WL_OK(ib_cursor_open_table(YCSB_TABLE, NULL, &crsr));
	tpl = ib_clust_read_tuple_create(crsr);
	assert(tpl != NULL);

	start = wl_now();
	for (base = 0; base < g_records; base += BATCH) {
		uint64_t	end = base + BATCH;
		uint64_t	k;
		ib_trx_t	trx;

		if (end > g_records) {
			end = g_records;
		}
		trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
		ib_cursor_attach_trx(crsr, trx);
		WL_OK(ib_cursor_lock(crsr, IB_LOCK_IX));

		for (k = base; k < end; ++k) {
			int f;

			tpl = ib_tuple_clear(tpl);
			WL_OK(ib_tuple_write_u64(tpl, 0, (ib_u64_t) k));
			for (f = 0; f < g_fields; ++f) {
				fill_field(&r, buf, g_fieldlen);
				WL_OK(ib_col_set_value(
					tpl, (ib_ulint_t) (1 + f),
					buf, (ib_ulint_t) g_fieldlen));
			}
			WL_OK(ib_cursor_insert_row(crsr, tpl));
		}

		WL_OK(ib_cursor_reset(crsr));
		WL_OK(ib_trx_commit(trx));
	}

	ib_tuple_delete(tpl);
	WL_OK(ib_cursor_close(crsr));
	free(buf);
	return wl_now() - start;
}

/* ------------------------------------------------------------------ */
/* Reporting.                                                          */
/* ------------------------------------------------------------------ */

static double
hist_pct(uint64_t* hist, uint64_t count, double pct)
{
	uint64_t	target = (uint64_t) (pct * (double) count);
	uint64_t	cum = 0;
	int		b;

	if (count == 0) {
		return 0.0;
	}
	for (b = 0; b < HIST_BUCKETS; ++b) {
		cum += hist[b];
		if (cum >= target) {
			/* Upper edge of the bucket, in milliseconds. */
			return (double) (b + 1) * HIST_US / 1000.0;
		}
	}
	return (double) HIST_BUCKETS * HIST_US / 1000.0;
}

static void
report(stats_t* merged, double elapsed, double cpu)
{
	uint64_t	total = 0;
	int		i;

	for (i = 0; i < N_OP; ++i) {
		total += merged->count[i];
	}

	printf("\n==== YCSB results ====\n");
	printf("workload        : %c\n", g_workload);
	printf("distribution    : %s\n", g_zipfian ? "zipfian(0.99)" : "uniform");
	printf("records loaded  : %llu\n", (unsigned long long) g_records);
	printf("row size        : %d fields x %d bytes (~%d B)\n",
		g_fields, g_fieldlen, g_fields * g_fieldlen);
	printf("threads         : %d\n", g_threads);
	printf("total ops       : %llu\n", (unsigned long long) total);
	printf("elapsed         : %.3f s\n", elapsed);
	printf("throughput      : %.0f ops/sec\n",
		elapsed > 0 ? (double) total / elapsed : 0.0);
	printf("CPU time        : %.3f us/op\n",
		total ? cpu * 1e6 / (double) total : 0.0);
	printf("\n%-8s %12s %12s %12s %12s\n",
		"op", "count", "avg(ms)", "p99(ms)", "share%");
	for (i = 0; i < N_OP; ++i) {
		double avg_ms;
		double p99_ms;
		double share;

		if (merged->count[i] == 0) {
			continue;
		}
		avg_ms = merged->sum_lat[i] / (double) merged->count[i] * 1000.0;
		p99_ms = hist_pct(merged->hist[i], merged->count[i], 0.99);
		share = total ? 100.0 * (double) merged->count[i]
				/ (double) total : 0.0;
		printf("%-8s %12llu %12.3f %12.3f %12.1f\n",
			op_name[i], (unsigned long long) merged->count[i],
			avg_ms, p99_ms, share);
	}
	fflush(stdout);
}

/* ------------------------------------------------------------------ */
/* Workload presets and option parsing.                                */
/* ------------------------------------------------------------------ */

static void
set_workload_mix(char w)
{
	double p[N_OP];
	int i;
	double acc = 0.0;

	memset(p, 0, sizeof(p));
	switch (w) {
	case 'a': p[OP_READ] = 0.5;  p[OP_UPDATE] = 0.5;  break;
	case 'b': p[OP_READ] = 0.95; p[OP_UPDATE] = 0.05; break;
	case 'c': p[OP_READ] = 1.0;                       break;
	case 'd': p[OP_READ] = 0.95; p[OP_INSERT] = 0.05; break;
	case 'e': p[OP_SCAN] = 0.95; p[OP_INSERT] = 0.05; break;
	case 'f': p[OP_READ] = 0.5;  p[OP_RMW] = 0.5;     break;
	default:
		fprintf(stderr, "ycsb: unknown workload '%c'\n", w);
		exit(2);
	}
	for (i = 0; i < N_OP; ++i) {
		acc += p[i];
		g_cum[i] = acc;
	}
	/* Guard against FP drift so the last bucket catches u ~ 1.0. */
	g_cum[N_OP - 1] = 1.0001;
}

static int
want_arg(int argc, char** argv, int* ip, const char* flag, const char** val)
{
	if (strcmp(argv[*ip], flag) == 0) {
		if (*ip + 1 >= argc) {
			fprintf(stderr, "ycsb: %s needs a value\n", flag);
			exit(2);
		}
		*val = argv[++(*ip)];
		return 1;
	}
	return 0;
}

int
ycsb_run(const char* data_dir, int argc, char** argv)
{
	int		do_load = 1;
	int		do_run = 1;
	int		i;
	const char*	v;
	thr_t*		ctx;
	pthread_t*	tids;
	stats_t		merged;
	double		load_secs = 0.0;
	double		run_secs = 0.0;
	double run_cpu;

	/* Leading subcommand: load | run | both (default both). */
	i = 1;
	if (i < argc && argv[i][0] != '-') {
		if (strcmp(argv[i], "load") == 0) {
			do_run = 0; ++i;
		} else if (strcmp(argv[i], "run") == 0) {
			do_load = 0; ++i;
		} else if (strcmp(argv[i], "both") == 0) {
			++i;
		}
	}

	for (; i < argc; ++i) {
		if (want_arg(argc, argv, &i, "--records", &v)) {
			g_records = strtoull(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--ops", &v)) {
			g_ops = strtoull(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--seconds", &v)) {
			g_seconds = (int) strtol(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--warmup", &v)) {
			g_warmup = (int) strtol(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--threads", &v)) {
			g_threads = (int) strtol(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--workload", &v)) {
			g_workload = (char) tolower((unsigned char) v[0]);
		} else if (want_arg(argc, argv, &i, "--distribution", &v)) {
			g_zipfian = (strcmp(v, "uniform") != 0);
		} else if (want_arg(argc, argv, &i, "--fields", &v)) {
			g_fields = (int) strtol(v, NULL, 10);
		} else if (want_arg(argc, argv, &i, "--fieldlen", &v)) {
			g_fieldlen = (int) strtol(v, NULL, 10);
		} else {
			fprintf(stderr, "ycsb: unknown arg '%s'\n", argv[i]);
			return 2;
		}
	}

	if (g_records == 0 || g_threads < 1 || g_fields < 1 || g_fieldlen < 1) {
		fprintf(stderr, "ycsb: invalid configuration\n");
		return 2;
	}

	set_workload_mix(g_workload);

	printf("[ycsb] starting engine in %s\n", data_dir);
	printf("[ycsb] workload=%c dist=%s records=%llu ops=%llu threads=%d "
		"fields=%d fieldlen=%d\n",
		g_workload, g_zipfian ? "zipfian" : "uniform",
		(unsigned long long) g_records, (unsigned long long) g_ops,
		g_threads, g_fields, g_fieldlen);

	wl_startup(data_dir);
	wl_create_database(YCSB_DB);

	if (do_load) {
		create_table();
		printf("[ycsb] loading %llu rows...\n",
			(unsigned long long) g_records);
		load_secs = load_phase();
		printf("[ycsb] load done in %.3f s (%.0f rows/sec)\n",
			load_secs,
			load_secs > 0 ? (double) g_records / load_secs : 0.0);
	}

	if (do_run) {
		/* Zipfian spans the loaded key space [0, records). */
		zipf_init(&g_zipf, g_records, 0.99);

		ctx = (thr_t*) calloc((size_t) g_threads, sizeof(thr_t));
		tids = (pthread_t*) calloc((size_t) g_threads, sizeof(pthread_t));
		assert(ctx != NULL && tids != NULL);

		for (i = 0; i < g_threads; ++i) {
			ctx[i].tid = i;
			ctx[i].ops = g_ops / (uint64_t) g_threads;
			if ((uint64_t) i < g_ops % (uint64_t) g_threads) {
				ctx[i].ops += 1;
			}
			wl_rng_seed(&ctx[i].rng, 0x59C5B0000ULL + (uint64_t) i,
				    (uint64_t) i * 2 + 1);
			stats_init(&ctx[i].stats);
		}

		if (g_seconds > 0) {
			g_phase = WARM_UP;
			printf("[ycsb] running %d threads for %d s, after a "
				"warm-up of %d s...\n",
				g_threads, g_seconds, g_warmup);
		} else {
			printf("[ycsb] running %llu ops across %d threads...\n",
				(unsigned long long) g_ops, g_threads);
		}

		run_secs = wl_now();
		run_cpu = wl_cpu();
		for (i = 0; i < g_threads; ++i) {
			int rc = pthread_create(&tids[i], NULL, worker,
						&ctx[i]);
			assert(rc == 0);
		}
		if (g_seconds > 0) {
			sleep((unsigned) g_warmup);
			run_secs = wl_now();
			run_cpu = wl_cpu();
			__atomic_store_n(&g_phase, MEASURE, __ATOMIC_RELAXED);
			sleep((unsigned) g_seconds);
			__atomic_store_n(&g_phase, STOP, __ATOMIC_RELAXED);
			run_secs = wl_now() - run_secs;
			run_cpu = wl_cpu() - run_cpu;
		}
		for (i = 0; i < g_threads; ++i) {
			pthread_join(tids[i], NULL);
		}
		if (g_seconds <= 0) {
			run_secs = wl_now() - run_secs;
			run_cpu = wl_cpu() - run_cpu;
		}

		/* Merge per-thread stats. */
		stats_init(&merged);
		for (i = 0; i < g_threads; ++i) {
			int o;
			for (o = 0; o < N_OP; ++o) {
				int b;
				merged.count[o] += ctx[i].stats.count[o];
				merged.sum_lat[o] += ctx[i].stats.sum_lat[o];
				for (b = 0; b < HIST_BUCKETS; ++b) {
					merged.hist[o][b] +=
						ctx[i].stats.hist[o][b];
				}
			}
		}

		report(&merged, run_secs, run_cpu);

		for (i = 0; i < g_threads; ++i) {
			int o;
			for (o = 0; o < N_OP; ++o) {
				free(ctx[i].stats.hist[o]);
			}
		}
		for (i = 0; i < N_OP; ++i) {
			free(merged.hist[i]);
		}
		free(ctx);
		free(tids);
	}

	wl_shutdown();
	printf("[ycsb] done\n");
	return 0;
}
