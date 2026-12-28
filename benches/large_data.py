#!/usr/bin/env python3
"""Compares this engine with 1.0.6 on a disk, with tables of ten times the
buffer pool (issue #901).

    python3 benches/large_data.py --dir DIR --build        # builds, and runs all
    python3 benches/large_data.py --dir DIR --tiny         # does it still work?
    python3 benches/large_data.py --dir DIR --plan         # what would run
    python3 benches/large_data.py --out FILE --report      # the tables

DIR has to be on the disk that is measured, with 30 GB of free space. The
machine must have nothing else to do. The program is `capi/ctest/c/large_data.c`,
linked against each of the two libraries.

What is the same for both: the size of the pool and of the log, `O_DIRECT` for
the data files, a sync of the log at each commit, checksums, the doublewrite
buffer, the rows, and the order in which they are read and written. 1.0.6 has
the best of the settings in TUNE, which the step `tune` finds out on a copy of
its files, or its defaults if none is clearly better. This engine has the same
`io_capacity` and numbers of I/O threads, and otherwise its defaults. The report
names the settings.

The step `fill` needs no quiet machine, as its times aren't used:

    python3 benches/large_data.py --dir DIR --build --steps fill --keep
    python3 benches/large_data.py --dir DIR --steps tune,compare

Each case does a fixed number of operations, and both engines must find the same
rows with the same checksum. The cases with inserts and updates change the
files, by the same rows in both engines. Each round scans the changed tables
again, and so does the end.

A run that fails, takes longer than --limit, or finds other rows is noted, and
the script goes on. The report names all of these. After a failed run that
changes the files, the rows of the two engines can differ from then on.

`compare` can run only once on the same files, as it would insert the same rows
again. Copy them before it if they are needed for longer.

A case begins with an empty pool, and when the disk is calm (see `Disk` in
round.py). The times of the shutdown, which writes what is still dirty, are
noted beside those of the case.
"""

import argparse
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE))
sys.dont_write_bytecode = True
from round import Disk  # noqa: E402

ROWS, POOL_MB, LOG_MB = 2_500_000, 256, 256
# Case, threads, operations, and other parameters. Those before the first
# insert see the files as `fill` has left them, in the first round.
CASES = [
    ("scan", 1, 0, {"table": 0}),
    ("scan", 1, 0, {"table": 1}),
    ("by_k", 1, 200_000, {}),
    ("read", 1, 100_000, {}),
    ("read", 8, 800_000, {}),
    ("read", 32, 2_000_000, {}),
    ("mix", 1, 20_000, {}),
    ("mix", 8, 160_000, {}),
    ("mix", 32, 480_000, {}),
    ("rising", 1, 300_000, {}),
    ("rising", 8, 300_000, {}),
    ("random", 1, 100_000, {}),
    ("random", 8, 200_000, {}),
]
NAMES = {
    ("scan", "seq"): "Scan in table order",
    ("scan", "rnd"): "Scan of a table filled in random order",
    ("by_k", "idx"): "Whole rows by a secondary index in random order",
    ("read", "seq"): "Single reads",
    ("mix", "seq"): "Half reads, half updates",
    ("rising", "seq"): "Inserts in rising order",
    ("random", "rnd"): "Inserts in random order",
}
# Settings of 1.0.6 that could make it faster on this disk. Its defaults are the
# first of each. The hash index is on in 1.0.6 unless the setting is 1: the
# library takes it the wrong way round.
TUNE = [
    {},
    {"read_io_threads": 16, "write_io_threads": 16},
    {"read_io_threads": 64, "write_io_threads": 64},
    {"io_capacity": 2000},
    {"io_capacity": 20000},
    {"adaptive_hash_index": 1},
]
# This engine takes these from 1.0.6. It has no hash index.
SHARED = ("io_capacity", "read_io_threads", "write_io_threads")
# Less is taken for noise, and then the defaults stay.
GAIN = 1.03
# What the settings are judged by.
TUNE_CASES = [("scan", 1, 0, {"table": 0}), ("scan", 1, 0, {"table": 1}),
              ("read", 32, 1_000_000, {}), ("mix", 32, 240_000, {}),
              ("random", 1, 50_000, {}), ("rising", 1, 200_000, {})]


