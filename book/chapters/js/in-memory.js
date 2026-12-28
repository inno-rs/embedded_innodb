// When everything is in memory: a search that doesn't wait. White pages are
// free, lilac ones are latched shared, yellow ones exclusively.
"use strict";

// ------------------------------------------------------------------ 1. try

const PLACE = { index: 70, root: 146, middle: 222, leaf: 298 };
const PAGE_X = 410, WIDE = 190;

/** A crab at (x, y) and its arms to everything it holds. */
const holder = (id, x, y, holds, o = {}) => [
  holds.map(n => line(`${id}.${n}`, x, y, PAGE_X + (x < PAGE_X ? -1 : 1) * WIDE / 2, PLACE[n], { stroke: o.fill || C.violet, sw: 5, bend: 0, from: { x2: x, y2: y, o: 1 } })),
  crab(id, x, y, { k: 1.25, ...o }),
];

story("try", {
  title: "One try, and then the ordinary way",
  alt: "A search takes the index latch, the root, the middle page and the leaf, without waiting, and finds its row. A second search meets a leaf that is being changed. It lets go of everything and starts again in the way that can wait.",
  h: 372,
  steps: [
    { say: "A search is looking for row 37. It takes the index latch. That one is free, so it doesn't have to wait.", st: { way: "without waiting", y: 70, holds: ["index"] } },
    { say: "The root is free too, and so is the page in the middle. It keeps everything that it has.", st: { y: 222, holds: ["index", "root", "middle"] } },
    { say: "The leaf is in memory and free. The search copies row 37.", st: { y: 298, holds: ["index", "root", "middle", "leaf"], lit: true } },
    { say: "Only now does it let go, of everything at once. It never had to wait, and the machinery for waiting was never touched.", st: { holds: [], done: true } },
    { say: "Another search wants the same row. But somebody is just changing the leaf.", st: { y: 70, holds: ["index"], lit: false, done: false, writer: true } },
    { say: "It gets as far as the page in the middle. The leaf isn't free, and this way can't wait.", st: { y: 222, holds: ["index", "root", "middle"], sad: true } },
    { say: "So it lets go of everything, as if it had never been there. The cursor is still on its old row.", st: { y: 70, holds: [] } },
    { say: "It starts again in the ordinary way, which lets go of the root as soon as it has the next page. At the leaf it takes its place in the queue. Its thread can do something else until then.", st: { way: "the ordinary way", y: 222, holds: ["index", "middle"], sad: false, queue: true } },
    { say: "The other one is done. The search gets the leaf and finds its row. There is no third way and no second try.", st: { y: 298, holds: ["leaf"], writer: false, queue: false, lit: true } },
  ],
  draw: s => {
    const kind = n => n === "leaf" && s.writer ? "X" : s.holds.includes(n) ? "S" : null;
    return [
      chip("way", 100, 34, s.way, { w: 172, h: 28, size: 14, fill: s.way === "without waiting" ? C.sheet : C.old }),
      ["root", "middle"].map((n, i) => line("w" + n, PAGE_X, PLACE[n] + 23, PAGE_X, PLACE[["middle", "leaf"][i]] - 25, { stroke: C.edge, sw: 2, head: true })),
      Object.entries(PLACE).map(([n, y]) => {
        const k = kind(n), latch = n === "index";
        return [
          rect("p" + n, PAGE_X - WIDE / 2, y - 22, WIDE, 44, latch ? C.slot : HOLD[k] || C.sheet, { r: latch ? 12 : 5, stroke: latch ? HOLD[k] || C.edge : C.sheet, sw: latch && k ? 4 : 1.5, dash: latch && !k ? "4 5" : null }),
          text("t" + n, latch ? PAGE_X : PAGE_X - 82, y + 5, { index: "index latch", root: "root", middle: "middle page", leaf: "leaf" }[n], { size: 14, anchor: latch ? "middle" : "start", fill: latch ? C.light : C.ink }),
        ];
      }),
      chip("row", PAGE_X + 58, PLACE.leaf, "37", { w: 44, h: 28, size: 15, fill: s.lit ? C.amber : C.sheet }),
      s.queue && label("queue", 226, 270, "waits for the leaf", { size: 14, anchor: "middle" }),
      s.writer && holder("b", 620, PLACE.leaf, ["leaf"], { fill: C.amber }),
      s.done && chip("mine", 160, PLACE.leaf, "37", { w: 44, h: 28, size: 15, fill: C.amber, from: { x: PAGE_X + 58, o: 1 } }),
      holder("a", 226, s.y, s.holds, { sad: s.sad }),
    ];
  },
});

// ---------------------------------------------------------- 2. The numbers

const NOW = {
  before: { name: "this engine, before", fill: C.sheet, mark: "circle", hollow: true },
  after: { name: "this engine, trying first", fill: C.sheet, mark: "circle" },
  noahi: { name: "InnoDB 1.0.6 without its hash index", fill: C.old, mark: "square", hollow: true },
  c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
};

chart("one", {
  title: "One search by primary key",
  alt: "Microseconds for one search from C, before and after, and with InnoDB 1.0.6 with and without its hash index.",
  source: RESULTS.inMemory, who: NOW,
  view: () => ({ table: "one", kind: "bars", title: "Microseconds for one search, shorter is better",
    say: "The search takes about half the time that it took before. Point at a row for its numbers." }),
});

chart("ycsb", {
  title: "YCSB, before and after",
  alt: "Operations per second with only reads and with half updates, with 1 and 32 threads, before and after.",
  source: RESULTS.inMemory, who: NOW,
  pick: [{ name: "at the same time", options: [["1 thread", "1 thread"], ["32 threads", "32 threads"]] }],
  view: threads => ({ table: threads, kind: "bars", title: `Operations per second, ${threads}`,
    say: "The gain is largest where there are only reads. Point at a row for its numbers." }),
});
