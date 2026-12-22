"use strict";

// The leaf segment of a table that is filled in key order.
sim("extents", {
  title: "Give a table more pages",
  alt: "Six extents of 64 pages. The leaf segment takes 32 single pages from the first extent, then whole extents.",
  h: 380,
  setup(s) {
    const N = 6, P = 15, X = e => 28 + e * 153, Y = 62, FRAG = 32, MAX = FRAG + (N - 1) * 64;
    let n = 0;
    // Page number of the i-th leaf page: 32 pages after the root, then
    // extents 1, 2, ...
    const pageNo = i => i < FRAG ? 4 + i : 64 + (i - FRAG);
    const FIXED = 4;
    const lag = (i, from) => i >= from && i < n ? (i - from) * 14 : 0;
    function nodes(from = n) {
      const used = new Map(Array.from({ length: n }, (_, i) => [pageNo(i), i]));
      const owned = Math.ceil(Math.max(0, n - FRAG) / 64);
      const out = [];
      for (let e = 0; e < N; e++) {
        const mine = e > 0 && e <= owned;
        out.push(rect("x" + e, X(e) - 6, Y - 6, 8 * P + 10, 8 * P + 10, C.deep, { stroke: mine ? C.paper : C.deep, sw: 3, r: 5, delay: mine ? lag(FRAG + (e - 1) * 64, from) : 0 }),
          text("xt" + e, X(e) - 6, Y - 16, `Extent ${e}`, { size: 18 }),
          text("xo" + e, X(e) - 6, Y + 8 * P + 27, e === 0 ? "shared, page by page" : mine ? "the segment's own" : "free", { size: 16, fill: C.quiet }));
        for (let p = 0; p < 64; p++) {
          const no = e * 64 + p, i = used.get(no), fixed = no < FIXED;
          out.push(rect("p" + no, X(e) + (p % 8) * P + (fixed ? 1 : 0), Y + (p >> 3) * P + (fixed ? 1 : 0),
            P - (fixed ? 4 : 2), P - (fixed ? 4 : 2), fixed ? C.deep : i !== undefined ? C.paper : C.faint,
            { r: 2, stroke: fixed ? C.paper : undefined, o: fixed || i !== undefined ? 1 : .55, delay: i !== undefined ? lag(i, from) : 0, dur: 300 }));
        }
      }
      out.push(text("it", 22, 270, "What the segment's inode records", { size: 18 }),
        text("i1", 22, 304, "Single pages, 32 slots", { size: 17, fill: C.quiet }),
        text("i2", 22, 338, "Extents it owns", { size: 17, fill: C.quiet }));
      for (let i = 0; i < FRAG; i++) out.push(rect("f" + i, 220 + i * 17, 290, 14, 18, i < n ? C.paper : C.faint, { r: 2, o: i < n ? 1 : .5, delay: i < n ? lag(i, from) : 0, dur: 300 }));
      const full = Math.floor(Math.max(0, n - FRAG) / 64);
      out.push(text("i3", 220, 338, !owned ? "none yet" : [full && `${full} full`, owned > full && `${owned - full} with room`].filter(Boolean).join(", "), { size: 18 }));
      return out;
    }
    async function add(k) {
      const from = n;
      n = Math.min(MAX, n + k);
      s.draw(nodes(from), 350);
      s.say(n < FRAG ? `The segment has ${n} leaf page${n > 1 ? "s" : ""}, each taken one at a time from the shared extent.`
        : n === FRAG ? "The segment has 32 leaf pages, so its slots for single pages are used up. The next page brings a whole extent."
        : from <= FRAG ? "The 33rd leaf page is page 64. The segment stopped sharing and took a whole extent, 64 pages in a row, for itself."
        : n === MAX ? `The segment has ${n} leaf pages, all but the first 32 in extents of its own. The figure stops here; a real segment doesn't.`
        : `The segment has ${n} leaf pages. The rows went in by key, so within an extent, key order and file order are the same.`);
      await s.wait(Math.min(1000, (n - from) * 14 + 200));
    }
    const intro = "A new table. The four outlined pages have fixed jobs: the space header, the insert buffer bitmap, the segment inodes and the root of the tree.";
    const more = { when: () => n < MAX };
    s.button("Add a leaf page", () => add(1), more);
    s.button("Add 8", () => add(8), more);
    s.button("Add 64", () => add(64), { cls: "hot", ...more });
    s.button("Start again", async () => { n = 0; s.draw(nodes()); s.say(intro); }, { cls: "plain" });
    s.draw(nodes(), 0);
    s.say(intro);
  },
});

// The list that an extent's descriptor is on.
(() => {
  const LISTS = {
    free: [30, "Free"], frag: [214, "Shared, with room"], fullfrag: [398, "Shared, full"],
    notfull: [602, "With room"], full: [786, "Full"],
  };
  const W = 144;
  story("lists", {
    title: "Follow four extents from list to list",
    alt: "Extents move between three lists of the tablespace and two lists of a segment as their pages are used and freed.",
    h: 330,
    steps: [
      { say: "Every extent is on one list. Extent 0 is shared from the start, because it holds the space header. The others are free.", st: { at: ["frag", "free", "free", "free"], use: [36, 0, 0, 0] } },
      { say: "The leaf segment needs more than single pages, so it takes extent 1. The extent leaves the space's list and joins one of the segment's.", st: { at: ["frag", "notfull", "free", "free"], use: [36, 1, 0, 0] } },
      { say: "Extent 1 fills up and moves to the full list. The segment takes extent 2.", st: { at: ["frag", "full", "notfull", "free"], use: [36, 64, 20, 0] } },
      { say: "Meanwhile, other indexes in the same file have used the last single pages of extent 0. The next single page has to come from extent 3, so that one is shared from now on.", st: { at: ["fullfrag", "full", "notfull", "frag"], use: [64, 64, 20, 1] } },
      { say: "Rows are deleted, and a page of extent 1 becomes empty. The extent has room again, and only this segment can use it.", st: { at: ["fullfrag", "notfull", "notfull", "frag"], use: [64, 63, 20, 1] } },
      { say: "When the last page of extent 1 is freed, the whole extent goes back to the space. Any segment in the file can take it now. The file itself doesn't get smaller.", st: { at: ["fullfrag", "free", "notfull", "frag"], use: [64, 0, 20, 1] } },
    ],
    draw: s => [
      text("sp", 24, 36, "Lists of the space", { size: 20 }),
      text("sg", 596, 36, "Lists of the leaf segment", { size: 20 }),
      Object.entries(LISTS).map(([k, [x, name]]) => [
        rect("l" + k, x - 6, 84, W + 12, 226, C.deep, { r: 5 }),
        text("t" + k, x - 6, 72, name, { size: 17, fill: C.quiet }),
      ]),
      s.at.map((l, e) => {
        // Extents on one list are drawn in the order of their numbers.
        const x = LISTS[l][0], y = 92 + 72 * s.at.slice(0, e).filter(m => m === l).length;
        return [
          rect("e" + e, x, y, W, 64, C.paper, { lift: 24 }),
          text("n" + e, x + 12, y + 26, `Extent ${e}`, { fill: C.ink, size: 18, lift: 24 }),
          text("u" + e, x + W - 12, y + 26, `${s.use[e]}/64`, { fill: C.ink, size: 16, anchor: "end", lift: 24 }),
          rect("b" + e, x + 12, y + 42, W - 24, 10, "#cdd3ff", { r: 2, lift: 24 }),
          rect("c" + e, x + 12, y + 42, (W - 24) * s.use[e] / 64, 10, C.stage, { r: 2, lift: 24 }),
        ];
      }),
    ],
  });
})();
