// Benchmarks: the prefix format, and the new page split.
"use strict";

const NEWER = { name: "difference", fill: C.sheet, mark: "circle" };

// The rows of a table with this many threads, with the names on the left.
const NAMES = {
  "reads, 50 B": ["reads", "50 bytes"], "reads, 1 KB": ["reads", "1 KB"],
  "reads by secondary index, 50 B": ["reads by an index", "50 bytes"], "reads by secondary index, 1 KB": ["reads by an index", "1 KB"],
  "random inserts, 50 B": ["random inserts", "50 bytes"], "random inserts, 1 KB": ["random inserts", "1 KB"],
  "rising inserts, 50 B": ["rising inserts", "50 bytes"], "rising inserts, 1 KB": ["rising inserts", "1 KB"],
  "falling inserts, 50 B": ["falling inserts", "50 bytes"], "falling inserts, 1 KB": ["falling inserts", "1 KB"],
};
const WORK = { A: ["A", "reads and updates"], B: ["B", "95 % reads"], C: ["C", "only reads"], D: ["D", "reads of new rows"], E: ["E", "scans"], F: ["F", "read, then update"], "TPC-C, tpmC": ["TPC-C", "orders"] };
const only = (table, threads, names) => ({
  ...table, unit: "change in %",
  rows: Object.keys(names).flatMap(n => table.rows.filter(([name]) => name[0] === n && name[1] === threads).map(([, ...v]) => [names[n], ...v])),
});

chart("prefix", {
  title: "The prefix format against today's format",
  alt: "The change in operations per second with the prefix format, for reads and inserts, with the range of the rounds.",
  source: RESULTS.formats,
  who: { gain: NEWER },
  pick: [{ name: "at the same time", options: [["1 thread", "1 thread"], ["8 threads", "8 threads"], ["32 threads", "32 threads"]] }],
  view: threads => ({
    data: only(RESULTS.formats.tables["prefix, difference"], threads, NAMES), kind: "range",
    title: `Change in operations per second with the prefix format, ${threads}`,
    say: "Right of zero, the prefix format is faster. The mark is the middle of four rounds, and the bar goes from the lowest to the highest. No bar is wholly on the right. Point at a row to read it, or use the arrow keys.",
  }),
});

chart("split", {
  title: "The new page split against the old one",
  alt: "The change in operations per second with the new split, for inserts, with the range of the rounds.",
  source: RESULTS.formats,
  who: { gain: NEWER },
  pick: [{ name: "at the same time", start: "16 threads", options: [["1 thread", "1 thread"], ["2 threads", "2"], ["4 threads", "4"], ["8 threads", "8"], ["16 threads", "16"], ["32 threads", "32"], ["64 threads", "64"]] }],
  view: threads => ({
    data: only(RESULTS.formats.tables["split, difference"], threads, NAMES), kind: "range",
    title: `Change in operations per second with the new split, ${threads}`,
    say: "Right of zero, the new split is faster. Both sides use the prefix format, because the new split needs it. Point at a row to read it.",
  }),
});

chart("both", {
  title: "Prefix format and new split in the whole engine",
  alt: "The change for YCSB and TPC-C with the prefix format and the new split, with the range of the rounds.",
  source: RESULTS.final,
  who: { gain: NEWER },
  pick: [{ name: "at the same time", options: [["8 threads", "8 threads"], ["64 threads", "64 threads"], ["1 thread", "1 thread"]] }],
  view: threads => ({
    data: { limits: "YCSB with 200,000 rows of 1 KB and a pool of 1 GB, TPC-C with 8 warehouses and a pool of 4 GB, files in memory, no sync at a commit, on cores 0 to 23, while others used the rest of the machine, but with 64 threads on the whole machine",
      ...only(RESULTS.final.tables["formats, difference"], threads, WORK) },
    kind: "range",
    title: `Change with the prefix format and the new split, ${threads}`,
    say: threads === "8 threads" ? "Only for D, the reads of new rows, is the whole bar to the right of zero. Point at a row to read it."
      : "The scale is smaller now, and so are the differences. Only TPC-C was faster in every round, by about 1 percent.",
  }),
});
