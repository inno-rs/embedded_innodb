#!/usr/bin/env python3
"""The round of benchmarks of issue #341: all steps, one after the other.

    python3 benches/round.py --disk DIR          # everything, for some hours
    python3 benches/round.py --disk DIR --plan   # what would run, and how long
    python3 benches/round.py --steps calls,final # only these steps
    python3 benches/round.py --report            # the report of what is there
    python3 benches/round.py --tiny --disk DIR   # does the script still work?

The machine must have nothing else to do: a run waits until other programs use
fewer than --calm CPUs, and is repeated if they used more meanwhile.

Everything is kept in --out (target/bench-round): the programs, a file with
one JSON object per measurement for each step, and report.md, whose tables can
go into book/reference/performance/log.md. A step that runs again replaces its
results. Data and log go to a new directory in --data, which is deleted at the
end. With /dev/shm, that and the buffer pools need about 20 GB of memory.

Each configuration runs once per round. The variants that are compared run
right after each other, in random order, and the differences are taken within
a round.

"Before" and "after" are two commits that differ only in the change. They are
built with the workload drivers of the working tree. Unless a table says "one
thread per call", the thread that the C API starts for every call is switched
off, because it would take most of the time.
"""

import argparse
import contextlib
import hashlib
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
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE / "split_cost"))
sys.dont_write_bytecode = True
import run as split_cost  # noqa: E402

THREADS = [1, 2, 4, 8, 16, 32, 64]
DRIVERS = ["ycsb.c", "tpcc.c", "workload.h"]
# Seconds that a run takes in addition to its warm-up and its measurement.
OVERHEAD = 4
BUILD = 120

# The commits to compare: name, before, after.
HEADERS = ("page and log headers", "0089dc2", "a291ed7")
UNDO_HEADERS = ("undo page headers", "7376322", "46aef3b")
CALLS = ("finish dropped calls", "b3c4d3e", "8fae9f8")
FSYNC = ("fsync longer files", "8fae9f8", "58f4678")

# Settings that don't exist yet. Such a step is skipped until the file reads
# the variable in release builds, so that it can't compare something with
# itself. `do_step` looks for the name in the program again.
# When the new split gets another name, change it here and in `step_split`.
NEEDS = {
    "prefixes": ("INNODB_PAGE_FORMAT", "src/api/api0eng.rs"),
    "split": ("INNODB_PAGE_SPLIT", "src/api/api0eng.rs"),
}


class Variant:
    """A program and its environment, as one column of a table."""

    def __init__(self, name, commit=None, env=None, per_call=False):
        self.name, self.commit, self.env = name, commit, env or {}
        self.per_call = per_call


class Point:
    """One configuration, which each of the `variants` runs."""

    def __init__(self, kind, name, variants, threads, args=(), env=None,
                 data=None, disk=False):
        self.kind, self.name, self.variants = kind, name, variants
        self.threads = threads  # a number, or a list for split_cost
        self.args, self.env, self.disk = list(args), env or {}, disk
        self.data = data  # what the files depend on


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
    ]


def step_split(a):
    """4. The new page split (#308)"""
    v = [Variant(s, env={"INNODB_PAGE_SPLIT": s}) for s in ("old", "new")]
    return [inserts(f"{order} inserts, {size}", v, order, row, 0, THREADS)
            for order in ("random", "rising")
            for row, size in ((50, "50 B"), (1000, "1 KB"))]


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


def step_final(a):
    """5. YCSB A to F and TPC-C on the final state"""
    fast = [Variant("without")]
    asis = [Variant("as is", per_call=True)]
    points = []
    for v, title, threads in ((fast, "", THREADS),
                              (asis, "one thread per call: ", [1, 8, 64])):
        points += [ycsb(w, t, v, title=title)
                   for w in "abcdef" for t in threads]
        points += [Point("tpcc", f"{title}TPC-C, tpmC", v, t, data="tpcc",
                         env={"WL_BUFFER_POOL_MB": "4096"}) for t in threads]
    return points


STEPS = {
    "headers": step_headers,
    "segments": step_segments,
    "prefixes": step_prefixes,
    "split": step_split,
    "calls": step_calls,
    "fsync": step_fsync,
    "final": step_final,
}


# ---------------------------------------------------------------------
# Building.

