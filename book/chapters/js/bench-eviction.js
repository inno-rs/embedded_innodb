// Benchmarks: the LRU list against the clock.
"use strict";

chart("rate", {
  title: "How often a page is in memory",
  alt: "The hit rates of the LRU list and the clock for eight patterns of requests.",
  source: RESULTS.eviction,
  pick: [{ name: "the pool", options: [["hash", "hash table"], ["vmcache", "vmcache"]] }],
  view: pool => ({
    table: "rate, " + pool, kind: "bars", max: 100, title: "Percent of requests served from memory",
    say: "The bars of a pair are nearly always equally long. Only in the last row there is a real gap. Point at a row for its numbers.",
  }),
});

chart("speed", {
  title: "The speed of both rules",
  alt: "Million pages per second from 1 to 32 threads, for the LRU list and the clock, with the hash table and with vmcache.",
  source: RESULTS.eviction,
  pick: [{ name: "the pages", options: [["misses", "come and go"], ["hits", "are all in memory"]] }],
  view: what => ({
    table: what, kind: "lines", title: `Million pages per second, ${what === "hits" ? "every page in memory" : "pages come and go"}`,
    say: what === "misses" ? "Lines with hollow marks are the clock. Up to 16 threads both rules go together. At 32, the list of the hash table falls behind. Point at a number of threads to read the values."
      : "Nothing has to leave, so the rule has nearly nothing to do. It makes no difference which one it is.",
  }),
});

// Four threads look for a page that can go.
story("victims", {
  title: "Four threads need room",
  alt: "On the left a list of eight pages, and four threads that all want the last one. On the right the same pages for a clock, whose hand sends each thread to a page of its own.",
  h: 350,
  steps: [
    { say: "Four threads each need a frame, so four pages have to go. On the left there is a list, ordered by the last use. On the right there is a clock with a hand.", st: { gone: 0, left: {}, right: {} } },
    { say: "In the list, the last page should go first. Everybody can see that, so all four go for the same page. The hand of the clock moves on with each thread that asks, so each gets another page.", st: { left: { 1: 8, 2: 8, 3: 8, 4: 8 }, right: { 1: 1, 2: 2, 3: 3, 4: 4 } } },
    { say: "Only one thread can have the page. The other three have done all this for nothing, and begin again. On the right, all four are done.", st: { gone: 1, left: { 1: 8 }, wait: [2, 3, 4], done: true } },
    { say: "And again three threads want the same page, the new last one. The more threads there are, the more of their work is for nothing.", st: { left: { 2: 7, 3: 7, 4: 7 }, wait: [] } },
  ],
  draw(s) {
    const L = i => 36 + (i - 1) * 42, R = i => 402 + (i - 1) * 42, Y = 214, T = k => 60;
    const side = (id, X, at, isDone, isGone) => [
      [1, 2, 3, 4, 5, 6, 7, 8].map(i => sheet(id + i, X(i), Y, { w: 36, h: 46, main: isGone(i) ? "" : i, size: 16, state: isGone(i) ? "ghost" : "clean", lit: !isGone(i) && Object.values(at).includes(i) })),
      [1, 2, 3, 4].map(k => {
        const x = X(1) + 30 + (k - 1) * 78, to = at[k], idle = id === "a" && s.wait?.includes(k);
        return [
          chip(id + "t" + k, x, T(k), idle ? "again" : "thread " + k, { w: 70, h: 28, size: 12, fill: isDone(k) ? C.lilac : idle ? C.dim : to ? C.yellow : C.sheet }),
          to && line(id + "l" + k, x, T(k) + 16, X(to), Y - 27, { stroke: isDone(k) ? C.lilac : C.yellow, sw: 2, head: true }),
        ];
      }),
    ];
    return [
      text("tl", 16, 28, "LRU list", { size: 16 }), text("tr", 382, 28, "clock", { size: 16 }),
      line("mid", 366, 20, 366, 330, { stroke: C.board, sw: 1.5 }),
      side("a", L, s.left, k => s.gone && k === 1, i => i > 8 - s.gone),
      side("c", R, s.right, () => s.done, i => s.done && i <= 4),
      label("lf", 18, 262, "used just now"), label("le", 348, 262, "longest unused", { anchor: "end" }),
      arrow("hand", R(s.right[4] ? 5 : 1), 292, R(s.right[4] ? 5 : 1), 246, { stroke: C.lilac, sw: 3 }),
      label("handl", R(s.right[4] ? 5 : 1), 310, "the hand", { anchor: "middle" }),
    ];
  },
});
