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
    2: { unit: "transactions per second", runs: "Medians of 7 to 21 runs, and the range. 1.0.6 ran 5 times, in an earlier round", series: ["before", "after", "c106"],
      rows: [
        ["1 client", [11875, 10181, 12725], [51962, 51332, 53006], [83510, 82591, 84004]],
        ["8 clients", [65916, 63213, 69588], [64049, 58329, 66033], [94569, 92192, 95249]],
        ["32 clients", [57587, 43661, 58773], [57697, 40180, 59649], [65848, 63989, 67244]],
      ] },
    1: { unit: "transactions per second", runs: "Medians of 7 runs, and the range. 1.0.6 ran 5 times, in an earlier round", series: ["before", "after", "c106"],
      rows: [
        ["1 client", [870, 851, 884], [963, 947, 1037], [976, 943, 997]],
        ["32 clients", [13456, 13190, 13561], [13508, 13373, 13823], [13291, 12564, 13689]],
      ] },
  },
};
