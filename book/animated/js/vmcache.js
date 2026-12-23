// Chapter 5.2: the optional pool. The steps follow src/buf/pool/vm.rs.
"use strict";

story("address", {
  title: "Every page has an address",
  alt: "Twelve addresses in a row, one for each page of a file. Only some have a frame of memory behind them. Page 7 is found by its address, page 5 is read in, and page 2 is evicted.",
  h: 440,
  steps: [
    { say: "A file of 12 pages gets a row of 12 addresses, 16 KiB apart. Addresses cost next to nothing. Only four of them have memory behind them.", st: { have: { 2: 3, 4: 1, 7: 4, 9: 2 } } },
    { say: "A thread wants page 7. Its address is where the row starts, plus 7 times 16 KiB. That is all there is to finding it.", st: { want: 7, sum: "start + 7 x 16 KiB" } },
    { say: "First it looks at the state of page 7, in a second row that works the same way. The page is in memory. The thread latches the state and reads.", st: { latch: 7 } },
    { say: "Which frame is it? The engine doesn't know, and doesn't need to. The processor follows the address on its own, with the help of the page table.", st: { follow: 7 } },
    { say: "Now page 5. The state says it isn't in memory. The address is there, but nothing is behind it.", st: { want: 5, sum: "start + 5 x 16 KiB", latch: null, follow: null } },
    { say: "The thread latches the state and reads the page from the disk to that address. The system puts a frame behind it as soon as something is written there.", st: { latch: 5, have: { 2: 3, 4: 1, 7: 4, 9: 2, 5: 5 }, fresh: 5 } },
    { say: "Only five pages may be in memory here. When another is needed, page 2 has to go. The engine tells the system that it no longer needs the memory at that address. The address stays, for the next time.", st: { want: null, sum: null, latch: null, fresh: null, have: { 4: 1, 7: 4, 9: 2, 5: 5 }, out: 2 } },
  ],
  draw(s) {
    const X = p => 45 + p * 58.4, AY = 152, FX = f => 126 + (f - 1) * 120, FY = 372;
    return [
      s.want != null && chip("want" + s.want, 62, 36, `page ${s.want}`, { w: 96, h: 34, size: 16 }),
      s.sum && text("sum" + s.want, 128, 42, s.sum, { size: 16 }),
      s.want != null && line("to", 62, 56, X(s.want), AY - 38, { stroke: C.yellow, sw: 3, head: true }),
      label("la", 14, 98, "addresses"),
      Array.from({ length: 12 }, (_, p) => {
        const on = s.want === p, here = p in s.have;
        return [
          rect("a" + p, X(p) - 27, AY - 30, 54, 60, here ? C.board : C.well, { r: 4, stroke: on || s.out === p ? C.yellow : here ? C.lilac : C.faint, sw: on || s.out === p ? 3 : 1.2, dash: here ? null : "4 5" }),
          text("an" + p, X(p), AY + 7, p, { size: 20, anchor: "middle", fill: here ? C.light : C.faint }),
          rect("st" + p, X(p) - 27, 214, 54, 28, s.latch === p ? C.yellow : C.slot, { r: 4 }),
          text("sv" + p, X(p), 233, s.latch === p ? "latch" : here ? "here" : "-", { size: 12, anchor: "middle", fill: s.latch === p ? C.ink : here ? C.lilac : C.faint }),
        ];
      }),
      label("ls", 14, 206, "states"),
      Object.entries(s.have).map(([p, f]) => line("w" + p, X(+p), 246, FX(f), 330, { stroke: s.follow === +p || s.fresh === +p ? C.yellow : C.faint, sw: s.follow === +p || s.fresh === +p ? 4 : 2 })),
      label("lp", 718, 262, "page table", { anchor: "end" }),
      label("lf", 14, 314, "frames"),
      memory("ram", 14, 324, 704, 98),
      [1, 2, 3, 4, 5].map(f => sheet("g" + f, FX(f), FY, { w: 62, h: 66, state: "ghost" })),
      Object.entries(s.have).map(([p, f]) => sheet("p" + p, FX(f), FY, { w: 62, h: 66, main: p, size: 24, lit: s.follow === +p || s.fresh === +p, from: { y: 480, o: 1 }, to: { y: 480 } })),
    ];
  },
});

