// Chapter 2.1: latch crabbing. White pages are free, lilac ones are latched
// shared, yellow ones exclusively. Every crab is a thread on its way down.
"use strict";

const HOLD = { S: C.lilac, X: C.yellow };

/** A crab. (x, y) is its middle. */
const crab = (id, x, y, { fill = C.violet, k = 1, carry, sad, ...o } = {}) => group(id, x, y, [
  shape(id + ".l", 0, 0, "M-10 5L-17 11M-7 8L-11 15M10 5L17 11M7 8L11 15", null, { stroke: fill, sw: 2.6 }),
  shape(id + ".a", 0, 0, "M-11 -1Q-19 -3 -18 -10M11 -1Q19 -3 18 -10", null, { stroke: fill, sw: 3 }),
  shape(id + ".c", 0, 0, "M-18 -8A6.5 6.5 0 1 1 -14 -19L-17 -13L-11 -15A6.5 6.5 0 0 1 -18 -8ZM18 -8A6.5 6.5 0 1 0 14 -19L17 -13L11 -15A6.5 6.5 0 0 0 18 -8Z", fill),
  shape(id + ".b", 0, 0, "M-14 2C-14 -9 14 -9 14 2C14 11 -14 11 -14 2Z", fill),
  [-5, 5].map(e => [circle(`${id}.e${e}`, e, -8, 4, C.sheet), circle(`${id}.p${e}`, e, -7.4, 1.9, C.well)]),
  shape(id + ".m", 0, 0, sad ? "M-4 6.5Q0 3 4 6.5" : "M-4 3.5Q0 6.5 4 3.5", null, { stroke: C.well, sw: 1.6 }),
  carry && chip(id + ".n", 62, -2, carry, { w: 74, h: 24, size: 13, fill: C.sheet }),
], { k, ...o });

// ------------------------------------------------- The tree of the stories

const SPOT = { 3: [366, 84, 236], 5: [226, 204, 300], 6: [588, 204, 200], 7: [82, 330, 136], 8: [240, 330, 170], 9: [418, 330, 128], 11: [588, 330, 150] };
const START = { 3: [["1", 5], ["50", 6]], 5: [["1", 7], ["30", 8]], 6: [["50", 11], ["70", ".."]] };
const ROWS = { 7: [4, 12, 21], 8: [30, 34, 37, 41], 11: [50, 58, 66] };
const CUT = { 8: [30, 34, 35], 9: [37, 41] };

/** Draws the tree. s.hold: latches by page (`index` for the whole tree).
 *  s.cut: page 8 has been cut. s.linked: page 5 knows it. */
