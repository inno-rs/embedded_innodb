// Benchmarks: before the synchronous core, right after it, now, and InnoDB 1.0.6.
"use strict";

const WORK = {
  insert: ["Inserts of tiny rows", "Now, 32 threads insert nearly as many rows as 8. Before, more than half was lost on the way, and in 1.0.6 it still is."],
  copy: ["Copies of tiny rows", "It looks like the inserts, because a copy is an insert for every row. With one thread, 1.0.6 is nearly twice as fast."],
  join: ["A join of tiny rows", "The rounds with 32 threads are far apart, so there is no clear difference between our three versions."],
  A: ["YCSB A, half reads and half updates", "With 32 threads, all versions do half as much as with 8, or even less. This isn't solved."],
  C: ["YCSB C, only reads", "Most of what was lost right after the change is back, but not all of it."],
  E: ["YCSB E, short scans", "With 8 threads, 1.0.6 is ahead of us. With 32, it is the other way round."],
  tpcc: ["TPC-C, transactions of all kinds", "Here 1.0.6 is ahead with any number of threads. The distance is small with 32, and largest with one."],
  commit: ["One row and a commit", "With 8 threads, 1.0.6 commits more often. With 32, only our newest version gains from more threads."],
  random: ["A full insert buffer, random keys", "1.0.6 isn't in this chart, because the program is written in Rust."],
  rising: ["A full insert buffer, rising keys", "Right after the change this was slower than before, with any number of threads. Now it is the fastest."],
};

chart("now", {
  title: "The engine in four versions",
  alt: "Lines over 1, 8 and 32 threads, for this engine before its work was cut into steps, right after that, and now, and for InnoDB 1.0.6.",
  source: RESULTS.now,
  who: {
    before: { name: "before the steps", fill: C.sheet, mark: "circle", hollow: true },
    after: { name: "right after", fill: C.violet, mark: "triangle" },
    now: { name: "now", fill: C.sheet, mark: "circle" },
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
  },
  pick: [{ name: "the work", options: [["insert", "inserts"], ["copy", "copies"], ["join", "join"], ["A", "YCSB A"], ["C", "YCSB C"], ["E", "YCSB E"],
    ["tpcc", "TPC-C"], ["commit", "commits"], ["random", "insert buffer, random"], ["rising", "insert buffer, rising"]] }],
  view: work => ({ table: work, kind: "lines", title: `${WORK[work][0]}: ${RESULTS.now.tables[work].unit}`, say: WORK[work][1] }),
});