def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, check=True,
                          stdout=subprocess.PIPE).stdout


def copy_source(commit, dst):
    """The files of `commit`, or of the working tree."""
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


def build_drivers(a, commit, per_call):
    """The programs ycsb and tpcc, which are built once."""
    drivers = ROOT / "capi/ctest/c"
    # What the programs are made of: the commit, or the working tree.
    key = hashlib.sha256(commit.encode() if commit else
                         git("rev-parse", "HEAD")
                         + git("diff", "HEAD", "--", "src", "capi",
                               "Cargo.lock"))
    for f in DRIVERS:
        key.update((drivers / f).read_bytes())
    kind = "per-call" if per_call else "fast"
    name = f"{commit or 'head'}-{kind}-{key.hexdigest()[:12]}"
    out = a.out / "bin" / name
    if (out / "tpcc").exists():
        return out
    print(f"building {name}", flush=True)
    src = a.out / "src" / f"{commit or 'head'}-{kind}"
    copy_source(commit, src)
    for f in DRIVERS:
        shutil.copy2(drivers / f, src / "capi/ctest/c" / f)
    if not per_call:
        state = src / "capi/abi/src/state.rs"
        s = state.read_text()
        old = "if BIG_STACK.with(|b| b.get()) {"
        if s.count(old) != 1:
            raise SystemExit(f"{commit}: `block_on` has changed: {state}")
        state.write_text(s.replace(old, "if true || " + old[3:]))
    target = a.out / "target"
    subprocess.run(["cargo", "build", "--release", "-p", "innodb-capi-ctest",
                    "--bin", "ycsb", "--bin", "tpcc", "--target-dir", target],
                   cwd=src, check=True)
    out.mkdir(parents=True, exist_ok=True)
    for f in ("ycsb", "tpcc"):
        shutil.copy2(target / "release" / f, out / f)
    return out


class Programs:
    def __init__(self, a):
        self.a, self.split_cost, self.built = a, None, {}

    def get(self, point, v):
        if point.kind == "split_cost":
            if not self.split_cost:
                self.split_cost = split_cost.build(ROOT, self.a.out / "target")
            return self.split_cost
        key = (v.commit, v.per_call)
        if key not in self.built:
            self.built[key] = build_drivers(self.a, *key)
        return self.built[key] / ("tpcc" if point.kind == "tpcc" else "ycsb")


# ---------------------------------------------------------------------
# Running.

def command(a, exe, cmd, threads, env):
    # One hardware thread of each core, as long as that is enough.
    n = os.cpu_count()
    cpus = f"0-{n // 2 - 1}" if threads <= n // 2 else f"0-{n - 1}"
    env = {"WL_FLUSH_LOG_AT_COMMIT": "0", "WL_LOG_FILE_MB": "256",
           "WL_BUFFER_POOL_MB": "1024", "TPCC_LOAD_SCALE": str(a.tpcc_scale),
           "SPLIT_COST_LOAD_MB": str(a.load_mb)} | env
    p = subprocess.run(["taskset", "-c", cpus, exe, *map(str, cmd)],
                       env=os.environ | env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True, timeout=3600)
    if p.returncode != 0:
        raise RuntimeError(f"{cmd}: exit {p.returncode}\n{p.stdout[-2000:]}")
    return p.stdout


def number(pattern, out):
    return float(re.search(pattern, out)[1])


def load(a, exe, point, v, files):
    """Makes the files that the runs of this variant start from."""
    files.mkdir()
    env = point.env | v.env | {"WL_DATA_DIR": str(files),
                               "WL_BUFFER_POOL_MB": "4096"}
    if point.kind == "split_cost":
        order, row, tables, _ = point.args
        cmd = ["load", files, order, row, tables, 64]
    elif point.kind == "tpcc":
        cmd = ["load", "--warehouses", a.warehouses]
    else:
        cmd = ["load", "--records", a.records]
    command(a, exe, cmd, 1, env)


