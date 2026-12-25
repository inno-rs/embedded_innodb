#!/usr/bin/env python3
"""Reads the coverage that `llvm-cov export` wrote and prints a table by
module, then the functions and the branches that no test reached. Writes the
counts of the lines to a second file, in the format of lcov. Test code doesn't
count. See .github/coverage.sh."""
import collections
import json
import os
import re
import sys

root = os.getcwd() + "/"
sources = {}


def source(file):
    """The lines of `file`, and which of them are engine code."""
    if file not in sources:
        lines = open(root + file).read().split("\n")
        ours = [True] * (len(lines) + 2)
        test = False
        for i, line in enumerate(lines):
            if re.match(r"(pub(\(.*\))? )?mod \w+ \{", line):
                test = any("cfg(test)" in x or "cfg(all(test" in x
                           for x in lines[max(0, i - 3):i])
            ours[i + 1] = not test
            if line == "}":
                test = False
        sources[file] = lines, ours
    return sources[file]


def engine_file(path):
    if not path.startswith(root):
        return None
    file = path[len(root):]
    test = re.search(r"^src/tests/|_tests?\.rs$|/tests/|^capi/ctest/", file)
    return None if test or not re.match("src/|capi/", file) else file


def module(file):
    parts = file.split("/")
    return "capi" if parts[0] == "capi" else "/".join(parts[1:-1]) or "src"


data = json.load(open(sys.argv[1]))["data"][0]

# For each function (by the place where it begins) its regions and counts,
# over all programs and all types that it was compiled for.
functions = collections.defaultdict(dict)
names = {}
for f in data["functions"]:
    file = engine_file(f["filenames"][0])
    regions = [r for r in f["regions"] if r[7] == 0 and r[5] == 0]
    if not file or not regions or not source(file)[1][regions[0][0]]:
        continue
    key = file, regions[0][0], regions[0][1]
    names[key] = f["name"]
    for r in regions:
        place = tuple(r[:4])
        functions[key][place] = functions[key].get(place, 0) + r[4]

# Lines, regions and functions: how many there are, and how many were reached.
table = collections.defaultdict(lambda: [0] * 6)
lcov = open(sys.argv[2], "w")
for f in data["files"]:
    file = engine_file(f["filename"])
    if not file:
        continue
    ours = source(file)[1]
    by_line = collections.defaultdict(list)
    for s in f["segments"]:
        by_line[s[0]].append(s)
    before = None
    row = table[module(file)]
    print(f"SF:{file}", file=lcov)
    for line in range(1, len(ours)):
        here = by_line.get(line, [])
        entries = [s[2] for s in here if s[3] and s[4] and not s[5]]
        counts = entries + ([before[2]] if before and before[3] else [])
        if counts and ours[line]:
            row[0] += 1
            row[1] += max(counts) > 0
            print(f"DA:{line},{max(counts)}", file=lcov)
        before = here[-1] if here else before
    print("end_of_record", file=lcov)
lcov.close()
for (file, _, _), regions in functions.items():
    row = table[module(file)]
    row[2] += len(regions)
    row[3] += sum(n > 0 for n in regions.values())
    row[4] += 1
    row[5] += any(regions.values())

print(f"{'module':<12}{'lines':>16}{'regions':>16}{'functions':>16}")
table["all"] = [sum(c) for c in zip(*table.values())]
for name, row in sorted(table.items(), key=lambda x: (x[0] == "all", x[0])):
    cells = (f"{100 * row[i + 1] / max(row[i], 1):.1f}% of {row[i]}"
             for i in (0, 2, 4))
    print(f"{name:<12}" + "".join(f"{c:>16}" for c in cells))


def signature(file, line):
    lines = source(file)[0]
    while line > 1 and not re.search(r"\bfn \w+|\|", lines[line - 1]):
        line -= 1
    return lines[line - 1].strip()


print("\n# Functions that no test calls\n")
unreached = {k: r for k, r in functions.items() if not any(r.values())}
end = "", 0
for (file, line, _), regions in sorted(
        unreached.items(),
        key=lambda f: (*f[0][:2], -max(r[2] for r in f[1]))):
    last = max(r[2] for r in regions)
    # A closure or an `async` body in such a function.
    if file == end[0] and last <= end[1]:
        continue
    end = file, last
    print(f"{file}:{line} ({last - line + 1} lines) {signature(file, line)}")

# In the other functions: the first and the last line of what was not reached.
branches, passed_on = [], []
for (file, line, column), regions in functions.items():
    if (file, line, column) in unreached:
        continue
    lines = source(file)[0]
    group = None
    for (l1, c1, l2, c2) in sorted(r for r, n in regions.items() if n == 0):
        text = lines[l1 - 1][c1 - 1:c2 - 1] if l1 == l2 else ""
        if text == "?":
            passed_on.append((file, l1, lines[l1 - 1].strip()))
        elif text == "}":
            continue
        elif group and l1 <= group[2] + 1:
            group[2] = max(group[2], l2)
        else:
            group = [file, l1, l2]
            branches.append(group)


print("\n# Branches that no test takes, in functions that one calls\n")
for file, first, last in sorted(branches):
    code = " ".join(x.strip() for x in source(file)[0][first - 1:last])
    print(f"{file}:{first}-{last} {code[:200]}")

print("\n# Errors that `?` passes on in no test\n")
for file, line, code in sorted(set(passed_on)):
    print(f"{file}:{line} {code}")