// Eight pages leave per batch. LinuxMadvise::release makes one call for each
// stretch of neighbours, and each call interrupts the other processors.
machine("calls", {
  title: "Eight pages have to go",
  alt: "A row of forty addresses. Eight of them are evicted together. A bracket under each stretch of neighbouring pages is one system call, and each call interrupts three processors.",
  h: 372,
  setup(m) {
    const N = 40, BATCH = 8, X = p => 28 + p * 17.35, Y = 206;
    let scattered = true, inPool, going, runs, now, calls, pages, rounds;
    const reset = () => { calls = pages = rounds = 0; next(); m.say("The engine has chosen eight pages to evict, and latched them."); draw(0); };
    function next() {
      inPool = new Set(Array.from({ length: N }, (_, i) => i)); now = -1;
      if (scattered) going = Array.from({ length: BATCH }, (_, i) => i * 5 + Math.floor(Math.random() * 4));
      else { const a = Math.floor(Math.random() * 12), b = 20 + Math.floor(Math.random() * 14); going = [0, 1, 2, 3, 4].map(i => a + i).concat([0, 1, 2].map(i => b + i)); }
      runs = [];
      for (const p of going) if (runs.at(-1)?.[1] === p - 1) runs.at(-1)[1] = p; else runs.push([p, p]);
    }
    function draw(dur) {
      const busy = now >= 0 && now < runs.length;
      m.draw([
        [0, 1, 2, 3].map(i => {
          const hit = busy && i > 0;
          return [
            rect("c" + i, 14 + i * 108, 40, 98, 62, C.board, { r: 8, stroke: hit ? C.yellow : C.edge, sw: hit ? 4 : 2 }),
            text("cn" + i, 63 + i * 108, 66, i ? `processor ${i + 1}` : "evicts", { size: 12, anchor: "middle" }),
            label("cs" + i, 63 + i * 108, 88, hit ? "stops" : "works", { anchor: "middle", fill: hit ? C.yellow : C.dim }),
          ];
        }),
        meter("mc", 482, 40, "calls per page", pages ? (calls / pages).toFixed(2) : "-", { size: 34, alert: calls / pages > .6 }),
        meter("mi", 622, 40, "interruptions", calls * 3, { size: 34 }),
        label("la", 14, 164, "addresses, side by side"),
        rect("row", 14, Y - 30, 704, 60, C.slot, { r: 6 }),
        Array.from({ length: N }, (_, p) => rect("p" + p, X(p) - 7, Y - 20, 14, 40, !inPool.has(p) ? C.well : going.includes(p) ? C.yellow : C.lilac, { r: 2, o: going.includes(p) || !inPool.has(p) ? 1 : .55 })),
        runs.map(([a, b], i) => [
          line(`r${rounds}.${i}`, X(a) - 7, 252, X(b) + 7, 252, { stroke: i === now ? C.yellow : i < now ? C.lilac : C.faint, sw: 5 }),
          i === now && chip("call", (X(a) + X(b)) / 2, 282, "call", { w: 50, h: 26, size: 13, from: { y: 300 } }),
        ]),
        label("lr", 14, 336, `${runs.length} ${runs.length === 1 ? "stretch" : "stretches"} of neighbours in this batch, so ${runs.length} ${runs.length === 1 ? "call" : "calls"}`, { size: 14, fill: C.light }),
      ], dur);
    }
    async function step() {
      next(); rounds++;
      m.say(scattered ? "Eight pages from all over the file. Each needs a call of its own, and each call stops the other processors." : "Eight pages in two stretches. Two calls are enough.");
      draw(350); await m.wait(1300);
      for (now = 0; now < runs.length; now++) {
        for (let p = runs[now][0]; p <= runs[now][1]; p++) { inPool.delete(p); pages++; }
        calls++; draw(180); await m.wait(520);
      }
      draw(200); await m.wait(1200);
    }
    m.choose(m.group("the pages are"), [[true, "scattered"], [false, "neighbours"]], scattered, v => { scattered = v; m.restart(reset); });
    m.speed();
    reset();
    return step;
  },
});