function tree(s, { index } = {}) {
  const hold = s.hold || {}, rows = { ...ROWS, ...(s.cut && CUT) };
  const ptrs = p => s.linked && p === 5 ? [...START[5], ["37", 9]] : START[p];
  const cell = (p, i) => { const [x, , w] = SPOT[p], n = ptrs(p).length, cw = (w - 12) / n; return [x - w / 2 + 6 + cw * (i + .5), cw]; };
  return [
    index && [
      rect("ix", 6, 28, 720, 350, C.slot, { r: 14, stroke: HOLD[hold.index] || C.faint, sw: hold.index ? 5 : 1.5, dash: hold.index ? null : "4 6" }),
      chip("ixn", 112, 28, hold.index ? `index latch: ${hold.index === "S" ? "shared" : "exclusive"}` : "index latch: free", { w: 170 + (hold.index === "X" ? 18 : 0), h: 24, fill: HOLD[hold.index] || C.board, ink: hold.index ? C.ink : C.dim }),
    ],
    [3, 5, 6].flatMap(p => ptrs(p).map(([, kid], i) => SPOT[kid] && line(`w${p}.${kid}`, cell(p, i)[0], SPOT[p][1] + 21, SPOT[kid][0], SPOT[kid][1] - 23, { stroke: s.see === `${p}.${kid}` ? C.yellow : C.faint, sw: s.see === `${p}.${kid}` ? 3.5 : 2, head: true }))),
    [3, 5, 6, 7, 8, 9, 11].filter(p => p !== 9 || s.cut).map(p => {
      const [x, y, w] = SPOT[p];
      return [
        rect("p" + p, x - w / 2, y - 22, w, 44, HOLD[hold[p]] || C.sheet, { r: 6, ...(p === 9 && { from: { y: y + 60, o: 0 } }) }),
        label("n" + p, p < 7 ? x - w / 2 - 8 : x - w / 2 + 4, p < 7 ? y + 5 : y + 38, `page ${p}`, { size: 12, anchor: p < 7 ? "end" : "start", fill: hold[p] ? HOLD[hold[p]] : C.dim }),
      ];
    }),
    [3, 5, 6].flatMap(p => ptrs(p).map(([key, kid], i) => {
      const [x, cw] = cell(p, i), y = SPOT[p][1], on = s.see === `${p}.${kid}`, id = `c${p}.${kid}`;
      return [
        rect(id, x - cw / 2 + 3, y - 16, cw - 6, 32, on ? C.held : "#ffffff", { r: 4, stroke: C.old, sw: 1 }),
        text(id + "t", x, y + 5, `from ${key}`, { size: 14, anchor: "middle", fill: on ? C.sheet : C.ink }),
      ];
    })),
    Object.entries(rows).flatMap(([p, rs]) => rs.map((r, i) => {
      const [x, y, w] = SPOT[p], pw = (w - 12) / Math.max(rs.length, 3);
      return chip("r" + r, x - w / 2 + 6 + pw * (i + .5), y, r, { w: pw - 5, h: 30, size: 15,
        fill: s.lit === r ? C.held : r === 35 || s.fresh === r ? C.amber : "#ffffff", ink: s.lit === r ? C.sheet : C.ink, stroke: null, ...(r === 35 && { from: { y: y + 60, o: 0 } }) });
    })),
  ];
}
/** A crab and what its claws hold: arms from it to pages. */
const holder = (id, [x, y], pages, o = {}) => [
  pages.map(p => { const [px, py, w] = SPOT[p], side = x < px ? -1 : 1; return line(`${id}.h${p}`, x, y, Math.abs(x - px) > w / 2 ? px + side * w / 2 : x, y < py ? py - 22 : py + 22, { stroke: o.fill || C.violet, sw: 5, bend: 0, from: { x2: x, y2: y, o: 1 } }); }),
  crab(id, x, y, { k: 1.25, ...o }),
];

// ---------------------------------------------------------------- 1. split

story("split", {
  title: "The row that moved away",
  alt: "A search reads in page 5 that row 37 is in page 8. Before it gets there, page 8 is cut and row 37 moves to page 9. The search finds nothing.",
  h: 402,
  steps: [
    { say: "A search is looking for row 37. In page 5 it reads that rows from 30 on are in page 8.", st: { at: [420, 152], see: "5.8", want: "37?" } },
    { say: "It holds on to nothing. It has only remembered a number, and it sets off.", st: { at: [372, 262], see: null, want: "page 8" } },
    { say: "Before it arrives, somebody inserts row 35. Page 8 is full, so it is cut. Rows 37 and 41 slide out into a new page 9.", st: { cut: true } },
    { say: "Page 5 gets a pointer to the new page. That is too late for our search, which has already read page 5.", st: { linked: true } },
    { say: "It looks through page 8 and finds 30, 34 and 35. It reports that there is no row 37. The row is there, though, one page further on.", st: { at: [276, 278], want: "no 37!", sad: true, lit: 37 } },
  ],
  draw: s => [tree(s), crab("a", ...s.at, { k: 1.25, carry: s.want, sad: s.sad })],
});

// ----------------------------------------------------------------- 2. walk

story("walk", {
  title: "Hand over hand",
  alt: "A search latches each page before it lets go of the page above. An insert that wants to cut page 8 has to wait until the search has passed.",
  h: 402,
  steps: [
    { say: "The same search, and this time it holds on. It latches the root and reads that rows below 50 are under page 5.", st: { at: [366, 34], has: [3], hold: { 3: "S" }, see: "3.5" } },
    { say: "Now the important move. It reaches for page 5 and latches that one too, while it is still holding the root.", st: { at: [306, 144], has: [3, 5], hold: { 3: "S", 5: "S" } } },
    { say: "Only then does it let go of the root. At no moment did it hold nothing.", st: { at: [306, 154], has: [5], hold: { 5: "S" }, see: null } },
    { say: "Row 37 is under page 8. Meanwhile an insert turns up that has to cut page 8. It will need to write a new pointer into page 5, but the search is holding that page. The insert waits.", st: { see: "5.8", other: [60, 154] } },
    { say: "The search latches page 8, then lets go of page 5.", st: { at: [282, 268], has: [8], hold: { 8: "S" }, see: null } },
    { say: "The insert gets page 5 for itself. Page 8 is still being read, so the row is safe, and the search finds it.", st: { hold: { 5: "X", 8: "S" }, other: [130, 150], ohas: [5], lit: 37 } },
    { say: "The search is done and lets go. Now the insert can latch page 8 and cut it. Nobody was on the way between the two pages when the row moved.", st: { at: null, has: [], hold: { 5: "X", 8: "X", 9: "X" }, other: [150, 268], ohas: [5, 8], lit: null, cut: true, linked: true } },
  ],
  draw: s => [tree(s), s.other && holder("b", s.other, s.ohas || [], { fill: C.amber }), s.at && holder("a", s.at, s.has)],
});

