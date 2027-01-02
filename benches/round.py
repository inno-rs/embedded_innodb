#!/usr/bin/env python3
"""The round of benchmarks of issue #341: all steps, one after the other.

    python3 benches/round.py --disk DIR          # all but tables, for hours
    python3 benches/round.py --disk DIR --plan   # what would run, and how long
    python3 benches/round.py --steps calls,final # only these steps
    python3 benches/round.py --report            # the report of what is there
    python3 benches/round.py --tiny --disk DIR   # does the script still work?
    python3 benches/round.py --steps core --minutes 90 --go-on  # in parts

The machine must have nothing else to do: a run waits until other programs use
fewer than --calm CPUs, and is repeated if they used more meanwhile. --no-wait
switches that off.

An SSD has a calm and a slow state, and in the slow one all that a run shows is
the SSD. So before a run that uses the disk, the script also waits until the
disk is calm, looks at it during the run and after it, and repeats the run if
the disk became slow. The report says how often. See --calm-disk and the class
Disk.

Before all this, the script checks that it has everything it needs, and builds
all programs.

Everything is kept in --out (target/bench-round): the programs, a file with
one JSON object per measurement for each step, and report.md, whose tables can
go into book/reference/performance/log.md. A step that runs again replaces its
results. Data and log go to a new directory in --data, which is deleted at the
end. With /dev/shm, that and the buffer pools need about 20 GB of memory.

With --minutes, the script ends before that time is over, and --go-on goes on
with the results that are there. --build only builds the programs.

Each configuration runs once per round. The variants that are compared run
right after each other, in random order, and the differences are taken within
a round.

"Before" and "after" are two commits that differ only in the change. They are
built with the workload drivers of the working tree. Older versions of the C API
start a thread for every call. That is switched off, because it would take most
of the time.
"""

import argparse
import contextlib
import hashlib
import inspect
import io
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE / "split_cost"))
sys.dont_write_bytecode = True
import run as split_cost  # noqa: E402

# The sources of 1.0.6.
ORACLE = Path(os.environ.get("INNODB_ORACLE_SRC",
                             ROOT / "oracle/innodb-c/embedded_innodb"))

THREADS = [1, 2, 4, 8, 16, 32, 64]
DELETE_THREADS = [1, 8, 32]
DRIVERS = ["ycsb.c", "tpcc.c", "workload.h"]
# The kinds of points whose programs print lines `RESULT`: operations.rs, and
# key_formats.rs for the last one.
OPERATIONS = ("resize", "tables", "recovery", "insert", "keys", "past",
              "history")
# Steps that measure times and memory, and what the report says about them.
MEASURES = {
    "resize": "The operations are those that ran during a part of the time, "
              "and the 99th percentile and the longest are of these. A few "
              "operations have no percentile worth the name.",
    "tables": "`_s` are seconds and `_mb` MB of resident memory, with a "
              "buffer pool of 256 MB.",
    "recovery": "Milliseconds: more is slower. The difference is the median "
                "of the differences within a round.",
    "past": "Times of one thread, with everything in memory: a scan of all "
            "rows as they are now and as they were before their changes, and "
            "the opening of a view after many more commits. Each run has "
            "several, and the median of them counts.",
    "history": "Threads update random rows of 1 KB, each in a transaction. "
               "`longest_history` are undo logs that weren't purged yet.",
    "scan": "One thread scans a table by primary key, forwards, with rows of "
            "1 KB and everything in the buffer pool. Each other line changes "
            "one thing. `mb_s` are the bytes of the columns that the scan "
            "returned, and `pages_mb_s` those of its pages, without old "
            "versions. `cpu_ns` is the CPU time for each row. `view_s` is the "
            "longest scan, and so the age of its view. `others_s` are the "
            "operations of the other threads, and `alone_s` the same without "
            "the scan. `engine_cpus` are the CPUs that the engine's own tasks "
            "used. `disk_mb_s` is what really came from the disk.",
    "writes": "Each thread inserts rows of 1 KB, 100 in a transaction, "
              "without a sync at the commits. It is measured once the log has "
              "been nearly full for the first time. `insert_ms` are the times "
              "of single inserts. `pages_s` are pages written per second, and "
              "`cpu_us` is the CPU time of the process for each insert.",
    "ahead": "One thread scans a table with rows of 1 KB. `linear before` is "
             "the version in which linear read-ahead found no free frame in a "
             "full pool. The leaves of the "
             "table in random order aren't in the order of the keys in the "
             "file: `out_of_order` is the share of those whose next leaf is "
             "somewhere else. `scan_us` and `scan_us_p99` are the median and "
             "the 99th percentile of the times of short scans. `disk_mb`, "
             "`pool_mb`, `ahead_pages` and `unused_pages` are for each scan: "
             "what came from the disk, what the pool asked for, the pages "
             "that were read ahead, and those of them that left the pool "
             "without having been used. `others_s` are the reads of single "
             "rows of another table, and `alone_s` the same without the "
             "scan.",
    "io": "Files on the disk, and none in the page cache before a run. The "
          "base case has 8 threads or tasks, and each other line changes one "
          "thing. `reads_s` and `commits_s` are for each second, `_us` is "
          "the median of their times, and `_us_p99` the 99th percentile. "
          "`disk_kb` came from the disk for each read. `pages_s` are pages "
          "written by a checkpoint per second. `ops_s` are operations of YCSB "
          "per second, with the 99th percentiles of reads and updates in ms, "
          "and `tpmC` new orders of TPC-C per minute. "
          "`start_ms` is the time to start after a crash. `cpu_us` is the CPU "
          "time of the process for each operation, page or transaction, and "
          "`cpu_ms` that of the whole recovery. They have the threads of the "
          "kernel that work for the ring, but not what the kernel writes "
          "later on its own.",
    "keys": "One thread, with rows of 100 bytes beside the key. Everything is "
            "in the buffer pool, unless the line names a smaller one. Then "
            "the files are on the disk, and not in the page cache. `leaves` "
            "and `inner` are the pages of the index with the keys, after the "
            "rows were loaded. `reads_s` are reads of single entries by key, "
            "`scan_rows_s` the entries for each second in scans of the whole "
            "index, and `inserts_s` new rows, half as many as there were. "
            "`index` is a secondary index, and otherwise the keys are the "
            "primary key.",
}
# These need a real disk.
ON_DISK = ("fsync", "tables", "recovery", "scan", "ahead", "io",
           "writes", "keys")
# These only run if --steps names them: #486 is on hold, core takes hours, and
# the others are for single pages of the book (#828).
ON_HOLD = ("tables", "core", "readers", "past", "history", "builds", "pools")
# The report has the lowest and the highest value of these, too.
RANGES = ("core", "readers", "past", "history", "builds", "pools")
# Seconds that a run takes in addition to its warm-up and its measurement.
OVERHEAD = 4
# More of them: three probes of the disk, and for the large files of cold runs
# also the copy, and the disk that has to recover from it.
CALM, COLD = 2, 8
BUILD = 120
# MB/s, for the scans with a limit: about what an SSD with SATA can do.
DISK_LIMIT = 500
# Seconds to create a table, and to start with it later: a rough value from a
# busy machine.
PER_TABLE = 0.008

# The commits to compare: name, before, after.
HEADERS = ("page and log headers", "0089dc2", "a291ed7")
UNDO_HEADERS = ("undo page headers", "7376322", "46aef3b")
CALLS = ("finish dropped calls", "b3c4d3e", "8fae9f8")
FSYNC = ("fsync longer files", "8fae9f8", "58f4678")
READS = ("count running reads", "b44731a", "1af1780")
RECOVERY = ("recovery writes again", "784ab7e", "976d7d7")
RESIZE = ("a pool that can be resized", "676f87d7", "784ab7e")
ROOM = ("room in the log", "f0337fb0", "b5fee846")
# Linear read-ahead found no free frame in a full pool until this commit.
OLD_AHEAD = "2c986042"
WRITES = ("the margin of the log in batches", "c133835d", "27b6d0c8")
# None is the working tree, with all that has been merged since.
THREADS_750 = ("transactions, scans and tables", "dd435de9", None)
TURNS = ("turns of statements", "08490b85", "a2e784e3")
# The last version before the synchronous core (#1055).
OLD_CORE = "41e33249"
# Before a search of the clock ended with a full batch of changed pages.
SHRINK = ("the end of a search", "65144ea6", None)
HISTORY = ("purge without the segment's mutex", "2a62034d", None)

OLD_SPLIT = {"INNODB_PAGE_FORMAT": "prefix", "INNODB_PAGE_SPLIT": "old"}
NEW_SPLIT = {"INNODB_PAGE_FORMAT": "prefix", "INNODB_PAGE_SPLIT": "new"}


class Variant:
    """A program and its environment, as one column of a table."""

    def __init__(self, name, commit=None, env=None, c106=False, args=(),
                 profile="release", library=None):
        # How the C library is built that the C programs are linked with:
        # "release", "plain" or "profile". See build_library.
        self.library = library
        self.name, self.commit, self.env = name, commit, env or {}
        self.args = args  # added to those of the point
        self.c106 = c106  # the original library
        self.profile = profile  # only for the C interface


class Point:
    """One configuration, which each of the `variants` runs."""

    def __init__(self, kind, name, variants, threads, args=(), env=None,
                 data=None, disk=False, rounds=1000, memory=None, io=None,
                 cold=False):
        self.rounds = rounds  # at most
        # Limits for the process: MB of memory, and MB/s from the disk.
        self.memory, self.io = memory, io
        self.kind, self.name, self.variants = kind, name, variants
        self.threads = threads  # a number, or a list for split_cost
        self.args, self.env, self.disk = list(args), env or {}, disk
        self.data = data  # what the files depend on
        # Runs start without files in the page cache. All variants share the
        # files, whatever their settings.
        self.cold = cold


def pair(p):
    return [Variant("before", p[1]), Variant("after", p[2])]


def ycsb(workload, threads, variants, pool=1024, title="", data="ycsb"):
    return Point("ycsb", f"{title}{workload.upper()}", variants, threads,
                 ["--workload", workload],
                 {"WL_BUFFER_POOL_MB": str(pool)}, data)


def step_headers(a):
    """1. Typed page headers (#287)"""
    return ([ycsb(w, 1, pair(HEADERS), title="headers: ") for w in "abcdef"]
            + [ycsb(w, 1, pair(UNDO_HEADERS), title="undo headers: ")
               for w in "adf"])


