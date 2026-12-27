// Normalised keys against typed keys: bench-keys.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.keys = {
  date: "23 December 2026",
  version: "PR 284",
  log: "performance/log.html#2026-12-23--normalised-keys-against-typed-keys",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release with lto and one codegen unit",
  limits: "15 million rows of 1 KB, a pool of 22 GiB that holds them all, files in memory, no sync at a commit, 1 client thread, each version on a core of its own",
  tables: {
    "gain": { unit: "percent, compared with typed keys before", runs: "median of 9 rounds of about 4 s, and the range of all 9", series: ["gain"],
      rows: [
        [["C", "only reads, some rows busier"], [6.0, 4.1, 10.6]],
        [["C", "only reads, all rows alike"], [7.2, 4.9, 16.7]],
        [["B", "95 % reads"], [4.3, 3.0, 8.2]],
        [["D", "reads of new rows"], [5.9, 2.6, 11.2]],
        [["A", "reads and updates"], [0.7, -0.5, 1.7]],
        [["F", "read, then update"], [0.3, -1.2, 5.9]],
        [["E", "scans"], [-1.2, -5.5, 0.9]],
      ] },
    "ops": { unit: "operations per second", runs: "median of 9 rounds of about 4 s", series: ["before", "typed", "normalised"],
      rows: [
        [["C", "only reads, some rows busier"], 38613, 38186, 40854],
        [["C", "only reads, all rows alike"], 35354, 35190, 37722],
        [["B", "95 % reads"], 33065, 33019, 34495],
        [["D", "reads of new rows"], 35103, 36570, 38801],
        [["A", "reads and updates"], 15096, 14922, 15187],
        [["F", "read, then update"], 15461, 15168, 15315],
        [["E", "scans"], 4029, 3943, 3956],
      ] },
    "search": { unit: "nanoseconds for one search in a page", runs: "a benchmark of the search alone", series: ["typed-search", "normalised"],
      rows: [
        [["INT", "one number"], 704, 257],
        [["3 columns", "a combined key"], 942, 284],
      ] },
  },
};
