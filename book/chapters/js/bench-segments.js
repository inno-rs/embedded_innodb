// Benchmarks: one rollback segment against 64.
"use strict";

chart("segments", {
  title: "One rollback segment against 64",
  alt: "Operations per second from 1 to 64 threads with 1 and with 64 rollback segments.",
  source: RESULTS.segments,
  who: {
    seg1: { name: "1 segment", fill: C.old, mark: "square" },
    seg64: { name: "64 segments", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "the work", options: [["A", "half reads, half updates"], ["D", "reads and 5 % inserts"]] }],
  view: work => ({
    table: work, kind: "lines", max: 160000,
    title: `Operations per second, YCSB ${work}`,
    say: work === "A" ? "With one segment, more than two threads bring nothing. With 64, eight threads do three times as much. Point at a number of threads to read the values."
      : "The two lines lie on each other. Only one operation in twenty writes here, so hardly anybody meets at the segment.",
  }),
});
