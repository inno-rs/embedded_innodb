// Scans that read ahead in the file, in the tree, or not at all.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.ahead = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "one thread scans 200 MB of rows of 1 KB with a pool of 100 MB, files on a disk",
  tables: {
    "in order, std": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree"],
      rows: [
        ["forwards", [99.8, 99.3, 100], [441, 427, 444], [623, 621, 625]],
        [["forwards", "O_DIRECT"], [83.5, 83.4, 83.8], [452, 449, 461], [622, 620, 623]],
        [["forwards", "pool of 20 MB"], [99.8, 97.4, 100], [442, 436, 444], [612, 611, 613]],
        ["backwards", [63.1, 62.5, 63.1], [268, 268, 269], [468, 468, 470]],
        [["forwards", "beside 8 threads"], [83.5, 83.5, 83.8], [329, 321, 331], [527, 526, 530]],
        [["forwards", "only 75 rows"], [96.8, 95.1, 97.2], [92, 90.7, 92.1], [107, 106, 108]],
      ] },
    "random, std": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree"],
      rows: [
        ["forwards", [46.5, 45, 46.6], [45.9, 42, 46.3], [518, 516, 518]],
        [["forwards", "O_DIRECT"], [47.1, 46.6, 47.2], [46.5, 46, 47.2], [531, 528, 533]],
        [["forwards", "pool of 20 MB"], [45.7, 41.8, 46.1], [45.7, 45.1, 46.2], [457, 454, 458]],
        ["backwards", [44.7, 44.3, 44.8], [44.8, 44, 44.8], [418, 416, 422]],
        [["forwards", "beside 8 threads"], [41.7, 40.4, 41.7], [41.1, 38.4, 41.4], [419, 416, 420]],
        [["forwards", "only 75 rows"], [53, 52.5, 53.3], [52.6, 51.8, 53.3], [72.7, 72, 77.3]],
      ] },
    "in order, io_uring": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree"],
      rows: [
        ["forwards", [97.8, 97.2, 98.6], [479, 465, 483], [627, 623, 628]],
        [["forwards", "O_DIRECT"], [82, 81.5, 82.8], [468, 467, 477], [626, 622, 627]],
        [["forwards", "pool of 20 MB"], [97.7, 97.6, 98.2], [480, 479, 485], [610, 605, 613]],
        ["backwards", [61.8, 61.8, 62], [265, 257, 269], [470, 468, 471]],
        [["forwards", "beside 8 threads"], [83.9, 83.1, 83.9], [349, 339, 355], [529, 521, 531]],
        [["forwards", "only 75 rows"], [94.7, 94.5, 95.5], [94.4, 93.6, 95.2], [107, 106, 108]],
      ] },
    "random, io_uring": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree"],
      rows: [
        ["forwards", [45.4, 45.3, 45.5], [45.4, 45, 45.7], [527, 514, 528]],
        [["forwards", "O_DIRECT"], [46.4, 46.3, 46.5], [45.5, 43.6, 46.3], [539, 536, 539]],
        [["forwards", "pool of 20 MB"], [45.2, 44.9, 45.2], [44.9, 44.8, 45.2], [397, 390, 428]],
        ["backwards", [44.3, 43.8, 44.4], [43.9, 42.7, 44.3], [416, 415, 419]],
        [["forwards", "beside 8 threads"], [41.3, 41.2, 42.1], [41.2, 40.4, 41.4], [412, 410, 417]],
        [["forwards", "only 75 rows"], [52.3, 51.6, 52.3], [52.6, 51.9, 53.2], [73.7, 72.8, 74.8]],
      ] },
  },
};
