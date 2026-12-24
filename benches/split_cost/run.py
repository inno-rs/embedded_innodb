#!/usr/bin/env python3
"""What page splits and the exclusive index latch cost (issue #308, step 4).

    python3 benches/split_cost/run.py            # everything, 25 minutes and more
    python3 benches/split_cost/run.py --tables   # only the tables of the last run

Builds benches/split_cost.rs twice: with the engine as it is, and with
counters.patch applied to a copy of the working tree. The results are kept in
target/split-cost/results.txt. Data and log go to a new directory in /dev/shm
(or --data), which is deleted at the end; that needs about 15 GB of memory,
buffer pool included. It waits while other programs keep the machine busy.
"""

import argparse
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
OUT = ROOT / "target/split-cost"
RESULTS = OUT / "results.txt"

THREADS = [1, 2, 4, 8, 16, 32]
RSEGS = [1, 64]
# Name, order of the keys, bytes per row, percentage of reads.
WORKLOADS = [
    ("random, 50 B", "random", 50, 0),
    ("rising, 50 B", "rising", 50, 0),
    ("random, 1 KB", "random", 1000, 0),
    ("rising, 1 KB", "rising", 1000, 0),
    ("95 % reads, 1 KB", "random", 1000, 95),
]
SPLIT_WAITS = ["index_s", "index_x", "page_upper"]


def build(src, target):
    cmd = ["cargo", "bench", "--bench", "split_cost", "--no-run", "-j", "12",
           "--message-format", "json", "--target-dir", target]
    out = subprocess.run(cmd, cwd=src, check=True, stdout=subprocess.PIPE)
    for line in out.stdout.splitlines():
        m = json.loads(line)
        if m.get("executable") and m["target"]["name"] == "split_cost":
            return m["executable"]
    raise SystemExit("cargo built no split_cost")


def build_with_counters():
    src = OUT / "src"
    shutil.rmtree(src, ignore_errors=True)
    files = subprocess.run(["git", "ls-files", "-z"], cwd=ROOT, check=True,
                           stdout=subprocess.PIPE, text=True).stdout
    for f in filter(None, files.split("\0")):
        if (ROOT / f).is_file():
            (src / f).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / f, src / f)
    subprocess.run(["patch", "-p1", "-s", "-i", HERE / "counters.patch"],
                   cwd=src, check=True)
    return build(src, OUT / "target")


def busy_seconds():
    """CPU time used by the whole machine so far."""
    with open("/proc/stat") as f:
        t = [int(x) for x in f.readline().split()[1:9]]
    return (sum(t) - t[3] - t[4]) / os.sysconf("SC_CLK_TCK")


def wait_for_calm(limit):
    """Waits until other programs use fewer than `limit` CPUs."""
    while True:
        busy, t = busy_seconds(), time.time()
        time.sleep(1)
        if (busy_seconds() - busy) / (time.time() - t) < limit:
            return


def own_seconds():
    t = os.times()
    return t.user + t.system + t.children_user + t.children_system


