// The test program ib_perf1 of Embedded InnoDB 1.0.6, with the original library and with this engine.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.capi = {
  date: "25 and 26 December 2026",
  version: "fb51a994",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "tiny rows of two columns, a table for each thread, files in memory, on cores 0 to 23, while others used the rest of the machine, but with 32 threads on the whole machine",
  tables: {
    "1 thread": { unit: "rows per second", runs: "median of 4 rounds, and the range", series: ["c106", "port"],
      rows: [
        ["insert", [540071, 538486, 542523], [95007, 93446, 99035]],
        ["copy", [410888, 407120, 412984], [65127, 63731, 68731]],
        ["join", [1086139, 1067037, 1088467], [128786, 128475, 133574]],
      ] },
    "1 thread, difference": { unit: "% of the rows of 1.0.6, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        ["insert", [-82.4, -82.7, -81.7]],
        ["copy", [-84.1, -84.5, -83.4]],
        ["join", [-88, -88.2, -87.7]],
      ] },
    "8 threads": { unit: "rows per second", runs: "median of 4 rounds, and the range", series: ["c106", "port"],
      rows: [
        ["insert", [355013, 350911, 373260], [380434, 367149, 388807]],
        ["copy", [292617, 289399, 319052], [256609, 247401, 273807]],
        ["join", [2502853, 2419853, 2533751], [376289, 366156, 383604]],
      ] },
    "8 threads, difference": { unit: "% of the rows of 1.0.6, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        ["insert", [5.6, 1.3, 10.8]],
        ["copy", [-13.2, -20.8, -5.4]],
        ["join", [-85.1, -85.2, -84.1]],
      ] },
    "32 threads": { unit: "rows per second", runs: "median of 4 rounds, and the range", series: ["c106", "port"],
      rows: [
        ["insert", [177920, 173478, 179707], [186509, 183939, 187585]],
        ["copy", [139738, 139431, 142091], [167270, 157592, 176331]],
        ["join", [1601412, 1586104, 1615446], [91247, 90811, 92743]],
      ] },
    "32 threads, difference": { unit: "% of the rows of 1.0.6, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        ["insert", [4.8, 4.4, 6]],
        ["copy", [18.9, 12.5, 26.4]],
        ["join", [-94.3, -94.4, -94.2]],
      ] },
  },
};
