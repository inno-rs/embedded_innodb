#!/usr/bin/env python3
"""What page splits and the exclusive index latch cost (issue #308, step 4).

    python3 benches/split_cost/run.py            # everything, 25 minutes and more
    python3 benches/split_cost/run.py --tables   # only the tables of the last run
    python3 benches/split_cost/run.py --compare split   # old and new split

The first compares 1 and 64 rollback segments. With `--compare split`, it is
the two ways to split and merge pages in the prefix format, and there are also
deletes, whose pages purge merges.

Builds benches/split_cost.rs twice: with the engine as it is, and with
counters.patch applied to a copy of the working tree. The results are kept in
target/split-cost/results-*.txt. Data and log go to a new directory in /dev/shm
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
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
OUT = ROOT / "target/split-cost"
RESULTS = OUT / "results-segments.txt"

THREADS = [1, 2, 4, 8, 16, 32]
DELETE_THREADS = [1, 8, 32]
# What is compared: name, rollback segments, environment.
SETTINGS = {
    "segments": [(f"{n} rollback segment(s)", n,
                  {"INNODB_PAGE_FORMAT": "plain", "INNODB_PAGE_SPLIT": "old"})
                 for n in (1, 64)],
    "split": [(f"{s} split", 64,
               {"INNODB_PAGE_FORMAT": "prefix", "INNODB_PAGE_SPLIT": s})
              for s in ("old", "new")],
}
# Name, order of the keys, bytes per row, percentage of reads.
WORKLOADS = [
    ("random, 50 B", "random", 50, 0),
    ("rising, 50 B", "rising", 50, 0),
    ("random, 1 KB", "random", 1000, 0),
    ("rising, 1 KB", "rising", 1000, 0),
    ("95 % reads, 1 KB", "random", 1000, 95),
]
FALLING = [("falling, 50 B", "falling", 50, 0)]
DELETES = [
    ("random deletes, 50 B", "random", 50, "delete"),
    ("rising deletes, 50 B", "rising", 50, "delete"),
]
SPLIT_WAITS = ["index_s", "index_x", "page_upper"]


def build(src, target, bench="split_cost"):
    cmd = ["cargo", "bench", "--bench", bench, "--no-run",
           "--message-format", "json", "--target-dir", target]
    out = subprocess.run(cmd, cwd=src, check=True, stdout=subprocess.PIPE)
    for line in out.stdout.splitlines():
        m = json.loads(line)
        if m.get("executable") and m["target"]["name"] == bench:
            return m["executable"]
    raise SystemExit(f"cargo built no {bench}")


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
    """CPU time used so far on the CPUs that this process may use."""
    mine, busy = {f"cpu{i}" for i in os.sched_getaffinity(0)}, 0
    with open("/proc/stat") as f:
        for name, *t in map(str.split, f):
            if name in mine:
                t = [int(x) for x in t[:8]]
                busy += sum(t) - t[3] - t[4]
    return busy / os.sysconf("SC_CLK_TCK")


def wait_for_calm(limit):
    """Waits until other programs use fewer than `limit` CPUs."""
    start, told = time.time(), 0
    while limit != float("inf"):
        busy, t = busy_seconds(), time.time()
        time.sleep(1)
        others = (busy_seconds() - busy) / (time.time() - t)
        if others < limit:
            return
        if time.time() - start > 600 * (told + 1):
            told += 1
            print(f"waiting for {10 * told} minutes: other programs use "
                  f"{others:.0f} CPUs", file=sys.stderr, flush=True)


def own_seconds():
    t = os.times()
    return t.user + t.system + t.children_user + t.children_system


def measure(a, exes, tmp):
    def data(workload, tables, setting):
        _, order, row, reads = workload
        kind = "delete" if reads == "delete" else "insert"
        return tmp / f"{kind}-{order}-{row}-{tables}-{setting[0]}"

    def env(workload, setting):
        # A run deletes all rows: fewer of them.
        mb = {"SPLIT_COST_LOAD_MB": str(a.delete_mb)} \
            if workload[3] == "delete" else {}
        return os.environ | setting[2] | mb

    def load(args):
        workload, tables, setting = args
        d = data(*args)
        d.mkdir()
        subprocess.run([*pin, exes["plain"], "load", d, workload[1],
                        str(workload[2]), str(tables), str(setting[1])],
                       check=True, stdout=subprocess.DEVNULL,
                       env=env(workload, setting))
        for log in d.glob("ib_logfile*"):  # made again at the next start
            log.unlink()

    pin = ["taskset", "-c", a.cpus]
    settings = SETTINGS[a.compare]
    if a.compare == "segments":
        configs = [(b, w, t, s, THREADS) for w in WORKLOADS for s in settings
                   for b, t in (("plain", 1), ("plain", max(THREADS)),
                                ("counters", 1))]
        # What limits separate tables: two rounds are enough to name it.
        extra = [("counters", w, max(THREADS), settings[-1], THREADS)
                 for w in WORKLOADS]
    else:
        configs = [(b, w, 1, s, THREADS) for w in WORKLOADS + FALLING
                   for s in settings for b in ("plain", "counters")]
        configs += [(b, w, 1, s, [n]) for w in DELETES for s in settings
                    for b in ("plain", "counters") for n in DELETE_THREADS]
        extra = []
    kinds = {data(w, t, s): (w, t, s) for _, w, t, s, _ in configs}
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(load, kinds.values()))
    print(f"loaded after {time.time() - a.start:.0f} s", flush=True)
    measured = repeated = 0
    with open(RESULTS, "w") as out:
        for round_ in range(a.rounds):
            todo = configs + (extra if round_ < 2 else [])
            random.shuffle(todo)
            while todo and measured < a.minutes * 60:
                config = todo.pop()
                b, workload, tables, setting, threads = config
                name, order, row, reads = workload
                wait_for_calm(a.calm)
                run = tmp / "run"
                shutil.copytree(data(workload, tables, setting), run)
                threads = random.sample(threads, len(threads))
                # Deletes end when no row is left.
                seconds = 120 if reads == "delete" else a.seconds
                busy, own, t = busy_seconds(), own_seconds(), time.time()
                p = subprocess.run(
                    [*pin, exes[b], "run", run, order, str(row), str(tables),
                     str(reads), str(seconds), *map(str, threads)],
                    check=True, stdout=subprocess.PIPE, text=True,
                    env=env(workload, setting))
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
                              "setting": setting[0], "round": round_,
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


def tables(compare):
    rs = [json.loads(line) for line in open(RESULTS)]
    others = [r["others"] for r in rs]
    print("CPUs busy with other programs:",
          spread(others, lambda x: f"{x:.0f}"))
    many = max(THREADS)
    segments = compare == "segments"
    workloads = WORKLOADS if segments else WORKLOADS + FALLING

    def get(b, w, t, setting, n):
        """Results by round."""
        return {r["round"]: r for r in rs
                if (r["build"], r["workload"], r["tables"], r["setting"],
                    r["threads"]) == (b, w, t, setting, n)}

    def k(x):
        return f"{x / 1000:.1f}"

    for setting, *_ in SETTINGS[compare]:
        print(f"\n## {setting[0].upper() + setting[1:]}\n")
        print("Thousand operations per second, one table: median (range)\n")
        table(["Workload", *map(str, THREADS)],
              [[w, *(spread([r["per_s"] for r in
                             get("plain", w, 1, setting, n).values()], k)
                     for n in THREADS)] for w, *_ in workloads])
        if segments:
            print("\nThe same with a table per thread\n")
            table(["Workload", *map(str, THREADS)],
                  [[w, *(spread(
                      [r["per_s"] for r in
                       get("plain", w, many, setting, n).values()], k)
                         for n in THREADS)] for w, *_ in workloads])

            print("\nUpper limit of the gain, from separate tables "
                  "(corrected by the ratio with one thread)\n")
            rows = []
            for w, *_ in workloads:
                one, one_each = (statistics.median(
                    r["per_s"] for r in get("plain", w, t, setting, 1).values())
                    for t in (1, many))
                one /= one_each
                row = [w]
                for n in THREADS[1:]:
                    a = get("plain", w, 1, setting, n)
                    b = get("plain", w, many, setting, n)
                    row.append(spread([b[i]["per_s"] * one / a[i]["per_s"] - 1
                                       for i in a.keys() & b.keys()], percent))
                rows.append(row)
            table(["Workload", *map(str, THREADS[1:])], rows)

        print("\nUpper limit of the gain, from the waits: 1/(1 - share) - 1\n")
        rows = []
        for w, *_ in workloads:
            row = [w]
            for n in THREADS[1:]:
                v = [sum(r[c] for c in SPLIT_WAITS) / r["wall_ns"]
                     for r in get("counters", w, 1, setting, n).values()]
                row.append(spread([1 / (1 - x) - 1 for x in v], percent))
            rows.append(row)
        table(["Workload", *map(str, THREADS[1:])], rows)

        for t in (1, many):
            if t == many and not get("counters", workloads[0][0], t, setting,
                                     1):
                continue
            print(f"\nShares of the threads' time in %, {t} table(s), "
                  "medians\n")
            waits = ["index_s", "index_x", "page_upper", "page_leaf",
                     "rseg", "trx_sys", "lock_sys", "log_mutex"]
            rows = []
            for w, *_ in workloads:
                for n in THREADS:
                    g = list(get("counters", w, t, setting, n).values())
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
        for w, *_ in workloads:
            for n in THREADS:
                g = list(get("counters", w, 1, setting, n).values())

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
                   for plain in [get("plain", w, 1, setting, n)]
                   for i, r in get("counters", w, 1, setting, n).items()
                   if i in plain],
                  percent) for n in THREADS)] for w, *_ in workloads])

    if not segments:
        delete_tables(get, k)


def delete_tables(get, k):
    """What the two ways to merge pages cost, each beside the other."""
    names = [s[0] for s in SETTINGS["split"]]
    print("\n## Deletes\n\nThousand deletes per second. With purge: until it "
          "has removed all rows and merged the pages.\n")
    rows = []
    for w, *_ in DELETES:
        for n in DELETE_THREADS:
            rows.append([w, n] + [
                spread([r[c] for r in get("plain", w, 1, s, n).values()], k)
                for c in ("per_s", "purged_per_s") for s in names])
    table(["Workload", "Threads", *names, *(f"{s}, with purge"
                                            for s in names)], rows)

    print("\nFrom the counters, medians. The first two are shares of the "
          "deleting threads' time. The rest is what purge did in the "
          "background, and its times add up over its threads.\n")
    rows = []
    for w, *_ in DELETES:
        for n in DELETE_THREADS:
            for s in names:
                g = list(get("counters", w, 1, s, n).values())

                def med(f):
                    return statistics.median(map(f, g))

                def ms(c):
                    return f"{med(lambda r: r['bg_' + c]) / 1e6:.0f}"
                rows.append([
                    w, n, s,
                    share(med(lambda r: sum(r[c] for c in SPLIT_WAITS)
                              / r["wall_ns"])),
                    share(med(lambda r: r["page_leaf"] / r["wall_ns"])),
                    f"{med(lambda r: r['bg_n_pages_freed']):.0f}",
                    f"{med(lambda r: r['bg_n_index_x']):.0f}",
                    f"{med(lambda r: r['bg_n_merge_steps']):.0f}",
                    ms("hold_x"), ms("merge_steps"), ms("index_x"),
                    ms("page_upper"), ms("page_leaf")])
    table(["Workload", "Threads", "Merges", "Split waits, %",
           "Leaf waits, %", "Pages freed", "Exclusive latches",
           "Merge steps", "Held exclusively, ms", "In merge steps, ms",
           "Waited for the exclusive latch, ms", "For upper pages, ms",
           "For leaves, ms"], rows)


def main():
    global OUT, RESULTS
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--tables", action="store_true",
                   help="only print the tables of the last run")
    p.add_argument("--compare", choices=SETTINGS, default="segments")
    p.add_argument("--delete-mb", type=int, default=5, help="user bytes that "
                   "a run with deletes begins with")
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
    OUT, RESULTS = a.out, a.out / f"results-{a.compare}.txt"
    if not a.tables:
        OUT.mkdir(parents=True, exist_ok=True)
        exes = {"plain": build(ROOT, OUT.parent),
                "counters": build_with_counters()}
        a.start = time.time()
        with tempfile.TemporaryDirectory(prefix="split-cost-",
                                         dir=a.data) as tmp:
            measure(a, exes, Path(tmp))
    tables(a.compare)


if __name__ == "__main__":
    main()