// ---------------------------------------------------------------- 3. crowd

machine("crowd", {
  title: "A crowd on its way down",
  middle: true,
  alt: "Small crabs climb down a tree of three levels. Now and then a yellow one has to split a page. Depending on the rule, it stops everyone or only the crabs near it.",
  h: 440,
  setup(m) {
    const TICK = 430, LAST = 40, FULL = 11;
    const NODES = { root: [366, 116, 130, 34], ...Object.fromEntries([0, 1, 2].map(i => ["m" + i, [128 + i * 238, 226, 112, 32]])),
      ...Object.fromEntries(Array.from({ length: 9 }, (_, i) => ["l" + i, [48 + i * 79.5, 340, 62, 34]])) };
    let rule = "root", splits = true;
    let all, S, X, want, inMem, load, tick, uid, done, still, saw, told;

    const has = (a, n) => a.holds.includes(n);
    const share = (a, n) => {
      if (has(a, n)) return true;
      if (X[n] || want[n]) return false;        // whoever wants it alone goes first
      S[n] = (S[n] || 0) + 1; a.holds.push(n); return true;
    };
    const alone = (a, n) => {
      if (has(a, n)) return true;
      if (X[n] || S[n]) { want[n] = a.id; return false; }
      delete want[n]; X[n] = a.id; a.holds.push(n); return true;
    };
    const drop = (a, keep = []) => {
      for (const n of a.holds) if (!keep.includes(n)) { if (a.splits) delete X[n]; else S[n]--; }
      a.holds = a.holds.filter(n => keep.includes(n));
    };

    function reset() {
      all = []; S = {}; X = {}; want = {}; load = {}; tick = 0; uid = 0; done = []; still = []; saw = 0; told = "";
      inMem = new Set([0, 1, 2, 4, 5, 7, 8].map(i => "l" + i));
      draw(0);
      tell(rule === "root" ? "Everyone keeps the root until they have their leaf."
        : rule === "crab" ? "Everyone lets go of a page as soon as they have the next one."
        : "Everyone crabs, and also keeps the index latch until they have their leaf.");
    }
    const tell = s => { if (s !== told) m.say(told = s); };

    function move(a) {
      const get = a.splits ? alone : share;
      a.stuck = false;
      if (a.at === 2) {
        if (--a.rest > 0) return;
        drop(a); a.gone = true; if (!a.splits) done.push(tick);
        return;
      }
      if (a.at < 0 && rule === "index" && !get(a, "index")) return void (a.stuck = true);
      const next = a.path[a.at + 1];
      if (next[0] === "l" && !inMem.has(next)) {
        // The leaf has to be read from the disk first. What we hold, we keep.
        if (!(next in load)) load[next] = 7;
        return void (a.stuck = true);
      }
      if (!get(a, next)) return void (a.stuck = true);
      a.at++;
      if (a.at === 2) {
        a.rest = a.splits ? 4 : 2;
        if (!a.splits) drop(a, [next]);
      } else if (rule === "crab" || (rule === "index" && !a.splits)) drop(a, [next, "index"]);
    }

    function draw(dur = TICK) {
      const seat = {};
      const at = a => a.at < 0 ? "door" : a.path[a.at];
      for (const a of all) if (!a.gone) (seat[at(a)] ||= []).push(a);
      const place = a => {
        const here = seat[at(a)], i = here.indexOf(a) - (here.length - 1) / 2;
        if (a.at < 0) return [366 + i * 38, 40];
        const [x, y, w, h] = NODES[at(a)];
        return [x + i * Math.min(27, (w + 34) / here.length), y - h / 2 - 9];
      };
      const link = (a, b) => line(`k${a}${b}`, NODES[a][0], NODES[a][1] + 17, NODES[b][0], NODES[b][1] - 17, { stroke: C.faint, sw: 1.6 });
      const ix = rule === "index";
      m.draw([
        ix && rect("index", 6, 66, 720, 324, C.slot, { r: 14, stroke: X.index ? C.yellow : S.index ? C.lilac : C.faint, sw: X.index || S.index ? 4 : 1.5 }),
        ix && label("indexn", 20, 86, "the index latch", { fill: X.index ? C.yellow : C.lilac }),
        [0, 1, 2].map(i => [link("root", "m" + i), [0, 1, 2].map(j => link("m" + i, "l" + (i * 3 + j)))]),
        Object.entries(NODES).map(([n, [x, y, w, h]]) => {
          const ghost = n[0] === "l" && !inMem.has(n);
          return [
            rect(n, x - w / 2, y - h / 2, w, h, X[n] ? C.yellow : ghost ? C.slot : S[n] ? C.lilac : C.sheet, { r: 5, stroke: ghost ? C.faint : want[n] ? C.yellow : C.sheet, sw: want[n] ? 4 : 1.5, dash: ghost ? "4 5" : null }),
            n in load && [rect(n + ".d", x - w / 2 + 6, y - 4, (w - 12) * (1 - load[n] / 7), 8, C.violet, { r: 3, from: { w: 0, o: 1 }, ease: "linear" })],
          ];
        }),
        all.map(a => {
          if (a.gone) return null;
          const [x, y] = place(a);
          return crab("s" + a.id, x, y, { k: a.splits ? .82 : .62, fill: a.splits ? C.amber : a.stuck ? C.faint : C.violet, from: { x: x + 10, y: 4, o: 0 }, to: { y: y + 60, o: 0, dur: 400 } });
        }),
        meter("md", 20, 22, `searches in ${LAST} moves`, tick < LAST ? "..." : done.length, { size: 22 }),
        meter("mw", 712, 22, "standing still, on average", tick < LAST ? "..." : (still.reduce((a, n) => a + n, 0) / LAST).toFixed(1), { size: 22, anchor: "end" }),
        [[C.sheet, "free"], [C.lilac, "shared"], [C.yellow, "exclusive"], [C.slot, "on the disk"]].map(([c, s], i) => [
          rect("lg" + i, 108 + i * 144, 410, 18, 14, c, { r: 3, stroke: c === C.slot ? C.faint : c, sw: 1.5, dash: c === C.slot ? "3 3" : null }),
          label("lt" + i, 134 + i * 144, 422, s, { size: 13 })]),
      ], dur);
    }

    async function step() {
      tick++;
      done = done.filter(t => t > tick - LAST);
      for (const n in load) if (--load[n] <= 0) {
        delete load[n]; inMem.add(n);
        // Another leaf that nobody uses makes room.
        const idle = [...inMem].filter(l => l !== n && !S[l] && !X[l] && !want[l] && !all.some(a => a.splits && a.path[2] === l));
        if (inMem.size > 7 && idle.length) inMem.delete(idle[Math.floor(Math.random() * idle.length)]);
      }
      for (const a of all) if (!a.gone) move(a);
      all = all.filter(a => !a.gone);
      still = [...still, all.filter(a => a.stuck && !a.splits).length].slice(-LAST);
      const pick = Math.floor(Math.random() * 9), path = l => ["root", "m" + Math.floor(l / 3), "l" + l];
      if (splits && tick - saw >= 13 && !all.some(a => a.splits)) {
        saw = tick;
        const l = [...inMem][Math.floor(Math.random() * inMem.size)];
        all.push({ id: uid++, splits: true, at: -1, holds: [], path: path(+l.slice(1)) });
      } else if (all.length < FULL) all.push({ id: uid++, at: -1, holds: [], path: path(pick) });
      const w = all.find(a => a.splits), loading = Object.keys(load).length > 0;
      if (w) {
        if (w.at === 2) tell(rule === "crab" ? "The insert splits a leaf. It kept the page above, which gets the new pointer. The root is free, and the rest of the tree goes on."
          : "The insert splits a leaf. Until it is done, nobody else can even start.");
        else if (w.stuck) tell(rule === "crab" ? "An insert that has to split waits for the crabs on the page it wants. They will be gone in a moment."
          : loading ? `An insert wants the ${rule === "root" ? "root" : "index latch"} for itself. Someone still holds it while waiting for the disk, so everybody waits.`
          : `An insert wants the ${rule === "root" ? "root" : "index latch"} for itself and waits until everyone inside has reached a leaf.`);
      } else if (!splits) tell("Only searches. They all share their latches, so nobody is ever in anyone's way, whatever the rule.");
      else if (all.length) tell(rule === "root" ? "Everyone keeps the root until they have their leaf."
        : rule === "crab" ? "Everyone lets go of a page as soon as they have the next one." : "Everyone crabs, and also keeps the index latch until they have their leaf.");
      draw();
      await m.wait(TICK);
    }
    m.choose(m.group("on the way down"), [["root", "keep the root"], ["crab", "crabbing"], ["index", "this engine"]], rule, v => { rule = v; m.restart(reset); });
    m.choose(m.group("inserts that split"), [[true, "some"], [false, "none"]], splits, v => { splits = v; m.restart(reset); });
    m.speed();
    reset();
    return step;
  },
});