def step_segments(a):
    """2. Rollback segments (#339)"""
    v = [Variant(f"{n} segment(s)", env={"INNODB_ROLLBACK_SEGMENTS": str(n)})
         for n in (1, 64)]
    return [ycsb(w, t, v, data="ycsb-segments") for w in "ad" for t in THREADS]


def inserts(name, variants, order, row, reads, threads, index=False):
    env = {"SPLIT_COST_INDEX": "1"} if index else {}
    return Point("split_cost", name, variants, threads,
                 [order, str(row), "1", str(reads)], env,
                 f"{order}-{row}-{index}")


def step_prefixes(a):
    """3. Key prefixes (#304)"""
    v = [Variant(f, env={"INNODB_PAGE_FORMAT": f})
         for f in ("plain", "prefix")]
    t = [1, 8, 32]
    return [
        inserts("reads, 50 B", v, "random", 50, 100, t),
        inserts("reads, 1 KB", v, "random", 1000, 100, t),
        inserts("reads by secondary index, 50 B", v, "random", 50, 100, t,
                True),
        inserts("reads by secondary index, 1 KB", v, "random", 1000, 100, t,
                True),
        inserts("random inserts, 50 B", v, "random", 50, 0, t),
        inserts("rising inserts, 50 B", v, "rising", 50, 0, t),
        inserts("random inserts, 1 KB", v, "random", 1000, 0, t),
        # The old split puts the new page on the right in the prefix format.
        inserts("falling inserts, 50 B", v, "falling", 50, 0, t),
        inserts("falling inserts, 1 KB", v, "falling", 1000, 0, t),
    ]


def step_split(a):
    """4. The new page split (#308)"""
    v = [Variant("old", env=OLD_SPLIT), Variant("new", env=NEW_SPLIT)]
    # Large rows fill the log, so each number of threads starts with a new one.
    points = [inserts(f"{order} inserts, {size}", v, order, row, 0, threads)
              for order in ("random", "rising", "falling")
              for row, size, each in ((50, "50 B", [THREADS]),
                                      (1000, "1 KB", [[t] for t in THREADS]))
              for threads in each]
    # A run deletes all rows, so it is for one number of threads.
    return points + [
        Point("split_cost", f"{order} deletes, 50 B", v, [t],
              [order, "50", "1", "delete"],
              {"SPLIT_COST_LOAD_MB": str(a.delete_mb)}, f"delete-{order}")
        for order in ("random", "rising") for t in DELETE_THREADS]


def step_calls(a):
    """Dropped calls (#363)"""
    v = pair(CALLS)
    # The small pool has to write pages all the time.
    return ([ycsb(w, t, v) for w in "adf" for t in (1, 8)]
            + [ycsb("a", t, v, pool=32, title="32 MB pool: ")
               for t in (1, 8)])


def step_fsync(a):
    """Longer files (#364)"""
    return [Point("load", f"load, flush_log_at_trx_commit = {n}",
                  pair(FSYNC), 1, [], {"WL_FLUSH_LOG_AT_COMMIT": str(n)},
                  disk=True) for n in (0, 1)]


def step_reads(a):
    """Shutdown waits for reads (#338)"""
    return [ycsb("c", t, pair(READS)) for t in THREADS]


