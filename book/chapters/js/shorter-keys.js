// "Shorter keys": one leaf and its limits, and the parts of the keys that
// each of the three ideas is about.
"use strict";

{
  const KEYS = ["smith, anna", "smith, carl", "smith, emma", "smith, hugo", "smith, john"];
  // The last key of the leaf before this one, and the first of the one after it.
  const BEFORE = "smith, abel", AFTER = "smith, paul";
  const LIMITS = [[BEFORE, KEYS[0]], [KEYS.at(-1), AFTER]].map(([a, b]) => ({ whole: b, short: separator(a, b) }));
  const SAME = commonOf(LIMITS.map(l => l.short));
  const X = 190, Y = i => 178 + i * 38, sum = ns => ns.reduce((a, b) => a + b, 0);
  story("ideas", {
    title: "Three ways to need fewer bytes",
    alt: "A leaf with five names, and above it the two keys that say where the leaf begins and ends. Each step marks the letters that one of the ideas moves or leaves out.",
    h: 430, hold: 4800,
    steps: [
      { say: "A leaf with five records. The page above has a key for this leaf and one for the next, and these are its limits. All keys are whole.", st: { slots: false, front: false, end: false } },
      { say: "Key prefixes: the directory of the page keeps 4 bytes of a key. A search looks there first, and often doesn't need the record. This takes a little more room, not less. In the figure every record has a slot, but in the engine it is one for four to eight records.", st: { slots: true, mark: true } },
      { say: `The common beginning: both limits begin with the same ${SAME} letters, so every key between them does, too. The page stores them once, and the records leave them out.`, st: { slots: false, front: true, mark: false } },
      { say: `Short separators: the page above only has to tell two leaves apart. The leaf before this one ends with ${BEFORE}, so ${LIMITS[0].short} is enough. This leaf ends with ${KEYS.at(-1)}, and the next begins with ${AFTER}, so ${LIMITS[1].short} is enough there.`, st: { front: false, end: true } },
      { say: "All three together. The records leave out the front, the page above leaves out the end, and the 4 bytes of the directory come from the place where the keys differ.", st: { slots: true, front: true, mark: true } },
    ],
    draw(s) {
      const above = sum(LIMITS.map(l => (s.end ? l.short : l.whole).length)), rest = sum(KEYS.map(k => k.length - (s.front ? SAME : 0)));
      return [
        rect("pa", 6, 28, 720, 88, C.board, { r: 8 }), label("pal", 14, 20, "in the page above", { size: 13 }),
        LIMITS.map((l, i) => [
          text("ln" + i, 18, 57 + i * 38, ["this leaf", "next leaf"][i], { size: 14, fill: C.lilac }),
          letters("l" + i, X, 52 + i * 38, l.whole, { look: j => s.end && j >= l.short.length ? LEFT_OUT : { fill: s.end && j === l.short.length - 1 ? C.yellow : C.sheet } }),
        ]),
        rect("leaf", 6, 154, 720, 200, C.board, { r: 8 }), label("ll", 14, 144, "in this leaf", { size: 13 }),
        s.front && [label("onl", 306, 144, "stored once", { size: 13, anchor: "end" }), chip("once", 388, 139, KEYS[0].slice(0, SAME), { w: 144, h: 24, size: 14, fill: C.yellow })],
        s.slots && label("sl", 560, 144, "in the directory", { size: 13 }),
        KEYS.map((k, r) => [
          text("n" + r, 18, Y(r) + 5, `record ${r + 1}`, { size: 14 }),
          letters("k" + r, X, Y(r), k, { look: j => s.front && j < SAME ? LEFT_OUT : { fill: s.mark && j >= SAME && j < SAME + 4 ? C.yellow : C.sheet } }),
          s.slots && [...k.slice(SAME, SAME + 4)].map((c, j) => chip(`s${r}.${j}`, 574 + j * 30, Y(r), c, { w: 27, h: 28, size: 14, fill: C.yellow, from: { x: X + (SAME + j) * 22 + 11, y: Y(r), o: 1 } })),
        ]),
        meter("ma", 18, 384, "bytes above", above), meter("mr", 190, 384, "bytes in the records", rest),
        meter("mo", 400, 384, "stored once", s.front ? SAME : 0), meter("ms", 560, 384, "in the directory", s.slots ? KEYS.length * 4 : 0),
      ];
    },
  });
}
