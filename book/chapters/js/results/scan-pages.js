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
