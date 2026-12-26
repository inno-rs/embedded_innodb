// Benchmarks: this engine against InnoDB 1.0.6, both from C.
"use strict";

chart("original", {
  title: "This engine against the original",
  alt: "Rows per second for inserting, copying and joining, with InnoDB 1.0.6 and with this engine.",
  source: RESULTS.capi,
  who: {
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
    port: { name: "this engine", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "at the same time", options: [["1 thread", "1 thread"], ["8 threads", "8 threads"], ["32 threads", "32 threads"]] }],
  view: threads => ({
    table: threads, kind: "bars", max: 2600000,
    title: `Rows per second, ${threads}`,
    say: threads === "1 thread" ? "The original is six to eight times as fast in all three parts. The scale stays the same with more threads. Point at a row for its numbers."
      : threads === "8 threads" ? "Inserting is about equal now, and copying is close. In the join, the original is still nearly seven times as fast."
        : "This engine is ahead when it inserts and copies, but both do much less than with 8 threads. In the join, the original is more than 17 times as fast.",
  }),
});
