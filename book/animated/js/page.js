"use strict";

// One index page, which fills up part by part.
(() => {
  const CX = 366, CY = 254, W = 304, H = 476, L = -W / 2, T = -H / 2, IN = W - 24, ROW = 26;
  const ROWS = [[42, "Omar", 100], [7, "Ada", 80], [88, "Theo", 125], [19, "Mira", 60], [63, "Ines", 110], [30, "Noor", 95],
    [51, "Ravi", 140], [12, "Lena", 75], [75, "Hugo", 100], [26, "Yuki", 55], [94, "Sara", 130]];
  const cells = (id, x, y, [key, name, sum], w) => [
    text(id + ".k", x + 26, y, key, { size: 12, fill: C.ink, anchor: "end" }),
    text(id + ".n", x + 44, y, name, { size: 12, fill: C.ink }),
    text(id + ".m", x + w - 10, y, sum, { size: 12, fill: C.ink, anchor: "end" }),
  ];
  const band = (id, y, w, on, s, t = "") => [
    rect(id, L + 12, T + y, w, 24, on ? C.yellow : C.lilac, { r: 3 }),
    text(id + ".s", L + 22, T + y + 16.5, s, { size: 12, fill: C.ink }),
    text(id + ".t", L + w + 2, T + y + 16.5, t, { size: 12, fill: C.ink, anchor: "end" }),
  ];
  // A label with a leader line; yellow while its part is new.
  const tag = (id, side, y, name, more, to, on, inset = 6) => {
    const x = side < 0 ? 180 : 552, anchor = side < 0 ? "end" : "start", ink = on ? C.yellow : C.dim;
    return [
      text(id + ".n", x, y, name, { size: 13, fill: on ? C.yellow : C.light, anchor }),
      text(id + ".m", x, y + 18, more, { size: 12, fill: C.dim, anchor }),
      line(id + ".l", x - side * 8, y - 4, CX + side * (W / 2 - inset), to, { stroke: ink, sw: 1.2 }),
      circle(id + ".d", CX + side * (W / 2 - inset), to, 3.5, on ? C.yellow : C.metal, { stroke: C.ink, sw: 1 }),
    ];
  };
  story("anatomy", {
    title: "An index page fills up",
    middle: true,
    alt: "One page seen from above. From the top: file header, page header, infimum and supremum, rows. From the bottom: trailer and directory. The free space is in the middle.",
    h: 508,
    steps: [
      { say: "A table is a file of 16 KiB pages. Page 5 starts at byte 5 x 16384, so finding a page takes one multiplication.", st: { on: "file", n: 0 } },
      { say: "Every page starts with the same header: a checksum, the page's number, its neighbours, and the log position of its last change.", st: { on: "fil", fil: 1 } },
      { say: "The trailer repeats half of that log position. If the two differ, only part of the page reached the disk before a crash.", st: { on: "tail", tail: 1 } },
      { say: "An index page adds counters of its own: how many rows it has, where the free space starts, and its level in the tree.", st: { on: "head", head: 1 } },
      { say: "Two records are always there. Infimum is below every key and supremum is above every key, so no search runs off the end.", st: { on: "sys", sys: 1 } },
      { say: "Rows fill the page from the top, in the order they arrive.", st: { on: "rows", n: 4 } },
      { say: "A directory grows from the bottom. Each slot is 2 bytes and points at a row, which makes searching fast.", st: { on: "dir", dir: 2 } },
      { say: "More rows come in at the top and more slots at the bottom. The free space between them shrinks.", st: { on: "free", n: 8, dir: 3 } },
      { say: "The page is full. The next row doesn't fit between the two ends, so the page has to split.", st: { on: "full", n: 11 } },
    ],
    draw(s) {
      const file = s.on === "file", px = i => 366 + (i - 5) * 92, k = .26, end = 112 + s.n * ROW, f = 24, log = "log " + (9000 + s.n * 41);
      const news = i => s.on === "rows" || (s.on === "free" && i > 3) || (s.on === "full" && i > 7);
      return [
        file && [
          label("fn", 366, 128, "accounts.ibd", { size: 14, anchor: "middle", fill: C.light }),
          Array.from({ length: 10 }, (_, i) => [
            i !== 5 && sheet("f" + i, px(i), 230, { w: 79, h: 124, o: .55, to: { y: 330 } }),
            i > 1 && i < 9 && text("fi" + i, px(i), 320, i, { size: 14, anchor: "middle", fill: i === 5 ? C.yellow : C.dim }),
          ]),
          note("at", 236, 388, "byte 81920", px(5) - 40, 300, { drop: -14 }),
        ],
        group("pg", file ? px(5) : CX, file ? 230 : CY, [
          shape("pg.p", 0, 0, `M${L + 5} ${T}H${-L - f}L${-L} ${T + f}V${-T - 5}Q${-L} ${-T} ${-L - 5} ${-T}H${L + 5}Q${L} ${-T} ${L} ${-T - 5}V${T + 5}Q${L} ${T} ${L + 5} ${T}Z`, C.sheet,
            { stroke: file ? C.yellow : C.sheet, sw: file ? 14 : 1 }),
          shape("pg.f", 0, 0, `M${-L - f} ${T}V${T + f}H${-L}Z`, C.lilac),
          s.fil && band("fil", 12, IN - 22, s.on === "fil", "page 5", log),
          s.head && band("head", 42, IN, s.on === "head", `rows ${s.n}`, "level 0"),
          s.sys && ["infimum", "supremum"].map((n, i) =>
            chip("sys" + i, L + 12 + IN * (.25 + i * .5) + (i ? 1.5 : -1.5), T + 84, n, { w: IN / 2 - 3, h: 24, fill: s.on === "sys" ? C.yellow : C.lilac })),
          (s.on === "free" || s.on === "rows" || s.on === "dir") && [
            arrow("down", 0, T + end + 8, 0, T + end + 30, { stroke: C.violet }),
            s.dir && arrow("up", 0, T + 398, 0, T + 376, { stroke: C.violet }),
          ],
          s.dir && Array.from({ length: s.dir }, (_, i) =>
            chip("d" + i, -L - 12 - 26 - i * 56, T + 418, "slot " + i, { w: 52, h: 24, fill: s.on === "dir" || (s.on === "free" && i === 2) ? C.yellow : C.violet,
              ink: s.on === "dir" || (s.on === "free" && i === 2) ? C.ink : C.sheet, delay: i * 200, from: { y: T + 450, o: 0 } })),
          s.tail && band("tail", 440, IN, s.on === "tail", "", log),
          ROWS.slice(0, s.n).map((r, i) => group("r" + i, 0, T + 112 + i * ROW, [
            rect(`r${i}.b`, L + 12, -10, IN, 22, news(i) ? C.yellow : C.lilac, { r: 3 }),
            cells("r" + i, L + 12, 5.5, r, IN),
          ], { delay: (i % 4) * 260, dur: 700, ease: "drop", from: { y: T - 40, o: 0 } })),
        ], { k: file ? k : 1 }),
        s.fil && tag("tf", -1, 34, "file header", "38 bytes", CY + T + 24, s.on === "fil"),
        s.head && tag("th", 1, 64, "page header", "56 bytes", CY + T + 54, s.on === "head"),
        s.sys && tag("ts", -1, 112, "fixed records", "always there", CY + T + 84, s.on === "sys"),
        s.n && tag("tr", 1, 190, "rows", "oldest first", CY + T + 165, s.on === "rows"),
        s.dir && tag("td", 1, 412, "directory", "2 bytes a slot", CY + T + 418, s.on === "dir"),
        s.tail && tag("tt", -1, 474, "trailer", "8 bytes", CY + T + 452, s.on === "tail"),
        s.on === "free" && tag("te", -1, 356, "free space", "in the middle", CY + T + 358, true, 60),
        s.on === "full" && [
          group("late", 24, 392, [rect("late.b", 0, -15.5, 150, 22, C.yellow, { r: 3 }), cells("late", 0, 0, [37, "Eli", 90], 150)], { from: { y: 300, o: 0 }, ease: "drop", delay: 1300 }),
          text("late.t", 99, 428, "no room for it", { size: 13, fill: C.yellow, anchor: "middle", delay: 1300 }),
        ],
      ];
    },
  });
})();

