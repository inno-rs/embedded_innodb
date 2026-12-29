// Transactions of one row, with the log written by a task or by the caller.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.logWriter = {
  date: "28 December 2026",
  version: "98ffd691",
  log: "performance/log.html#2026-12-28--a-commit-that-writes-the-log-itself-901",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "files on an SSD",
  tables: {
    2: { unit: "transactions per second", runs: "Medians of 7 to 21 runs, and the range", series: ["before", "after"],
      rows: [
        ["1 client", [11875, 10181, 12725], [51962, 51332, 53006]],
        ["8 clients", [65916, 63213, 69588], [64049, 58329, 66033]],
        ["32 clients", [57587, 43661, 58773], [57697, 40180, 59649]],
      ] },
    1: { unit: "transactions per second", runs: "Medians of 7 runs, and the range", series: ["before", "after"],
      rows: [
        ["1 client", [870, 851, 884], [963, 947, 1037]],
        ["32 clients", [13456, 13190, 13561], [13508, 13373, 13823]],
      ] },
  },
};

RESULTS.shortCommit = {
  date: "28 December 2026",
  version: "0639d796",
  log: "performance/log.html#2026-12-28--a-commit-that-doesnt-wait-and-106-with-its-atomics-901",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "files on an SSD",
  tables: {
    2: { unit: "transactions per second", runs: "Medians of 9 to 27 runs, and the range. 1.0.6 ran 9 times, in a series of its own in the same hour", series: ["before", "after", "c106"],
      rows: [
        ["1 client", [61207, 60334, 62773], [72941, 61046, 74518], [91260, 62247, 92103]],
        ["8 clients", [74454, 72280, 77627], [76496, 73770, 79543], [100299, 6110, 104173]],
        ["32 clients", [64236, 47265, 66450], [66017, 63587, 67825], [65638, 41428, 66686]],
      ] },
    1: { unit: "transactions per second", runs: "Medians of 9 runs, and the range. 1.0.6 ran in a series of its own in the same hour", series: ["before", "after", "c106"],
      rows: [
        ["1 client", [976, 948, 1033], [966, 926, 988], [975, 40, 1034]],
        ["32 clients", [13529, 1306, 13889], [13955, 13444, 14340], [13725, 1936, 13929]],
      ] },
  },
};
