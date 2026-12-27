// Benchmarks: this engine against InnoDB 1.0.6, both from C.
"use strict";

chart("original", {
  title: "This engine against the original",
  alt: "Rows per second for inserting, copying and joining, with InnoDB 1.0.6 and with this engine.",
  source: RESULTS.capi,
  who: {
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
    port: { name: "this engine", fill: C.sheet, mark: "circle" },
    lto: { name: "this engine, built with release-lto", fill: C.violet, mark: "triangle" },
  },
  pick: [{ name: "at the same time", options: [["1 thread", "1 thread"], ["8 threads", "8 threads"], ["32 threads", "32 threads"]] }],
  view: threads => ({
    table: threads, kind: "bars", max: 2700000,
    title: `Rows per second, ${threads}`,
    say: threads === "1 thread" ? "The original is five to six times as fast in all three parts. The scale stays the same with more threads. Point at a row for its numbers."
      : threads === "8 threads" ? "This engine is ahead now when it inserts and copies. In the join, the original is still nearly seven times as fast."
        : "This engine is ahead when it inserts and copies, but both do much less than with 8 threads. In the join, the original is 17 times as fast.",
  }),
});
