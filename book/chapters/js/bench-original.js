// Benchmarks: this engine against InnoDB 1.0.6, both from C.
"use strict";

chart("original", {
  title: "This engine against the original",
  alt: "Rows per second for inserting, copying and joining, with InnoDB 1.0.6 and with this engine.",
  source: RESULTS.capi,
  who: {
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
    before: { name: "this engine, before issue #890", fill: C.sheet, mark: "circle", hollow: true },
    port: { name: "this engine", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "at the same time", options: [["1 thread", "1 thread"], ["8 threads", "8 threads"], ["32 threads", "32 threads"]] }],
  view: threads => ({
    table: threads, kind: "bars", max: threads === "1 thread" ? 1300000 : 6500000,
    title: `Rows per second, ${threads}`,
    say: threads === "1 thread" ? "The original does 1.7 to 2.1 times as many rows. Look at the scale, it is larger with more threads. Point at a row for its numbers."
      : threads === "8 threads" ? "Now this engine is ahead in all three parts. The join gains most from more threads. Look at the scale when you compare this with one thread."
        : "In the join, this engine does 2.5 times as many rows as the original. When they insert and copy, both do much less than with 8 threads.",
  }),
});
