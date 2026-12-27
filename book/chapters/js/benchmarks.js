// Benchmarks: one engine and six kinds of work, and how versions take turns.
"use strict";

chart("six", {
  title: "One engine, six kinds of work",
  alt: "Operations per second of the engine for the six workloads of YCSB.",
  source: RESULTS.pools,
  pick: [
    { name: "at the same time", options: [["8 threads", "8 threads"], ["1 thread", "1 thread"]] },
    { name: "the data", options: [["in memory", "fits in memory"], ["larger than memory", "is larger"]] },
  ],
  view: (threads, data) => ({
    table: `${threads}, ${data}`, kind: "bars", series: ["hash"], max: 220000,
    title: `Operations per second, ${threads}, ${data === "in memory" ? "all data in memory" : "more data than memory"}`,
    say: threads === "1 thread" ? "The scale is the same as before, so that you can compare. One thread does far less, but for updates the step is smaller than for reads."
      : data === "in memory" ? "Only reading is 13 times as fast as scanning, because a scan reads many rows. Point at a row to see its number, or use the arrow keys."
        : "The pool has only 32 MiB now, so pages have to leave all the time. Reads are about half as fast. Updates lose much less.",
  }),
});

const WORK = [["A", "half reads, half updates"], ["B", "95% reads"], ["C", "only reads"], ["D", "reads of new rows"], ["E", "scans"], ["F", "read, then update"]];

chart("threads", {
  title: "The same engine with more threads",
  alt: "Operations per second for the workloads of YCSB, and orders per minute for TPC-C, with 1 to 64 threads.",
  source: RESULTS.final,
  who: Object.fromEntries([...WORK.map(w => w[0]), "tpmc"].map(w => [w, { name: w === "tpmc" ? "tpmC" : "YCSB " + w, fill: C.sheet, mark: "circle" }])),
  pick: [{ name: "the work", options: [...WORK, ["tpmc", "TPC-C"]] }],
  view: work => ({
    table: work === "tpmc" ? "tpcc" : "ycsb", series: [work], kind: "lines",
    title: work === "tpmc" ? "New orders per minute, TPC-C" : `Operations per second, YCSB ${work}`,
    say: work === "tpmc" ? "Eight threads take 4.4 times as many orders as one, and it takes 64 for a clear fall. TPC-C has transactions of many steps, and a pool of 4 GB. Point at a number of threads to read the values."
      : work === "E" ? "A scan does much more work for one operation, so the numbers are small. Look at the scale. Eight threads do about four times as much as one, and 64 do about the same as one."
        : "The scale fits the work, so look at it when you change from one to another. The small lines go from the slowest round to the fastest. Point at a number of threads to read the values.",
  }),
});

chart("later", {
  title: "Before and after the shared lock",
  alt: "Operations per second with 1 to 64 threads, for only reads and for half reads and half updates, before and after the changes for many readers.",
  source: RESULTS.threads,
  who: {
    before: { name: "before", fill: C.old, mark: "square" },
    after: { name: "after", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "the work", options: [["C", "only reads"], ["A", "half reads, half updates"]] }],
  view: work => ({
    table: work, kind: "lines",
    title: `Operations per second, YCSB ${work}`,
    say: work === "C" ? "Up to 8 threads the new line climbs much further. Then both fall. Point at a number of threads to read the values."
      : "The two lines are close up to 16 threads. Here the updates take most of the time. Look at the scale, it is smaller now.",
  }),
});

chart("calls", {
  title: "Before and after the mutex of the C calls",
  alt: "Operations per second with 1 to 32 threads, for only reads and for half reads and half updates, before and after the calls stopped taking a common mutex.",
  source: RESULTS.handles,
  who: {
    before: { name: "before", fill: C.old, mark: "square" },
    after: { name: "after", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "the work", options: [["C", "only reads"], ["A", "half reads, half updates"]] }],
  view: work => ({
    table: work, kind: "lines",
    title: `Operations per second, YCSB ${work}`,
    say: work === "C" ? "Before, the line fell beyond 8 threads. Now it goes on climbing. Point at a number of threads to read the values."
      : "Here the two lines lie on top of each other, and both fall beyond 8 threads. Look at the scale, it is smaller now.",
  }),
});

story("turns", {
  title: "Three versions take turns",
  alt: "Three groups of cores, each with a cache. Versions A, B and C first run mixed in all of them, then each in a group of its own, and they change places every round.",
  h: 330,
  steps: [
    { say: "Three versions of the engine are to be compared. If the system may put them anywhere, they share cores and caches, and each one disturbs the others.", st: { mix: true, round: 0 } },
    { say: "So each version gets a group of cores with a cache of its own. Now they all run at the same time, and nobody is in the way.", st: { mix: false, round: 1 } },
    { say: "But the groups may not be equally good. One could be a little warmer, or have more to do for the system. So in the second round they change places.", st: { round: 2 } },
    { say: "And once more. After three rounds each version has been everywhere. Then it begins again.", st: { round: 3 } },
    { say: "We compare the versions within a round. If something slowed down the whole machine for a moment, it slowed down all three. The result is the middle of these differences.", st: { compare: true } },
  ],
  draw(s) {
    const X = i => 130 + i * 236, NAMES = ["A", "B", "C"], CORE = k => [-54 + (k % 2) * 108, 104 + (k >> 1) * 52];
    const place = v => (v + Math.max(s.round, 1) - 1) % 3;
    return [
      [0, 1, 2].map(i => group("g" + i, X(i), 0, [
        rect(`g${i}.b`, -112, 62, 224, 176, C.board, { r: 8, stroke: C.edge, sw: 2 }),
        [0, 1, 2, 3].map(k => rect(`g${i}.c${k}`, CORE(k)[0] - 48, CORE(k)[1] - 21, 96, 42, C.slot, { r: 5 })),
        rect(`g${i}.l`, -102, 190, 204, 36, s.mix ? C.yellow : C.held, { r: 5 }),
        text(`g${i}.t`, 0, 213, s.mix ? "one cache for all" : "a cache of its own", { size: 13, anchor: "middle", fill: s.mix ? C.ink : C.light }),
        label(`g${i}.n`, 0, 262, "a group of cores", { anchor: "middle" }),
      ])),
      NAMES.flatMap((n, v) => [0, 1, 2, 3].map(k => {
        // Mixed: the four threads of a version are spread over the groups.
        const at = s.mix ? (v + k) % 3 : place(v), core = s.mix ? [0, 1, 2, 3][(v * 4 + k * 3) % 4] : k;
        return chip(n + k, X(at) + CORE(core)[0], CORE(core)[1], n, { w: 82, h: 30, size: 15, fill: [C.sheet, C.old, C.lilac][v] });
      })),
      text("round", 366, 38, s.mix ? "anywhere" : s.compare ? "compare within each round" : `round ${s.round}`, { size: 17, anchor: "middle" }),
      s.compare && [line("cmp", X(0) - 112, 284, X(2) + 112, 284), text("cl", X(1), 308, "all at the same moment", { size: 13, anchor: "middle" })],
    ];
  },
});