class Bench:
    def __init__(self, a):
        self.a = a
        self.rows = a.rows
        self.scale = a.rows / ROWS
        self.exe = {"ours": a.ours, "1.0.6": a.theirs}
        self.disk = Disk(a.dir, float("inf") if a.tiny else a.calm_disk)
        self.disk.WAIT = 60  # there are more than 100 runs
        self.end = time.time() + a.minutes * 60

    def common(self):
        return {"buffer_pool_size": self.a.pool << 20,
                "log_file_size": self.a.log << 20,
                "log_buffer_size": 8 << 20,
                "flush_method": "O_DIRECT", "flush_log_at_trx_commit": 1}

    def ops(self, n):
        return max(int(n * self.scale), 200) if n else 0

    def run(self, version, files, case, threads, ops, extra, settings, note):
        """Runs a case, and returns the lines of its result, or None."""
        files.mkdir(exist_ok=True)
        cmd = [str(self.exe[version]), f"{files}/", case, f"rows={self.rows}",
               f"threads={threads}", f"ops={ops}"]
        cmd += [f"{k}={v}" for k, v in extra.items()]
        cmd += [f"set.{k}={v}"
                for k, v in (self.common() | settings).items()]
        state = {"before": self.disk.wait_for_calm()}
        with self.disk.watch(self.a, state):
            begin = self.disk.stat()
            # Not `subprocess.run`: its output is bytes after a timeout.
            p = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True,
                                 stderr=subprocess.STDOUT, errors="replace")
            why = ""
            try:
                out, _ = p.communicate(
                    timeout=None if case == "fill" else self.a.limit)
            except subprocess.TimeoutExpired:
                p.kill()
                out, _ = p.communicate()
                why = f"killed after {self.a.limit:.0f} s"
            end = self.disk.stat()
        # Of the whole disk, with the start and the shutdown. What the kernel
        # counts for a process is far too much for small writes to the log.
        mb = {"disk_read_mb": (end[2] - begin[2]) / 2048,
              "disk_write_mb": (end[6] - begin[6]) / 2048}
        if not why and p.returncode:
            why = f"exit {p.returncode}"
        if not why and not re.search(r"^RESULT ", out, re.M):
            why = "no result"
        if why:
            self.failed(f"{' '.join(cmd)}: {why}", note, out[-3000:])
            return None
        found = []
        for line in re.findall(r"^RESULT (.*)$", out, re.M):
            row = {"version": version, "settings": settings, "ops": ops,
                   **note, **json.loads(line), **mb, "disk": state}
            row["per_s"] = row["rows"] / row["secs"]
            found.append(row)
            with open(self.a.out, "a") as f:
                f.write(json.dumps(row) + "\n")
            print(f"{time.strftime('%H:%M:%S')} {note.get('step')} "
                  f"{version:6} {row['case']:7} {row['table']} "
                  f"{row['threads']:3} threads {row['per_s']:10.0f} rows/s "
                  f"{row['secs']:7.1f} s, shutdown {row['shutdown_s']:5.1f} s"
                  f"{', disk slow' if state['slow'] > 0.1 else ''}",
                  flush=True)
        shown = re.search(r"^SETTINGS (.*)$", out, re.M)
        if shown and case == "fill":
            with open(self.a.out, "a") as f:
                f.write(json.dumps({"step": "settings", "version": version,
                                    "all": json.loads(shown[1])}) + "\n")
        return found

    def failed(self, what, note, out=""):
        print(f"FAILED: {what}\n{out}", flush=True)
        with open(self.a.out, "a") as f:
            f.write(json.dumps({**note, "step": "failed", "in": note["step"],
                                "what": what, "output": out}) + "\n")

    def same(self, results, note):
        """All versions must have found the same rows."""
        if None in results.values():
            return
        seen = {tuple((r["rows"], r["sum"]) for r in rows)
                for rows in results.values()}
        if len(seen) != 1:
            self.failed("the engines don't have the same rows: " + ", ".join(
                f"{v}: {[(r['case'], r['table'], r['rows'], r['sum']) for r in rows]}"
                for v, rows in results.items()), note)

    def files(self, version):
        return self.a.dir / f"large-data-{version}"

    def fill(self):
        out = {}
        for v in self.exe:
            shutil.rmtree(self.files(v), ignore_errors=True)
            # Only the order of the random table is random, so it may have
            # threads. The time isn't one of the results.
            out[v] = self.run(v, self.files(v), "fill", 8, 0, {"batch": 1000},
                              {"io_capacity": 2000}, {"step": "fill"})
            if out[v] is None:
                sys.exit("without the tables there is nothing to compare")
            size = sum(f.stat().st_size for f in self.files(v).rglob("*.ibd"))
            print(f"{v}: {size / 1e9:.2f} GB in the tables", flush=True)
        self.same(out, {"step": "fill"})

    def tune(self):
        """The best settings of 1.0.6, by the geometric mean over the cases."""
        copy = self.a.dir / "large-data-tune"
        shutil.rmtree(copy, ignore_errors=True)
        shutil.copytree(self.files("1.0.6"), copy)
        os.sync()
        speed = [[] for _ in TUNE]
        done = {"rising": 0, "random": 0}
        for r in range(self.a.tune_rounds):
            for n, (case, threads, ops, extra) in enumerate(TUNE_CASES):
                ops = self.ops(ops)
                order = list(range(len(TUNE)))
                random.shuffle(order)
                for i in order:
                    extra = extra | {"seed": 1000 + 100 * r + n}
                    if case in done:
                        extra["from"] = done[case]
                        done[case] += ops
                    rows = self.run("1.0.6", copy, case, threads, ops, extra,
                                    TUNE[i], {"step": "tune", "round": r})
                    speed[i].append(rows[0]["per_s"] if rows else None)
        shutil.rmtree(copy)
        # Without the runs of the defaults that have failed. Settings with
        # which another one has failed are out.
        means = [statistics.geometric_mean(q) if q and all(q) else 0
                 for q in ([(x or 0) / y for x, y in zip(s, speed[0]) if y]
                           for s in speed)]
        for settings, mean in zip(TUNE, means):
            print(f"{mean:6.3f} {settings}")
        top = max(means)
        best = TUNE[means.index(top)] if top >= GAIN else {}
        with open(self.a.out, "a") as f:
            f.write(json.dumps({"step": "best", "settings": best,
                                "means": means}) + "\n")
        return best

    def best(self):
        """What `tune` has found."""
        found = [r for r in read(self.a.out) if r["step"] == "best"]
        return found[-1]["settings"] if found else {}

    def compare(self):
        best = self.best()
        settings = {"ours": {k: v for k, v in best.items() if k in SHARED},
                    "1.0.6": best}
        for v, changed in settings.items():
            print(f"{v}: {self.common() | changed}", flush=True)
        done = {"rising": 0, "random": 0}
        for r in range(self.a.rounds):
            for n, (case, threads, ops, extra) in enumerate(CASES):
                if time.time() > self.end:
                    print(f"left out, no time: round {r}, {case}", flush=True)
                    continue
                ops = self.ops(ops)
                extra = extra | {"seed": 100 * r + n}
                if case in done:
                    extra["from"] = done[case]
                    done[case] += ops
                order = list(self.exe)
                random.shuffle(order)
                note = {"step": "compare", "round": r, "common": self.common()}
                self.same({v: self.run(v, self.files(v), case, threads, ops,
                                       extra, settings[v], note)
                           for v in order}, note)
        note = {"step": "check"}
        for table in range(3):
            self.same({v: self.run(v, self.files(v), "scan", 1, 0,
                                   {"table": table}, {}, note)
                       for v in self.exe}, note)


