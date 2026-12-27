// The truncated format of the pages against the plain one.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.truncated = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "300,000 rows of 100 bytes and a key, one thread, files in memory, or on a disk without the memory of the system where the pool is smaller than the data",
  tables: {
    "reads, memory": { unit: "change in %", runs: "median of 5 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [6.7, 4, 7]],
        [["web addresses", "primary key"], [7.3, 2.3, 8.2]],
        [["UUIDs", "in an index"], [0.8, -0.7, 2.1]],
        [["UUIDs", "primary key"], [1.8, -1.7, 1.9]],
        [["UUIDs", "rising"], [-0.8, -4, 1.5]],
        [["numbers", "random"], [-4, -5, 1.9]],
        [["numbers", "rising"], [-1.4, -2.5, 0]],
      ] },
    "reads, disk": { unit: "change in %", runs: "median of 3 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [37.3, 34.1, 39.7]],
        [["web addresses", "primary key"], [11.8, 10.1, 13.8]],
        [["numbers", "random"], [2.2, -14.7, 18.1]],
      ] },
    "scans, memory": { unit: "change in %", runs: "median of 5 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [-0.6, -1.3, 1.5]],
        [["web addresses", "primary key"], [-1.6, -2.1, -0.2]],
        [["UUIDs", "in an index"], [-0.8, -1.3, -0.5]],
        [["UUIDs", "primary key"], [-1.3, -2.4, -0.5]],
        [["UUIDs", "rising"], [-2.1, -3.3, -1.2]],
        [["numbers", "random"], [-1.3, -2.7, 1.1]],
        [["numbers", "rising"], [-1.3, -3.5, -0.7]],
      ] },
    "scans, disk": { unit: "change in %", runs: "median of 3 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [36.2, 35.6, 38.2]],
        [["web addresses", "primary key"], [21.8, 20, 22.5]],
        [["numbers", "random"], [1.4, -9.3, 12.9]],
      ] },
    "inserts, memory": { unit: "change in %", runs: "median of 5 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [-5.4, -6.4, -4.4]],
        [["web addresses", "primary key"], [-2.5, -3.4, -0.6]],
        [["UUIDs", "in an index"], [-6.8, -8.9, -5.7]],
        [["UUIDs", "primary key"], [-4.6, -5.3, -0.7]],
        [["UUIDs", "rising"], [-9, -9.5, -8.1]],
        [["numbers", "random"], [-3.9, -6.1, -3.2]],
        [["numbers", "rising"], [-9.1, -11.6, -7.2]],
      ] },
    "inserts, disk": { unit: "change in %", runs: "median of 3 rounds, and the range", series: ["gain"],
      rows: [
        [["web addresses", "in an index"], [34.5, 31.4, 34.8]],
        [["web addresses", "primary key"], [10.3, 10.3, 14.1]],
        [["numbers", "random"], [2.8, 2.6, 3.1]],
      ] },
  },
};