// --------------------------------------------------------------- 4. writer

story("writer", {
  title: "An update, and an insert that doesn't fit",
  alt: "An update latches only its leaf exclusively. An insert finds the leaf full, lets go, and comes back with the whole index latched exclusively.",
  h: 402, hold: 3800,
  steps: [
    { say: "An update of row 37 goes down just like a search. It takes the index latch shared, then the root.", st: { at: [366, 34], has: [3], hold: { index: "S", 3: "S" }, see: "3.5" } },
    { say: "Hand over hand, it moves on to page 5. The index latch stays.", st: { at: [306, 152], has: [5], hold: { index: "S", 5: "S" }, see: "5.8" } },
    { say: "The leaf is the only page it will change, so that is the only one it latches exclusively. As soon as it has the leaf, it lets go of everything else.", st: { at: [282, 268], has: [8], hold: { 8: "X" }, see: null, lit: 37 } },
    { say: "Row 37 is changed. Nobody outside page 8 noticed.", st: { lit: null, fresh: 37 } },
    { say: "Next comes an insert of row 35, by the same path. It hopes that there is room, because usually there is. This time page 8 is full.", st: { fresh: null, hold: { 8: "X" }, want: "35" } },
    { say: "A split changes page 5 as well, and perhaps the root. Those are above it now, and nobody may reach upwards. So it lets go of everything and starts again.", st: { at: [540, 146], has: [], hold: {} } },
    { say: "This time it asks for the index latch exclusively. It waits until all who are on their way down have reached their leaves. After that, nobody else can start.", st: { at: [366, 34], hold: { index: "X" }, wait: true } },
    { say: "Now it keeps every page on the way: the root, page 5, then the leaf and both its neighbours, from left to right.", st: { at: [330, 268], has: [8], hold: { index: "X", 3: "X", 5: "X", 7: "X", 8: "X", 11: "X" } } },
    { say: "Page 8 is cut, page 5 gets its new pointer, and the neighbours learn who is next to them.", st: { cut: true, linked: true, want: null, hold: { index: "X", 3: "X", 5: "X", 7: "X", 8: "X", 9: "X", 11: "X" }, at: [330, 268] } },
    { say: "Everything is released at once, and the searches that were waiting outside go in.", st: { at: null, has: [], hold: { index: "S", 3: "S" }, wait: false, enter: true } },
  ],
  draw: s => [tree(s, { index: true }),
    (s.wait || s.enter) && [0, 1, 2].map(i => crab("q" + i, s.enter ? 326 + i * 42 : 560 + i * 48, s.enter ? 46 : 17, { k: .7, fill: s.enter ? C.violet : C.faint, delay: i * 120 })),
    s.at && holder("a", s.at, s.has, { fill: C.amber, carry: null }),
    s.want && s.at && chip("w", s.at[0] + 46, s.at[1] - 4, s.want, { w: 40, h: 26, size: 15, fill: C.yellow })],
});

