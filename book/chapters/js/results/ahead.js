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

// The linear way beside the tree. e91411b0 with two changes: the building of an
// index reads ahead with the tree, and "both" can be switched on.
RESULTS.both = {
  date: "27 December 2026",
  version: "e91411b0",
  log: "performance/log.html#2026-12-27--read-ahead-the-tree-and-the-linear-way-together-766",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "with the changes that the log names, one thread, 200 MB of rows of 1 KB, a pool of 100 MB, files on a disk",
  tables: {
    "scans": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree", "both"],
      rows: [
        [["forwards", "in order"], [99.2, 98.2, 100.5], [439, 437, 447.7], [598.2, 594.4, 615.2], [607.2, 604.4, 612.6]],
        [["backwards", "in order"], [63.1, 48.5, 63.4], [265.9, 265.8, 266.2], [453.3, 449.1, 455.3], [455.8, 450.1, 455.8]],
        [["forwards", "random order"], [44.8, 44.3, 46.1], [44, 40.3, 46.2], [507.2, 483.6, 518.1], [483.6, 480.9, 512.6]],
        [["backwards", "random order"], [42.5, 42.2, 43.3], [44.9, 38.8, 45.3], [406.3, 400, 408.1], [403.7, 401.3, 404.6]],
      ] },
    "scans, 20 MB": { digits: 0, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree", "both"],
      limits: "with the changes that the log names, one thread, 200 MB of rows of 1 KB, a pool of 20 MB, files on a disk",
      rows: [
        [["forwards", "in order"], [98.6, 97.6, 98.8], [442.5, 434.4, 442.9], [595.1, 591.5, 604.7], [565.4, 550.7, 600.4]],
        [["backwards", "in order"], [62.9, 62.7, 63.3], [262, 229.8, 266.6], [363.9, 363.2, 370.7], [437.7, 321.6, 448.1]],
        [["forwards", "random order"], [46, 45.4, 46.2], [43.4, 42, 46], [459.8, 330.5, 460.6], [461.9, 368.5, 462.3]],
        [["backwards", "random order"], [44.5, 38.6, 44.6], [44.3, 39.5, 44.8], [393.1, 393.1, 394.5], [390.2, 314, 392.2]],
      ] },
    "rows": { digits: 1, unit: "MB per second", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree", "both"],
      rows: [
        [["searches", "by rising key"], [68.1, 67.4, 68.3], [158.9, 156.4, 160.1], [67.5, 67.4, 67.7], [156.2, 152.1, 159]],
        [["whole rows", "index in table order"], [61, 60.7, 62.1], [126, 125.5, 128.1], [56.5, 55.3, 57.1], [128.6, 125.9, 129.3]],
        [["whole rows", "index with regular jumps"], [31.1, 30.7, 31.2], [31.5, 28.6, 31.6], [28.7, 28.3, 29.2], [28.3, 27.8, 28.9]],
      ] },
    "building": { digits: 1, unit: "seconds", runs: "median of 3 rounds, and the range", series: ["off", "linear", "tree", "both"],
      rows: [
        [["a new index", "table in order"], [13, 13, 13.2], [12.5, 12.5, 12.5], [11.2, 10.9, 11.4], [11.3, 11.1, 11.3]],
        [["a new index", "table in random order"], [22.3, 20.6, 22.5], [22.5, 22.5, 22.6], [16.5, 16.4, 16.6], [16.5, 16.4, 16.7]],
      ] },
  },
};
