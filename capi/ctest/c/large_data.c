/*
 * large_data.c: one case of the comparison with data that is larger than the
 * buffer pool, for `benches/large_data.py`. The same source is linked against
 * the original 1.0.6 library and against ours.
 *
 *   large_data DIR/ CASE [name=value ...]
 *
 * The names are those of the numbers in `par` below, and settings of the
 * engine with `set.` before them, such as `set.read_io_threads=16`.
 *
 * Each table has the columns id (primary key), k (random), n (a counter of
 * updates) and pad. Row i of the first `rows` ones has the id 2 * i, so that
 * new rows with odd ids fit in between.
 *
 *   seq  filled in the order of the ids
 *   rnd  filled in random order
 *   idx  filled in the order of the ids, with a secondary index on k
 *
 * Cases:
 *   fill    creates and fills the three tables
 *   scan    reads all rows of `table` in the order of the ids
 *   by_k    reads `ops` whole rows of idx in the order of k
 *   read    reads `ops` rows of seq with random ids, each in a transaction
 *   rising  inserts `ops` rows behind the last one of seq
 *   random  inserts `ops` rows with random odd ids into rnd
 *   mix     half reads, and half updates that add 1 to n, of random rows of seq
 *
 * All do a fixed number of operations, which only depend on the numbers in
 * `par`. So the rows and the checksums of both libraries must be the same.
 * `from` is the number of rows that earlier runs of `rising` or `random` have
 * inserted.
 *
 * The result is one line of JSON after the word RESULT.
 */

#include <sys/resource.h>

#include "workload.h"

/* ------------------------------------------------------------------ */
/* Parameters.                                                         */
/* ------------------------------------------------------------------ */

static struct {
	const char*	name;
	uint64_t	value;
} par[] = {
	{"rows", 100000},	/* of each table after `fill` */
	{"pad", 950},		/* bytes */
	{"ops", 10000},
	{"threads", 1},
	{"batch", 100},		/* rows in a transaction that inserts */
	{"from", 0},
	{"seed", 1},
	{"table", 0}		/* 0: seq, 1: rnd, 2: idx */
};

enum { ROWS, PAD, OPS, THREADS, BATCH, FROM, SEED, TABLE, N_PAR };

#define P(x)	(par[x].value)

static const char* const tables[] = {"big/seq", "big/rnd", "big/idx"};

/* ------------------------------------------------------------------ */
/* Rows.                                                               */
/* ------------------------------------------------------------------ */

#define MAX_PAD	8000

static uint64_t
mix64(uint64_t x)
{
	x += 0x9e3779b97f4a7c15ULL;
	x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
	x = (x ^ (x >> 27)) * 0x94d049bb133111ebULL;
	return x ^ (x >> 31);
}

/* A random permutation of [0, n): a Feistel network over the next power of
four, repeated until the result is below n. */
static uint64_t
permute(uint64_t i, uint64_t n, uint64_t key)
{
	int		half = 1;
	uint64_t	mask;

	while ((1ULL << (2 * half)) < n) {
		++half;
	}
	mask = (1ULL << half) - 1;
	do {
		uint64_t	l = i >> half;
		uint64_t	r = i & mask;
		int		round;

		for (round = 0; round < 4; ++round) {
			uint64_t t = l ^ (mix64(r + key + round * 7919) & mask);
			l = r;
			r = t;
		}
		i = (l << half) | r;
	} while (i >= n);
	return i;
}

typedef struct {
	uint64_t	rows;
	uint64_t	sum;
} sum_t;

/* What a row adds to the checksum, in any order. */
static uint64_t
row_sum(uint64_t id, uint32_t k, uint32_t n, const char* pad, uint64_t len)
{
	uint64_t	sum = mix64(id) + mix64(k + (1ULL << 40)) + n;
	uint64_t	word;
	uint64_t	i;

	for (i = 0; i + 8 <= len; i += 8) {
		memcpy(&word, pad + i, 8);
		sum = (sum << 7 | sum >> 57) ^ word;
	}
	return sum;
}

typedef struct {
	ib_crsr_t	crsr;
	ib_tpl_t	key;
	ib_tpl_t	row;
	ib_tpl_t	new_row;
	char		pad[MAX_PAD + 8];
} cur_t;

static void
open_cursor(cur_t* c, int table)
{
	WL_OK(ib_cursor_open_table(tables[table], NULL, &c->crsr));
	c->key = ib_clust_search_tuple_create(c->crsr);
	c->row = ib_clust_read_tuple_create(c->crsr);
	c->new_row = ib_clust_read_tuple_create(c->crsr);
	assert(c->key && c->row && c->new_row);
}