def run(a, exe, point, v, files):
    """Runs on `files`, and returns threads and operations per second."""
    env = point.env | v.env | {"WL_DATA_DIR": str(files)}
    if point.kind == "split_cost":
        threads = random.sample(point.threads, len(point.threads))
        out = command(a, exe, ["run", files, *point.args, a.seconds / 2,
                               *threads], max(threads), env)
        return [(int(m[1]), float(m[2])) for m in
                re.finditer(r"RESULT threads=(\d+) per_s=(\d+)", out)]
    if point.kind == "load":
        out = command(a, exe, ["load", "--records", a.records], 1, env)
        return [(1, number(r"load done in .*\((\d+) rows/sec", out))]
    if point.kind == "tpcc":
        out = command(a, exe, ["run", "--warehouses", a.warehouses,
                               "--threads", point.threads,
                               "--duration", 2 * a.seconds],
                      point.threads, env)
        return [(point.threads, number(r"tpmC .*: ([\d.]+)", out))]
    out = command(a, exe, ["run", "--records", a.records, *point.args,
                           "--threads", point.threads, "--seconds", a.seconds,
                           "--warmup", a.warmup], point.threads, env)
    return [(point.threads, number(r"throughput +: (\d+)", out))]


def measure(a, exe, point, v, files, where):
    """`run` on a copy of `files`, again if the machine wasn't quiet."""
    for attempt in range(4):
        split_cost.wait_for_calm(a.calm)
        copy = where / "run"
        shutil.rmtree(copy, ignore_errors=True)
        if files:
            shutil.copytree(files, copy)
        else:
            copy.mkdir()
        # On a disk, the copy isn't written while the run is measured.
        subprocess.run(["sync", "-f", copy], check=True)
        busy, own, t = (split_cost.busy_seconds(), split_cost.own_seconds(),
                        time.time())
        try:
            results = run(a, exe, point, v, copy)
        finally:
            shutil.rmtree(copy)
        others = (split_cost.busy_seconds() - busy
                  - split_cost.own_seconds() + own) / (time.time() - t)
        if others <= 1.5 * a.calm:
            break
    return results, others


def do_step(a, name, programs, tmp, disk):
    points = STEPS[name](a)
    for p in points:
        for v in p.variants:
            exe = Path(programs.get(p, v))
    var = NEEDS.get(name, [None])[0]
    if var and var.encode() not in exe.read_bytes() and not a.force:
        print(f"skipped {name}: the program doesn't know {var}", flush=True)
        return
    files = {}
    out = open(a.out / f"{name}.jsonl.new", "w")
    print(f"== {STEPS[name].__doc__}", flush=True)
    for round_ in range(a.rounds):
        random.shuffle(points)
        for p in points:
            for v in random.sample(p.variants, len(p.variants)):
                r = {"step": name, "point": p.name, "variant": v.name,
                     "commit": v.commit or a.head, "round": round_}
                try:
                    start = None
                    if p.data:
                        # Two commits share the files, which the older one
                        # makes, and two settings don't.
                        old = p.variants[0] if v.commit else v
                        key = (p.data, old.commit, *old.env.values())
                        start = files.get(key)
                        if not start:
                            start = tmp / f"{name}-{len(files)}"
                            fast = Variant(old.name, old.commit, old.env)
                            load(a, programs.get(p, fast), p, fast, start)
                            files[key] = start
                    results, others = measure(
                        a, programs.get(p, v), p, v, start,
                        disk if p.disk else tmp)
                    for threads, per_s in results:
                        print(json.dumps(r | {"threads": threads,
                                              "per_s": per_s,
                                              "others": others}), file=out)
                except (RuntimeError, subprocess.TimeoutExpired) as e:
                    # The other configurations are still worth having.
                    print(f"FAILED {p.name}, {v.name}: {e}", flush=True)
                    print(json.dumps(r | {"failed": str(e)}), file=out)
                out.flush()
        print(f"round {round_ + 1} of {a.rounds} after "
              f"{(time.time() - a.start) / 60:.0f} min", flush=True)
    out.close()
    os.replace(out.name, a.out / f"{name}.jsonl")
    for f in files.values():
        shutil.rmtree(f)


def split_waits(a):
    """The first half of step 2: what splits and segments cost, in detail."""
    seconds, minutes, rounds = (0.5, 25, a.rounds)
    if a.tiny:
        seconds, rounds = 0.05, 1
    p = subprocess.run(
        [sys.executable, HERE / "split_cost/run.py", "--data", a.data,
         "--out", a.out / "target/split-cost", "--calm", str(a.calm),
         "--seconds", str(seconds), "--minutes", str(minutes),
         "--rounds", str(rounds)],
        env=os.environ | {"SPLIT_COST_LOAD_MB": str(a.load_mb)},
        stdout=subprocess.PIPE, text=True)
    (a.out / "split_cost.txt").write_text(p.stdout)
    if p.returncode != 0:
        print("FAILED split_cost/run.py, see split_cost.txt", flush=True)


