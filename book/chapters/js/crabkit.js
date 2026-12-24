// The crab of the pages about latches: a thread on its way through a tree. White
// pages are free, lilac ones are latched shared, yellow ones exclusively.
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
