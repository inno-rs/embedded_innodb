"use strict";

// The parts of an index page.
(() => {
  const X = 330, W = 300, TOP = 16, H = 408;
  const part = (id, y, h, fill, name, bytes, s, note) => [
    rect(id, X, y, W, h, fill, { r: 0, stroke: C.stage, sw: 2, delay: 60 }),
    text(id + ":n", X + 14, y + h / 2 + 6, name, { fill: C.ink, size: 17 }),
    text(id + ":b", X - 14, y + 15, bytes, { size: 14, mono: 1, anchor: "end", weight: 500, fill: C.quiet }),
    s.on === id && text(id + ":t", X + W + 20, y + h / 2 + 6, note, { size: 18 }),
  ];
  story("anatomy", {
    title: "An index page, from byte 0 to byte 16384",
    middle: true,
    alt: "An index page with header, page header, infimum and supremum, records growing downwards, free space, a page directory growing upwards and a trailer.",
    h: 440,
    steps: [
      { say: "A table's file is an array of 16 KiB pages. Page 5 starts at byte 5 × 16384, so finding a page takes one multiplication.", st: { file: 1, n: 0 } },
      { say: "The first 38 bytes are the same on every page of every type: a checksum, the page's own number, its neighbours, and the log position of its last change.", st: { file: 0, page: 1, on: "fil" } },
      { say: "The last 8 bytes hold an older kind of checksum and half of that log position again. If the two copies differ, only part of the page was written before a crash.", st: { tail: 1, on: "tail" } },
      { say: "An index page then keeps its own counters: how many records it has, where free space begins, its level in the tree, and which index it belongs to.", st: { head: 1, on: "head" } },
      { say: "Two records are always there. Infimum sorts before every key and supremum after every key, so a search never runs off either end.", st: { sys: 1, on: "sys" } },
      { say: "Rows fill the page from the top, in the order they arrive.", st: { n: 4, on: "recs" } },
      { say: "From the bottom, a directory of 2-byte pointers grows towards them. It is what makes searching inside the page fast.", st: { dir: 2, on: "dir" } },
      { say: "Rows grow down, the directory grows up, and the free space between them shrinks. When a new row no longer fits between them, the page has to split.", st: { n: 9, dir: 3, on: "free" } },
    ],
    draw(s) {
      if (s.file) return [
        Array.from({ length: 12 }, (_, i) => box("f" + i, 40 + i * 74, 150, 66, 130, i === 5 ? C.paper : C.clean, i, { size: 22, o: i === 5 ? 1 : .75, delay: i * 30 })),
        text("off", 40 + 5 * 74, 308, "byte 81920", { size: 15, mono: 1, weight: 500 }),
        text("fn", 40, 130, "accounts.ibd", { size: 20 }),
      ];
      const rh = 23, y0 = TOP + 34 + 34 + 30, end = y0 + s.n * rh;
      return [
        rect("f5", X, TOP, W, H, C.clean, { r: 4 }),
        part("fil", TOP, 34, C.paper, "File header", "0", s, "38 bytes, on every page"),
        s.head && part("head", TOP + 34, 34, "#cdd3ff", "Page header", "38", s, "56 bytes of counters"),
        s.sys && part("sys", TOP + 68, 30, C.paper, "Infimum and supremum", "94", s, "the two fixed records"),
        Array.from({ length: s.n }, (_, i) => rect("r" + i, X + 1, y0 + i * rh, W - 2, rh - 2, "#a9b2ff", { r: 0, delay: i * 90, from: { x: X + 160, o: 0 } })),
        s.on === "recs" && text("recs", X + W + 20, y0 + 50, "rows, in arrival order", { size: 18 }),
        s.n && [
          arrow("grow", X + W / 2, end + 5, X + W / 2, end + 32, { stroke: C.stage }),
          text("heap", X - 14, end + 6, "heap top", { size: 14, mono: 1, anchor: "end", weight: 500, fill: C.quiet }),
        ],
        s.on === "free" && text("ft", X + W + 20, end + 24, "free space", { size: 18 }),
        s.dir && Array.from({ length: s.dir }, (_, i) => rect("d" + i, X + W - 62 - i * 62, TOP + H - 30 - 26, 58, 22, C.deep, { r: 0, delay: i * 120, from: { y: TOP + H - 20, o: 0 } })),
        s.on === "dir" && text("dt", X + W + 20, TOP + H - 40, "directory slots, 2 bytes each", { size: 18 }),
        s.tail && part("tail", TOP + H - 28, 28, C.paper, "Trailer", "16376", s, "8 bytes: the check on the header"),
      ];
    },
  });
})();

