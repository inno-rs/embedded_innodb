// Scans of a table that is larger than the pool, beside InnoDB 1.0.6.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.scanStory = {
  date: "27 December 2026",
  version: "1371cf9a",
  log: "performance/log.html#2026-12-27--scans-from-the-disk-beside-106-937",
  machine: "Threadripper 3970X, Linux",
  build: "an SSD",
  limits: "a table of 100,000 rows of about 1 KB, a pool of 10 MB, one thread, from C. This engine had one more change, which is part of version 00c4750c",
  tables: {
    disk: { digits: 2, unit: "microseconds for each row", runs: "medians, with the lowest and the highest of 5 runs", series: ["ours", "c106"],
      rows: [
        [["in order", "filled in key order"], [2.55, 2.51, 2.59], [4.48, 4.46, 4.54]],
        [["random", "filled in random order"], [3.62, 3.58, 3.71], [16.03, 16.00, 16.05]],
      ] },
    cache: { digits: 2, unit: "microseconds for each row", runs: "medians, with the lowest and the highest of 5 runs", series: ["ours", "c106"],
      rows: [
        [["in order", "filled in key order"], [2.37, 2.27, 2.38], [4.21, 4.15, 4.23]],
        [["random", "filled in random order"], [3.28, 3.16, 3.32], [6.76, 6.74, 6.78]],
      ] },
  },
};