static void
close_cursor(cur_t* c)
{
	ib_tuple_delete(c->key);
	ib_tuple_delete(c->row);
	ib_tuple_delete(c->new_row);
	WL_OK(ib_cursor_close(c->crsr));
}

static void
insert(cur_t* c, uint64_t id)
{
	uint64_t	word;
	uint64_t	i;

	for (i = 0; i < P(PAD); i += 8) {
		word = mix64(id * 1000 + i);
		memcpy(c->pad + i, &word, 8);
	}
	c->new_row = ib_tuple_clear(c->new_row);
	WL_OK(ib_tuple_write_u64(c->new_row, 0, id));
	/* Unique for the rows of `fill`. */
	WL_OK(ib_tuple_write_u32(c->new_row, 1,
		(ib_u32_t) (id % 2 == 0 && id / 2 < P(ROWS)
			    ? permute(id / 2, P(ROWS), 77) : mix64(id))));
	WL_OK(ib_tuple_write_u32(c->new_row, 2, 0));
	WL_OK(ib_col_set_value(c->new_row, 3, c->pad, P(PAD)));
	WL_OK(ib_cursor_insert_row(c->crsr, c->new_row));
}

/* Reads the row at the cursor `at`, adds it to `s`, and returns its id. */
static uint64_t
read_row(cur_t* c, ib_crsr_t at, sum_t* s, uint32_t* k, uint32_t* n)
{
	ib_u64_t	id;

	c->row = ib_tuple_clear(c->row);
	WL_OK(ib_cursor_read_row(at, c->row));
	WL_OK(ib_tuple_read_u64(c->row, 0, &id));
	WL_OK(ib_tuple_read_u32(c->row, 1, k));
	WL_OK(ib_tuple_read_u32(c->row, 2, n));
	s->rows++;
	s->sum += row_sum(id, *k, *n, ib_col_get_value(c->row, 3),
			  ib_col_get_len(c->row, 3));
	return id;
}

/* ------------------------------------------------------------------ */
/* Times of single operations, with 32 steps for each power of two.    */
/* ------------------------------------------------------------------ */

#define N_BUCKETS	(64 * 32)

static int
bucket_of(uint64_t ns)
{
	int	log = 63 - __builtin_clzll(ns | 32);

	return (log - 5) * 32 + (int) (ns >> (log - 5));
}

/* The lower bound of a bucket in microseconds. */
static double
bucket_us(int b)
{
	int	log = b < 64 ? 0 : b / 32 - 1;

	return (double) (((uint64_t) (b - log * 32)) << log) / 1000;
}

/* ------------------------------------------------------------------ */
/* Work of the threads.                                                */
/* ------------------------------------------------------------------ */

typedef struct {
	pthread_t	thread;
	uint64_t	no;
	void		(*work)(void*);
	int		table;
	sum_t		found;
	uint64_t	n_retries;
	uint64_t	hist[N_BUCKETS];
} thr_t;

static uint64_t	g_next;		/* the next batch */
static int	g_random;	/* the order of the inserts */
static uint64_t	g_first;	/* `fill`: rows of the table itself */

static void
note_time(thr_t* t, double start)
{
	t->hist[bucket_of((uint64_t) ((wl_now() - start) * 1e9))]++;
}

/* Inserts rows, `batch` in a transaction. */
static void
insert_work(void* arg)
{
	thr_t*		t = arg;
	cur_t		c;

	open_cursor(&c, t->table);
	for (;;) {
		uint64_t	i = __atomic_fetch_add(&g_next, P(BATCH),
						       __ATOMIC_RELAXED);
		uint64_t	end = i + P(BATCH);
		ib_trx_t	trx;

		if (i >= P(OPS)) {
			break;
		}
		if (end > P(OPS)) {
			end = P(OPS);
		}
		trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
		ib_cursor_attach_trx(c.crsr, trx);
		WL_OK(ib_cursor_lock(c.crsr, IB_LOCK_IX));
		for (; i < end; ++i) {
			uint64_t	no = P(FROM) + i;
			double		start = wl_now();

			if (g_first) {
				no = g_random ? permute(i, P(ROWS), 5) : i;
				insert(&c, 2 * no);
			} else if (g_random) {
				insert(&c, 2 * permute(no, P(ROWS), 9) + 1);
			} else {
				insert(&c, 2 * (P(ROWS) + no));
			}
			note_time(t, start);
			t->found.rows++;
		}
		WL_OK(ib_cursor_reset(c.crsr));
		WL_OK(ib_trx_commit(trx));
	}
	close_cursor(&c);
}

