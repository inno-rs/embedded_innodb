// Searches that don't wait, against the engine before them and InnoDB 1.0.6.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.inMemory = {
  date: "27 December 2026",
  version: "a83fcc3f",
  log: "performance/log.html#2026-12-27--a-search-that-doesnt-wait-901",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "files in memory",
  limits: "no commit waits for the disk",
  tables: {
    one: { digits: 2, unit: "microseconds", runs: "Medians of 2 runs with 2,000,000 searches each, from C with one thread", series: ["before", "after", "noahi", "c106"],
      rows: [
        [["closest", "the first row from a key on"], [6.64, 6.61, 6.67], [3.33, 3.32, 3.35], [2.36, 2.36, 2.36], [1.07, 1.06, 1.08]],
        [["exact", "only a row with this key"], [6.08, 6.01, 6.15], [3.11, 3.11, 3.12], [2.23, 2.23, 2.23], [0.79, 0.78, 0.79]],
      ] },
    "1 thread": { digits: 0, unit: "operations per second", runs: "Medians of 2 runs, with a pool of 1 GB", series: ["before", "after"],
      rows: [
        ["only reads", [64826, 64175, 65477], [92233, 91289, 93177]],
        ["half reads, half updates", [17164, 16877, 17450], [19730, 19534, 19926]],
      ] },
    "32 threads": { digits: 0, unit: "operations per second", runs: "Medians of 2 runs, with a pool of 1 GB", series: ["before", "after"],
      rows: [
        ["only reads", [580719, 580238, 581200], [715511, 709079, 721943]],
        ["half reads, half updates", [76095, 75379, 76811], [83135, 82632, 83637]],
      ] },
  },
};