// ------------------------------------------------------------------ 5. held

machine("held", {
  title: "What a search holds, and for how long",
  alt: "Four rows: the index latch, the root, the page in the middle and the leaf. Bars show from when to when a search holds each of them.",
  h: 392,
  setup(m) {
    const T0 = 236, U = 92, X = t => T0 + t * U, ROW = { index: 78, root: 154, middle: 230, leaf: 306 };
    // [row, from, to, what]
    const WAYS = {
      old: { bars: [["index", 0, 3.12, "shared"], ["root", 1, 5, "pin"], ["middle", 2, 5, "pin"], ["leaf", 3, 5, "shared"]],
        say: "InnoDB 1.0.6. The index latch guarantees that no page above the leaves changes. So those pages are only pinned, which keeps them in memory but keeps nobody out." },
      here: { bars: [["index", 0, 3.12, "shared"], ["root", 1, 2.12, "shared"], ["middle", 2, 3.12, "shared"], ["leaf", 3, 5, "shared"]],
        say: "This engine. The same index latch, and crabbing as well. The two protect the search against the same thing." },
      sx: { bars: [["index", 0, 3.12, "shared"], ["root", 1, 3.12, "shared"], ["middle", 2, 3.12, "shared"], ["leaf", 3, 5, "shared"]],
        say: "MySQL 5.7. The search keeps all pages above until it has the leaf. It needs them, because a split may now be going on in another part of the tree." },
      book: { bars: [["root", 1, 2.12, "shared"], ["middle", 2, 3.12, "shared"], ["leaf", 3, 5, "shared"]],
        say: "Crabbing alone, as in the textbooks. Never more than two pages, and nothing for the whole tree." },
    };
    let way = "here", t = 0, run = 0;
    function draw(dur) {
      const bars = WAYS[way].bars;
      const on = n => { const b = bars.find(b => b[0] === n); return b && t >= b[1] && t < b[2] ? b[3] : null; };
      const at = t < 1 ? "index" : t < 2 ? "root" : t < 3 ? "middle" : "leaf";
      m.draw([
        ["the whole tree", "the root", "the middle page", "the leaf"].map((s, i) => {
          const n = Object.keys(ROW)[i], y = ROW[n], h = on(n);
          return [
            rect("row" + n, 14, y - 29, 704, 58, C.slot, { r: 8 }),
            n === "index" ? rect("p" + n, 24, y - 20, 134, 40, C.slot, { r: 8, stroke: h ? C.lilac : C.faint, sw: h ? 4 : 1.5, dash: h ? null : "4 5" })
              : rect("p" + n, 24, y - 20, 134, 40, h === "shared" ? C.lilac : C.sheet, { r: 5, stroke: h === "pin" ? C.violet : C.sheet, sw: h === "pin" ? 3 : 1 }),
            text("t" + n, 91, y + 5, s, { size: 13, anchor: "middle", fill: n === "index" ? C.light : C.ink }),
          ];
        }),
        !bars.some(b => b[0] === "index") && label("none", T0 + 8, ROW.index + 5, "nothing", { size: 14 }),
        [1, 2, 3].map(i => line("g" + i, X(i), 46, X(i), 338, { stroke: C.faint, sw: 1, dash: "2 7" })),
        bars.map(([n, a, b, kind]) => t > a && [
          rect(`b${way}${run}${n}`, X(a), ROW[n] - 17, (Math.min(t, b) - a) * U, 34, kind === "pin" ? C.board : C.lilac, { r: 5, stroke: kind === "pin" ? C.violet : C.lilac, sw: 2, dash: kind === "pin" ? "5 5" : null, ease: "linear", from: { w: 0, o: 1 } }),
          text(`s${way}${run}${n}`, X(a) + 10, ROW[n] + 5, kind === "pin" ? "pinned" : "shared", { size: 13, fill: kind === "pin" ? C.lilac : C.ink, delay: 350 }),
        ]),
        t < 5 && crab("a" + run, 190, ROW[at] + 4, { k: 1.05, from: { y: 20, o: 0 }, to: { y: ROW.leaf + 60, o: 0 } }),
        text("time", X(5), 368, "time", { size: 12, fill: C.dim, anchor: "end" }),
        arrow("axis", T0, 352, X(5), 352, { stroke: C.faint, sw: 1.5 }),
      ], dur);
    }
    const reset = () => { t = 0; run++; m.say(WAYS[way].say); draw(300); };
    async function step() {
      if (t) { t = 0; run++; draw(400); await m.wait(700); }
      for (const to of [1, 2, 3, 4, 5]) {
        // A page is let go just after the next one is held.
        if (to > 1 && to < 5) { t = to - 1 + .12; draw(160); await m.wait(160); }
        t = to; draw(850); await m.wait(850);
      }
      await m.wait(3200);
    }
    m.choose(m.group("a search in"), [["old", "InnoDB 1.0.6"], ["here", "this engine"], ["sx", "MySQL 5.7"], ["book", "textbooks"]], way, v => { way = v; m.restart(reset); });
    m.speed();
    reset(); t = 5; draw(0);
    return step;
  },
});
