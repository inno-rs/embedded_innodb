// What one insert costs, before and after the changes, and in InnoDB 1.0.6.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.insert = {
  date: "27 December 2026",
  version: "4f5b6e73",
  log: "performance/log.html#2026-12-27--what-one-insert-costs",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "ib_perf1 with tiny rows of two columns, one thread, files in memory, while other programs used the machine as well",
  // Instructions of a part: before, now, and in 1.0.6.
  parts: {
    call: [790, 790, null],
    statement: [3853, 3168, null],
    locks: [1331, 616, 144],
    entry: [1066, 1066, null],
    search: [9133, 8157, 1123],
    undo: [4679, 3957, 1425],
    change: [5964, 4090, 2065],
    hash: [null, null, 414],
    split: [1612, 699, 210],
    commit: [1371, 1299, 491],
    stats: [null, null, 2777],
    rest: [3742, 3268, 1232],
  },
  // What a part consists of: name, before, now. The rest isn't listed.
  inside: {
    search: [["comparing keys in two pages", 2666, 2666], ["from page to page, with their latches", 3294, 2812], ["the latch of the index", 973, 786], ["asking for a page that it has", 833, 527]],
    undo: [["getting the undo page", 1129, 944], ["the undo record and its redo record", 824, 734], ["ending its own small step", 781, 789], ["making its future", 618, 177]],
    locks: [["the lock of the table", 939, 370], ["is the gap locked by others?", 392, 246]],
    statement: [["packing the call", 1388, 878], ["may it begin?", 398, 398], ["the fields of the row", 437, 437]],
    change: [["making the record", 990, 685], ["putting it into the page", 596, 598], ["describing it for the redo log", 2995, 1393]],
  },
  // Instructions of an insert, after each of the changes.
  steps: [33541, 32256, 30988, 30332, 29417, 28929, 27110],
  tables: {
    "search": { unit: "instructions", runs: "Counted, not timed", series: ["compare", "way"],
      rows: [
        ["this engine", 2666, 5491],
        ["1.0.6, no hash index", 2729, 1385],
        ["1.0.6", 0, 1123],
      ] },
    "1 thread": { unit: "ns", runs: "Median of 12 rounds, and the range", series: ["before", "now", "lto", "c106"],
      rows: [
        ["insert", [10036, 9861, 13134], [8895, 8643, 10710], [7759, 7513, 8388], [1815, 1780, 1946]],
        ["copy", [14304, 13783, 20757], [12806, 12559, 20005], [10756, 10577, 11718], [2305, 2278, 2526]],
        ["join", [7180, 6814, 9596], [7091, 7046, 10144], [5817, 5762, 5875], [870, 848, 1405]],
      ] },
  },
};
