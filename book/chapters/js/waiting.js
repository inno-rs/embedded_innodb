// "Spin or sleep": eight threads want one mutex, as in SpinMutex
// (src/ut/ut0sync.rs) and in the two rules that came before it.
"use strict";

// One tick is the time for which the mutex is held. The others are in ticks,
// too: the work on a row, how long a thread tries, and how long it takes until
// a thread that was woken is there. Who wakes another loses time as well.
const N = 8, WORK = 3, TRIES = 5, WAKING = 6, CALL = 2;

/** The threads and the mutex. `rule`: "sleep", "try" or "one". */
function crowd(rule) {
  const s = { rows: 0, woken: 0, vain: 0, late: null, queue: [], threads: Array.from({ length: N }, (_, i) => ({ i, at: "work", left: 1 + i % WORK, turn: false })) };
  const free = () => !s.threads.some(t => t.at === "has");
  const sleep = t => { t.at = "sleep"; s.queue.push(t); };
  /** The first that sleeps is woken. With "one" it gets the turn, too. */
  const wake = () => {
    const t = s.queue.shift();
    if (!t) return false;
    t.at = "woken"; t.left = WAKING; s.woken++;
    return true;
  };
  const take = t => {
    t.at = "has"; t.left = 1;
    // Whoever had the turn passes it on, and only that wakes anybody.
    if (t.turn) { t.turn = false; if (!pass()) s.turn = false; }
  };
  const pass = () => { const t = s.queue[0]; if (t) t.turn = true; return wake(); };
  const comes = t => {
    if (free()) return take(t);
    if (rule === "sleep") return sleep(t);
    t.at = "tries"; t.left = TRIES;
  };
  s.tick = () => {
    s.late = null;
    for (const t of s.threads) if (t.at !== "sleep") t.left--;
    // The mutex is given back.
    for (const t of s.threads) if (t.at === "has") {
      t.at = "work"; s.rows++;
      t.left = WORK + (rule !== "one" && wake() ? CALL : 0);
    }
    // Who tries is there at once. The others come when their work is done.
    const order = s.threads.map(t => [t.at === "tries" ? 0 : 1, Math.random(), t]).sort((a, b) => a[0] - b[0] || a[1] - b[1]).map(x => x[2]);
    for (const t of order) {
      if (t.at === "tries") {
        if (free()) take(t);
        else if (t.left <= 0 && !t.turn) {
          if (rule === "one" && !s.turn) { s.turn = t.turn = true; t.left = TRIES; } else sleep(t);
        }
      } else if (t.at === "work" && t.left <= 0) comes(t);
      else if (t.at === "woken" && t.left <= 0) {
        if (free()) take(t);
        else if (rule === "one") { t.at = "tries"; t.left = TRIES; }
        else { s.vain++; s.late = t.i; sleep(t); }
      }
    }
  };
  return s;
}

machine("crowd", {
  title: "Eight threads and one mutex",
  alt: "Each thread moves between five rows: it works, has the mutex, tries to get it, is being woken, or sleeps. Counters show the rows, the threads that were woken, and those that were woken in vain.",
  h: 392,
  setup(m) {
    const ROWS = [["work", "work on a row", 104], ["has", "has the mutex", 162], ["tries", "try to get it", 220], ["woken", "being woken", 278], ["sleep", "sleep", 336]];
    const Y = Object.fromEntries(ROWS.map(([at, , y]) => [at, y])), X = i => 208 + i * 68;
    const ABOUT = {
      sleep: "Who finds the mutex taken goes to sleep. Each time it is given back, one of the sleepers is woken.",
      try: "Who finds the mutex taken tries for a while first. But once some of them sleep, each unlock still wakes one.",
      one: "Who has tried in vain sleeps in a queue. The next one is woken only when the last one that was woken has got the mutex.",
    };
    let rule = "sleep", s, ticks;

    function draw(dur = 380) {
      m.draw([
        meter("m1", 14, 20, "rows", s.rows, { size: 20 }),
        meter("m2", 170, 20, "threads woken", s.woken, { size: 20 }),
        meter("m3", 370, 20, "of them in vain", s.vain, { size: 20 }),
        ROWS.map(([at, name, y]) => [
          rect("b" + at, 14, y - 25, 704, 50, at === "has" ? C.board : C.slot, { r: 8 }),
          label("n" + at, 28, y + 5, name),
        ]),
        s.threads.map(t => chip("t" + t.i, X(t.i), Y[t.at], t.i + 1, { w: 44, h: 34, size: 15,
          fill: t.at === "has" ? C.yellow : t.at === "sleep" ? C.board : t.at === "woken" ? C.lilac : C.sheet,
          ink: t.at === "sleep" ? C.dim : C.ink, ...(t.at === "sleep" && { stroke: C.edge }) })),
        s.late !== null && label("late", X(s.late), Y.sleep - 34, "in vain", { anchor: "middle", fill: C.yellow }),
      ], dur);
    }
    async function step() {
      s.tick(); ticks++;
      if (ticks % 60 === 0) m.say(`After ${ticks} ticks: ${s.rows} rows, ${s.woken} threads woken, ${s.vain} of them in vain. ${ABOUT[rule]}`);
      draw(); await m.wait(520);
    }
    const reset = () => { s = crowd(rule); ticks = 0; m.say(ABOUT[rule]); };
    m.choose(m.group("who finds it taken"), [["sleep", "sleeps at once"], ["try", "tries first"], ["one", "tries first, and one is woken at a time"]], rule,
      v => m.restart(() => { rule = v; reset(); draw(300); }));
    m.speed();
    reset();
    draw(0);
    return step;
  },
});
