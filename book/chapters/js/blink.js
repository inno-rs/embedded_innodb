// Chapter 2.1.1: the B-link split and merges without the index latch, a design
// (docs/design/blink-split.md).
"use strict";

// --------------------------------------------------------------- 1. halves

const W = { fill: C.amber };
tell("halves", "A split in two steps",
  "Page 8 is cut in the first step, and its right half goes to page 9. Page 8 links to page 9 and gets a flag. In the second step the father gets its pointer to page 9, and the flag is cleared.", [
    { say: "An insert of row 35 has latched page 8 exclusively, and the page is full. The line at the bottom of each leaf is new. It says where the page ends.", st: { hold: { 8: "X" }, crabs: [["a", 262, 172, [8], { ...W, carry: "35" }]] } },
    { say: "Step one. The upper rows go to a new page 9. It also gets the old limit of page 8 and the link to page 11. Nobody can come by yet, because nothing leads to page 9.", st: { hold: { 8: "X", 9: "X" }, leaves: { ...CUT, 8: { rows: [30, 34], end: 50, next: 11 } } } },
    { say: "In the same step, page 8 gets its new limit, the link to page 9, the new row, and a flag. The flag means: my right neighbour may lack its pointer from above.", st: { leaves: CUT, flag: 8, fresh: 35, crabs: [["a", 262, 172, [8], W]] } },
    { say: "Both latches go. The row is in, and the tree is complete, although the father doesn't know page 9 yet. Whoever gets to page 8 and wants more finds the link.", st: { hold: {}, fresh: null, crabs: [["a", 262, 40, [], W]] } },
    { say: "Step two. The insert has remembered only the key where the new page begins, 37. It comes down from the root again and latches the father exclusively.", st: { hold: { 5: "X" }, crabs: [["a", 262, 40, [5], { ...W, carry: "37" }]] } },
    { say: "It keeps the father and latches page 8. The limit is 37 and the flag is there. So the page to the right of it is the one without a pointer.", st: { hold: { 5: "X", 8: "X" }, see: 8, look: 8, crabs: [["a", 262, 162, [5, 8], { ...W, carry: "37" }]] } },
    { say: "The father gets the pointer to page 9, and the flag is cleared. Both are in one mini-transaction, so nobody can ever see one without the other.", st: { ptrs: POINTED, see: 9, look: null, flag: null, crabs: [["a", 262, 162, [5, 8], W]] } },
    { say: "Done. Pages 7 and 11 weren't latched at all, and nobody was kept out of the rest of the tree.", st: { hold: {}, see: null, crabs: [] } },
  ]);

// ---------------------------------------------------------------- 2. right

tell("right", "A search that moves right",
  "A search for row 37 follows an old pointer to page 8. The limit there says that all rows are below 37. So the search goes on to page 9 and finds the row.", [
    { say: "The moment between the two steps. Page 8 has been cut, and the father doesn't know it. A search for row 37 reads that rows from 30 on are in page 8.", st: { leaves: CUT, flag: 8, hold: { 5: "S" }, see: 8, crabs: [["a", 262, 40, [5], { carry: "37?" }]] } },
    { say: "Hand over hand, it goes to page 8. This is the right page for the pointer, but no longer for row 37.", st: { hold: { 8: "S" }, see: null, crabs: [["a", 262, 172, [8], { carry: "37?" }]] } },
    { say: "Now it looks at the limit. All rows here are below 37, so 37 isn't one of them. The page must have been split, and the rest is to the right.", st: { look: 8 } },
    { say: "It latches page 9 before it lets go of page 8.", st: { look: null, hold: { 8: "S", 9: "S" }, crabs: [["a", 355, 172, [8, 9], { carry: "37?" }]] } },
    { say: "There is row 37. In the chapter before, the same search came back with nothing. It cost one more page this time, and the answer is right.", st: { hold: { 9: "S" }, lit: 37, crabs: [["a", 448, 172, [9], { carry: "37!" }]] } },
    { say: "And a search for 36? The limit of page 8 is 37, and 36 is below it. So 36 would have to be here, and since it isn't, there is no such row. The search doesn't move.", st: { hold: { 8: "S" }, lit: null, look: 8, crabs: [["a", 262, 172, [8], { carry: "no 36" }]] } },
  ]);

// ---------------------------------------------------------------- 3. merge

const THIN = { 7: BASE.leaves[7], 11: BASE.leaves[11], 8: { rows: [30], end: 37, next: 9 }, 9: { rows: [41], end: 50, next: 11 } };
tell("merge", "A merge from the father down",
  "A merge latches the father, then page 8, then page 9. A scan that reads page 9 moves on first. Then the rows of page 9 go to page 8, the pointer in the father is removed, and page 9 is free.", [
    { say: "Later. Most rows have been deleted, and pages 8 and 9 are nearly empty. They have the same father, so they can become one. A scan is just reading page 9.", st: { ptrs: POINTED, leaves: THIN, hold: { 9: "S" }, crabs: [["s", 448, 172, [9], {}]] } },
    { say: "The merge comes down from the root and latches the father exclusively. From now on, nobody else gets past it to any of these pages.", st: { hold: { 5: "X", 9: "S" }, crabs: [["a", 262, 40, [5], W], ["s", 448, 172, [9], {}]] } },
    { say: "Next is page 8, the left one of the two. Then it wants page 9, but the scan is still there. So it waits.", st: { hold: { 5: "X", 8: "X", 9: "S" }, crabs: [["a", 262, 162, [5, 8], W], ["s", 448, 172, [9], {}]] } },
    { say: "The scan latches page 11 and lets go of page 9. It moves to the right, and so does the merge. That is why the two can't wait for each other in a circle.", st: { hold: { 5: "X", 8: "X", 9: "X", 11: "S" }, crabs: [["a", 355, 162, [5, 8, 9], W], ["s", 640, 172, [11], {}]] } },
    { say: "Row 41 goes to page 8, together with the limit and the link of page 9. The father forgets page 9. Now nothing leads there any more.", st: { ptrs: BASE.ptrs, leaves: { ...THIN, 8: { rows: [30, 41], end: 50, next: 11 }, 9: { rows: [], end: 50 } } } },
    { say: "The number of page 9 was only in the father and in page 8, and the merge holds both. So nobody can be on the way to page 9, and it can be freed at once.", st: { leaves: { ...BASE.leaves, 8: { rows: [30, 41], end: 50, next: 11 } }, hold: { 5: "X", 8: "X", 11: "S" }, crabs: [["a", 262, 162, [5, 8], W], ["s", 640, 172, [11], {}]] } },
    { say: "All latches go. Page 8 still begins where it began before, so everything that leads to it is right.", st: { hold: { 11: "S" }, crabs: [["s", 640, 172, [11], {}]] } },
  ]);
