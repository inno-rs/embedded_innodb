// What the pages about the B-link split share: a father and its leaves, each with
// its limit. The tree is the one of latches.js.
"use strict";

// The middle and the width of each page. 5 is the father.
const SPOT = { 5: [366, 96, 420], 7: [84, 256, 150], 8: [262, 256, 150], 9: [448, 256, 150], 11: [640, 256, 150] };
const BASE = {
  hold: {}, crabs: [], ptrs: [[1, 7], [30, 8], [50, 11]], see: null, lit: null, look: null, flag: null, fresh: null,
  leaves: { 7: { rows: [4, 12, 21], end: 30, next: 8 }, 8: { rows: [30, 34, 37, 41], end: 50, next: 11 }, 11: { rows: [50, 58, 66], end: null } },
};
const CUT = {
  7: BASE.leaves[7], 11: BASE.leaves[11],
  8: { rows: [30, 34, 35], end: 37, next: 9 }, 9: { rows: [37, 41], end: 50, next: 11 },
};
const POINTED = [[1, 7], [30, 8], [37, 9], [50, 11]];

/** s.hold: latches by page. s.ptrs: [from which key, page] in page 5. s.see:
 *  the pointer that is read. s.leaves: rows, limit and next of each leaf.
 *  s.look: the leaf whose limit is read. s.flag: the leaf with the flag.
 *  (or more of them). s.crabs: [id, x, y, what it holds, options]. s.spots:
 *  other places for the pages. */
function level(s) {
  const SPOTS = s.spots || SPOT;
  const [fx, fy, fw] = SPOTS[5], cw = (fw - 12) / s.ptrs.length, cx = i => fx - fw / 2 + 6 + cw * (i + .5);
  const ink = p => s.hold[p] ? HOLD[s.hold[p]] : C.dim;
  return [
    s.ptrs.map(([key, p], i) => line("w" + p, cx(i), fy + 21, SPOTS[p][0], 206, { stroke: s.see === p ? C.yellow : C.faint, sw: s.see === p ? 3.5 : 2, head: true })),
    rect("p5", fx - fw / 2, fy - 22, fw, 44, HOLD[s.hold[5]] || C.sheet, { r: 6 }),
    label("n5", fx + fw / 2 + 10, fy + 5, "page 5, the father", { fill: ink(5) }),
    s.ptrs.map(([key, p], i) => [
      rect("c" + p, cx(i) - cw / 2 + 3, fy - 16, cw - 6, 32, s.see === p ? C.held : "#ffffff", { r: 4, stroke: C.old, sw: 1 }),
      text("ct" + p, cx(i), fy + 5, `from ${key}`, { size: 14, anchor: "middle", fill: s.see === p ? C.sheet : C.ink }),
    ]),
    Object.entries(s.leaves).map(([p, { rows, end, next }]) => {
      const [x, y, w] = SPOTS[p], chips = Math.min(34, (w - 8) / 4), left = x - w / 2, read = s.look === +p;
      return [
        next && arrow("x" + p, x + w / 2, y + 30, SPOTS[next][0] - SPOTS[next][2] / 2 - 3, y + 30, { stroke: C.lilac, sw: 2.5 }),
        rect("p" + p, left, y - 46, w, 92, HOLD[s.hold[p]] || C.sheet, { r: 6, ...((p === "9" || p === "10") && { from: { y: y + 20, o: 0 } }) }),
        rows.map((r, i) => chip("r" + r, left + (w < 150 ? 4 : 8) + chips * (i + .5), y - 21, r, { w: chips - 3, h: 30, size: 15,
          fill: s.lit === r ? C.held : s.fresh === r ? C.amber : "#ffffff", ink: s.lit === r ? C.sheet : C.ink })),
        rect("e" + p, left + 8, y + 12, w - 16, 26, read ? C.held : "#ffffff", { r: 4, stroke: C.old, sw: 1 }),
        text("et" + p, x, y + 30, end ? `all below ${end}` : "no limit", { size: 13, anchor: "middle", fill: read ? C.sheet : C.ink }),
        label("n" + p, left + 4, y + 64, `page ${p}`, { fill: ink(p) }),
        [s.flag].flat().includes(+p) && chip("flag" + p, x + w / 2 - (w < 150 ? 36 : 43), y + 60, "unfinished", { w: w < 150 ? 72 : 84, h: 22, size: w < 150 ? 11 : 12, fill: C.held, ink: C.light }),
      ];
    }),
    s.crabs.map(([id, x, y, holds, o]) => [
      holds.map(p => { const [px, py, w] = SPOTS[p], h = p === 5 ? 22 : 46, to = Math.max(px - w / 2 + 8, Math.min(px + w / 2 - 8, x)); return line(`${id}.h${p}`, x, y, to, y < py ? py - h : py + h, { stroke: o.fill || C.violet, sw: 5, from: { x2: x, y2: y, o: 1 } }); }),
      crab(id, x, y, { k: 1.15, ...o }),
    ]),
  ];
}
const tell = (id, title, alt, steps, o) => story(id, { title, alt, middle: true, h: 352, hold: 4200, ...o, steps: [{ ...steps[0], st: { ...BASE, ...steps[0].st } }, ...steps.slice(1)], draw: level });