// Records and directory slots of one page.
sim("records", {
  title: "Put rows in, then look one up",
  alt: "Records of a page in arrival order and in key order, with the page directory that points at every fourth to eighth record.",
  h: 362,
  setup(s) {
    const MAX = 16, CW = 43.8, W = 38, X0 = 146;
    const LABELS = [[54, "Arrival order", "where the rows are"], [200, "Key order", "how they are linked"],
      [316, "Directory", "rows per group"]];
    let heap, order, slots, lit;   // slots: [{ rec, n }], rec is an entry of `order`
    const inf = { id: "inf", s: "inf" }, sup = { id: "sup", s: "sup" };
    const reset = () => {
      heap = []; order = [inf, sup]; lit = {};
      slots = [{ rec: inf, n: 1 }, { rec: sup, n: 1 }];
    };
    const ox = r => X0 + order.indexOf(r) * CW;
    const owner = r => slots.find(sl => order.indexOf(sl.rec) >= order.indexOf(r));

    function nodes() {
      return [
        LABELS.map(([y, name, about], i) => [
          text("t" + i, 22, y, name, { size: 18 }),
          text("u" + i, 22, y + 20, about, { size: 15, fill: C.quiet }),
        ]),
        heap.map((r, i) => [
          arrow("l" + r.id, X0 + CW + i * CW + W / 2, 80, ox(r) + W / 2, 186, { stroke: "#7f89e0", head: false, sw: 1.5 }),
          box("h" + r.id, X0 + CW + i * CW, 40, W, 40, C.clean, r.s, { size: 18, from: { y: 0 } }),
        ]),
        order.map((r, i) => {
          const g = slots.indexOf(owner(r));
          const hot = lit.rec === r, cut = lit.lo !== undefined && (i < lit.lo || i > lit.hi);
          return [
            i + 1 < order.length && arrow("n" + r.id, X0 + i * CW + W, 206, X0 + (i + 1) * CW, 206, { head: false, sw: 2 }),
            box("o" + r.id, X0 + i * CW, 186, W, 40, hot ? C.dirty : C.paper, r.s,
              { size: r.key ? 18 : 15, o: cut ? .3 : 1, from: { y: 40, x: X0 + CW + heap.indexOf(r) * CW } }),
            rect("g" + r.id, X0 + i * CW - 3, 234, CW + .5, 7, g % 2 ? C.paper : "#7f89e0", { r: 0, o: cut ? .3 : 1 }),
          ];
        }),
        slots.map((sl, i) => [
          arrow("a" + sl.rec.id, ox(sl.rec) + W / 2, 298, ox(sl.rec) + W / 2, 250),
          box("s" + sl.rec.id, ox(sl.rec), 302, W, 36, lit.slot === sl ? C.dirty : C.deep, sl.n, { size: 18, ink: lit.slot === sl ? C.ink : C.paper }),
        ]),
      ];
    }
    function insert(key) {
      const r = { id: "k" + key, key, s: key };
      let at = order.findIndex(o => o === sup || o.key > key);
      heap.push(r); order.splice(at, 0, r);
      const sl = owner(r), n = ++sl.n;
      if (n <= 8) return false;
      // The group has 9 rows: the lower 4 get a slot of their own.
      const i = slots.indexOf(sl), first = order.indexOf(slots[i - 1].rec);
      slots.splice(i, 0, { rec: order[first + (n >> 1)], n: n >> 1 });
      sl.n = n - (n >> 1);
      return true;
    }
    async function add(key) {
      lit = {};
      const split = insert(key);
      s.draw(nodes());
      s.say(split
        ? `Row ${key} would make a group of 9, and 8 is the limit. The group splits into 4 and 5, and the directory gets a new slot.`
        : `Row ${key} goes into the next free space. Only the links change, so its neighbours don't move.`);
      if (!room()) s.say(`Row ${key} was the last this figure has space for. A real page would have room for hundreds.`);
      await s.wait(350);
    }
    const free = () => { let k; do k = 1 + Math.floor(Math.random() * 99); while (order.some(o => o.key === k)); return k; };
    const room = () => heap.length < MAX;
    const top = () => order.at(-2).key || 0;

    s.button("Insert a random row", () => add(free()), { when: room });
    s.button("Insert the next higher key", () => add(top() + 1 + Math.floor(Math.random() * 3)), { when: () => room() && top() < 96 });
    s.button("Look up a row", async () => {
      const want = heap[Math.floor(Math.random() * heap.length)];
      let lo = 0, hi = slots.length - 1, n = 0;
      const pos = sl => order.indexOf(sl.rec);
      lit = { lo: 0, hi: order.length - 1 };
      s.say(`Looking for ${want.key}. The search starts with the directory.`);
      s.draw(nodes(), 300); await s.wait(1300);
      while (hi - lo > 1) {
        const mid = (lo + hi) >> 1, sl = slots[mid], up = want.key >= sl.rec.key;
        n++;
        lit = { lo: pos(slots[lo]), hi: pos(slots[hi]), slot: sl, rec: sl.rec };
        s.say(`Is ${want.key} below ${sl.rec.key}? ${up ? "No, so everything before it is out." : "Yes, so everything after it is out."}`);
        s.draw(nodes(), 350); await s.wait(1500);
        if (up) lo = mid; else hi = mid;
      }
      for (let i = pos(slots[lo]); ; i++) {
        lit = { lo: pos(slots[lo]), hi: pos(slots[hi]), rec: order[i] };
        if (i > pos(slots[lo])) n++;
        s.draw(nodes(), 200); await s.wait(420);
        if (order[i] === want) break;
      }
      s.say(`Found ${want.key} after ${n} comparison${n > 1 ? "s" : ""}. A real page has hundreds of rows, and the directory still narrows a search down to at most 8 of them.`);
    }, { cls: "hot", when: () => heap.length > 0 });
    s.button("Empty the page", async () => { reset(); s.draw(nodes()); s.say("An empty page has two records and two directory slots."); }, { cls: "plain" });

    reset();
    [42, 7, 88, 19, 63, 30].forEach(insert);
    s.draw(nodes(), 0);
    s.say("Six rows so far. The lines show where each one ended up in key order.");
  },
});