#define RETRYABLE(e)							\
	((e) == DB_LOCK_WAIT || (e) == DB_DEADLOCK			\
	 || (e) == DB_LOCK_WAIT_TIMEOUT)

/* Reads or updates the row with `id` in a transaction of its own. */
static ib_err_t
one_row(cur_t* c, uint64_t id, int updates, sum_t* s)
{
	ib_trx_t	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	sum_t		found = {0, 0};
	uint32_t	k;
	uint32_t	n;
	int		cmp = 1;
	ib_err_t	err;

	ib_cursor_attach_trx(c->crsr, trx);
	WL_OK(ib_cursor_set_lock_mode(c->crsr,
				      updates ? IB_LOCK_X : IB_LOCK_NONE));
	if (updates) {
		err = ib_cursor_lock(c->crsr, IB_LOCK_IX);
		if (err != DB_SUCCESS) {
			goto failed;
		}
	}
	c->key = ib_tuple_clear(c->key);
	WL_OK(ib_tuple_write_u64(c->key, 0, id));
	err = ib_cursor_moveto(c->crsr, c->key, IB_CUR_GE, &cmp);
	if (err != DB_SUCCESS) {
		goto failed;
	}
	if (cmp != 0 || read_row(c, c->crsr, &found, &k, &n) != id) {
		fprintf(stderr, "the row %llu is missing\n",
			(unsigned long long) id);
		abort();
	}
	if (updates) {
		c->new_row = ib_tuple_clear(c->new_row);
		WL_OK(ib_tuple_copy(c->new_row, c->row));
		WL_OK(ib_tuple_write_u32(c->new_row, 2, n + 1));
		err = ib_cursor_update_row(c->crsr, c->row, c->new_row);
		if (err != DB_SUCCESS) {
			goto failed;
		}
	}
	WL_OK(ib_cursor_reset(c->crsr));
	WL_OK(ib_trx_commit(trx));
	s->rows++;
	/* How often another thread has updated the row before is chance. */
	s->sum += updates ? mix64(id) : found.sum;
	return DB_SUCCESS;

failed:
	if (!RETRYABLE(err)) {
		WL_OK(err);
	}
	WL_OK(ib_cursor_reset(c->crsr));
	WL_OK(ib_trx_rollback(trx));
	return err;
}

static int	g_updates;	/* `mix` */

/* Reads or updates random rows. */
static void
rows_work(void* arg)
{
	thr_t*		t = arg;
	uint64_t	ops = P(OPS) / P(THREADS);
	uint64_t	i;
	wl_rng_t	rng;
	cur_t		c;
	sum_t		ignored = {0, 0};

	wl_rng_seed(&rng, P(SEED), t->no + 1);
	open_cursor(&c, t->table);
	for (i = 0; i < ops; ++i) {
		uint64_t	id = 2 * wl_rand_range(&rng, 0, P(ROWS) - 1);
		int		updates = g_updates && wl_rng_u32(&rng) % 2;
		double		start = wl_now();

		/* The rows that `mix` reads may have been updated. */
		while (one_row(&c, id, updates,
			       g_updates && !updates ? &ignored : &t->found)
		       != DB_SUCCESS) {
			t->n_retries++;
		}
		note_time(t, start);
	}
	t->found.rows += ignored.rows;
	close_cursor(&c);
}

/* Reads a whole table by its primary key, or `ops` rows of idx by k. */
static int	g_by_k;

static void
scan_work(void* arg)
{
	thr_t*		t = arg;
	cur_t		c;
	ib_crsr_t	at;
	ib_trx_t	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	uint64_t	last = 0;
	ib_err_t	err;

	open_cursor(&c, t->table);
	at = c.crsr;
	ib_cursor_attach_trx(c.crsr, trx);
	if (g_by_k) {
		WL_OK(ib_cursor_open_index_using_name(c.crsr, "by_k", &at));
		ib_cursor_set_cluster_access(at);
	}
	for (err = ib_cursor_first(at); err == DB_SUCCESS;
	     err = ib_cursor_next(at)) {
		uint32_t	k;
		uint32_t	n;
		uint64_t	key = read_row(&c, at, &t->found, &k, &n);

		key = g_by_k ? k : key;
		if (t->found.rows > 1 && key <= last) {
			fprintf(stderr, "wrong order after %llu rows\n",
				(unsigned long long) t->found.rows);
			abort();
		}
		last = key;
		if (g_by_k && t->found.rows == P(OPS)) {
			break;
		}
	}
	if (err != DB_END_OF_INDEX) {
		WL_OK(err);
	}
	if (g_by_k) {
		WL_OK(ib_cursor_close(at));
	}
	WL_OK(ib_cursor_reset(c.crsr));
	WL_OK(ib_trx_commit(trx));
	close_cursor(&c);
}