def read(out):
    return [json.loads(x) for x in open(out)] if out.exists() else []


def report(out):
    rows = [r for r in read(out) if r["step"] == "compare"]
    by = {}
    for r in rows:
        by.setdefault((r["case"], r["table"], r["threads"]), {}).setdefault(
            r["version"], {})[r["round"]] = r
    print("| Case | Threads | Rows/s | 1.0.6 | Times as fast | p99 | 1.0.6 "
          "| Read, MB | 1.0.6 | Written, MB | 1.0.6 | CPU, µs per row "
          "| 1.0.6 |")
    print("|---|" + "---:|" * 12)
    for (case, table, threads), v in by.items():
        ours, old = v.get("ours", {}), v.get("1.0.6", {})
        both = sorted(set(ours) & set(old))
        if not both:
            print(f"| {NAMES[case, table]} | {threads} | not in both |")
            continue

        def mid(x, f):
            return statistics.median(f(r) for r in x.values())
        quotients = [ours[i]["per_s"] / old[i]["per_s"] for i in both]
        cells = [NAMES[case, table], threads,
                 *(f"{mid(x, lambda r: r['per_s']):,.0f}"
                   for x in (ours, old)),
                 f"{statistics.median(quotients):.2f} "
                 f"({min(quotients):.2f} to {max(quotients):.2f})"]
        single = case not in ("scan", "by_k")
        cells += [f"{mid(x, lambda r: r['p99_us']):,.0f} µs" if single else ""
                  for x in (ours, old)]
        cells += [f"{mid(x, lambda r: r['disk_read_mb']):,.0f}"
                  for x in (ours, old)]
        cells += [f"{mid(x, lambda r: r['disk_write_mb']):,.0f}"
                  for x in (ours, old)]
        cells += [f"{mid(x, lambda r: r['cpu_s'] / r['rows'] * 1e6):.1f}"
                  for x in (ours, old)]
        print("| " + " | ".join(map(str, cells)) + " |")
    print()
    for v in ("ours", "1.0.6"):
        used = {json.dumps(r["common"] | r["settings"]) for r in rows
                if r["version"] == v}
        print(f"Settings of {v}, the others are defaults: {' or '.join(used)}")
    slow = sum(r["disk"]["slow"] > 0.1 for r in rows)
    print(f"\n{len(rows)} runs, the disk was slow in {slow} of them.")
    failed = [r for r in read(out) if r["step"] == "failed"]
    print(f"{len(failed)} failed or found other rows.")
    for r in failed:
        print(f"- {r['in']}, round {r.get('round', '-')}: {r['what']}")


