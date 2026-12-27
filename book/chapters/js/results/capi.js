// The test program ib_perf1 of Embedded InnoDB 1.0.6, with the original library and with this engine.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.capi = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "tiny rows of two columns, tables of its own for each thread, files in memory, nothing else on the machine",
  tables: {
    "1 thread": { unit: "rows per second", runs: "median of 5 rounds, and the range", series: ["c106", "port", "lto"],
      rows: [
        ["insert", [557997, 549962, 562447], [108334, 106717, 108763], [121806, 119808, 122316]],
        ["copy", [418574, 412888, 421560], [70019, 69724, 71358], [83791, 82311, 84840]],
        ["join", [1085962, 1078419, 1088976], [228904, 227412, 231587], [278790, 277732, 279921]],
      ] },
    "8 threads": { unit: "rows per second", runs: "median of 5 rounds, and the range", series: ["c106", "port", "lto"],
      rows: [
        ["insert", [357123, 351281, 361106], [427413, 419923, 431345], [439131, 424668, 443856]],
        ["copy", [299348, 293027, 302184], [314307, 310924, 323699], [346639, 340452, 352627]],
        ["join", [2483701, 2387228, 2659921], [375656, 334095, 392987], [365708, 349323, 373316]],
      ] },
    "32 threads": { unit: "rows per second", runs: "median of 5 rounds, and the range", series: ["c106", "port", "lto"],
      rows: [
        ["insert", [179109, 174542, 181792], [188143, 184835, 191193], [187695, 184825, 190994]],
        ["copy", [139278, 137743, 143429], [186359, 183814, 200421], [196439, 185676, 203232]],
        ["join", [1623292, 1612182, 1664382], [95488, 94153, 96605], [93364, 93177, 94939]],
      ] },
  },
};