/* ------------------------------------------------------------------ */
/* Running and reporting.                                              */
/* ------------------------------------------------------------------ */

static void*
thread_main(void* arg)
{
	((thr_t*) arg)->work(arg);
	return NULL;
}

/* The largest amount of memory that the process has had, in MB. */
static double
max_rss_mb(void)
{
	struct rusage	u;

	getrusage(RUSAGE_SELF, &u);
	return (double) u.ru_maxrss / 1024;
}

typedef struct {
	double	secs, cpu;
} used_t;

static used_t
used(void)
{
	used_t	u = {wl_now(), wl_cpu()};
	return u;
}

/* Runs `work` in `threads` threads, and prints the result. The engine is shut
down after `last`, as the pages that are still dirty belong to the case. */
static void
run(const char* name, int table, void (*work)(void*), uint64_t threads,
    int last)
{
	thr_t*		thr = calloc(threads, sizeof(*thr));
	sum_t		all = {0, 0};
	uint64_t	retries = 0;
	uint64_t	hist[N_BUCKETS] = {0};
	uint64_t	n = 0;
	uint64_t	seen = 0;
	double		p50 = 0, p99 = 0, p999 = 0;
	used_t		a, b, c;
	uint64_t	i;
	int		j;

	g_next = 0;
	a = used();
	for (i = 0; i < threads; ++i) {
		thr[i].no = i;
		thr[i].work = work;
		thr[i].table = table;
		assert(!pthread_create(&thr[i].thread, NULL, thread_main,
				       &thr[i]));
	}
	for (i = 0; i < threads; ++i) {
		assert(!pthread_join(thr[i].thread, NULL));
		all.rows += thr[i].found.rows;
		all.sum += thr[i].found.sum;
		retries += thr[i].n_retries;
		for (j = 0; j < N_BUCKETS; ++j) {
			hist[j] += thr[i].hist[j];
			n += thr[i].hist[j];
		}
	}
	b = used();
	if (last) {
		wl_shutdown();
	}
	c = used();
	for (j = 0; j < N_BUCKETS; ++j) {
		uint64_t	next = seen + hist[j];

#define AT(p, x) if (seen <= (p) * n && next > (p) * n) x = bucket_us(j)
		AT(0.5, p50);
		AT(0.99, p99);
		AT(0.999, p999);
		seen = next;
	}
	printf("RESULT {\"case\": \"%s\", \"table\": \"%s\", \"threads\": %llu,"
	       " \"rows\": %llu, \"sum\": \"%016llx\", \"retries\": %llu,"
	       " \"secs\": %.4f, \"cpu_s\": %.3f, \"shutdown_s\": %.3f,"
	       " \"p50_us\": %.1f,"
	       " \"p99_us\": %.1f, \"p999_us\": %.1f, \"rss_mb\": %.0f}\n",
	       name, tables[table] + 4, (unsigned long long) threads,
	       (unsigned long long) all.rows, (unsigned long long) all.sum,
	       (unsigned long long) retries, b.secs - a.secs, b.cpu - a.cpu,
	       c.secs - b.secs, p50, p99, p999,
	       max_rss_mb());
	fflush(stdout);
	free(thr);
}

static void
create_table(int table)
{
	ib_tbl_sch_t	sch = NULL;
	ib_idx_sch_t	idx = NULL;
	ib_trx_t	trx = ib_trx_begin(IB_TRX_REPEATABLE_READ);
	ib_id_t		id = 0;

	WL_OK(ib_table_schema_create(tables[table], &sch, IB_TBL_COMPACT, 0));
	WL_OK(ib_table_schema_add_col(sch, "id", IB_INT,
				      IB_COL_UNSIGNED | IB_COL_NOT_NULL, 0, 8));
	WL_OK(ib_table_schema_add_col(sch, "k", IB_INT,
				      IB_COL_UNSIGNED | IB_COL_NOT_NULL, 0, 4));
	WL_OK(ib_table_schema_add_col(sch, "n", IB_INT,
				      IB_COL_UNSIGNED | IB_COL_NOT_NULL, 0, 4));
	WL_OK(ib_table_schema_add_col(sch, "pad", IB_VARCHAR, IB_COL_NONE, 0,
				      MAX_PAD));
	WL_OK(ib_table_schema_add_index(sch, "PRIMARY", &idx));
	WL_OK(ib_index_schema_add_col(idx, "id", 0));
	WL_OK(ib_index_schema_set_clustered(idx));
	if (table == 2) {
		WL_OK(ib_table_schema_add_index(sch, "by_k", &idx));
		WL_OK(ib_index_schema_add_col(idx, "k", 0));
	}
	WL_OK(ib_schema_lock_exclusive(trx));
	WL_OK(ib_table_create(trx, sch, &id));
	WL_OK(ib_trx_commit(trx));
	ib_table_schema_delete(sch);
}

