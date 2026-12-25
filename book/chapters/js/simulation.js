// "Testing by simulation": runs that are decided by a seed, or by luck.
"use strict";

machine("seed", {
  title: "A run for every seed",
  alt: "Rows of coloured blocks, one row for each run. A block shows which of three threads ran. The same seed gives the same row, and one particular order fails.",
  h: 372,
  setup(m) {
    const STEPS = 14, NAMES = "ABC", BAD = "ABCA";
    const FILL = { A: C.sheet, B: C.lilac, C: C.violet };
    let runs = [], count = 0, seed = 9, seeded = true, turn = 0;

    /** Random numbers that all follow from the first one. */
    const dice = s => () => {
      s = s + 0x6d2b79f5 | 0;
      let t = Math.imul(s ^ s >>> 15, 1 | s);
      t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t;
      return ((t ^ t >>> 14) >>> 0) / 4294967296;
    };
    const order = s => {
      const next = seeded ? dice(s) : Math.random;
      return Array.from({ length: STEPS }, () => NAMES[Math.floor(next() * 3)]).join("");
    };

    const draw = dur => m.draw([
      label("ls", 24, 30, "seed"), label("lo", 104, 30, "who ran, step by step"), label("lr", 708, 30, "result", { anchor: "end" }),
      runs.map((r, i) => {
        const bad = r.order.indexOf(BAD), y = 74 + i * 50;
        return group("r" + r.n, 0, y, [
          text(`r${r.n}s`, 24, 6, r.seed, { size: 18, fill: r.again ? C.yellow : C.light }),
          [...r.order].map((who, j) => {
            const hit = bad >= 0 && j >= bad && j < bad + BAD.length;
            return chip(`r${r.n}b${j}`, 120 + j * 36, 0, who, { w: 32, h: 34, size: 14, fill: hit ? C.yellow : FILL[who], ink: hit || who !== "C" ? C.ink : C.light,
              // The run takes its steps one after the other.
              from: { o: 0, k: .6 }, delay: j * 70, dur: 200 });
          }),
          text(`r${r.n}v`, 708, 6, bad < 0 ? "passed" : "failed", { size: 15, anchor: "end", fill: bad < 0 ? C.dim : C.yellow, from: { o: 0 }, delay: STEPS * 70 + 100, dur: 200 }),
        ], { from: { o: 1 } });
      }),
    ], dur);

    async function run(s, again) {
      const was = runs[0]?.order;
      seed = s;
      runs = [{ n: ++count, seed: seeded ? s : "none", again, order: order(s) }, ...runs].slice(0, 6);
      const now = runs[0].order, bad = now.includes(BAD);
      m.say(!seeded ? (again ? `The same test again, and the threads run in another order.${bad ? " It fails, but try to get this one back." : ""}`
          : `The machine decides. ${bad ? "It fails this time." : "It passes this time."}`)
        : again ? (now === was ? `Seed ${s} again: the same order, block for block${bad ? ", and the same failure." : "."}` : `Back to seed ${s}.`)
        : bad ? `Seed ${s} fails: A, B, C and A again, in a row. Note the number.` : `Seed ${s} passes. The next one may not.`);
      draw(500); await m.wait(bad || again ? 3400 : 2000);
    }
    const fresh = () => run(seed + 1, false), same = () => run(seed, true);

    const row = m.group("run the test");
    m.button(row, "next seed", fresh, "go");
    m.button(row, "the same again", same);
    m.choose(m.group("who decides the order"), [[true, "the seed"], [false, "the machine"]], seeded, v => {
      m.restart(() => { seeded = v; runs = []; turn = 0; draw(300); });
    });
    m.speed();

    return async () => {
      if (!runs.length) return fresh();
      // A failure is tried twice more before going on.
      if (runs[0].order.includes(BAD) && turn < 2 && seeded) { turn++; return same(); }
      if (!seeded && !runs[0].again) return same();
      turn = 0;
      await fresh();
    };
  },
});