# ---------------------------------------------------------------------
# The plan and the report.

def missing(name):
    """The setting that a step needs and the engine doesn't have."""
    var, file = NEEDS.get(name, (None, None))
    if not var:
        return None
    # Without the lines that are only in test builds.
    source = re.sub(r"#\[cfg\(test\)\]\n.*", "", (ROOT / file).read_text())
    return None if f'"{var}"' in source else var


def plan(a):
    total = 0
    for name in a.steps:
        points, n, t = STEPS[name](a), 0, 0
        data, commits = set(), set()
        for p in points:
            n += len(p.variants)
            if p.kind == "split_cost":
                each = 3 + len(p.threads) * (a.seconds / 2 + 0.2)
            elif p.kind == "tpcc":
                each = 2 * a.seconds
            elif p.kind == "load":
                each = a.records / 20_000
            else:
                each = a.warmup + a.seconds
            t += len(p.variants) * (each + OVERHEAD)
            for v in p.variants:
                commits.add((p.kind == "split_cost", v.commit, v.per_call))
                data.add((p.data, *v.env.values()))
        loads = sum(90 if d[0] == "tpcc" else 15 for d in data if d[0])
        t = t * a.rounds + loads + BUILD * len(commits)
        if name == "segments" and not a.tiny:
            t += 25 * 60  # split_cost/run.py
        note = ""
        if missing(name) and not a.force:
            note = f"; skipped, the engine has no {missing(name)}"
        else:
            total += t
        print(f"{name:9} {len(points):3} configurations, {n * a.rounds:4} "
              f"runs, {t / 60:4.0f} min{note}")
    print(f"together about {total / 3600:.1f} hours on a quiet machine")


def lscpu(name):
    out = subprocess.run(["lscpu"], stdout=subprocess.PIPE, text=True).stdout
    m = re.search(rf"^{name}: *(.*)$", out, re.M)
    return m[1] if m else "?"