/* Sets `name` of the engine to `value`, whatever its type is. */
static void
set(const char* name, const char* value)
{
	ib_cfg_type_t	type;

	WL_OK(ib_cfg_var_get_type(name, &type));
	if (type == IB_CFG_TEXT) {
		WL_OK(ib_cfg_set_text(name, value));
	} else if (type == IB_CFG_IBOOL) {
		WL_OK(ib_cfg_set(name, (ib_bool_t) (strcmp(value, "0") != 0)));
	} else {
		WL_OK(ib_cfg_set_int(name,
				     (ib_ulint_t) strtoull(value, NULL, 10)));
	}
}

/* Prints all settings that are numbers or texts, for the report. */
static void
print_settings(void)
{
	const char**	names;
	ib_u32_t	n;
	ib_u32_t	i;

	WL_OK(ib_cfg_get_all(&names, &n));
	printf("SETTINGS {");
	for (i = 0; i < n; ++i) {
		ib_cfg_type_t	type;
		union { const char* s; ib_ulint_t i; } v = {0};
		const char*	comma = i ? ", " : "";

		WL_OK(ib_cfg_var_get_type(names[i], &type));
		if (type == IB_CFG_CB || strcmp(names[i], "version") == 0
		    || ib_cfg_get(names[i], &v) != DB_SUCCESS) {
			printf("%s\"%s\": null", comma, names[i]);
		} else if (type == IB_CFG_TEXT) {
			printf("%s\"%s\": \"%s\"", comma, names[i],
			       v.s ? v.s : "");
		} else {
			printf("%s\"%s\": %lu", comma, names[i], v.i);
		}
	}
	printf("}\n");
	free(names);
}

int
main(int argc, char** argv)
{
	const char*	what;
	int		i;
	int		j;

	if (argc < 3) {
		fprintf(stderr, "large_data DIR/ CASE [name=value ...]\n");
		return 2;
	}
	what = argv[2];
	WL_OK(ib_init());
	set("data_home_dir", argv[1]);
	set("log_group_home_dir", argv[1]);
	for (i = 3; i < argc; ++i) {
		char*	value = strchr(argv[i], '=');

		if (value == NULL) {
			fprintf(stderr, "%s has no value\n", argv[i]);
			return 2;
		}
		*value++ = '\0';
		if (strncmp(argv[i], "set.", 4) == 0) {
			set(argv[i] + 4, value);
			continue;
		}
		for (j = 0; j < N_PAR && strcmp(argv[i], par[j].name); ++j) {
		}
		if (j == N_PAR) {
			fprintf(stderr, "unknown: %s\n", argv[i]);
			return 2;
		}
		P(j) = strtoull(value, NULL, 10);
	}
	assert(P(PAD) <= MAX_PAD && P(TABLE) < 3 && P(THREADS) > 0);
	/* `random` can't insert more rows than there are gaps. */
	assert(strcmp(what, "random") || P(FROM) + P(OPS) <= P(ROWS));
	WL_OK(ib_startup("barracuda"));
	print_settings();

	if (strcmp(what, "fill") == 0) {
		assert(ib_database_create("big"));
		g_first = 1;
		P(OPS) = P(ROWS);
		for (i = 0; i < 3; ++i) {
			create_table(i);
			g_random = i == 1;
			/* Only the order of rnd is random anyway. */
			run("fill", i, insert_work, i == 1 ? P(THREADS) : 1,
			    i == 2);
		}
	} else if (strcmp(what, "scan") == 0) {
		run(what, (int) P(TABLE), scan_work, 1, 1);
	} else if (strcmp(what, "by_k") == 0) {
		g_by_k = 1;
		run(what, 2, scan_work, 1, 1);
	} else if (strcmp(what, "read") == 0 || strcmp(what, "mix") == 0) {
		g_updates = *what == 'm';
		run(what, 0, rows_work, P(THREADS), 1);
	} else if (strcmp(what, "rising") == 0) {
		run(what, 0, insert_work, P(THREADS), 1);
	} else if (strcmp(what, "random") == 0) {
		g_random = 1;
		run(what, 1, insert_work, P(THREADS), 1);
	} else {
		fprintf(stderr, "unknown case %s\n", what);
		return 2;
	}
	return 0;
}
