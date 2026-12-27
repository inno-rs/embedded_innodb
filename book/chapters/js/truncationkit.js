// What the pages about shorter keys share: what two keys have in common, the
// shortest separator, and keys drawn letter by letter. One letter stands for
// one byte; the marks of an encoded text (key-text.html) are left out.
"use strict";

/** How many letters two keys have in common at the beginning. */
const common = (a, b) => { let n = 0; while (n < a.length && a[n] === b[n]) n++; return n; };
const commonOf = keys => Math.min(...keys.map(k => common(keys[0], k)));
/** The shortest key above `left` that isn't above `right`: the beginning of
 *  `right` up to the first letter that differs. */
const separator = (left, right) => right.slice(0, common(left, right) + 1);
const total = keys => keys.reduce((n, k) => n + k.length, 0);

/** A key, one chip for each letter. (x, y): the left end, and the middle of
 *  its height. `look(i)` gives the options of the chip of letter i. */
const letters = (id, x, y, s, { step = 22, h = 28, size = 14, look = () => ({}) } = {}) =>
  [...s].map((c, i) => chip(id + "." + i, x + i * step + step / 2, y, c, { w: step - 2, h, size, fill: C.sheet, ...look(i) }));
/** A letter that a record leaves out. */
const LEFT_OUT = { fill: C.well, ink: C.dim, stroke: C.edge, dash: "3 4" };