def report(a):
    k = split_cost
    for name, step in STEPS.items():
        print(f"\n### {step.__doc__}\n")
        path = a.out / f"{name}.jsonl"
        if not path.exists():
            var = missing(name)
            print(f"Not measured: the engine has no `{var}` yet." if var
                  else "Not measured.")
            continue
        rs = [json.loads(line) for line in open(path)]
        ok = [r for r in rs if "failed" not in r]
        if not ok:
            print("All runs failed.")
            continue
        print(f"Median of {1 + max(r['round'] for r in rs)} rounds. Other "
              "programs used at most "
              f"{max(r['others'] for r in ok):.1f} CPUs.\n")
        if missing(name):
            print(f"**Both columns are the same engine**, because it has no "
                  f"`{missing(name)}` yet.\n")
        points = sorted({r["point"] for r in ok})
        order = list(dict.fromkeys(
            v.name for p in step(a) for v in p.variants))

        def get(point, variant, threads):
            return {r["round"]: r["per_s"] for r in ok
                    if (r["point"], r["variant"], r["threads"])
                    == (point, variant, threads)}

        def num(x):
            return f"{x:,.0f}".replace(",", " ")

        threads = sorted({r["threads"] for r in ok})
        if name == "final":
            rows = []
            for p in points:
                row = [p]
                for t in threads:
                    v = [x for o in order for x in get(p, o, t).values()]
                    row.append(num(statistics.median(v)) if v else "")
                rows.append(row)
            print("Operations per second by the number of threads. TPC-C: "
                  "new orders per minute.\n")
            k.table(["Workload", *map(str, threads)], rows)
        else:
            old, new = order
            print("Operations per second. The difference is the median of "
                  "the differences within a round.\n")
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
            k.table(["Workload", "Threads", old, new, "Difference", "Range"],
                    [[str(c).replace("-", "−") if i > 3 else c
                      for i, c in enumerate(r)] for r in rows])
        for r in rs:
            if "failed" in r:
                first = r["failed"].splitlines()[0]
                print(f"\nFailed: {r['point']}, {r['variant']}: {first}")
        if name == "segments" and (a.out / "split_cost.txt").exists():
            print("\nWhat page splits cost with 1 and 64 segments is in "
                  "`split_cost.txt`.")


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
    p.add_argument("--steps", default=",".join(STEPS),
                   help="which steps to run, separated by commas")
    p.add_argument("--data", default="/dev/shm",
                   help="directory for data and log, on tmpfs or on a disk")
    p.add_argument("--disk", help="directory on a real disk for the step "
                   "fsync, because an fsync costs nothing on tmpfs")
    p.add_argument("--out", type=Path, default=ROOT / "target/bench-round")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--seconds", type=int, default=5,
                   help="time for each run of YCSB. TPC-C gets twice as much, "
                   "and split_cost half of it for each number of threads")
    p.add_argument("--warmup", type=int, default=2)
    p.add_argument("--records", type=int, default=200_000)
    p.add_argument("--warehouses", type=int, default=8)
    p.add_argument("--calm", type=float, default=2)
    p.add_argument("--plan", action="store_true", help="run nothing")
    p.add_argument("--report", action="store_true",
                   help="only write the report again")
    p.add_argument("--tiny", action="store_true", help="a test of this "
                   "script on any machine: its numbers mean nothing")
    p.add_argument("--force", action="store_true", help="run steps whose "
                   "setting the engine doesn't have, as a test")
    a = p.parse_args()
    a.steps = [s for s in STEPS if s in a.steps.split(",")] \
        if set(a.steps.split(",")) <= STEPS.keys() else p.error(
            f"the steps are {', '.join(STEPS)}")
    a.load_mb, a.tpcc_scale = 200, 1
    if a.tiny:
        global THREADS
        THREADS = [1, 64]
        a.rounds, a.seconds, a.warmup, a.records = 1, 1, 0, 2000
        a.warehouses, a.calm, a.load_mb, a.tpcc_scale = 1, 1000, 2, 0.01
        if a.out == p.get_default("out"):
            a.out = ROOT / "target/bench-round-tiny"
    if a.plan:
        return plan(a)
    a.out = a.out.resolve()
    if a.report:
        return write_report(a)
    if "fsync" in a.steps and not a.disk:
        p.error("the step fsync needs --disk")
    a.out.mkdir(parents=True, exist_ok=True)
    a.head = git("rev-parse", "--short", "HEAD").decode().strip()
    dirty = git("status", "--porcelain", "-uno").decode().strip()
    (a.out / "info.json").write_text(json.dumps({
        "date": time.strftime("%Y-%m-%d"),
        "text": {
            "Commit": a.head + (" with local changes" if dirty else ""),
            "Machine": f"{lscpu('Model name')}, {os.cpu_count()} hardware "
                       f"threads, Linux {os.uname().release}.",
            "Build": "`--release`.",
            "Method": ("**A test of the script: the numbers mean nothing.** "
                       if a.tiny else "")
                      + f"`benches/round.py`, {a.rounds} rounds. YCSB: "
                      f"{a.records} rows of 1 KB, Zipfian keys, 1 GB buffer "
                      f"pool, {a.seconds} s after a warm-up of {a.warmup} s. "
                      f"TPC-C: {a.warehouses} warehouses, {2 * a.seconds} s. "
                      "`WL_FLUSH_LOG_AT_COMMIT=0`. Files on "
                      + subprocess.run(
                          ["stat", "-f", "-c", "%T", a.data], check=True,
                          stdout=subprocess.PIPE, text=True).stdout.strip()
                      + ".",
        }}))
    a.start = time.time()
    programs = Programs(a)
    dirs = [tempfile.TemporaryDirectory(prefix="bench-round-", dir=d)
            for d in (a.data, a.disk or a.data)]
    with dirs[0] as tmp, dirs[1] as disk:
        for name in a.steps:
            if missing(name) and not a.force:
                print(f"skipped {name}: the engine has no {missing(name)}")
                continue
            if name == "segments":
                split_waits(a)
            do_step(a, name, programs, Path(tmp), Path(disk))
            write_report(a)
    print(f"done after {(time.time() - a.start) / 60:.0f} min")


if __name__ == "__main__":
    main()
