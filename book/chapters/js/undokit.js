// What the pages about the undo log share: the accounts in three data pages,
// one transaction, and a history to look back on.
"use strict";

// Where the accounts are, and what they hold when a figure begins.
const HOME = { Ada: 0, Ines: 0, Mira: 1, Omar: 1, Theo: 2, Uma: 2 };
const DATA_NO = [7, 8, 9];
const START_ROWS = { Ada: [120, 12], Ines: [90, 15], Mira: [100, 12], Omar: [80, 19], Theo: [110, 15] };

/** Transaction 24, in the order of its undo numbers. */
const OPS24 = [
  { name: "Ada", val: 90 }, { name: "Theo", val: 140 }, { name: "Uma", val: 10, ins: true }, { name: "Ada", val: 80 },
].map(o => ({ ...o, by: 24 }));
/** Four later transactions. Each entry is one update. */
const OPS30 = [
  [30, "Ada", 100], [30, "Mira", 130], [30, "Theo", 100], [31, "Ines", 70], [31, "Omar", 100],
  [32, "Ada", 90], [32, "Omar", 110], [33, "Mira", 110], [33, "Theo", 120],
].map(([by, name, val]) => ({ by, name, val }));

/** Applies the first `rows` updates of `ops`. Returns the rows as they are
 *  then, and an undo record for each op: what the row was, and `prev`, the
 *  row's undo record before that one. */
function replay(ops, rows) {
  const now = {}, recs = [];
  for (const n in START_ROWS) now[n] = { name: n, val: START_ROWS[n][0], by: START_ROWS[n][1], ptr: null };
  const at = structuredClone(now);
  ops.forEach((o, no) => {
    const old = at[o.name];
    recs.push({ no, name: o.name, ins: o.ins, val: old?.val, by: old?.by, prev: old?.ptr ?? null, trx: o.by });
    at[o.name] = { name: o.name, val: o.val, by: o.by, ptr: no };
    if (no < rows) now[o.name] = at[o.name];
  });
  return { rows: now, recs };
}

const PAGE_W = 214, ROW_Y = i => 30 + i * 34;

/** A data page and its rows. (x, y) is the top left corner.
 *  rows: [{ name, val, by, ptr, fresh, lit }]. */
const dataPage = (id, x, y, no, rows, { slots = 2, w = PAGE_W, side = 1, lit } = {}) => [
  rect(id, x, y, w, 36 + slots * 34, C.sheet, { r: 6, stroke: lit ? C.yellow : C.sheet, sw: lit ? 4 : 1 }),
  label(id + "n", x + 12, y + 19, `data page ${no}`, { fill: C.ink }),
  rows.map((r, i) => {
    const Y = y + ROW_Y(i), k = "row" + r.name;
    return group(k, x + 7, Y, [
      rect(k + ".r", 0, 0, w - 14, 29, r.fresh || r.lit ? C.yellow : "#ffffff", { r: 4, stroke: C.lilac, sw: 1 }),
      text(k + ".n", 9, 20, r.name, { size: 14, fill: C.ink }),
      text(k + ".v", 95, 20, r.val, { size: 16, fill: C.ink, anchor: "end" }),
      text(k + ".b", 110, 19, r.by === undefined ? "" : `by ${r.by}`, { size: 12, fill: C.ink }),
      circle(k + ".p", side > 0 ? w - 14 : 0, 14.5, 4.5, r.ptr === null ? C.lilac : C.held, { stroke: C.lilac, sw: 2 }),
    ]);
  }),
];

/** An undo page: a frame with its name at the top, or at the foot. */
const undoPage = (id, x, y, w, h, name, { lit, ghost, foot } = {}) => [
  rect(id, x, y, w, h, ghost ? C.slot : C.board, { r: 8, stroke: lit ? C.yellow : ghost ? C.faint : C.violet, sw: lit ? 4 : 1.5, dash: ghost ? "4 5" : null }),
  label(id + "n", x + 12, foot ? y + h - 10 : y + 19, name, { fill: lit ? C.yellow : ghost ? C.dim : C.light }),
];

/** What an undo record says, in one line. */
const says = r => r.ins ? `${r.name}: remove` : `${r.name} ${r.val}, by ${r.by}`;

/** An undo record on one line. (x, y) is the top left corner. */
const undoRec = (id, x, y, w, s, { fresh, lit, ghost, other, no } = {}) => group(id, x, y, [
  rect(id + ".r", 0, 0, w, 27, fresh || lit ? C.yellow : ghost ? C.slot : other ? C.edge : C.old, { r: 4, stroke: ghost ? C.faint : lit || fresh ? C.yellow : other ? C.edge : C.old, sw: 1, dash: ghost ? "3 4" : null }),
  no !== undefined && text(id + ".o", 8, 18, no, { size: 12, fill: ghost ? C.dim : C.held }),
  text(id + ".s", no === undefined ? 8 : 24, 18, s, { size: 12, fill: ghost || other ? C.dim : C.ink }),
]);

/** A pointer along a path `d` that ends at (x, y). */
const wire = (id, d, x, y, { on, dash, o = 1 } = {}) => [
  shape(id, 0, 0, d, null, { stroke: on ? C.yellow : C.lilac, sw: on ? 3 : 2, dash, o }),
  circle(id + ".e", x, y, 4, on ? C.yellow : C.held, { stroke: on ? C.yellow : C.lilac, sw: 2, o }),
];
