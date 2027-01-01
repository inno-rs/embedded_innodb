/* ib_perf1 calls this instead of time(), once at the start and once at the end
of the insert, the copy and the join of each thread. time() only has whole
seconds. The last call ends the program, because 1.0.6 takes five seconds to
shut down. round.py starts it with the number of threads in PERF1_THREADS. */
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

time_t perf1_time(time_t *unused)
{
	static const char *const parts[] = {"insert", "copy", "join"};
	static atomic_int ended;
	static __thread int calls;
	static __thread double from;
	struct timespec t;
	double now;

	clock_gettime(CLOCK_MONOTONIC, &t);
	now = t.tv_sec + t.tv_nsec * 1e-9;
	if (calls++ % 2 == 0) {
		from = now;
	} else {
		fprintf(stderr, "PART %s %.6f %.6f\n",
			parts[(calls / 2 - 1) % 3], from, now);
		if (atomic_fetch_add(&ended, 1) + 1
		    == 3 * atoi(getenv("PERF1_THREADS"))) {
			_exit(0);
		}
	}
	return 0;
}