def measure(a, exes, tmp):
    def data(order, row, tables, rsegs):
        return tmp / f"{order}-{row}-{tables}-{rsegs}"

    def load(args):
        d = data(*args)
        d.mkdir()
        subprocess.run([*pin, exes["plain"], "load", d, *map(str, args)],
                       check=True, stdout=subprocess.DEVNULL)
        for log in d.glob("ib_logfile*"):  # made again at the next start
            log.unlink()

    pin = ["taskset", "-c", a.cpus]
    kinds = {(o, row) for _, o, row, _ in WORKLOADS}
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(load, [(*k, t, r) for k in sorted(kinds)
                             for t in (1, max(THREADS)) for r in RSEGS]))
    print(f"loaded after {time.time() - a.start:.0f} s", flush=True)

    configs = [(b, w, t, r) for w in WORKLOADS for r in RSEGS
               for b, t in (("plain", 1), ("plain", max(THREADS)),
                            ("counters", 1))]
    # What limits separate tables: two rounds are enough to name it.
    extra = [("counters", w, max(THREADS), 64) for w in WORKLOADS]
    measured = repeated = 0
    with open(RESULTS, "w") as out:
        for round_ in range(a.rounds):
            todo = configs + (extra if round_ < 2 else [])
            random.shuffle(todo)
            while todo and measured < a.minutes * 60:
                config = todo.pop()
                b, (name, order, row, reads), tables, rsegs = config
                wait_for_calm(a.calm)
                run = tmp / "run"
                shutil.copytree(data(order, row, tables, rsegs), run)
                threads = random.sample(THREADS, len(THREADS))
                busy, own, t = busy_seconds(), own_seconds(), time.time()
                p = subprocess.run(
                    [*pin, exes[b], "run", run, order, str(row), str(tables),
                     str(reads), str(a.seconds), *map(str, threads)],
                    check=True, stdout=subprocess.PIPE, text=True)
                t = time.time() - t
                others = (busy_seconds() - busy - own_seconds() + own) / t
                shutil.rmtree(run)
                measured += t
                if others > 1.5 * a.calm:
                    # Too much else was going on: again, later in the round.
                    repeated += 1
                    todo.insert(0, config)
                    continue
                for line in p.stdout.splitlines():
                    if line.startswith("RESULT "):
                        r = {k: float(v) for k, v in
                             re.findall(r"(\w+)=(\S+)", line)}
                        r |= {"build": b, "workload": name, "tables": tables,
                              "rsegs": rsegs, "round": round_,
                              "others": others}
                        out.write(json.dumps(r) + "\n")
                out.flush()
            print(f"round {round_ + 1} of {a.rounds} after "
                  f"{time.time() - a.start:.0f} s, {measured:.0f} s of them "
                  f"measuring, {repeated} runs repeated", flush=True)


def spread(v, f):
    return f"{f(statistics.median(v))} ({f(min(v))} to {f(max(v))})"


def percent(x):
    return f"{100 * x:+.0f} %".replace("-", "−")


def share(x):
    return f"{100 * x:.1f}" if x < 0.0995 else f"{100 * x:.0f}"


def table(head, rows):
    print("|" + "|".join(head) + "|")
    print("|---|" + "---:|" * (len(head) - 1))
    for r in rows:
        print("| " + " | ".join(map(str, r)) + " |")