// Rows of one page: where they lie, how they are linked, how they are found.
machine("records", {
  title: "Rows, links and the directory",
  alt: "Rows fall into the next free place on a page. A thread links them in key order. Directory slots point at the last row of each group, and a reader uses them to find a row.",
  h: 410,
  setup(m) {
    const MAX = 14, X = i => 122 + i * 39, HEAP = 116, BEAD = 232, SLOT = 312, GROUPS = [C.old, C.violet, C.held];
    const inf = { id: "inf", s: "inf" }, sup = { id: "sup", s: "sup" };
    let heap, order, slots, look;   // slots: [{ rec, n, c }], rec is the last row of the group
    let hand = null;                // the row in the chute
    const reset = () => {
      heap = []; order = [inf, sup]; look = {}; hand = null;
      slots = [{ rec: inf, n: 1, c: 2 }, { rec: sup, n: 1, c: 0 }];
    };
    const pos = r => order.indexOf(r);
    const owner = r => slots.find(sl => pos(sl.rec) >= pos(r));
    const place = r => r === inf ? 0 : r === sup ? 1 : 2 + heap.indexOf(r);

    function draw(dur) {
      const out = i => look.lo !== undefined && (i < look.lo || i > look.hi);
      const at = X(2 + Math.min(MAX - 1, hand || !look.fresh ? heap.length : heap.length - 1));
      m.draw([
        label("l0", 8, 30, "new rows"),
        label("l1", 8, HEAP + 4, "on the page"),
        label("l2", 8, BEAD + 4, "in key order"),
        label("l3", 8, SLOT + 4, "directory"),
        // The chute runs on a rail above the page.
        line("rail", X(0) - 18, 14, X(15) + 18, 14, { stroke: C.edge, sw: 4 }),
        rect("tray", X(0) - 22, HEAP - 23, 39 * 16 + 5, 46, C.board, { r: 6, stroke: C.edge, sw: 2 }),
        Array.from({ length: 16 }, (_, i) => rect("c" + i, X(i) - 17, HEAP - 16, 34, 32, C.slot, { r: 4 })),
        order.map((r, i) => line("w" + r.id, X(place(r)), HEAP + 23, X(i), BEAD - 14,
          { stroke: look.fresh === r ? C.yellow : out(i) ? C.slot : C.edge, sw: look.fresh === r ? 2.5 : 1.5 })),
        order.slice(0, -1).map((r, i) => {
          const hot = look.fresh && (look.fresh === r || look.fresh === order[i + 1]);
          return line("n" + r.id, X(i), BEAD, X(i + 1), BEAD, { stroke: hot ? C.yellow : out(i) || out(i + 1) ? C.board : C.lilac, sw: 3 });
        }),
        slots.map((sl, i) => {
          const a = i ? pos(slots[i - 1].rec) + 1 : 0, b = pos(sl.rec), id = sl.rec.id, big = sl.n > 8 || look.born === sl;
          const gone = out(b), was = sl.from && X(pos(sl.from)), fill = big ? C.yellow : gone ? C.slot : GROUPS[sl.c];
          return [
            rect("b" + id, X(a) - 16, BEAD + 23, X(b) - X(a) + 32, 7, fill, { r: 3 }),
            arrow("a" + id, X(b), SLOT - 17, X(b), BEAD + 38, { stroke: big ? C.yellow : gone ? C.board : C.lilac, ...(was && { from: { x1: was, x2: was, o: 0 } }) }),
            chip("s" + id, X(b), SLOT, sl.n, { w: 30, h: 28, size: 15, fill, ink: gone ? C.faint : big || sl.c === 0 ? C.ink : C.light, ...(was && { from: { x: was } }) }),
          ];
        }),
        order.map((r, i) => {
          const c = owner(r).c, hot = look.fresh === r || look.rec === r;
          return group("o" + r.id, X(i), BEAD, [
            circle(`o${r.id}.c`, 0, 0, 14.5, hot ? C.yellow : out(i) ? C.slot : GROUPS[c], { stroke: C.well, sw: 2 }),
            text(`o${r.id}.s`, 0, r.key ? 5 : 4.5, r.s, { size: r.key ? 14 : 12, anchor: "middle", fill: hot ? C.ink : out(i) ? C.faint : c === 0 ? C.ink : C.light }),
          ], { from: { x: X(place(r)), y: HEAP, o: 0 } });
        }),
        [inf, sup, ...heap].map((r, i) => chip("h" + r.id, X(i), HEAP, r.s, {
          w: 34, h: 32, size: r.key ? 15 : 12, fill: look.fresh === r || look.found === r ? C.yellow : r.key ? C.sheet : C.lilac,
          ease: "drop", to: { y: HEAP + 60 },
        })),
        hand && chip("h" + hand.id, at, 56, hand.s, { w: 34, h: 32, size: 15, from: { y: 26, o: 0 } }),
        shape("chute", at, 14, "M-22 -8H22L18 22H-18Z", C.metal, { stroke: C.edge, sw: 2 }),
        meter("mr", X(0) - 18, 366, "rows", `${heap.length} of ${MAX}`, { size: 22 }),
        meter("mw", X(5) - 18, 366, "looking for", look.want ? look.want.key : "-", { size: 22, alert: look.want }),
        meter("mc", X(9) - 18, 366, "comparisons", look.count ?? "-", { size: 22, alert: look.want }),
        // The reader: a ring, so that what it looks at stays readable.
        group("eye", look.eye ? look.eye[0] : X(14), look.eye ? look.eye[1] : 374, [
          circle("eye.g", 0, 0, 20, null, { stroke: look.eye ? C.yellow : C.metal, sw: 3.5 }),
          line("eye.h", 14.5, 14.5, 25, 25, { stroke: look.eye ? C.yellow : C.metal, sw: 6 }),
        ]),
      ], dur);
    }

    async function empty() {
      m.say("The page is full. A real page holds hundreds of rows and would split now. This one empties itself and starts again.");
      look = {}; draw(); await m.wait(3200);
      reset(); draw(700); await m.wait(1100);
    }
    async function add(key) {
      if (heap.length >= MAX) await empty();
      const r = { id: "k" + key, key, s: key };
      look = {}; hand = r;
      m.say(`Row ${key} arrives.`);
      draw(500); await m.wait(750);
      hand = null; heap.push(r);
      order.splice(order.findIndex(o => o === sup || o.key > key), 0, r);
      const sl = owner(r), i = pos(r), name = o => o === inf ? "infimum" : o === sup ? "supremum" : o.key;
      sl.n++;
      look = { fresh: r };
      m.say(`Row ${key} drops into the next free place. Now ${name(order[i - 1])} links to ${key}, and ${key} links to ${name(order[i + 1])}. No other row moves.`);
      draw(800); await m.wait(2300);
      if (sl.n > 8) {
        look = {};
        m.say(`${sl.rec === sup ? "Counting supremum, this" : "This"} group now has 9 rows, and 8 is the limit.`);
        draw(400); await m.wait(1700);
        // The lower 4 get a slot of their own.
        const j = slots.indexOf(sl), first = pos(slots[j - 1].rec);
        const born = { rec: order[first + 4], n: 4, from: sl.rec, c: 0 };
        while (born.c === sl.c || born.c === slots[j - 1].c) born.c++;
        slots.splice(j, 0, born);
        sl.n = 5;
        look = { born };
        m.say("The group splits into 4 and 5, and the directory gets a new slot.");
        draw(900); await m.wait(2300);
      }
      look = {}; draw(300); await m.wait(300);
    }
    async function find() {
      if (!heap.length) { m.say("There is nothing to find yet. Insert a row first."); return m.wait(1500); }
      const want = heap[Math.floor(Math.random() * heap.length)];
      let lo = 0, hi = slots.length - 1, count = 0;
      const see = more => { look = { want, count, lo: pos(slots[lo].rec), hi: pos(slots[hi].rec), ...more }; };
      see({ eye: [X(0) - 60, SLOT + 45] });
      m.say(`Find row ${want.key}. The reader starts with the directory.`);
      draw(600); await m.wait(1300);
      while (hi - lo > 1) {
        const mid = (lo + hi) >> 1, rec = slots[mid].rec, up = want.key >= rec.key;
        count++;
        see({ rec, eye: [X(pos(rec)), SLOT] });
        m.say(`This slot points at ${rec.key}. Row ${want.key} is ${up ? "not before it, so skip everything on the left" : "before it, so skip everything on the right"}.`);
        draw(600); await m.wait(1900);
        if (up) lo = mid; else hi = mid;
        see({ rec, eye: [X(pos(rec)), SLOT] });
        draw(400); await m.wait(600);
      }
      m.say("One group is left. From here the reader follows the thread.");
      for (let i = pos(slots[lo].rec); ; i++) {
        if (i > pos(slots[lo].rec)) count++;
        see({ rec: order[i], eye: [X(i), BEAD] });
        draw(350); await m.wait(560);
        if (order[i] === want) break;
      }
      look.found = want;
      m.say(`Found row ${want.key} after ${count} comparison${count > 1 ? "s" : ""}. With hundreds of rows, the last walk is still at most 8.`);
      draw(300); await m.wait(2600);
      look = {}; draw(500); await m.wait(500);
    }

    const free = () => { let k; do k = 1 + Math.floor(Math.random() * 99); while (heap.some(r => r.key === k)); return k; };
    // Above the highest key, while there is a number of two digits left.
    const next = () => { const k = (heap.length >= MAX ? 0 : order.at(-2).key || 0) + 1 + Math.floor(Math.random() * 3); return k < 100 ? k : null; };

    const ins = m.group("insert");
    m.button(ins, "random key", () => add(free()), "go");
    m.button(ins, "next key", async () => {
      const k = next();
      if (k) return add(k);
      m.say("The highest key is taken in this small figure. Empty the page to go on counting up."); await m.wait(2200);
    });
    const page = m.group("page");
    m.button(page, "find a row", find);
    m.instant(page, "empty", () => m.restart(() => {
      reset(); draw(700);
      m.say("An empty page still has infimum, supremum and two directory slots.");
      m.jobs.push(() => m.wait(2200));
    }));
    m.speed();

    reset();
    for (const key of [42, 7, 88, 19, 63]) {
      const r = { id: "k" + key, key, s: key };
      heap.push(r);
      order.splice(order.findIndex(o => o === sup || o.key > key), 0, r);
      slots[1].n++;
    }
    m.say("Five rows so far. The lines show where each one belongs in key order.");
    draw(0);

    let round = 0;
    return async () => {
      if (!round++) await m.wait(1200);
      if (heap.length > 3 && round % 4 === 0) await find(); else await add(free());
    };
  },
});
