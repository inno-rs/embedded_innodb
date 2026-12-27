// Inserts while the redo log is nearly full.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.writes = {
  date: "27 December 2026",
  version: "27b6d0c8",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "rows of 1 KB, 100 in a transaction, no sync at a commit, files on a disk, measured once the log has been nearly full",
  tables: {
    "inserts": { unit: "inserts per second", runs: "median of 3 rounds, and the range", series: ["before", "after"],
      rows: [
        [["rising keys", "2 × 256 MB"], [5338, 5303, 5346], [56781, 54523, 56789]],
        [["random keys", "2 × 256 MB"], [4240, 4182, 4253], [34347, 34338, 35357]],
        [["random keys", "2 × 64 MB"], [3471, 3469, 3479], [22066, 21816, 22146]],
        [["8 threads, random", "2 × 64 MB"], [4724, 4647, 4725], [19460, 19398, 20087]],
      ] },
    "slow": { digits: 2, unit: "ms", runs: "median of 3 rounds, and the range", series: ["before", "after"],
      rows: [
        [["rising keys", "2 × 256 MB"], [2.42, 2.42, 2.44], [0.0672, 0.066, 0.0673]],
        [["random keys", "2 × 256 MB"], [2.45, 2.45, 2.51], [0.092, 0.0907, 0.0929]],
        [["random keys", "2 × 64 MB"], [2.51, 2.5, 2.52], [0.0984, 0.0979, 0.1004]],
        [["8 threads, random", "2 × 64 MB"], [7.22, 7.06, 7.34], [7.08, 6.9, 7.17]],
      ] },
    "slowest": { digits: 0, unit: "ms", runs: "median of 3 rounds, and the range", series: ["before", "after"],
      rows: [
        [["rising keys", "2 × 256 MB"], [11.2, 11.2, 23.1], [19.9, 19.6, 384]],
        [["random keys", "2 × 256 MB"], [18.5, 18.4, 19.5], [102, 17.2, 131]],
        [["random keys", "2 × 64 MB"], [13.4, 12.9, 15.4], [19.8, 14.3, 115]],
        [["8 threads, random", "2 × 64 MB"], [106, 60.6, 253], [430, 209, 578]],
      ] },
  },
};
