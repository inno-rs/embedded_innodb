// "Every order of threads": a lost wake-up, in six orders.
"use strict";

machine("orders", {
  title: "Two threads, six orders",
  alt: "Thread A looks at a lock and goes to sleep, thread B gives the lock back and rings a bell. Below are the six orders of these four steps. In one of them A sleeps for ever.",
  h: 424,
  setup(m) {
    const ALL = ["AABB", "ABAB", "ABBA", "BAAB", "BABA", "BBAA"];
    const X = { A: 150, B: 582 }, FILL = { A: C.sheet, B: C.old };
    const BELL = "M-15 9C-9 4 -11 -12 0 -14C11 -12 9 4 15 9ZM-4 12A4 4 0 0 0 4 12Z";
    let first = false, taken = "", found = {}, byHand = 0, n = 0;

    /** Where everything is after the steps in `taken`. */
    function world() {
      const w = { a: 0, b: 0, free: false, saw: null, asleep: false, rung: false, has: false, rings: 0 };
      for (const who of taken) {
        if (who === "A") {
          if (w.a++ === 0) w.saw = w.free ? "free" : "taken";
          else if (w.saw === "free" || (first && w.rung)) w.has = true;
          else w.asleep = true;
        } else if (w.b++ === 0) w.free = true;
        else {
          w.rings = 1; w.rung = true;
          if (w.asleep) { w.asleep = false; w.has = true; }
        }
      }
      w.over = taken.length === 4;
      w.lost = w.over && !w.has;
      return w;
    }

    function draw(dur = 500) {
      const w = world();
      const steps = {
        A: [first ? "sign up, look at the lock" : "look at the lock", w.saw === "free" ? "take the lock" : first ? "sleep, unless it rang" : "sign up, sleep"],
        B: ["give the lock back", "ring the bell"],
      };
      const done = { A: w.a, B: w.b };
      const state = { A: w.lost ? "asleep for ever" : w.has ? "has the lock" : w.asleep ? "asleep" : w.saw === "taken" ? "saw that it is taken" : w.saw === "free" ? "saw that it is free" : "wants the lock",
        B: w.b === 0 ? "has the lock" : w.b === 1 ? "has given it back" : "is done" };
      m.draw([
        ["A", "B"].map(who => [
          text("n" + who, X[who], 34, `thread ${who}`, { size: 16, anchor: "middle", fill: FILL[who] }),
          steps[who].map((s, i) => {
            const past = i < done[who], next = i === done[who];
            return chip(`s${who}${i}`, X[who], 72 + i * 48, s, { w: 244, h: 38, size: 14, fill: past ? FILL[who] : C.board, ink: past ? C.ink : next ? C.light : C.dim, stroke: next ? C.lilac : past ? FILL[who] : C.edge });
          }),
          text("t" + who, X[who], 172, state[who], { size: 15, anchor: "middle", fill: who === "A" && (w.lost || w.has) ? C.yellow : C.light }),
        ]),
        padlock("lock", 366, 70, { open: w.free && !w.has, fill: w.has ? C.sheet : w.free ? C.dim : C.old, k: 1.5 }),
        label("lo", 366, 102, w.has ? "A's" : w.free ? "free" : "B's", { anchor: "middle" }),
        shape("bell", 366, 136, BELL, w.rings ? C.yellow : C.faint, { k: w.rings ? 1.25 : 1, rot: w.rings ? 14 : 0, ease: "out" }),
        label("bl", 366, 172, !w.rings ? "quiet" : w.lost ? "nobody heard it" : "rang", { anchor: "middle", fill: w.lost ? C.yellow : C.dim }),
        line("cut", 20, 200, 712, 200, { stroke: C.board, sw: 2 }),
        label("all", 24, 228, "the six orders"),
        ALL.map((o, i) => {
          const x = 24 + i % 3 * 236, y = 262 + Math.floor(i / 3) * 80, r = found[o], here = taken && o.startsWith(taken);
          return [
            [...o].map((who, j) => {
              const on = here ? j < taken.length : !!r;
              return chip(`o${i}${j}`, x + 18 + j * 40, y, who, { w: 34, h: 32, size: 14, fill: on ? FILL[who] : C.board, ink: on ? C.ink : C.dim, stroke: here ? C.lilac : null });
            }),
            text("r" + i, x, y + 36, r === "lost" ? "asleep for ever" : r === "ok" ? "fine" : "not tried yet", { size: 13, fill: r === "lost" ? C.yellow : r ? C.light : C.faint }),
          ];
        }),
      ], dur);
      return w;
    }

    const tell = who => {
      const w = world();
      m.say(who === "A"
        ? w.a === 1 ? (w.saw === "free" ? "A looks, and the lock is free." : `A ${first ? "signs up for the bell, looks" : "looks"}, and the lock is taken.`)
          : w.has ? (w.saw === "free" ? "A takes the lock. It never had to sleep." : "The bell rang since A signed up, so A stays awake and takes the lock.")
          : w.lost ? "A goes to sleep, but the bell has already rung. Nobody will ring it again." : "A goes to sleep and waits for the bell."
        : w.b === 1 ? "B gives the lock back. It hasn't rung the bell yet."
          : w.has && w.saw === "taken" ? "B rings, A wakes up and takes the lock."
          : w.a === 1 && w.saw === "taken" ? (first ? "B rings. A isn't asleep yet, but it is on the list, so the ring is kept for it." : "B rings. But A isn't asleep yet, so nobody hears it.")
          : "B rings. Nobody is waiting, and nobody needs to be.");
    };
    async function move(who) {
      if (taken.length === 4) taken = "";
      if ((world()[who.toLowerCase()]) === 2) return;
      taken += who;
      const w = world();
      if (w.over) found[taken] = w.lost ? "lost" : "ok";
      tell(who);
      draw();
      await m.wait(w.over ? 2600 : 1900);
    }
    const hand = who => async () => { if (!byHand) taken = ""; byHand = 5; await move(who); };

    const row = m.group("who goes next?");
    m.button(row, "A", hand("A"), "go");
    m.button(row, "B", hand("B"), "go");
    m.button(row, "start over", async () => { byHand = 5; taken = ""; m.say("Your turn. Who goes first?"); draw(); await m.wait(1500); });
    m.choose(m.group("thread A"), [[false, "look first"], [true, "sign up first"]], first, v => {
      m.restart(() => {
        first = v; taken = ""; found = {}; n = byHand = 0;
        m.say(v ? "A now signs up for the bell before it looks. All six orders again." : "A looks first, and signs up when it goes to sleep.");
        draw(); m.jobs.push(() => m.wait(1800));
      });
    });
    m.speed();
    m.say("B has the lock and A wants it. Each has two steps to go.");
    draw(0);

    return async () => {
      // Someone is trying it by hand: leave the threads where they are.
      if (byHand) { await m.wait(2500); if (!--byHand) taken = ""; return; }
      if (taken.length === 4) taken = "";
      if (!taken) { await m.wait(500); draw(300); await m.wait(400); }
      if (Object.keys(found).length === 6 && !taken && n % 6 === 0) {
        const bad = Object.values(found).includes("lost");
        m.say(bad ? "All six orders are tried. One of them never ends." : "All six orders are tried, and all of them end well.");
        await m.wait(5000);
        found = {}; draw();
      }
      const o = ALL[n++ % 6];
      for (const who of o) { await move(who); if (m.jobs.length) return; }
    };
  },
});
