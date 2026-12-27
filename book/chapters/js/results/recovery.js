// How long a start after a crash takes, before and after recovery writes the pages and the log again.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.recovery = {
  date: "25 December 2026",
  version: "976d7d7b",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 24 of its 32 cores, Linux",
  build: "--release",
  limits: "a table of 512 MB, on a disk, on cores 0 to 23, while others used the rest of the machine",
  tables: {
    "start": { unit: "ms, less is better", runs: "median of 4 rounds, and the range", series: ["before", "after"],
      rows: [
        [["64 MB of log", "most pages written"], [2889, 2812, 3541], [3894, 3822, 7440]],
        [["256 MB of log", "most pages written"], [5818, 5796, 5871], [11037, 8493, 20976]],
        [["1024 MB of log", "most pages written"], [15001, 14910, 15143], [23447, 21875, 27259]],
        [["64 MB of log", "no pages written"], [4311, 4282, 4337], [4459, 4379, 6719]],
        [["256 MB of log", "no pages written"], [10200, 9820, 15075], [12363, 10142, 15745]],
        [["1024 MB of log", "no pages written"], [25020, 24938, 27973], [32285, 26083, 54144]],
      ] },
    "start, difference": { unit: "% of the time before, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        [["64 MB of log", "most pages written"], [36.6, 7.9, 157.5]],
        [["256 MB of log", "most pages written"], [89.6, 46.5, 257.3]],
        [["1024 MB of log", "most pages written"], [56.6, 44.5, 82.1]],
        [["64 MB of log", "no pages written"], [3.1, 1.6, 56.9]],
        [["256 MB of log", "no pages written"], [21.8, -32.7, 60.3]],
        [["1024 MB of log", "no pages written"], [29, -6.8, 117.1]],
      ] },
  },
};
