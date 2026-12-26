// Benchmarks: the thread that the C interface started for every call.
"use strict";

// Two tables of the same entry, next to each other.
const beside = data => {
  const [then, now] = [", thread per call", ""].map(s => RESULTS.pools.tables[`8 threads, ${data}${s}`]);
  return { ...now, runs: "median of 3 runs with the threads, and of 6 without, the log has no range", series: ["hash+call", "hash"], rows: now.rows.map((r, i) => [r[0], then.rows[i][1], r[1]]) };
};

chart("calls", {
  title: "With and without a thread for every call",
  alt: "Operations per second for the workloads of YCSB with 8 threads. Without the extra thread there are 10 to 75 times as many.",
  source: RESULTS.pools,
  pick: [{ name: "the data", options: [["in memory", "fits in memory"], ["larger than memory", "is larger than memory"]] }],
  view: data => ({
    data: beside(data), kind: "bars", max: 220000,
    title: `Operations per second, 8 threads, ${data === "in memory" ? "all data in memory" : "more data than memory"}`,
    say: data === "in memory" ? "The hollow bars are so short that they are hard to see. That is no mistake in the chart. Point at a row for its numbers."
      : "With less memory, the full bars get shorter. The hollow ones stay as they were. That was the clue.",
  }),
});

story("read", {
  title: "One read from C",
  alt: "A line of 0.62 milliseconds in five parts. In each part a thread is started, does a very short piece of work, and ends. The work alone is 0.03 milliseconds.",
  h: 250,
  steps: [
    { say: "This is the time of one read, as the C program sees it: 0.62 milliseconds.", st: { parts: false } },
    { say: "The program makes five calls for it. They are drawn equally long here, because only the sum was measured.", st: { parts: true } },
    { say: "Each call starts a thread with a large stack, hands over the work, waits, and lets the thread end.", st: { threads: true } },
    { say: "And this is the work. All five pieces together take 0.03 milliseconds. The rest of the time goes into the threads.", st: { work: true } },
    { say: "Now the calls run on the thread of the caller. Only the work is left. The scale is the same.", st: { now: true } },
  ],
  draw(s) {
    const L = 24, W = 684, PART = W / 5, WORK = W * .03 / .62 / 5, Y = 78, H = 62;
    return [
      text("t", L, 44, s.now ? "one read, 0.03 ms" : "one read, 0.62 ms", { size: 17 }),
      rect("all", L, Y, W, H, s.now ? C.slot : C.held, { r: 6, ...(s.now && { stroke: C.edge, sw: 1.5, dash: "5 6" }) }),
      !s.now && s.parts && [1, 2, 3, 4].map(i => line("cut" + i, L + i * PART, Y, L + i * PART, Y + H, { stroke: C.well, sw: 3 })),
      !s.now && s.parts && [0, 1, 2, 3, 4].map(i => label("cn" + i, L + (i + .5) * PART, Y + H + 24, "call " + (i + 1), { anchor: "middle" })),
      !s.now && s.threads && [0, 1, 2, 3, 4].map(i => [
        text("st" + i, L + (i + .25) * PART, Y + 36, "start", { size: 13, anchor: "middle" }),
        text("en" + i, L + (i + .76) * PART, Y + 36, "end", { size: 13, anchor: "middle" }),
      ]),
      s.work && [0, 1, 2, 3, 4].map(i => rect("w" + i, s.now ? L + i * WORK : L + (i + .5) * PART - WORK / 2, Y, WORK, H, C.yellow, { r: 0 })),
      s.work && !s.now && note("wn", L + 2.5 * PART + 40, 212, "the work: 0.03 ms in all", L + 2.5 * PART, Y + H - 4),
      s.now && note("nn", L + 70, 196, "only the work", L + WORK * 2.5, Y + H - 4),
      s.now && label("nt", L + W / 2, Y + 36, "no threads to start and end", { anchor: "middle" }),
    ];
  },
});
