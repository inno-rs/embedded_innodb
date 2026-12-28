// Scans with and without pages of their own, simulated (benches/eviction/sim.rs).
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.scanPages = {
  date: "27 December 2026",
  version: "c9565f26",
  log: "performance/log.html#2026-12-27--pages-of-their-own-for-scans-a-simulation-888",
  machine: "A simulation and not the engine",
  build: "it counts pages and not time",
  limits: "single rows from a table of twice the pool, the popular ones far more often. Pages of 16 KiB, an LRU list, and scans that read ahead",
  tables: {
    "hits, 64 MB": { digits: 1, unit: "% of the single rows", runs: "one scanned page for each single row", series: ["off", "own", "counted"],
      rows: [
        ["0.5 times the pool", 78.3, 78.3, 78.3],
        ["0.9 times the pool", 69.8, 69.8, 69.8],
        ["1.1 times the pool", 69.8, 87.1, 84.6],
        ["1.5 times the pool", 69.8, 87.1, 84.7],
        ["2.5 times the pool", 69.8, 87.1, 85.0],
        ["8 times the pool", 69.8, 87.1, 86.0],
      ] },
    "alone, 64 MB": { digits: 1, unit: "times", runs: "20 scans of the same table, one after the other", series: ["off", "own", "counted"],
      rows: [
        ["0.5 times the pool", 1.0, 1.0, 1.0],
        ["0.9 times the pool", 1.0, 1.0, 1.0],
        ["1.1 times the pool", 20.0, 20.0, 15.6],
        ["1.5 times the pool", 20.0, 20.0, 16.7],
        ["2.5 times the pool", 20.0, 20.0, 17.9],
      ] },
    "hits, 1 GB": { digits: 1, unit: "% of the single rows", runs: "one scanned page for each single row", series: ["off", "own", "counted"],
      rows: [
        ["0.5 times the pool", 82.9, 82.9, 82.9],
        ["0.9 times the pool", 75.3, 75.3, 75.3],
        ["1.1 times the pool", 75.3, 91.4, 89.2],
        ["1.5 times the pool", 75.3, 91.4, 89.1],
        ["2.5 times the pool", 75.3, 91.4, 89.2],
        ["8 times the pool", 75.3, 91.4, 89.9],
      ] },
    "alone, 1 GB": { digits: 1, unit: "times", runs: "20 scans of the same table, one after the other", series: ["off", "own", "counted"],
      rows: [
        ["0.5 times the pool", 1.0, 1.0, 1.0],
        ["0.9 times the pool", 1.0, 1.0, 1.0],
        ["1.1 times the pool", 20.0, 20.0, 15.2],
        ["1.5 times the pool", 20.0, 20.0, 16.2],
        ["2.5 times the pool", 20.0, 20.0, 17.7],
      ] },
  },
};

// The same in the engine (benches/scan_pages.rs).
RESULTS.scanPagesEngine = {
  date: "27 December 2026",
  version: "e8fd6f0b",
  log: "performance/log.html#2026-12-27--pages-of-their-own-for-scans-the-engine-888",
  machine: "Threadripper 3970X, 16 of its 32 cores, Linux",
  build: "an SSD without the cache of Linux",
  limits: "rows of 1,000 bytes, and one thread that looks up single rows from a table of twice the pool. 80% of them are from the first fifth of it",
  tables: {
    "lookups, 64 MB": { digits: 0, unit: "lookups per second", runs: "medians, with the lowest and the highest of 5 runs", series: ["off", "own", "counted"],
      rows: [
        [["1 scan", "8 times the pool"], [2844, 2821, 2871], [13249, 13171, 13375], [11438, 11325, 11491]],
        [["4 scans", "8 times the pool"], [1519, 1108, 1553], [4889, 4180, 5345], [3555, 3441, 3631]],
        [["16 scans", "8 times the pool"], [817, 802, 828], [3870, 3171, 4109], [2741, 2489, 2917]],
        [["scans in a row", "1.1 times the pool"], [2836, 2792, 2845], [11760, 11579, 11877], [10335, 10218, 10411]],
      ] },
    "lookups, 1 GB": { digits: 0, unit: "lookups per second", runs: "medians, with the lowest and the highest of 5 runs", series: ["off", "own", "counted"],
      rows: [
        [["1 scan", "8 times the pool"], [2897, 2886, 2910], [15167, 15093, 15244], [13315, 13090, 13367]],
        [["16 scans", "8 times the pool"], [397, 373, 424], [2544, 2455, 2608], [2082, 2030, 2458]],
      ] },
    "alone, 64 MB": { digits: 0, unit: "MB per second", runs: "medians, with the lowest and the highest of 5 to 20 runs", series: ["off", "own", "counted"],
      rows: [
        [["one scan", "8 times the pool"], [583, 573, 594], [590, 578, 600], [578, 568, 587]],
        [["scans in a row", "1.1 times the pool"], [565, 563, 575], [578, 574, 586], [588, 579, 603]],
        [["scans in a row", "half of the pool"], [649, 642, 673], [658, 638, 677], [657, 639, 679]],
      ] },
    "alone, 1 GB": { digits: 0, unit: "MB per second", runs: "medians, with the lowest and the highest of 5 to 20 runs", series: ["off", "own", "counted"],
      rows: [
        [["one scan", "8 times the pool"], [581, 572, 589], [588, 581, 596], [580, 565, 592]],
        [["scans in a row", "1.1 times the pool"], [581, 577, 585], [592, 580, 592], [598, 594, 602]],
      ] },
  },
};
