/*
 * workload.h: shared helpers for the C workload drivers (ycsb.c, tpcc.c)
 * written against this project's innodb.h and linked with libinnodb (the
 * innodb-capi crate). Header-only; every helper is `static` so each driver
 * translation unit gets its own copy.
 *
 * Provides: engine startup/shutdown with benchmark-friendly config, a
 * monotonic timer, environment helpers and a small splittable PCG32 PRNG.
 * Workload-specific distributions (YCSB Zipfian, TPC-C NURand) live in the
 * drivers.
 */

#ifndef WORKLOAD_H
#define WORKLOAD_H

#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <dirent.h>

#include "innodb.h"

/* ------------------------------------------------------------------ */
/* Error checking.                                                     */
/* ------------------------------------------------------------------ */

/* Abort with context if `expr` does not evaluate to DB_SUCCESS. */
#define WL_OK(expr)                                                      \
	do {                                                             \
		ib_err_t _e = (expr);                                    \
		if (_e != DB_SUCCESS) {                                  \
			fprintf(stderr, "%s:%d: %s -> %s\n", __FILE__,   \
				__LINE__, #expr, ib_strerror(_e));       \
			abort();                                         \
		}                                                        \
	} while (0)

/* Abort unless `expr` evaluates to `want`. */
#define WL_EXPECT(expr, want)                                            \
	do {                                                             \
		ib_err_t _e = (expr);                                    \
		if (_e != (want)) {                                      \
			fprintf(stderr, "%s:%d: %s -> %s (wanted %s)\n", \
				__FILE__, __LINE__, #expr,               \
				ib_strerror(_e), ib_strerror(want));     \
			abort();                                         \
		}                                                        \
	} while (0)

/* ------------------------------------------------------------------ */
/* Timing.                                                             */
/* ------------------------------------------------------------------ */

/* Monotonic wall-clock seconds. */
static double
wl_now(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double) ts.tv_sec + (double) ts.tv_nsec * 1e-9;
}

/* CPU time of the whole process in seconds. */
static double
wl_cpu(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &ts);
	return (double) ts.tv_sec + (double) ts.tv_nsec * 1e-9;
}

/* ------------------------------------------------------------------ */
/* Environment.                                                        */
/* ------------------------------------------------------------------ */

static long
wl_env_long(const char* name, long dflt)
{
	const char* v = getenv(name);
	if (v == NULL || *v == '\0') {
		return dflt;
	}
	return strtol(v, NULL, 10);
}

/* ------------------------------------------------------------------ */
/* PCG32 PRNG (O'Neill 2014). One per thread; no shared state.         */
/* ------------------------------------------------------------------ */

typedef struct {
	uint64_t state;
	uint64_t inc;
} wl_rng_t;

static uint32_t
wl_rng_u32(wl_rng_t* r)
{
	uint64_t old = r->state;
	r->state = old * 6364136223846793005ULL + r->inc;
	uint32_t xorshifted = (uint32_t) (((old >> 18u) ^ old) >> 27u);
	uint32_t rot = (uint32_t) (old >> 59u);
	return (xorshifted >> rot) | (xorshifted << ((0u - rot) & 31u));
}

static void
wl_rng_seed(wl_rng_t* r, uint64_t seed, uint64_t seq)
{
	r->state = 0u;
	r->inc = (seq << 1u) | 1u;
	(void) wl_rng_u32(r);
	r->state += seed;
	(void) wl_rng_u32(r);
}

static uint64_t
wl_rng_u64(wl_rng_t* r)
{
	return ((uint64_t) wl_rng_u32(r) << 32) | (uint64_t) wl_rng_u32(r);
}

/* Uniform integer in [lo, hi] inclusive. */
static uint64_t
wl_rand_range(wl_rng_t* r, uint64_t lo, uint64_t hi)
{
	if (hi <= lo) {
		return lo;
	}
	return lo + wl_rng_u64(r) % (hi - lo + 1u);
}

/* Uniform double in [0, 1). */
static double
wl_rand_double(wl_rng_t* r)
{
	return (double) wl_rng_u32(r) / 4294967296.0;
}

/* ------------------------------------------------------------------ */
/* Engine lifecycle.                                                   */
/* ------------------------------------------------------------------ */

/*
 * Print which I/O backend really runs. Without io_uring in the kernel, or
 * the right to use it, the engine takes "std". Only the ring has this thread.
 */
static void
wl_print_backend(void)
{
	const char*	name = "std";
	DIR*		dir = opendir("/proc/self/task");
	struct dirent*	task;

	while (dir != NULL && (task = readdir(dir)) != NULL) {
		char	path[300];
		char	comm[32] = "";
		FILE*	f;

		snprintf(path, sizeof(path), "/proc/self/task/%s/comm",
			 task->d_name);
		f = fopen(path, "r");
		if (f != NULL) {
			if (fgets(comm, sizeof(comm), f) != NULL
			    && strcmp(comm, "innodb-uring\n") == 0) {
				name = "io_uring";
			}
			fclose(f);
		}
	}
	if (dir != NULL) {
		closedir(dir);
	}
	printf("I/O backend: %s\n", name);
}

/*
 * Start the engine with its data and log files under `data_dir` (a path
 * ending in '/'). Tunables, from the environment:
 *   WL_BUFFER_POOL_MB       buffer pool size in MiB     (default 256)
 *   WL_LOG_FILE_MB          redo log file size in MiB   (default 64)
 *   WL_FLUSH_LOG_AT_COMMIT  0/1/2, as InnoDB            (default 1)
 *   WL_FLUSH_METHOD         the setting flush_method    (default fsync)
 */
static void
wl_startup(const char* data_dir)
{
	ib_ulint_t	bp;
	ib_ulint_t	lf;
	unsigned long	flush;
	const char*	method = getenv("WL_FLUSH_METHOD");

	WL_OK(ib_init());

	WL_OK(ib_cfg_set_text("data_home_dir", data_dir));
	WL_OK(ib_cfg_set_text("log_group_home_dir", data_dir));
	WL_OK(ib_cfg_set_text("flush_method",
			      method && *method ? method : "fsync"));

	bp = (ib_ulint_t) wl_env_long("WL_BUFFER_POOL_MB", 256) * 1024 * 1024;
	WL_OK(ib_cfg_set_int("buffer_pool_size", bp));

	lf = (ib_ulint_t) wl_env_long("WL_LOG_FILE_MB", 64) * 1024 * 1024;
	WL_OK(ib_cfg_set_int("log_file_size", lf));

	flush = (unsigned long) wl_env_long("WL_FLUSH_LOG_AT_COMMIT", 1);
	WL_OK(ib_cfg_set_int("flush_log_at_trx_commit", flush));

	WL_OK(ib_startup("barracuda"));
	wl_print_backend();
}

static void
wl_shutdown(void)
{
	WL_OK(ib_shutdown(IB_SHUTDOWN_NORMAL));
}

/* Create a database sub-directory; a no-op if it already exists. */
static void
wl_create_database(const char* db)
{
	(void) ib_database_create(db);
}

#endif /* WORKLOAD_H */
