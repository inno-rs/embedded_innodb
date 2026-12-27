// The LRU list against the clock: bench-eviction.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.eviction = {
  date: "22 December 2026",
  version: "PR 280",
  log: "performance/log.html#2026-12-22--eviction-midpoint-lru-against-the-clock",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "a benchmark of the pool alone, 4,096 pages (64 MiB), files in memory",
  tables: {
    "rate, hash": { unit: "percent of requests served from memory", runs: "one fixed sequence of requests, 1 thread", series: ["hash+lru", "hash+clock"],
      rows: [
        [["2x the pool", "some pages busier"], 89.1, 88.8],
        [["4x the pool", "some pages busier"], 79.9, 79.3],
        [["10x the pool", "some pages busier"], 70.2, 69.4],
        [["changing", "other pages get busy"], 78.4, 78.0],
        [["all alike", "2x the pool"], 49.9, 50.0],
        [["in a circle", "1.25x the pool"], 0.0, 0.0],
        [["with scans", "setting 0"], 63.6, 63.6],
        [["with scans", "setting 1000"], 72.0, 66.7],
      ] },
    "rate, vmcache": { unit: "percent of requests served from memory", runs: "one fixed sequence of requests, 1 thread", series: ["vmcache+lru", "vmcache+clock"],
      rows: [
        [["2x the pool", "some pages busier"], 89.0, 88.7],
        [["4x the pool", "some pages busier"], 79.8, 79.2],
        [["10x the pool", "some pages busier"], 70.1, 69.3],
        [["changing", "other pages get busy"], 78.3, 77.9],
        [["all alike", "2x the pool"], 49.5, 49.5],
        [["in a circle", "1.25x the pool"], 0.0, 0.0],
        [["with scans", "setting 0"], 63.6, 63.6],
        [["with scans", "setting 1000"], 72.0, 66.4],
      ] },
    "hits": { unit: "million pages per second", runs: "median of 5 rounds, the log has no range", series: ["hash+lru", "hash+clock", "vmcache+lru", "vmcache+clock"],
      rows: [
        [1, 4.19, 4.22, 5.8, 5.9],
        [4, 13.02, 13.0, 18.87, 18.59],
        [8, 12.65, 12.72, 15.95, 15.28],
        [16, 17.02, 16.77, 18.87, 18.85],
        [32, 18.08, 17.87, 19.7, 19.47],
      ] },
    "misses": { unit: "million pages per second", runs: "median of 5 rounds, the log has no range", series: ["hash+lru", "hash+clock", "vmcache+lru", "vmcache+clock"],
      rows: [
        [1, 0.13, 0.13, 0.08, 0.08],
        [4, 0.41, 0.41, 0.24, 0.24],
        [8, 0.67, 0.71, 0.43, 0.44],
        [16, 0.63, 0.61, 0.46, 0.45],
        [32, 0.36, 0.59, 0.4, 0.39],
      ] },
  },
};