def step_capi(a):
    """C interface (#430): ib_perf1 against 1.0.6"""
    v = [Variant("1.0.6", c106=True),
         # Its option --ib-disable-ahi leaves the index on: c/ahi.c.
         Variant("1.0.6, no hash index", c106=True, env={"C106_NO_AHI": "1"}),
         Variant("this engine"),
         Variant("this engine, LTO", profile="release-lto")]
    # It inserts 10 000 rows at a time.
    return [Point("perf1", "ib_perf1", v, t,
                  ["--threads", t, "--rows",
                   max(a.perf1_rows // t, 10_000)])
            for t in ((1, 8) if a.tiny else (1, 8, 32))]


def step_resize(a):
    """Buffer pool resize (#371)"""
    small, *large = (8, 16, 32) if a.tiny else (512, 1024, 2048, 4096)
    # The rows fill the largest pool.
    return [Point("resize", "resize", pair(SHRINK), 8,
                  [large[-1], 8, a.seconds, small, *large], data="resize")]


def step_tables(a):
    """Many tablespaces (#486)"""
    # Until recovery opens fewer files, `ulimit -n` has to be larger than n.
    return [Point("tables", f"{n} tables", [Variant("default")], 1, [n],
                  disk=True, rounds=2) for n in a.tables]


def step_recovery(a):
    """Recovery after a crash (#366)"""
    mb, logs, small = (32, (8,), 8) if a.tiny else (512, (64, 256, 1024), 32)
    return [Point("recovery", f"{log} MB of log, {what} pages written",
                  [*pair(RECOVERY), Variant("now")], 1, [mb, log, pool],
                  data=f"crash-{log}-{pool}", disk=True)
            for log in logs for pool, what in ((small, "most"), (2048, "no"))]


def tpcc(threads, variants, title=""):
    return Point("tpcc", f"{title}TPC-C, tpmC", variants, threads,
                 data="tpcc", env={"WL_BUFFER_POOL_MB": "4096"})


def step_ordinary(a):
    """Ordinary work after the changes of #371 and #366"""
    # DROP INDEX with its transaction (3b793f53) has no run. Other statements
    # only test one flag for each index, and a commit looks at an empty list.
    points = [ycsb(w, t, pair(RESIZE), title="resizable pool: ")
              for w in "ac" for t in (1, 64)]
    for p, title in ((ROOM, "room in the log: "), (TURNS, "turns: ")):
        for t in (1, 8, 64):
            points += [ycsb("a", t, pair(p), title=title),
                       tpcc(t, pair(p), title)]
    return points


def step_scan(a):
    """Scans with one thread (#725)"""
    pool = 4 * a.scan_mb  # with room for new rows

    def scan(name, how="forward", row=1000, tables="one", pool=pool,
             others="nothing", threads=0, impl="hash", env=None, disk=False,
             io=None):
        # On a disk, the page cache only gets what the pool leaves.
        return Point("scan", name, [Variant("default", env=env)], 1 + threads,
                     [a.scan_mb, row, how, pool, a.seconds, others, threads],
                     {"INNODB_POOL_IMPL": impl}, f"{row}-{tables}", disk,
                     memory=pool + 256 if disk else None, io=io)

    small = a.scan_mb // 10
    points = [
        scan("alone"),
        scan("backwards", "backward"),
        scan("secondary index alone", "index", tables="index"),
        scan("secondary index, whole rows", "index-rows", tables="index"),
        scan("rows of 100 bytes", row=100),
        scan("rows of 32 KB", row=32_000),
        scan("prefix format", env={"INNODB_PAGE_FORMAT": "prefix"}),
        scan("vmcache pool", impl="vmcache"),
        scan("array pool", impl="array"),
        scan("from the disk", pool=small, disk=True),
        scan(f"from the disk, at most {DISK_LIMIT} MB/s", pool=small,
             disk=True, io=DISK_LIMIT)]
    for t in (1, 24) if a.tiny else (1, 8, 24):
        points += [scan(f"{others}, {t:2} threads", others=others, threads=t)
                   for others in ("reads", "updates", "inserts")]
        points.append(scan(f"reads of another table, on a disk, {t:2} threads",
                           tables="two", others="other-table", threads=t,
                           disk=True))
    return points


def step_ahead(a):
    """Read-ahead for scans (#766)"""
    # MB of the tables and of the pools. An entry of the index is small, so
    # the table with an index has short rows, or the index would fit.
    mb, indexed, small, large = (
        (60, 60, 10, 30) if a.tiny else (200, 200, 20, 100))

    def scan(name, how="forward", order="one", pool=large, backend="std",
             flush="fsync", updaters=0, before=False, disk=True):
        size, row = (indexed, 100) if order == "index" else (mb, 1000)
        settings = (f"io_backend={backend}", f"flush_method={flush}")
        variants = [Variant(x, args=(*settings, f"read_ahead={x}"))
                    for x in ("off", "linear", "tree")]
        if before:
            # That version has no setting: it always reads ahead.
            variants.insert(1, Variant("linear before", OLD_AHEAD,
                                       args=settings))
        name += {"one": ", in order", "random": ", random order",
                 "index": ""}[order]
        return Point("scan", f"{name}, {pool} MB pool, {backend}, {flush}",
                     variants, 1 + updaters,
                     [size, row, how, pool, a.seconds,
                      "updates-100" if updaters else "nothing", updaters],
                     {"INNODB_POOL_IMPL": "hash"}, f"{row}-{order}", disk,
                     memory=pool + 256 if disk else None)

    points = []
    for backend in ("std", "io_uring"):
        for order in ("one", "random"):
            def more(name, **args):
                points.append(scan(name, order=order, backend=backend, **args))

            more("forward", before=True)
            more("backward", how="backward", before=True)
            more("forward", pool=small, before=True)
            more("forward", flush="O_DIRECT", before=True)
            more("beside 8 threads with 100 updates/s each", updaters=8)
            more("75 rows, about 5 leaves", how="forward-75")
        points.append(scan("secondary index", "index", "index", small,
                           backend))
    # Without I/O, the backend makes no difference.
    points += [scan(f"{name}in memory", how, pool=4 * mb, disk=False)
               for name, how in (("", "forward"), ("75 rows ", "forward-75"))]
    return points


def step_io(a):
    """I/O backends (#758)"""
    variants = [Variant(f"{backend}, {flush}",
                        env={"INNODB_IO_BACKEND": backend,
                             "WL_FLUSH_METHOD": flush},
                        args=(f"io_backend={backend}",
                              f"flush_method={flush}"))
                for backend in ("std", "io_uring")
                for flush in ("fsync", "O_DIRECT")]
    base = 8
    mb, small, large = (32, 8, 64) if a.tiny else (1024, 64, 1536)
    # Room for the engine. The page cache only gets what is left of it.
    room = 128

    def speed(name, readers, writers):
        return Point("io", name, variants, max(readers + writers, base),
                     ["run", mb, small, 2 * a.seconds, readers, writers],
                     data="io", disk=True, memory=small + room, cold=True)

    def driver(kind, name, threads, pool, sync=0):
        # The large pool holds everything.
        mb = {"small": small * 2, "large": 4096}[pool]
        args = ["--workload", "a"] if kind == "ycsb" else []
        return Point(kind, f"{name}, {pool} pool, {threads:2} threads"
                     + (", sync at commits" if sync else ""),
                     variants, threads, args,
                     {"WL_BUFFER_POOL_MB": str(mb),
                      "WL_FLUSH_LOG_AT_COMMIT": str(sync)},
                     f"{kind}-io", True,
                     memory=mb + room if pool == "small" else None, cold=True)

    log = 8 if a.tiny else 256
    return [
        *(speed(f"reads, {n:2} tasks", n, 0) for n in (1, base, 64)),
        *(speed(f"commits, {n:2} threads", 0, n) for n in (1, base, 64)),
        *(speed(f"commits, {base:2} threads, beside {n} reading tasks", n,
                base) for n in (64, 256)),
        Point("io", "flushing changed pages", variants, base,
              ["flush", mb, large], data="io", disk=True, cold=True),
        driver("ycsb", "YCSB A", base, "small"),
        driver("ycsb", "YCSB A", base, "large"),
        driver("tpcc", "TPC-C", base, "small"),
        driver("tpcc", "TPC-C", base, "large"),
        driver("tpcc", "TPC-C", base, "large", 1),
        Point("recovery", f"recovery of {log} MB of log", variants, 1,
              [32 if a.tiny else 512, log, 2048], data=f"crash-{log}-2048",
              disk=True, cold=True)]


def step_writes(a):
    """Inserts when the log is full (#774)"""
    logs = (8, 16) if a.tiny else (64, 256)
    cases = [("loading in order", "insert", logs[1], 1),
             ("random inserts", "insert-random", logs[0], 1),
             ("random inserts", "insert-random", logs[1], 1),
             ("random inserts", "insert-random", logs[0], 8)]
    return [Point("insert", f"{name}, 2 log files of {log} MB, "
                  f"{threads} thread(s)", pair(WRITES), threads,
                  [cmd, log, threads, 4 * a.seconds], disk=True)
            for name, cmd, log, threads in cases]


def step_threads(a):
    """YCSB C and A by the number of threads (#750)"""
    return [ycsb(w, t, pair(THREADS_750)) for w in "ca" for t in THREADS]


def step_keys(a):
    """Page formats and keys (#799)"""
    v = [Variant(f, env={"INNODB_PAGE_FORMAT": f})
         for f in ("plain", "prefix", "truncated")]
    # The first three have much in common on a page. The others have little,
    # or their rows arrive in order, and may not become slower.
    points = [Point("keys", f"{keys}, {order}", v, 1,
                    [keys, order, a.key_rows], data=f"{keys}-{order}")
              for keys, order in (("url-index", "random"), ("url", "random"),
                                  ("uuid-index", "random"), ("uuid", "random"),
                                  ("uuid", "rising"), ("bigint", "random"),
                                  ("bigint", "rising"))]
    # The rows alone have about 40 MB, and the index of URLs has 25.
    return points + [
        Point("keys", f"{keys}, random, {pool} MB pool", v, 1,
              [keys, "random", a.key_rows], {"KEYS_POOL_MB": str(pool)},
              f"{keys}-random", disk=True, rounds=3)
        for keys, pool in (("url-index", 8), ("url", 16), ("bigint", 16))]


def step_final(a):
    """5. YCSB A to F and TPC-C on the final state"""
    points = []
    for v, title, threads in (
            ([Variant("default")], "", THREADS),
            ([Variant("new", env=NEW_SPLIT)],
             "prefix format and new split: ", [1, 8, 64])):
        points += [ycsb(w, t, v, title=title)
                   for w in "abcdef" for t in threads]
        points += [tpcc(t, v, title) for t in threads]
    return points


def step_core(a):
    """The synchronous core, and 1.0.6 (#828, #901, #1026)"""
    # The settings are those of the entry "Before and after the synchronous
    # core, and 1.0.6" in log.md.
    v = [Variant("before", OLD_CORE, library="plain"),
         Variant("now", library="plain"),
         Variant("now, profile", library="profile"),
         Variant("1.0.6", c106=True, library="plain"),
         Variant("1.0.6, profile", c106=True, library="profile")]
    warmup, seconds, longer = (0, 1, 1) if a.tiny else (1, 3, 5)
    points = [Point("ycsb", f"YCSB {w.upper()}, {keys} keys", v, t,
                    ["--workload", w, "--distribution", distribution,
                     "--warmup", warmup, "--seconds", seconds], data="ycsb")
              for w in "abcdef" for t in THREADS
              for keys, distribution in (("popular", "zipfian"),
                                         ("uniform", "uniform"))]
    some = (1, 8) if a.tiny else (1, 8, 32)
    points += [Point("tpcc", "TPC-C", v, t,
                     ["--warmup", warmup, "--duration", longer],
                     {"WL_BUFFER_POOL_MB": "3072"}, "tpcc") for t in some]
    # Its own pool has 5 MB. It inserts 10 000 rows at a time.
    return points + [
        Point("perf1", f"ib_perf1, {pool} MB", v, t,
              ["--ib-buffer-pool-size", pool, "--threads", t, "--rows",
               max(a.perf1_rows // t, 10_000)])
        for pool, t in ((512, 1), *((5, t) for t in some))]


def step_readers(a):
    """Readers without a shared lock (#750)"""
    v = [Variant("before", "fac409ba"), Variant("ideas 1 and 2", "52337e1c"),
         Variant("all three", "ae099d75"), Variant("now")]
    return [ycsb("c", t, v) for t in ((1, 64) if a.tiny else (1, 4, 8, 16))]


def step_past(a):
    """Reading old versions (#289)"""
    n = (100, 3, 100) if a.tiny else (8000, 25, 200_000)
    return [Point("past", "{} rows, {} changes, {} commits".format(*n),
                  [Variant("default")], 1, n)]


def step_history(a):
    """The history that purge leaves (#901)"""
    return [Point("history", f"{t:2} thread(s)", pair(HISTORY), t,
                  [t, 1 if a.tiny else 8]) for t in (1, 8, 32)]


def step_builds(a):
    """Builds of the library, and the hash index of 1.0.6 (#901)"""
    v = [Variant("release", library="release"),
         Variant("release-lto", library="plain"),
         Variant("1.0.6", c106=True, library="plain"),
         Variant("1.0.6, no hash index", c106=True, library="plain",
                 env={"C106_NO_AHI": "1"})]
    n = 1000 if a.tiny else 1_000_000
    return [Point("search", f"search, {key} key", v, 1, [key, n],
                  {"WL_BUFFER_POOL_MB": "512"}) for key in ("closest", "exact")
            ] + [Point("perf1", "ib_perf1", v, 1,
                       ["--ib-buffer-pool-size", 512, "--threads", 1,
                        "--rows", a.perf1_rows])]


def step_pools(a):
    """The three ways to find a page (#283)"""
    v = [Variant(p, env={"INNODB_POOL_IMPL": p, "INNODB_POOL_EVICTION": "lru"})
         for p in ("hash", "vmcache", "array")]
    points = [ycsb(w, t, v, pool, f"pool of {pool} MB: ")
              for w in "ace" for t in (1, 8) for pool in (1024, 32)]
    for p in points:
        p.rounds = 3
    return points


STEPS = {
    "headers": step_headers,
    "segments": step_segments,
    "prefixes": step_prefixes,
    "split": step_split,
    "calls": step_calls,
    "fsync": step_fsync,
    "reads": step_reads,
    "capi": step_capi,
    "resize": step_resize,
    "tables": step_tables,
    "recovery": step_recovery,
    "ordinary": step_ordinary,
    "scan": step_scan,
    "ahead": step_ahead,
    "io": step_io,
    "writes": step_writes,
    "threads": step_threads,
    "keys": step_keys,
    "final": step_final,
    "core": step_core,
    "readers": step_readers,
    "past": step_past,
    "history": step_history,
    "builds": step_builds,
    "pools": step_pools,
}


# ---------------------------------------------------------------------
# Building.

def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, check=True,
                          stdout=subprocess.PIPE).stdout


def copy_source(commit, dst):
    """The files of `commit`, or of the working tree. Each copy has a target
    directory of its own. In a shared one, cargo takes what it has built from
    one copy for that of another, if the files are not newer than that."""
    shutil.rmtree(dst, ignore_errors=True)
    dst.mkdir(parents=True)
    if commit:
        subprocess.run(["tar", "x", "-C", dst], check=True,
                       input=git("archive", commit))
        return
    for f in git("ls-files", "-z").decode().split("\0"):
        if f and (ROOT / f).is_file():
            (dst / f).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / f, dst / f)


def build_drivers(a, commit):
    """The programs ycsb and tpcc, which are built once."""
    drivers = ROOT / "capi/ctest/c"
    # What the programs are made of: the commit, or the working tree.
    key = hashlib.sha256(commit.encode() if commit else
                         git("rev-parse", "HEAD")
                         + git("diff", "HEAD", "--", "src", "capi",
                               "Cargo.lock"))
    for f in DRIVERS:
        key.update((drivers / f).read_bytes())
    name = f"{commit or 'head'}-{key.hexdigest()[:12]}"
    out = a.out / "programs" / name
    if (out / "tpcc").exists():
        return out
    print(f"building {name}", flush=True)
    src = a.out / "src" / (commit or "head")
    copy_source(commit, src)
    for f in DRIVERS:
        shutil.copy2(drivers / f, src / "capi/ctest/c" / f)
    state = src / "capi/abi/src/state.rs"
    text = state.read_text()
    if "BIG_STACK" in text:  # a thread for every call
        old = "if BIG_STACK.with(|b| b.get()) {"
        if text.count(old) != 1:
            raise SystemExit(f"{commit}: `block_on` has changed: {state}")
        state.write_text(text.replace(old, "if true || " + old[3:]))
    target = src / "target"
    subprocess.run(["cargo", "build", "--release", "-p", "innodb-capi-ctest",
                    "--bin", "ycsb", "--bin", "tpcc", "--target-dir", target],
                   cwd=src, check=True)
    out.mkdir(parents=True, exist_ok=True)
    for f in ("ycsb", "tpcc"):
        shutil.copy2(target / "release" / f, out / f)
    return out


def build_bench(a, commit, name):
    """A program of this directory. An older version gets it from here."""
    if not commit:
        return split_cost.build(ROOT, a.out / "target", name)
    program = HERE / f"{name}.rs"
    key = hashlib.sha256(program.read_bytes()).hexdigest()[:12]
    out = a.out / "programs" / f"{name}-{commit}-{key}"
    if not out.exists():
        src = a.out / "src" / commit
        copy_source(commit, src)
        shutil.copy2(program, src / "benches")
        if f'name = "{name}"' not in (src / "Cargo.toml").read_text():
            with open(src / "Cargo.toml", "a") as f:
                f.write(f'\n[[bench]]\nname = "{name}"\nharness = false\n')
        exe = split_cost.build(src, src / "target", name)
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(exe, out)
    return out


def limits(point, files):
    """The start of a command that sets the limits of `point`. A limit that
    the user may not set has no effect: the program says what is in force."""
    if not point.memory:
        return []
    cmd = ["systemd-run", "--user", "--scope", "--quiet",
           "-p", f"MemoryMax={point.memory}M", "-p", "MemorySwapMax=0"]
    if point.io:
        cmd += ["-p", f"IOReadBandwidthMax={files} {point.io}M"]
    works = shutil.which(cmd[0]) and subprocess.run(
        [*cmd, "true"], stderr=subprocess.DEVNULL).returncode == 0
    return cmd if works else []


def build_all(a, programs):
    """Builds everything, before the first run."""
    if set(WAITS) & set(a.steps):
        # split_cost/run.py builds it again.
        split_cost.OUT = a.out / "target/split-cost"
        split_cost.build_with_counters()
    for name in a.steps:
        for p in points_of(a, name):
            exes = [Path(programs.get(p, v)) for v in p.variants]
            if p.variants[0].commit and same_file(*exes[:2]):
                text = (f"{p.name}: both versions are the same program: "
                        f"{exes[0]}, {exes[1]}")
                if not a.tiny:  # which also runs before a change is there
                    raise SystemExit(text)
                print(text)


def same_file(a, b):
    return a.read_bytes() == b.read_bytes()


def build_perf1(a, profile):
    """ib_perf1 with this engine, and with the original library."""
    out = subprocess.run(
        ["cargo", "build", "--profile", profile, "-p", "innodb-capi-ctest",
         "--features", "c-oracle", "--bin", "refprogs", "--message-format",
         "json", "--target-dir", a.out / "target"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE).stdout
    exe = c106 = None
    for m in map(json.loads, out.splitlines()):
        if m.get("executable") and m["target"]["name"] == "refprogs":
            exe = Path(m["executable"])
        elif (m["reason"] == "build-script-executed"
              and "capi/ctest" in m["package_id"]):
            c106 = Path(m["out_dir"]) / "oracle-progs/ib_perf1"
    if not (exe and c106 and c106.exists()):
        raise SystemExit("no ib_perf1 with the original library: git "
                         "submodule update --init "
                         "oracle/innodb-c/embedded_innodb")
    return exe, c106


# The programs with a C library learn from the work of build-with-profile.sh.
LEARN = [["ycsb", "--workload", w, "--fields", 2, "--fieldlen", 50,
          "--records", 100_000, "--ops", 200_000] for w in "adef"]
LEARN.append(["tpcc", "--txns", 20_000])


def build_library(a, v):
    """The programs ycsb, tpcc, search and ib_perf1, linked with the C library
    of a version of this engine, or with 1.0.6. Returns their directory. The C
    programs are the same, but not the innodb.h. All libraries are built in
    the same directory, because its name can change the order of the code, and
    so the speed."""
    c, tests = ROOT / "capi/ctest/c", ORACLE / "tests"
    key = hashlib.sha256(inspect.getsource(build_library).encode())
    for f in [c / f for f in (*DRIVERS, "ahi.c")] + [
            HERE / f for f in ("perf1_times.c", "search.c")]:
        key.update(f.read_bytes())
    version = "1.0.6" if v.c106 else v.commit or a.head
    out = a.out / "programs" / f"{version}-{v.library}-{key.hexdigest()[:12]}"
    if (out / "ib_perf1").exists():
        return out
    print(f"building {version}, {v.library}", flush=True)
    src = a.out / "src/library"
    copy_source(v.commit or "HEAD", src)
    target, tmp = src / "target", src / "target/programs"
    tmp.mkdir(parents=True)
    main = tmp / "main.c"
    main.write_text("""#include <stdio.h>
#include <stdlib.h>
int RUN(const char *, int, char **);
int main(int n, char **args)
{
    char dir[4096];
    snprintf(dir, sizeof(dir), "%s/", getenv("WL_DATA_DIR"));
    return RUN(dir, n, args);
}
""")

    def link(to, include, library, *flags):
        def cc(name, std, files, *more):
            # The flags of the library aren't for the programs.
            subprocess.run(["cc", "-c", f"-std={std}", "-O2", "-w",
                            "-fcommon", "-I", include, *more, *files],
                           cwd=tmp, check=True)
            objects = [tmp / f"{f.stem}.o" for f in files]
            subprocess.run(["cc", "-o", to / name, *objects, library, *flags,
                            "-lz", "-lpthread", "-lm", "-ldl", "-lrt"],
                           cwd=tmp, check=True)

        to.mkdir(parents=True, exist_ok=True)
        more = [c / "ahi.c"] if v.c106 else []
        for name, where in (("ycsb", c), ("tpcc", c), ("search", HERE)):
            cc(name, "gnu99", [where / f"{name}.c", main, *more], "-I", c,
               f"-DRUN={name}_run")
        cc("ib_perf1", "gnu89", [tests / "ib_perf1.c", tests / "test0aux.c",
                                 HERE / "perf1_times.c", *more],
           "-I", tests, "-Dtime=perf1_time")

    def original(flags):
        """Builds 1.0.6, with -O2 if `flags` don't say something else. The
        build script would keep the frame pointers, which costs time."""
        out = subprocess.run(
            ["cargo", "build", "--release", "-p", "innodb-oracle-sys",
             "--message-format", "json", "--target-dir", target], cwd=src,
            env=os.environ | {"INNODB_ORACLE_SRC": str(ORACLE),
                              "CFLAGS": f"{flags} -fomit-frame-pointer",
                              "AR": "gcc-ar"},
            check=True, stdout=subprocess.PIPE).stdout
        for m in map(json.loads, out.splitlines()):
            if (m["reason"] == "build-script-executed"
                    and "innodb-oracle-sys" in m["package_id"]):
                return Path(m["out_dir"])

    if not v.c106:
        if v.library == "profile":
            subprocess.run(["capi/build-with-profile.sh", target], cwd=src,
                           check=True)
            (built,) = target.glob("use/*/release-lto/libinnodb.a")
        else:
            profile = "release" if v.library == "release" else "release-lto"
            subprocess.run(["cargo", "build", "--profile", profile,
                            "-p", "innodb-capi", "--target-dir", target],
                           cwd=src, check=True)
            built = target / profile / "libinnodb.a"
        link(out, src / "capi/include", built)
        return out
    flags = []
    if v.library == "profile":
        base = "-O3 -flto"
        built = original(f"{base} -fprofile-generate "
                         "-fprofile-update=prefer-atomic")
        link(tmp / "learn", built / "embedded_innodb",
             built / "libinnodb_c106.a", "-O3", "-flto=8",
             "-fprofile-generate")
        for i, (name, *args) in enumerate(LEARN):
            data = tmp / f"data-{i}"
            data.mkdir()
            command(a, tmp / "learn" / name, ["both", *args, "--threads", 1],
                    1, {"WL_DATA_DIR": str(data), "WL_BUFFER_POOL_MB": "512",
                        "WL_LOG_FILE_MB": "64", "TPCC_LOAD_SCALE": "1"})
        if not list(built.glob("*.gcda")):
            raise SystemExit(f"1.0.6 has learned nothing: {built}")
        again = original(f"{base} -fprofile-use -fprofile-correction")
        if again != built:
            raise SystemExit(f"the profile is in {built}, not in {again}")
        flags = ["-O3", "-flto=8", "-fprofile-use", "-fprofile-correction"]
    else:
        built = original("")
    link(out, built / "embedded_innodb", built / "libinnodb_c106.a", *flags)
    if b"use GCC atomic builtins" not in (out / "ycsb").read_bytes():
        shutil.rmtree(out)
        raise SystemExit("1.0.6 has been built without its atomics")
    return out


class Programs:
    def __init__(self, a):
        self.a, self.split_cost, self.built = a, None, {}
        self.perf1, self.benches, self.libraries = {}, {}, {}

    def get(self, point, v):
        if v.library:
            key = (v.commit, v.c106, v.library)
            if key not in self.libraries:
                self.libraries[key] = build_library(self.a, v)
            return self.libraries[key] / ("ib_perf1" if point.kind == "perf1"
                                          else point.kind)
        if point.kind == "split_cost":
            if not self.split_cost:
                self.split_cost = split_cost.build(ROOT, self.a.out / "target")
            return self.split_cost
        if point.kind == "perf1":
            if v.profile not in self.perf1:
                self.perf1[v.profile] = build_perf1(self.a, v.profile)
            return self.perf1[v.profile][v.c106]
        if point.kind in (*OPERATIONS, "scan", "io"):
            name = {"scan": "scan_speed", "keys": "key_formats",
                    "io": "io_speed"}.get(point.kind, "operations")
            key = (name, v.commit)
            if key not in self.benches:
                self.benches[key] = build_bench(self.a, v.commit, name)
            return self.benches[key]
        if v.commit not in self.built:
            self.built[v.commit] = build_drivers(self.a, v.commit)
        return self.built[v.commit] / ("tpcc" if point.kind == "tpcc"
                                       else "ycsb")


# ---------------------------------------------------------------------
# The state of the disk.

class Disk:
    """The state of the disk that has the directory `where`.

    The sign of the slow state is the time of a flush. In the calm state, it
    hardly depends on what else the disk does. The time of a write does: 100 MB
    that are written at once wait in the queue of the fastest disk."""

    WAIT = 300  # seconds at most, for a calm disk
    PROBES = 20  # small writes, each with a flush
    # A run is repeated if the disk was slow for a larger part of it.
    SLOW = 0.1

    def __init__(self, where, limit):
        self.where, self.limit = where, limit  # ms for each flush
        device = where.stat().st_dev
        name = f"{os.major(device)}:{os.minor(device)}"
        sys_ = Path("/sys/dev/block") / name
        if (sys_ / "partition").exists():
            sys_ = sys_.resolve().parent  # flushes are for the whole disk
        self.file = sys_ / "stat"
        self.known = self.file.exists() and len(self.stat()) > 16

    def stat(self):
        return [int(x) for x in self.file.read_text().split()]

    @staticmethod
    def latency(before, after):
        """ms for each read, write and flush, or None if there were none."""
        d = [y - x for x, y in zip(before, after)]
        return {name: round(d[ms] / d[n], 3) if d[n] else None
                for name, n, ms in (("read", 0, 3), ("write", 4, 7),
                                    ("flush", 15, 16))}

    def probe(self):
        """The latency now. An idle disk needs some work for that."""
        with open(self.where / "probe", "wb", buffering=0) as f:
            page = os.urandom(16384)
            f.write(page)
            os.fsync(f.fileno())
            before = self.stat()
            for _ in range(self.PROBES):
                f.seek(0)
                f.write(page)
                os.fdatasync(f.fileno())
            return self.latency(before, self.stat())

    def slow(self, latency):
        return (latency["flush"] or 0) > self.limit

    def wait_for_calm(self):
        """Waits until three probes in a row are fast. Returns the last."""
        begin, calm = time.time(), 0
        while True:
            now = self.probe()
            calm = 0 if self.slow(now) else calm + 1
            if calm == 3 or self.limit == float("inf"):
                return now
            if time.time() - begin > self.WAIT:
                print(f"the disk is still slow after {self.WAIT} s: "
                      f"{now['flush']} ms for each flush", flush=True)
                return now
            time.sleep(1)

    @contextlib.contextmanager
    def watch(self, a, state):
        """Adds to `state` how the disk was meanwhile and right after it, and
        the part of the seconds in which it was slow, only of those in
        `a.measured` if the program has told it. If there were hardly any
        flushes, only the state after it says something. Otherwise that isn't
        counted: many writes can make the disk slow just when they end."""
        a.measured = None
        seconds, stop = [], threading.Event()

        def look():
            last = self.stat()
            while not stop.wait(1):
                now = self.stat()
                if now[15] - last[15] >= 5:  # fewer say little
                    slow = self.slow(self.latency(last, now))
                    seconds.append((time.time(), slow))
                last = now

        first, thread = self.stat(), threading.Thread(target=look)
        thread.start()
        try:
            yield
        finally:
            stop.set()
            thread.join()
            state["during"] = self.latency(first, self.stat())
            state["after"] = self.probe()
            begin, end = a.measured or (0, float("inf"))
            slow = ([slow for t, slow in seconds if begin < t < end]
                    or [self.slow(state["after"])])
            state["slow"] = round(sum(slow) / len(slow), 3)


def leave_page_cache(files):
    """Takes `files` out of the page cache. They have been synced."""
    for f in files.rglob("*"):
        if f.is_file():
            with open(f, "rb") as opened:
                os.posix_fadvise(opened.fileno(), 0, 0,
                                 os.POSIX_FADV_DONTNEED)


# ---------------------------------------------------------------------
# Running.

def cores():
    """The first hardware thread of each core that may be used."""
    first = set()
    for cpu in os.sched_getaffinity(0):
        with open(f"/sys/devices/system/cpu/cpu{cpu}/topology/"
                  "thread_siblings_list") as f:
            first.add(int(re.match(r"\d+", f.read())[0]))
    return first & os.sched_getaffinity(0)


def cpus(threads):
    """One hardware thread of each core, as long as that is enough."""
    enough = threads <= len(cores())
    return ",".join(map(str, sorted(
        cores() if enough else os.sched_getaffinity(0))))


def points_of(a, name):
    """The points of a step, with the numbers of threads of `--threads`."""
    low, high = a.threads
    points = []
    for p in STEPS[name](a):
        if isinstance(p.threads, list):
            p.threads = [t for t in p.threads if low <= t <= high]
            if p.threads:
                points.append(p)
        elif low <= p.threads <= high:
            points.append(p)
    return points


def command(a, exe, cmd, threads, env, timeout=3600, limits=()):
    env = {"WL_FLUSH_LOG_AT_COMMIT": "0", "WL_LOG_FILE_MB": "256",
           "WL_BUFFER_POOL_MB": "1024", "TPCC_LOAD_SCALE": str(a.tpcc_scale),
           "SPLIT_COST_LOAD_MB": str(a.load_mb)} | env
    p = subprocess.run([*limits, "taskset", "-c", cpus(threads), exe,
                        *map(str, cmd)],
                       env=os.environ | env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True,
                       timeout=timeout)
    if p.returncode != 0:
        raise RuntimeError(f"{cmd}: exit {p.returncode}\n{p.stdout[-2000:]}")
    # When it was measured, in seconds since 1970, if the program says it.
    m = re.search(r"^MEASURED (\S+) (\S+)$", p.stdout, re.M)
    a.measured = m and (float(m[1]), float(m[2]))
    return p.stdout


def number(pattern, out):
    return float(re.search(pattern, out)[1])


def records(a, point):
    """Rows for YCSB. For the disk, far more than a small pool has room for."""
    return 5 * a.records if point.cold else a.records


def load(a, exe, point, v, files):
    """Makes the files that the runs of this variant start from."""
    files.mkdir()
    env = point.env | v.env | {"WL_DATA_DIR": str(files),
                               "WL_BUFFER_POOL_MB": "4096"}
    if point.kind == "split_cost":
        order, row, tables, _ = point.args
        cmd = ["load", files, order, row, tables, 64]
    elif point.kind == "scan":
        cmd = ["load", files, *point.args[:2], point.data.split("-", 1)[1]]
    elif point.kind == "resize":
        cmd = ["load", files, point.args[0]]
    elif point.kind == "io":
        cmd = ["load", files, point.args[1]]
    elif point.kind == "keys":
        cmd = ["load", files, *point.args]
    elif point.kind == "recovery":
        cmd = ["crash", files, *point.args]
    elif point.kind == "tpcc":
        cmd = ["load", "--warehouses", a.warehouses]
    else:
        cmd = ["load", "--records", records(a, point)]
    command(a, exe, cmd, 1, env)
    if point.kind == "split_cost":  # 2 GB that the next start makes again
        for log in files.glob("ib_logfile*"):
            log.unlink()


def perf1(exe, point, v, files):
    """Runs ib_perf1 and returns rows per second for each of its parts.

    The program itself only has whole seconds. It says when each part begins,
    and each thread drops its tables after the last one, the join. The process
    ends there: 1.0.6 takes five seconds to shut down."""
    (files / "log").mkdir()
    env = os.environ | {"REFPROG": "ib_perf1", "INNODB_LOG": "off"} | v.env
    begin, dropped = {}, {}
    with open(files / "out", "w+") as out:
        p = subprocess.Popen(
            ["taskset", "-c", cpus(point.threads), "stdbuf", "-oL", exe,
             *map(str, point.args), *v.args], cwd=files, env=env, stdout=out,
            stderr=subprocess.STDOUT)
        try:
            limit = time.time() + 600
            while len(dropped) < point.threads:
                ended, now = p.poll() is not None, time.time()
                text = (files / "out").read_text(errors="replace")
                for part in ("insert", "copy", "join"):
                    if f"Start {part}" in text:
                        begin.setdefault(part, now)
                for t in range(point.threads if "join" in begin else 0):
                    if not (files / f"test/T{2 * t}.ibd").exists():
                        dropped.setdefault(t, now)
                if (ended or now > limit) and len(dropped) < point.threads:
                    raise RuntimeError(f"ib_perf1 didn't finish\n{text}")
                time.sleep(0.005)
        finally:
            p.kill()
            p.wait()
    rows = point.threads * point.args[-1]
    end = statistics.mean(dropped.values())
    return [(point.threads, rows / (b - a), f", {part}") for part, a, b in (
        ("insert", begin["insert"], begin["copy"]),
        ("copy", begin["copy"], begin["join"]),
        ("join", begin["join"], end))]


def run_library(a, exe, point, v, files):
    """A run of a program of `build_library`, like `run`. It is ended after
    its results: 1.0.6 takes five seconds to shut down."""
    args, threads, where = point.args, point.threads, cpus(point.threads)
    if point.kind == "perf1":
        (files / "log").mkdir()
        last = None
        if threads == 1:  # one CPU, and not the one with the interrupts
            where = str(sorted(cores())[-1])
    elif point.kind == "tpcc":
        last = "CHECKED"
        args = ["run", "--warehouses", a.warehouses, "--threads", threads,
                "--check", 1, *args]
    elif point.kind == "search":  # the same CPU
        last, where = "throughput", str(sorted(cores())[-1])
    else:
        last = "CPU time"
        args = ["run", "--records", a.records, "--threads", threads, *args]
    env = {"WL_DATA_DIR": str(files), "WL_FLUSH_LOG_AT_COMMIT": "0",
           "WL_LOG_FILE_MB": "256", "WL_BUFFER_POOL_MB": "1024",
           "TPCC_LOAD_SCALE": str(a.tpcc_scale), "INNODB_LOG": "off",
           "PERF1_THREADS": str(threads)} | point.env | v.env
    p = subprocess.Popen(["taskset", "-c", where, exe, *map(str, args)],
                         cwd=files, env=os.environ | env, text=True,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    limit = threading.Timer(300, p.kill)
    limit.start()
    lines, ended = [], False
    try:
        for line in p.stdout:
            lines.append(line)
            if last and line.startswith(last):
                ended = True
                break
    finally:
        limit.cancel()
        if last:
            p.kill()
        p.wait()
    out = "".join(lines)
    if not ended and (last or p.returncode):
        raise RuntimeError(f"{args}: exit {p.returncode}\n{out[-2000:]}")
    if point.kind == "perf1":
        results = []
        for part in ("insert", "copy", "join"):
            times = [(float(m[1]), float(m[2])) for m in re.finditer(
                rf"^PART {part} (\S+) (\S+)$", out, re.M)]
            if len(times) != threads:
                raise RuntimeError(f"ib_perf1 didn't finish\n{out[-2000:]}")
            took = max(e for _, e in times) - min(b for b, _ in times)
            results.append((threads, threads * args[-1] / took, f", {part}"))
        return results
    if point.kind == "search":
        return [(threads, number(r"throughput : (\d+)", out), "")]
    per_s = (number(r"tpmTOTAL +: ([\d.]+)", out) / 60
             if point.kind == "tpcc" else
             number(r"throughput +: (\d+)", out))
    return [(threads, per_s, ""),
            (threads, number(r"CPU time +: ([\d.]+)", out),
             ", µs of CPU for each")]


def run(a, exe, point, v, files):
    """Runs on `files`. Returns threads, operations per second, and what to
    add to the name of the point. The steps in MEASURES have the name of a
    number and the number instead."""
    if v.library:
        return run_library(a, exe, point, v, files)
    if point.kind == "perf1":
        return perf1(exe, point, v, files)
    env = point.env | v.env | {"WL_DATA_DIR": str(files)}
    if point.kind == "split_cost":
        threads = random.sample(point.threads, len(point.threads))
        # Deletes end when no row is left.
        deletes = point.args[-1] == "delete"
        out = command(a, exe, ["run", files, *point.args,
                               120 if deletes else a.seconds / 2,
                               *threads], max(threads), env)
        results = [(int(m[1]), float(m[2]), "") for m in
                   re.finditer(r"RESULT threads=(\d+) per_s=(\d+)", out)]
        if deletes:
            results.append((threads[0], number(r"purged_per_s=(\d+)", out),
                            ", with purge"))
        return results
    if point.kind in OPERATIONS:
        args, limit = point.args, 3600
        if point.kind == "tables":
            cmds = ["create", "open"]
            limit = max(limit, *args)  # a million take hours
        elif point.kind == "recovery":
            cmds, args = ["recover"], [args[1], *v.args]
        elif point.kind == "insert":
            cmds, args = args[:1], args[1:]
        elif point.kind == "keys":
            cmds, args = ["run"], [*args, a.seconds / 2]
        else:  # the command has the name of the kind
            cmds = [point.kind]
        out = "".join(command(a, exe, [c, files, *args], point.threads, env,
                              limit) for c in cmds)
        check_backend(v, out)
        return [(m[1], float(m[2]), m[3] and f": {m[3]}") for m in
                re.finditer(r"^RESULT (\S+) (\S+) ?(.*)$", out, re.M)]
    if point.kind == "scan":
        out = command(a, exe, ["run", files, *point.args, *v.args],
                      point.threads, env, limits=limits(point, files))
        found = json.loads(out.splitlines()[-1])
        memory, io = found.pop("memory_max"), found.pop("io_max")
        missing = []
        if point.memory and memory != str(point.memory << 20):
            missing.append("memory")
        if point.io and f"rbps={point.io * 1_000_000} " not in io:
            missing.append("disk")
        part = missing and f" (no limit in force: {', '.join(missing)})"
        return [(name, x, part or "") for name, x in found.items()]
    if point.kind == "io":
        cmd, *args = point.args
        out = command(a, exe, [cmd, files, *args, *v.args], point.threads,
                      env, limits=limits(point, files))
        found = json.loads(out.splitlines()[-1])
        memory = found.pop("memory_max")
        part = ("" if not point.memory or memory == str(point.memory << 20)
                else " (no limit in force: memory)")
        return [(name, x, part) for name, x in found.items()]
    if point.cold and point.kind in ("ycsb", "tpcc"):
        return cold_driver(a, exe, point, v, files, env)
    if point.kind == "load":
        out = command(a, exe, ["load", "--records", a.records], 1, env)
        return [(1, number(r"load done in .*\((\d+) rows/sec", out), "")]
    if point.kind == "tpcc":
        out = command(a, exe, ["run", "--warehouses", a.warehouses,
                               "--threads", point.threads,
                               "--duration", 2 * a.seconds],
                      point.threads, env)
        return [(point.threads, number(r"tpmC .*: ([\d.]+)", out), "")]
    out = command(a, exe, ["run", "--records", a.records, *point.args,
                           "--threads", point.threads, "--seconds", a.seconds,
                           "--warmup", a.warmup], point.threads, env)
    return [(point.threads, number(r"throughput +: (\d+)", out), "")]


def check_backend(v, out):
    """Without io_uring in the kernel or its rights, the engine takes `std`."""
    wanted = v.env.get("INNODB_IO_BACKEND")
    if wanted and f"I/O backend: {wanted}\n" not in out:
        raise RuntimeError(f"the engine didn't run with {wanted}")


def cold_driver(a, exe, point, v, files, env):
    """A run of YCSB or TPC-C that starts with cold files, so it has a longer
    warm-up, and more numbers than the throughput."""
    times = ["--warmup", a.seconds]
    limit = limits(point, files)
    part = " (no limit in force: memory)" if point.memory and not limit else ""
    if point.kind == "tpcc":
        out = command(a, exe, ["run", "--warehouses", a.warehouses,
                               "--threads", point.threads, *times,
                               "--duration", 2 * a.seconds],
                      point.threads, env, limits=limit)
        found = {"tpmC": number(r"tpmC .*: ([\d.]+)", out)}
    else:
        out = command(a, exe, ["run", "--records", records(a, point),
                               *point.args, "--threads", point.threads,
                               *times, "--seconds", 2 * a.seconds],
                      point.threads, env, limits=limit)
        found = {"ops_s": number(r"throughput +: (\d+)", out)}
        for op in ("read", "update"):
            found[f"{op}_ms_p99"] = number(
                rf"(?m)^{op} +\d+ +[\d.]+ +([\d.]+)", out)
    check_backend(v, out)
    found["cpu_us"] = number(r"CPU time +: ([\d.]+)", out)
    return [(name, x, part) for name, x in found.items()]


def measure(a, exe, point, v, files, where):
    """`run` on a copy of `files`, again if the machine wasn't quiet or the
    disk was slow. If that doesn't help, the best attempt counts. Returns the
    results, the CPUs that others used, and the state of the disk or None."""
    attempts, slow, waited = [], 0, 0
    disk = Disk(where, a.calm_disk) if point.disk else None
    if disk and not disk.known:
        disk = None
    for _ in range(4):
        split_cost.wait_for_calm(a.calm)
        copy = where / "run"
        shutil.rmtree(copy, ignore_errors=True)
        if files:
            shutil.copytree(files, copy)
        else:
            copy.mkdir()
        # On a disk, the copy isn't written while the run is measured.
        subprocess.run(["sync", "-f", copy], check=True)
        if point.cold:
            leave_page_cache(copy)
        # The copy itself may have made the disk slow.
        t = time.time()
        state = {"before": disk.wait_for_calm()} if disk else None
        waited += time.time() - t
        busy, own, t = (split_cost.busy_seconds(), split_cost.own_seconds(),
                        time.time())
        try:
            with disk.watch(a, state) if disk else contextlib.nullcontext():
                results = run(a, exe, point, v, copy)
                others = (split_cost.busy_seconds() - busy
                          - split_cost.own_seconds() + own) / (time.time() - t)
        finally:
            shutil.rmtree(copy)
        was_slow = bool(disk) and state["slow"] > Disk.SLOW
        slow += was_slow
        loud = others > 1.5 * a.calm
        # First the attempts on a quiet machine, then those on a calm disk.
        order = (loud, was_slow, state["slow"] if disk else 0, others)
        attempts.append((order, results, others, state))
        if not loud and not was_slow:
            break
    order, results, others, state = min(attempts, key=lambda x: x[0])
    if disk:
        # The attempts with a slow disk, whether the one that counts is one of
        # them, and the seconds until the disk was calm before all of them.
        state |= {"slow_attempts": slow, "still_slow": order[1],
                  "waited": round(waited, 1)}
    return results, others, state


def results_so_far(a, name):
    """The file for the results of a step, and what it already has with
    --go-on: the points of each round that all variants have run."""
    new, old = a.out / f"{name}.jsonl.new", a.out / f"{name}.jsonl"
    if a.go_on and old.exists() and not new.exists():
        os.replace(old, new)  # for more rounds
    rows = ([json.loads(line) for line in open(new)]
            if a.go_on and new.exists() else [])
    ran = {}
    for r in rows:
        ran.setdefault((r["round"], *r["key"]), set()).add(r["variant"])
    wanted = {(p.name, p.threads): {v.name for v in p.variants}
              for p in points_of(a, name)} if rows else {}
    done = {k for k, v in ran.items() if v >= wanted.get(k[1:], v)}
    with open(f"{new}.tmp", "w") as f:
        for r in rows:
            if (r["round"], *r["key"]) in done:
                print(json.dumps(r), file=f)
    os.replace(f.name, new)
    return new, done


def do_step(a, name, programs, tmp, disk):
    """Returns whether the step is complete."""
    points = points_of(a, name)
    files, longest = {}, 0
    path, done = results_so_far(a, name)
    out = open(path, "a")
    print(f"== {STEPS[name].__doc__}", flush=True)
    for round_ in range(a.rounds):
        random.shuffle(points)
        for p in points:
            if round_ >= p.rounds or (round_, p.name, p.threads) in done:
                continue
            began = time.time()
            if began - a.start + longest > 60 * a.minutes:
                out.close()
                print(f"stopped in round {round_ + 1}: --go-on goes on",
                      flush=True)
                return False
            for v in random.sample(p.variants, len(p.variants)):
                r = {"step": name, "point": p.name, "variant": v.name,
                     "commit": ("1.0.6" if v.library and v.c106
                                else v.commit or a.head), "round": round_,
                     "key": [p.name, p.threads]}
                try:
                    start = None
                    if p.data:
                        # Two commits share the files, which the older one
                        # makes, and two settings don't. A scan doesn't
                        # depend on who made them.
                        same = v.commit or p.kind == "scan" or p.cold
                        old = p.variants[0] if same else v
                        if v.library:
                            old = next(x for x in p.variants
                                       if x.c106 == v.c106)
                        key = (p.data, old.commit, *old.env.values())
                        start = files.get(key)
                        if not start:
                            start = tmp / f"{name}-{len(files)}"
                            # From a load that failed.
                            shutil.rmtree(start, ignore_errors=True)
                            load(a, programs.get(p, old), p, old, start)
                            files[key] = start
                    results, others, state = measure(
                        a, programs.get(p, v), p, v, start,
                        disk if p.disk else tmp)
                    for threads, per_s, part in results:
                        print(json.dumps(r | {"point": p.name + part,
                                              "threads": threads,
                                              "per_s": per_s,
                                              "others": others}
                                         | ({"run": p.name, "disk": state}
                                            if state else {})),
                              file=out)
                except Exception as e:
                    # The other configurations are still worth having.
                    print(f"FAILED {p.name}, {v.name}: {e}", flush=True)
                    print(json.dumps(r | {"failed": str(e)}), file=out)
                out.flush()
            longest = max(longest, time.time() - began)
        print(f"round {round_ + 1} of {a.rounds} after "
              f"{(time.time() - a.start) / 60:.0f} min", flush=True)
    out.close()
    os.replace(out.name, a.out / f"{name}.jsonl")
    for f in files.values():
        shutil.rmtree(f)
    return True


# These steps begin with split_cost/run.py, which counts what the threads wait
# for. The other steps only have the throughput.
WAITS = ("segments", "split")


def split_waits(a, compare):
    """What splits and merges cost, in detail."""
    seconds, minutes, rounds = (0.5, 25, a.rounds)
    if a.tiny:
        seconds, rounds = 0.05, 1
    p = subprocess.run(
        [sys.executable, HERE / "split_cost/run.py", "--data", a.data,
         "--out", a.out / "target/split-cost", "--calm", str(a.calm),
         "--seconds", str(seconds), "--minutes", str(minutes),
         "--rounds", str(rounds), "--compare", compare,
         "--delete-mb", str(a.delete_mb), "--cpus", cpus(1)],
        env=os.environ | {"SPLIT_COST_LOAD_MB": str(a.load_mb)},
        stdout=subprocess.PIPE, text=True)
    (a.out / f"split_cost-{compare}.txt").write_text(p.stdout)
    if p.returncode != 0:
        print(f"FAILED split_cost/run.py --compare {compare}", flush=True)


# ---------------------------------------------------------------------
# The plan and the report.

def plan(a):
    total = 0
    for name in a.steps:
        points, n, t, load = points_of(a, name), 0, 0, 15
        data, commits = {}, set()
        for p in points:
            rounds = min(a.rounds, p.rounds)
            n += len(p.variants) * rounds
            if p.kind == "split_cost" and p.args[-1] == "delete":
                each = 6
            elif name in ("core", "builds"):  # with a second for the calm
                each = {"ycsb": 3, "tpcc": 11, "perf1": 2, "search": 4}[p.kind]
            elif p.kind == "perf1":
                each = 11
            elif p.kind == "split_cost":
                each = 3 + len(p.threads) * (a.seconds / 2 + 0.2)
            elif p.kind == "tpcc" and not p.cold:
                each = 2 * a.seconds
            elif p.kind == "resize":
                each = 40 + 6 * a.seconds
            elif p.kind == "past":
                each = 30
            elif p.kind == "history":
                each = 3 + p.args[1]
            elif p.kind == "tables":
                each = PER_TABLE * p.args[0]
            elif p.kind == "recovery":
                each = 3 + p.args[1] / (12 if p.cold else 50)
            elif p.kind == "io":
                # To change the pages takes longer than to write them.
                each = 30 if p.args[0] == "flush" else 2.4 * a.seconds
            elif p.cold:  # and its shutdown, for which TPC-C has more to do
                each = 3 * a.seconds + (6 if p.kind == "tpcc" else 2)
            elif p.kind == "insert":
                # And until the log is nearly full, which is slower at first.
                each = 20 + 4 * a.seconds
            elif p.kind == "scan":
                # The first scan isn't measured, and the last one goes on
                # to the end. On a disk, the files are copied there first.
                rows = p.args[0] * 1e6 / p.args[1]
                # One page after the other, which is the slowest way.
                mb_s = 30 if "random" in p.data else 100
                scan = 2 + p.args[0] / mb_s if p.disk else rows / 300_000
                each = 3 + 2 * scan + a.seconds
                load = rows * (7 if p.data.endswith("two") else 1) / 40_000
            elif p.kind == "keys":
                # The reads, the scans, and the inserts.
                each = a.seconds + a.key_rows / 2 / (
                    5_000 if p.disk else 50_000)
                load = a.key_rows / 50_000
            elif p.kind == "load":
                each = a.records / 20_000
            else:
                each = a.warmup + a.seconds
            overhead = OVERHEAD + (COLD if p.cold else CALM if p.disk else 0)
            t += len(p.variants) * (each + overhead) * rounds
            for v in p.variants:
                if v.library:  # the learning needs a build and runs
                    commits.add((v.commit, v.c106, v.library))
                    data[(p.data, v.c106)] = load
                    continue
                commits.add((p.kind in ("split_cost", "perf1", "scan", "io",
                                        *OPERATIONS),
                             v.commit))
                key = () if p.cold else v.env.values()
                data[(p.data, *key)] = 40 if p.kind == "io" else load
        t += sum(90 if d[0] in ("tpcc", "tpcc-io", "ycsb-io", "resize") else s
                 for d, s in data.items() if d[0]) + BUILD * len(commits)
        if name in WAITS and not a.tiny:
            t += 25 * 60  # split_cost/run.py
        total += t
        print(f"{name:9} {len(points):3} configurations, {n:4} "
              f"runs, {t / 60:4.0f} min")
    print(f"together about {total / 3600:.1f} hours on a quiet machine")


def check(a):
    """What the round needs and doesn't have."""
    missing = [f"the program {p}" for p in
               ("cargo", "cc", "git", "patch", "stdbuf", "sync", "taskset")
               if not shutil.which(p)]
    commits = {v.commit for name in a.steps for p in points_of(a, name)
               for v in p.variants if v.commit}
    for c in sorted(commits):
        if subprocess.run(["git", "merge-base", "--is-ancestor", c, "HEAD"],
                          cwd=ROOT, stderr=subprocess.DEVNULL).returncode:
            missing.append(f"the commit {c} in the history of HEAD")
    if ("capi" in a.steps and not (
            ROOT / "oracle/innodb-c/embedded_innodb/CMakeLists.txt").exists()
            or {"core", "builds"} & set(a.steps)
            and not (ORACLE / "CMakeLists.txt").exists()):
        missing.append("the original library: git submodule update --init "
                       "oracle/innodb-c/embedded_innodb")
    if set(WAITS) & set(a.steps) and shutil.which("patch"):
        p = subprocess.run(
            ["patch", "-p1", "--dry-run", "-f", "-i",
             HERE / "split_cost/counters.patch"],
            cwd=ROOT, stdout=subprocess.PIPE, text=True)
        if p.returncode:
            missing.append("a counters.patch that applies:\n" + p.stdout)

    # GB that each directory needs. Those on one file system add up.
    need = [(a.out, 1 if a.tiny else 40), (Path(a.data), 1 if a.tiny else 20)]
    if set(ON_DISK) & set(a.steps):
        if a.disk:
            tables = max(a.tables) * 64e-6 if "tables" in a.steps else 0
            need.append((Path(a.disk), tables + (1 if a.tiny else 10)))
        else:
            missing.append("--disk, a directory on a real disk, for the steps "
                           + ", ".join(ON_DISK))
    by_device = {}
    for d, gb in need:
        if not (d.is_dir() and os.access(d, os.W_OK)):
            missing.append(f"a directory {d} that can be written")
            continue
        sofar = by_device.get(d.stat().st_dev, (d, 0))
        by_device[d.stat().st_dev] = (sofar[0], sofar[1] + gb)
    for d, gb in by_device.values():
        free = shutil.disk_usage(d).free / 1e9
        if free < gb:
            missing.append(f"free space at {d}: {free:.0f} of {gb:.0f} GB")
    if a.disk and Path(a.disk).is_dir() and file_system(a.disk) == "tmpfs":
        missing.append(f"a real disk: {a.disk} is on tmpfs")
    memory = int(re.search(r"MemAvailable: *(\d+)",
                           Path("/proc/meminfo").read_text())[1]) / 1e6
    if memory < (4 if a.tiny else 20):
        missing.append(f"free memory: there are only {memory:.0f} GB")
    return missing


def file_system(d):
    return subprocess.run(["stat", "-f", "-c", "%T", d], check=True,
                          stdout=subprocess.PIPE, text=True).stdout.strip()


def lscpu(name):
    out = subprocess.run(["lscpu"], stdout=subprocess.PIPE, text=True).stdout
    m = re.search(rf"^{name}: *(.*)$", out, re.M)
    return m[1] if m else "?"


def report_disk(rs):
    """How often the disk was slow in a step with these results."""
    if not any("disk" in r for r in rs):
        return
    # A run has several results.
    runs = {(r["run"], r["variant"], r["round"]): r["disk"]
            for r in rs if "disk" in r}
    repeated = sum(d["slow_attempts"] > 0 for d in runs.values())
    attempts = sum(d["slow_attempts"] for d in runs.values())
    still = [k for k, d in runs.items() if d["still_slow"]]
    waited = sum(d["waited"] for d in runs.values())

    def flush(when):
        ms = [d[when]["flush"] for d in runs.values() if d[when]["flush"]]
        return f"{statistics.median(ms):.2f}" if ms else "?"

    print(f"The disk was slow in {repeated} of {len(runs)} runs, which were "
          f"repeated: {attempts} attempts with a slow disk in all. Runs in "
          f"which every attempt had a slow disk: {len(still)}. There the best "
          "attempt counts. The median of the times for a flush was "
          f"{flush('before')} ms before the runs, {flush('during')} ms during "
          f"them and {flush('after')} ms after them. The script waited "
          f"{waited / 60:.0f} minutes for a calm disk.\n")
    for point, variant in sorted({k[:2] for k in still}):
        n = sum(k[:2] == (point, variant) for k in still)
        print(f"- Slow in every attempt: {point}, {variant}, runs: {n}")
    if still:
        print()


def report(a):
    k = split_cost
    for name, step in STEPS.items():
        print(f"\n### {step.__doc__}\n")
        path = a.out / f"{name}.jsonl"
        if (a.out / f"{name}.jsonl.new").exists():  # until it is complete
            path = a.out / f"{name}.jsonl.new"
        if not path.exists():
            print("Not measured.")
            continue
        rs = [json.loads(line) for line in open(path)]
        if not rs:
            print("Not measured.")
            continue
        ok = [r for r in rs if "failed" not in r]
        if not ok:
            print("All runs failed.")
            continue
        print(f"Median of {1 + max(r['round'] for r in rs)} rounds. Other "
              "programs used at most "
              f"{max(r['others'] for r in ok):.1f} CPUs.\n")
        report_disk(ok)
        points = sorted({r["point"] for r in ok})
        order = list(dict.fromkeys(
            v.name for p in step(a) for v in p.variants))

        def get(point, variant, threads):
            return {r["round"]: r["per_s"] for r in ok
                    if (r["point"], r["variant"], r["threads"])
                    == (point, variant, threads)}

        def num(x):
            if x < 100 and (name in MEASURES or name in RANGES):
                return f"{x:.3g}"
            return f"{x:,.0f}".replace(",", " ")

        def cell(x):
            x = sorted(x)
            text = num(statistics.median(x)) if x else ""
            return (f"{text} ({num(x[0])} to {num(x[-1])})"
                    if x and name in RANGES else text)

        # The numbers in MEASURES stay in the order of the program.
        threads = list(dict.fromkeys(r["threads"] for r in ok))
        if name not in MEASURES:
            threads.sort()
        if name == "final" or len(order) == 1:
            rows = []
            for p in points:
                row = [p]
                for t in threads:
                    v = [x for o in order for x in get(p, o, t).values()]
                    row.append(cell(v))
                rows.append(row)
            print(MEASURES.get(name, "Operations per second by the number of "
                               "threads. TPC-C: new orders per minute.")
                  + "\n")
            k.table(["Workload", *map(str, threads)], rows)
        elif len(order) > 2:
            print(MEASURES.get(name, "Operations per second.") + "\n")
            rows = []
            for p in points:
                for t in threads:
                    v = [get(p, o, t).values() for o in order]
                    if any(v):
                        rows.append([p, t, *map(cell, v)])
            k.table(["Workload",
                     "Measure" if name in MEASURES else "Threads",
                     *order], rows)
        else:
            old, new = order
            print(MEASURES.get(name, "Operations per second. The difference "
                               "is the median of the differences within a "
                               "round.") + "\n")
            rows = []
            for p in points:
                for t in threads:
                    x, y = get(p, old, t), get(p, new, t)
                    both = [y[i] / x[i] - 1 for i in x.keys() & y.keys()]
                    if both:
                        f = "{:+.1f} %".format
                        d = [100 * z for z in both]
                        rows.append([
                            p, t, num(statistics.median(x.values())),
                            num(statistics.median(y.values())),
                            f"**{f(statistics.median(d))}**",
                            f"{f(min(d))} to {f(max(d))}"])
            k.table(["Workload",
                     "Measure" if name in MEASURES else "Threads",
                     old, new, "Difference", "Range"],
                    [[str(c).replace("-", "−") if i > 3 else c
                      for i, c in enumerate(r)] for r in rows])
        for r in rs:
            if "failed" in r:
                first = r["failed"].splitlines()[0]
                print(f"\nFailed: {r['point']}, {r['variant']}: {first}")
        if name in WAITS:
            print("\nWhat the threads waited for is in "
                  f"`split_cost-{name}.txt`.")


def write_report(a):
    info = json.loads((a.out / "info.json").read_text())
    text = io.StringIO()
    with contextlib.redirect_stdout(text):
        print(f"## {info['date']} — The round of benchmarks of #341\n")
        for what, value in info["text"].items():
            print(f"**{what}:** {value}")
        report(a)
    (a.out / "report.md").write_text(text.getvalue())
    print(f"report: {a.out / 'report.md'}")


def main():
    p = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--steps",
                   default=",".join(s for s in STEPS if s not in ON_HOLD),
                   help="which steps to run, separated by commas. By default "
                   f"all except {', '.join(ON_HOLD)}")
    p.add_argument("--data", default="/dev/shm",
                   help="directory for data and log, on tmpfs or on a disk")
    p.add_argument("--disk", help="directory on a real disk for the steps "
                   f"{', '.join(ON_DISK)}, because an fsync costs nothing on "
                   "tmpfs")
    p.add_argument("--out", type=Path, default=ROOT / "target/bench-round")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--seconds", type=int, default=5,
                   help="time for each run of YCSB. TPC-C gets twice as much, "
                   "and split_cost half of it for each number of threads")
    p.add_argument("--warmup", type=int, default=2)
    p.add_argument("--records", type=int, default=200_000)
    p.add_argument("--warehouses", type=int, default=8)
    p.add_argument("--tables", default="1000,10000,100000",
                   help="how many tables the step tables creates, separated "
                   "by commas. A million need 64 GB on the disk")
    p.add_argument("--calm", type=float, default=2)
    p.add_argument("--cpus", help="run only on these CPUs, such as "
                   "0-23,32-55. Others may use the rest: take whole cores, "
                   "and all that share an L3 cache")
    p.add_argument("--threads", default="1-999", help="only runs with so "
                   "many threads, such as 1-24")
    p.add_argument("--no-wait", dest="calm", action="store_const",
                   const=float("inf"), help="don't wait for a quiet machine")
    p.add_argument("--calm-disk", type=float, default=0.8, metavar="MS",
                   help="the disk is calm if a flush takes less than so many "
                   "ms. The default is for the SSD described in "
                   "book/reference/performance/benchmarking.md")
    p.add_argument("--minutes", type=float, default=float("inf"),
                   help="stop before this time is over, without the builds")
    p.add_argument("--go-on", action="store_true", help="keep the results in "
                   "--out, and only run what is missing")
    p.add_argument("--build", action="store_true",
                   help="only build the programs")
    p.add_argument("--plan", action="store_true", help="run nothing")
    p.add_argument("--report", action="store_true",
                   help="only write the report again")
    p.add_argument("--tiny", action="store_true", help="a test of this "
                   "script on any machine: its numbers mean nothing")
    a = p.parse_args()
    a.steps = [s for s in STEPS if s in a.steps.split(",")] \
        if set(a.steps.split(",")) <= STEPS.keys() else p.error(
            f"the steps are {', '.join(STEPS)}")
    a.load_mb, a.delete_mb, a.tpcc_scale, a.scan_mb = 200, 5, 1, 500
    a.perf1_rows = 640_000  # of all threads
    a.key_rows = 300_000  # as in docs/design/prefix-compression.md
    if a.tiny:
        global THREADS, DELETE_THREADS
        THREADS, DELETE_THREADS = [1, 64], [1, 32]
        a.rounds, a.seconds, a.warmup, a.records = 1, 1, 0, 2000
        a.warehouses, a.load_mb, a.tpcc_scale, a.scan_mb = 1, 2, 0.01, 100
        a.calm, a.delete_mb, a.perf1_rows = float("inf"), 1, 10_000
        a.tables, a.key_rows = "200", 5000
        if a.out == p.get_default("out"):
            a.out = ROOT / "target/bench-round-tiny"
    if a.calm == float("inf"):  # --no-wait
        a.calm_disk = a.calm
    a.tables = [int(n) for n in a.tables.split(",")]
    a.threads = [int(n) for n in a.threads.split("-")]
    if a.cpus:
        # All programs that this one starts inherit it.
        os.sched_setaffinity(0, {
            cpu for r in a.cpus.split(",")
            for cpu in range(int(r.split("-")[0]), int(r.split("-")[-1]) + 1)})
    if a.plan:
        return plan(a)
    a.out = a.out.resolve()
    if a.report:
        return write_report(a)
    a.out.mkdir(parents=True, exist_ok=True)
    missing = check(a)
    if missing:
        raise SystemExit("Not started:\n- " + "\n- ".join(missing))
    a.head = git("rev-parse", "--short", "HEAD").decode().strip()
    dirty = git("status", "--porcelain", "-uno").decode().strip()
    info = a.out / "info.json"
    if a.go_on and info.exists():
        was = json.loads(info.read_text())["text"]["Commit"].split()[0]
        if was != a.head:
            raise SystemExit(f"Not started: the results are from {was}, "
                             f"and this is {a.head}")
    (a.out / "info.json").write_text(json.dumps({
        "date": time.strftime("%Y-%m-%d"),
        "text": {
            "Commit": a.head + (" with local changes" if dirty else ""),
            "Machine": f"{lscpu('Model name')}, {os.cpu_count()} hardware "
                       f"threads, Linux {os.uname().release}."
                       + (f" Only CPUs {a.cpus}, while others used the rest."
                          if a.cpus else ""),
            "Build": "`--release`."
                     + (" For the synchronous core: this engine with "
                        "`--profile release-lto`, and with "
                        "`capi/build-with-profile.sh`. 1.0.6 with `-O2`, and "
                        "with `-O3 -flto` and a profile of the same work."
                        if "core" in a.steps else "")
                     + (" In the step `builds`: as the columns say, and 1.0.6 "
                        "with `-O2`." if "builds" in a.steps else ""),
            "Method": ("**A test of the script: the numbers mean nothing.** "
                       if a.tiny else "")
                      + f"`benches/round.py`, {a.rounds} rounds. YCSB: "
                      f"{a.records} rows of 1 KB, Zipfian keys, 1 GB buffer "
                      f"pool, {a.seconds} s after a warm-up of {a.warmup} s. "
                      f"TPC-C: {a.warehouses} warehouses, {2 * a.seconds} s. "
                      "`WL_FLUSH_LOG_AT_COMMIT=0`. Files on "
                      + file_system(a.data) + "."
                      + (" For the synchronous core: YCSB for 3 s after 1 s, "
                         "TPC-C for 5 s after 1 s with a pool of 3 GB, all "
                         "its transactions per second, and `ib_perf1` with "
                         f"{a.perf1_rows} rows of all threads."
                         if "core" in a.steps else ""),
        }}))
    # The old versions ask for older compilers.
    os.environ["RUSTUP_TOOLCHAIN"] = re.search(
        r'channel = "(.*)"', (ROOT / "rust-toolchain.toml").read_text())[1]
    programs = Programs(a)
    build_all(a, programs)
    if a.build:
        return
    a.start = time.time()
    dirs = [tempfile.TemporaryDirectory(prefix="bench-round-", dir=d)
            for d in (a.data, a.disk or a.data)]
    with dirs[0] as tmp, dirs[1] as disk:
        for name in a.steps:
            if name in WAITS:
                split_waits(a, name)
            complete = do_step(a, name, programs, Path(tmp), Path(disk))
            write_report(a)
            if not complete:
                break
    print(f"done after {(time.time() - a.start) / 60:.0f} min")


if __name__ == "__main__":
    main()
