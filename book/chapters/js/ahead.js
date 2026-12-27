// "Ahead of a scan": the way of a row from the disk to the program, and the two
// places where something can be ready early.
"use strict";

{
  const PER = 4, PAGES = 4, X = p => 214 + p * 142, at = r => X(Math.floor(r / PER)) - 42 + r % PER * 28;
  const DISK = 336, POOL = 200, CUR = 78;
  story("way", {
    title: "From the disk to the program",
    alt: "Four leaves on the disk, places for them in memory, and above them the scan, which gives rows to the program. In the steps, pages and then rows are fetched before they are needed.",
    h: 400, hold: 4600,
    steps: [
      { say: "The program asks for the first row. Its page isn't in memory, so the scan has to wait for the disk.", st: { pool: [], asked: [0], wait: true, rows: [], given: 0 } },
      { say: "The page is there. The scan goes to it, copies one row, and gives it to the program. For the next row it goes to the page again.", st: { pool: [0], asked: [], wait: false, rows: [0] } },
      { say: "After the last row of the page, the next page isn't there. The scan waits again, and this happens at every page.", st: { asked: [1], wait: true, rows: [], given: 4 } },
      { say: "Reading ahead: while the scan is still busy with one page, the next ones are on their way from the disk.", st: { pool: [0, 1], asked: [2, 3], wait: false, rows: [4] } },
      { say: "When the scan gets to them, they are in memory, and it doesn't have to wait.", st: { pool: [0, 1, 2, 3], asked: [], rows: [8], given: 8 } },
      { say: "Several rows at once: the scan copies more than one row while it is at the page. The next calls get theirs from these copies, and nobody has to go to the page for them.", st: { rows: [8, 9, 10, 11] } },
    ],
    draw(s) {
      return [
        text("pt", 14, CUR + 5, "the scan has", { size: 14, fill: C.lilac }),
        rect("cur", X(0) - 70, CUR - 28, 566, 56, C.slot, { r: 8, stroke: s.wait ? C.dim : C.edge, sw: 1.5, dash: s.wait ? "4 5" : null }),
        s.wait && text("w", X(0) - 44, CUR + 5, "nothing, and waits", { size: 14, fill: C.dim }),
        text("g", 14, 24, `The program has ${s.given === 0 ? "no rows" : s.given + " rows"} so far.`, { size: 14, fill: C.light }),
        text("mt", 14, POOL + 5, "in memory", { size: 14, fill: C.lilac }),
        memory("mem", X(0) - 70, POOL - 46, 566, 100),
        text("dt", 14, DISK + 5, "on the disk", { size: 14, fill: C.lilac }),
        shelf("disk", X(0) - 70, DISK - 46, 566, 102, { at: X(s.asked[0] ?? PAGES - 1), on: s.asked.length > 0 }),
        Array.from({ length: PAGES }, (_, p) => [
          sheet("d" + p, X(p), DISK - 6, { w: 124, h: 50, main: "leaf " + (p + 1), size: 14 }),
          s.pool.includes(p) ? group("m" + p, X(p), POOL - 6, [
            sheet("ms" + p, 0, 0, { w: 124, h: 58 }),
            Array.from({ length: PER }, (_, i) => { const r = p * PER + i; return chip("r" + r, i * 28 - 42, 6, r + 1, { w: 25, h: 26, fill: s.rows.includes(r) ? C.yellow : r < s.given ? C.lilac : C.mist }); }),
          ], { from: { x: X(p), y: DISK - 6, o: 1 } })
            : sheet("e" + p, X(p), POOL - 6, { w: 124, h: 58, state: "ghost", main: s.asked.includes(p) ? "on its way" : "", size: 13 }),
          s.asked.includes(p) && arrow("a" + p, X(p), DISK - 36, X(p), POOL + 60, { stroke: C.yellow, sw: 2.5 }),
        ]),
        s.rows.map((r, i) => chip("c" + r, X(0) - 34 + i * 48, CUR, r + 1, { w: 40, h: 34, size: 15, fill: C.yellow, from: { x: at(r), y: POOL, o: 1 } })),
        s.rows.length > 1 && label("cl", X(0) - 34 + s.rows.length * 48, CUR + 5, "copies for the next calls", { size: 13 }),
      ];
    },
  });
}
