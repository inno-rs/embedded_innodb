// Chapter 5.1: the default pool. The steps follow src/buf/pool/hash.rs and
// the shared request path in backend.rs.
"use strict";

story("shards", {
  title: "Two threads and a table in four parts",
  alt: "A hash table in four shards, each with a lock, above seven frames. Thread A finds page 7. Then A and B both want page 5, which has to be read. At the end page 9 is evicted.",
  h: 470,
  steps: [
    { say: "Five pages are in memory. The table is cut into four shards. Here the remainder after dividing by 4 says where a page belongs, so pages 11 and 7 share shard 3.", st: { map: { 4: 5, 9: 1, 2: 2, 11: 3, 7: 4 } } },
    { say: "Thread A wants page 7. It takes the lock of shard 3, which it can share with others that only want to look. The entry says frame 4.", st: { a: "wants 7", ax: 3, lock: 3, how: "shared", hot: 7 } },
    { say: "Before it lets go of the lock, A puts a fix on the frame. Now the page can't be evicted, and the shard is free for others.", st: { lock: null, fix: { 4: 1 } } },
    { say: "Then it takes the latch of the page and checks that this is still page 7. The latch keeps the page in place too, so the fix can go. A reads.", st: { a: "reads 7", fix: {}, latch: 4 } },
    { say: "Next, A and B want page 5, and it isn't in shard 1. Neither knows of the other, so each gets a free frame ready.", st: { a: "wants 5", b: "wants 5", ax: 1, bx: 1, hot: null, latch: null, take: { 6: "A", 7: "B" } } },
    { say: "To add an entry, a thread needs the lock for itself. A is first, and writes that page 5 is in frame 6. The page isn't there yet, but A holds its latch.", st: { map: { 4: 5, 9: 1, 2: 2, 11: 3, 7: 4, 5: 6 }, lock: 1, how: "alone", loading: 5, hot: 5, latch: 6 } },
    { say: "B comes second and finds the entry. It gives its frame back and waits for the latch. So the page is read from the disk only once.", st: { b: "waits", take: { 6: "A" }, lock: null } },
    { say: "The page has arrived, and both can read it.", st: { a: "reads 5", b: "reads 5", loading: null, take: {} } },
    { say: "Later a frame is needed, and page 9 has to go. Its shard is locked alone, so nobody can find the page in the meantime. If no one has a fix on it, the entry is removed and frame 1 is free.", st: { a: null, b: null, latch: null, hot: null, lock: 1, map: { 4: 5, 2: 2, 11: 3, 7: 4, 5: 6 }, gone: 1 } },
  ],
  draw(s) {
    const SX = i => 102 + i * 176, SY = 118, FX = f => 66 + (f - 1) * 100, FY = 380;
    const rows = [0, 1, 2, 3].map(i => [11, 7, 4, 9, 2, 5].filter(p => p % 4 === i && s.map[p]));
    const who = [["a", "A", s.ax, -40], ["b", "B", s.bx, 40]];
    return [
      who.map(([k, name, x, dx]) => s[k] && line("wl" + k, SX(x) + dx, 54, SX(x) + dx * .6, SY - 8, { stroke: s[k] === "waits" ? C.dim : C.lilac, sw: 3, dash: s[k] === "waits" ? "3 8" : null })),
      who.map(([k, name, x, dx]) => s[k] && chip("w" + k, SX(x) + dx, 34, `${name} ${s[k]}`, { w: 76, h: 34, size: 13, fill: s[k] === "waits" ? C.dim : C.sheet, from: { y: 0 }, to: { y: 0 } })),
      [0, 1, 2, 3].map(i => {
        const on = s.lock === i;
        return [
          rect("s" + i, SX(i) - 84, SY, 168, 146, C.board, { r: 8, stroke: !on ? C.edge : s.how === "shared" ? C.lilac : C.yellow, sw: on ? 4 : 2 }),
          text("sn" + i, SX(i) - 70, SY + 26, `shard ${i}`, { size: 14 }),
          padlock("sl" + i, SX(i) + 64, SY + 24, { open: !on, fill: !on ? C.dim : s.how === "shared" ? C.lilac : C.yellow, k: .85 }),
          on && label("sh" + i, SX(i) + 46, SY + 28, s.how, { anchor: "end", fill: s.how === "shared" ? C.lilac : C.yellow }),
          [0, 1].map(j => rect(`sr${i}.${j}`, SX(i) - 72, SY + 44 + j * 46, 144, 38, C.slot, { r: 4 })),
        ];
      }),
      rows.flatMap((ps, i) => ps.map((p, j) => chip("e" + p, SX(i), SY + 63 + j * 46, `page ${p}: frame ${s.map[p]}`, { w: 138, h: 32, size: 13, fill: s.hot === p ? C.yellow : C.sheet }))),
      label("lf", 14, 312, "frames"),
      memory("ram", 14, 322, 704, 116),
      [1, 2, 3, 4, 5, 6, 7].map(f => [
        label("fn" + f, FX(f) - 36, 342, f, { fill: C.lilac }),
        sheet("g" + f, FX(f), FY + 2, { w: 62, h: 62, state: "ghost" }),
        s.take?.[f] && text("t" + f, FX(f), FY + 9, s.take[f], { size: 20, anchor: "middle", fill: C.yellow }),
        s.fix?.[f] && chip("fx" + f, FX(f) + 14, 336, "1 fix", { w: 50, h: 22, from: { y: 300 } }),
      ]),
      Object.entries(s.map).map(([p, f]) => +p !== s.loading && sheet("p" + p, FX(f), FY + 2, { w: 62, h: 62, main: p, size: 24, lit: s.hot === +p, from: { y: 500, o: 1 }, to: { y: 500 } })),
      s.latch && padlock("latch", FX(s.latch) + 20, FY + 18, { fill: s.loading ? C.yellow : C.lilac, k: 1.05 }),
    ];
  },
});