def tables():
    rs = [json.loads(line) for line in open(RESULTS)]
    others = [r["others"] for r in rs]
    print("CPUs busy with other programs:",
          spread(others, lambda x: f"{x:.0f}"))
    many = max(THREADS)

    def get(b, w, t, rsegs, n):
        """Results by round."""
        return {r["round"]: r for r in rs
                if (r["build"], r["workload"], r["tables"], r["rsegs"],
                    r["threads"]) == (b, w, t, rsegs, n)}

    def k(x):
        return f"{x / 1000:.1f}"

    for rsegs in RSEGS:
        print(f"\n## {rsegs} rollback segment(s)\n")
        print("Thousand operations per second, one table: median (range)\n")
        table(["Workload", *map(str, THREADS)],
              [[w, *(spread([r["per_s"] for r in
                             get("plain", w, 1, rsegs, n).values()], k)
                     for n in THREADS)] for w, *_ in WORKLOADS])
        print("\nThe same with a table per thread\n")
        table(["Workload", *map(str, THREADS)],
              [[w, *(spread([r["per_s"] for r in
                             get("plain", w, many, rsegs, n).values()], k)
                     for n in THREADS)] for w, *_ in WORKLOADS])

        print("\nUpper limit of the gain, from separate tables (corrected by "
              "the ratio with one thread)\n")
        rows = []
        for w, *_ in WORKLOADS:
            one = statistics.median(
                r["per_s"] for r in get("plain", w, 1, rsegs, 1).values())
            one /= statistics.median(
                r["per_s"] for r in get("plain", w, many, rsegs, 1).values())
            row = [w]
            for n in THREADS[1:]:
                a = get("plain", w, 1, rsegs, n)
                b = get("plain", w, many, rsegs, n)
                row.append(spread([b[i]["per_s"] * one / a[i]["per_s"] - 1
                                   for i in a.keys() & b.keys()], percent))
            rows.append(row)
        table(["Workload", *map(str, THREADS[1:])], rows)

        print("\nUpper limit of the gain, from the waits: 1/(1 - share) - 1\n")
        rows = []
        for w, *_ in WORKLOADS:
            row = [w]
            for n in THREADS[1:]:
                v = [sum(r[c] for c in SPLIT_WAITS) / r["wall_ns"]
                     for r in get("counters", w, 1, rsegs, n).values()]
                row.append(spread([1 / (1 - x) - 1 for x in v], percent))
            rows.append(row)
        table(["Workload", *map(str, THREADS[1:])], rows)

        for t in (1, many):
            if t == many and rsegs == 1:
                continue
            print(f"\nShares of the threads' time in %, {t} table(s), "
                  "medians\n")
            waits = ["index_s", "index_x", "page_upper", "page_leaf",
                     "rseg", "trx_sys", "lock_sys", "log_mutex"]
            rows = []
            for w, *_ in WORKLOADS:
                for n in THREADS:
                    g = list(get("counters", w, t, rsegs, n).values())
                    if not g:
                        continue

                    def med(f):
                        return statistics.median(map(f, g))
                    split = [sum(r[c] for c in SPLIT_WAITS) / r["wall_ns"]
                             for r in g]
                    rows.append(
                        [w, n, spread(split, share)]
                        + [share(med(lambda r: r[c] / r["wall_ns"]))
                           for c in waits]
                        # Undo and file space pages, and room in the log.
                        + [share(med(lambda r: (r["page_other"]
                                                + r["log_space"])
                                     / r["wall_ns"])),
                           share(med(lambda r: r["cpu_ns"] / r["wall_ns"]))])
            table(["Workload", "Threads", "All split waits", *waits, "other",
                   "CPU"], rows)

        print("\nSplits and the exclusive index latch, one table, medians\n")
        rows = []
        for w, *_ in WORKLOADS:
            for n in THREADS:
                g = list(get("counters", w, 1, rsegs, n).values())

                def med(f):
                    return statistics.median(map(f, g))
                rows.append([
                    w, n,
                    share(med(lambda r: r["n_leaf_splits"] / r["inserts"])),
                    f"{med(lambda r: r['n_index_x'] / max(r['n_leaf_splits'], 1)):.1f}",
                    share(med(lambda r: r["n_index_s_waits"]
                              / r["n_index_s"])),
                    # Of the elapsed time, not of the sum over the threads.
                    share(med(lambda r: r["hold_x"] * n / r["wall_ns"])),
                    share(med(lambda r: r["tree_mtr"] * n / r["wall_ns"])),
                    f"{med(lambda r: r['hold_x'] / max(r['n_index_x'], 1)) / 1000:.0f}",
                    share(med(lambda r: r["wait_in_x"]
                              / max(r["hold_x"], 1)))])
        table(["Workload", "Threads", "Inserts that split, %",
               "Exclusive latches per split",
               "Shared latch had to wait, %", "Held exclusively, % of time",
               "Its mini-transactions, % of time", "Held for, µs",
               "Of that waiting, %"], rows)

        print("\nThroughput with counters against without\n")
        table(["Workload", *map(str, THREADS)],
              [[w, *(spread(
                  [r["per_s"] / plain[i]["per_s"] - 1
                   for plain in [get("plain", w, 1, rsegs, n)]
                   for i, r in get("counters", w, 1, rsegs, n).items()
                   if i in plain],
                  percent) for n in THREADS)] for w, *_ in WORKLOADS])


def main():
    global OUT, RESULTS
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--tables", action="store_true",
                   help="only print the tables of the last run")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--seconds", type=float, default=0.5,
                   help="time for each point")
    p.add_argument("--minutes", type=float, default=25,
                   help="stop after measuring for this long")
    p.add_argument("--calm", type=float, default=22, help="start a run when "
                   "other programs use fewer CPUs than this, and repeat it "
                   "if they used 1.5 times as many meanwhile")
    p.add_argument("--data", default="/dev/shm",
                   help="directory for data and log")
    p.add_argument("--out", type=Path, default=OUT, help="directory for the "
                   "results; the programs are built there and beside it")
    p.add_argument("--cpus", default="0-31", help="CPUs to run on (one "
                   "hardware thread of each core)")
    a = p.parse_args()
    OUT, RESULTS = a.out, a.out / "results.txt"
    if not a.tables:
        OUT.mkdir(parents=True, exist_ok=True)
        exes = {"plain": build(ROOT, OUT.parent),
                "counters": build_with_counters()}
        a.start = time.time()
        with tempfile.TemporaryDirectory(prefix="split-cost-",
                                         dir=a.data) as tmp:
            measure(a, exes, Path(tmp))
    tables()


if __name__ == "__main__":
    main()