def main():
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--dir", type=Path)
    p.add_argument("--out", type=Path,
                   default=ROOT / "target/large-data.jsonl")
    p.add_argument("--target", type=Path, default=Path(
        os.environ.get("CARGO_TARGET_DIR", ROOT / "target")))
    p.add_argument("--ours", type=Path)
    p.add_argument("--theirs", type=Path)
    p.add_argument("--steps", default="fill,tune,compare")
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--tune-rounds", type=int, default=1)
    p.add_argument("--rows", type=int, default=ROWS)
    p.add_argument("--pool", type=int, default=POOL_MB, help="MB")
    p.add_argument("--log", type=int, default=LOG_MB,
                   help="MB, for each of the two files")
    p.add_argument("--calm-disk", type=float, default=0.8,
                   help="ms for a flush")
    p.add_argument("--limit", type=float, default=600,
                   help="s for a run, but for `fill`")
    p.add_argument("--minutes", type=float, default=float("inf"),
                   help="`compare` starts no more cases after that")
    for flag in ("--build", "--tiny", "--plan", "--report", "--keep"):
        p.add_argument(flag, action="store_true")
    a = p.parse_args()
    if a.report:
        return report(a.out)
    if a.tiny:
        a.rows, a.pool, a.log = 50_000, 5, 8
    if a.plan:
        for case, threads, ops, extra in CASES:
            print(f"{case:7} {threads:3} threads {ops:9} {extra}")
        print(f"{a.rounds} rounds, and {len(TUNE) * len(TUNE_CASES)} runs of "
              f"`tune` for each of {a.tune_rounds} rounds")
        return
    if a.build:
        subprocess.run(["cargo", "build", "--release", "-p",
                        "innodb-capi-ctest", "--features", "c-oracle",
                        "--bin", "large_data"], cwd=ROOT, check=True)
    release = a.target / "release"
    a.ours = a.ours or release / "large_data"
    a.theirs = a.theirs or max(
        (release / "build").rglob("oracle-progs/large_data"),
        key=lambda f: f.stat().st_mtime)
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.dir.mkdir(parents=True, exist_ok=True)
    b = Bench(a)
    begin = time.time()
    for step in a.steps.split(","):
        getattr(b, step)()
        print(f"{step}: done after {time.time() - begin:.0f} s", flush=True)
    if not a.keep:
        for v in b.exe:
            shutil.rmtree(b.files(v))
    report(a.out)


if __name__ == "__main__":
    main()
