// How long a change of the size of the buffer pool takes, and what operations notice of it.
// ms: until the call returns. ops: operations that ran during the change, or
// during 5 seconds without one. p99 and longest: ms that these operations took.
// While the pool grows, only 8 to 15 operations run, too few for a p99.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.resize = {
  date: "25 December 2026",
  version: "fb51a994",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 24 of its 32 cores, Linux",
  build: "--release",
  limits: "rows that fill 4 GB, YCSB A with 8 threads where the line names it, 5 seconds without a resize, files in memory, on cores 0 to 23, while others used the rest of the machine",
  tables: {
    "resize": { unit: "ms, less is better, and ops: operations", runs: "median of 4 rounds, and the range", series: ["ms", "ops", "p99", "longest"],
      rows: [
        [["512 to 1024 MB", "idle"], [0.215, 0.152, 0.288], null, null, null],
        [["512 to 1024 MB", "under YCSB"], [0.0415, 0.039, 0.043], [8, 8, 8], null, [142, 103, 207]],
        [["512 to 2048 MB", "idle"], [0.707, 0.618, 0.801], null, null, null],
        [["512 to 2048 MB", "under YCSB"], [0.247, 0.089, 0.45], [9, 8, 15], null, [27.2, 2.8, 302]],
        [["512 to 4096 MB", "idle"], [1.7, 1.7, 1.9], null, null, null],
        [["512 to 4096 MB", "under YCSB"], [0.23, 0.17, 0.279], [9.5, 8, 12], null, [334, 145, 537]],
        [["1024 to 512 MB", "idle"], [172, 171, 183], null, null, null],
        [["1024 to 512 MB", "under YCSB"], [9405, 8417, 10211], [2488, 2212, 2511], [444, 420, 532], [811, 748, 852]],
        [["2048 to 512 MB", "idle"], [493, 489, 503], null, null, null],
        [["2048 to 512 MB", "under YCSB"], [6477, 5610, 6923], [6336, 6282, 7058], [245, 241, 246], [721, 588, 768]],
        [["4096 to 512 MB", "idle"], [1007, 1005, 1013], null, null, null],
        [["4096 to 512 MB", "under YCSB"], [8659, 8331, 8832], [15796, 15329, 16536], [181, 173, 190], [730, 696, 771]],
      ] },
    "no resize": { unit: "ms, less is better, and ops: operations", runs: "median of 4 rounds, and the range", series: ["ops", "p99", "longest"],
      rows: [
        ["512 MB", [67606, 65516, 71005], [1.4, 1.4, 1.6], [329, 221, 393]],
        ["1024 MB", [77278, 76905, 78264], [4.2, 4.1, 4.3], [14.5, 11.2, 16.9]],
        ["2048 MB", [93987, 92891, 95815], [3.8, 3.8, 3.9], [15.6, 14.3, 16.9]],
        ["4096 MB", [93448, 91338, 94155], [4, 4, 4.1], [13.8, 13.3, 16]],
      ] },
  },
};
