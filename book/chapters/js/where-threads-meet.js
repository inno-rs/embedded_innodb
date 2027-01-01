// "Where threads meet": threads with tables of their own that share three
// mutexes, and a popular leaf whose owner waits for one of them.
"use strict";

// One tick is a visit to a place where this thread was the last one. After
// somebody else it takes FAR, because the memory is at another core.
const WORK = 3, FAR = 3;
// What a transaction does: work at its own table, or a visit to the lock Table,
// the List of transactions or the loG. Three visits only ask for a known lock.
const ASKS = "TwLwTwTwTwLwTwTwwGwLTL", REMEMBERS = "TwLwwwTwLwwTwwGwLTL";

/** `n` threads. Each is at work ("w"), in a place ("in") or in its queue. */
function meeting(n, remembers) {
  const plan = remembers ? REMEMBERS : ASKS;
  const place = () => ({ owner: null, last: null, queue: [] });
  const s = { ticks: 0, done: 0, waited: 0, places: { T: place(), L: place(), G: place() } };
  const enter = (t, p) => {
    t.at = "in"; t.left = p.last === null || p.last === t.i ? 1 : FAR;
    p.owner = t; p.last = t.i;
  };
  const begin = t => {
    t.where = plan[t.step];
    const p = s.places[t.where];
    if (!p) { t.at = "w"; t.left = WORK; }
    else if (p.owner) { t.at = "queue"; p.queue.push(t); }
    else enter(t, p);
  };
  s.threads = Array.from({ length: n }, (_, i) => ({ i, step: i * 2 % 5 }));
  s.threads.forEach(begin);
  s.tick = () => {
    s.ticks++;
    for (const t of s.threads) {
      if (t.at === "queue") { s.waited++; continue; }
      if (--t.left > 0) continue;
      const p = s.places[t.where];
      if (p) { p.owner = null; if (p.queue.length) enter(p.queue.shift(), p); }
      if (++t.step === plan.length) { t.step = 0; s.done++; }
      begin(t);
    }
  };
  return s;
}

machine("doors", {
  title: "Threads with a table of their own, and three places for all",
  alt: "Numbered threads work at their own tables in the lower row. From there they go to the lock table, the list of transactions or the log. Each of these lets one thread in, and the others queue beside it. Counters show the transactions for each 100 ticks and the share of the time that the threads spend waiting.",
  h: 412,
  setup(m) {
    const PLACES = [["T", "the lock table", 100], ["L", "the list of transactions", 172], ["G", "the log", 244]];
    const Y = Object.fromEntries(PLACES.map(([k, , y]) => [k, y])), OWN = 358;
    let n = 1, remembers = false, narrow = false, s;

    function draw(dur = 380) {
      const X = i => narrow ? 26 + i * 44 : 60 + i * 88, [W, DOOR] = narrow ? [352, 40] : [704, 300];
      // On a narrow screen, the names are above the doors.
      const up = narrow ? 8 : 0, left = narrow ? 4 : 14, [w, h] = narrow ? [30, 26] : [40, 32];
      const at = t => t.at === "w" ? [X(t.i), OWN - 16]
        : t.at === "in" ? [DOOR, Y[t.where] + up]
        : [DOOR + (narrow ? 50 : 68) + s.places[t.where].queue.indexOf(t) * (narrow ? 38 : 48), Y[t.where] + up];
      m.draw([
        meter("m1", left, 20, "transactions in 100 ticks", s.ticks ? (100 * s.done / s.ticks).toFixed(1) : "0", { size: 20 }),
        meter("m2", narrow ? 208 : 300, 20, "waiting", s.ticks ? Math.round(100 * s.waited / s.ticks / n) + "%" : "0%", { size: 20 }),
        meter("m3", narrow ? 300 : 480, 20, "ticks", s.ticks, { size: 20 }),
        PLACES.map(([k, name, y]) => {
          const p = s.places[k], last = p.last === null ? "nobody was here yet" : `last here: thread ${p.last + 1}`;
          return [
            rect("b" + k, left, y - (narrow ? 33 : 30), W, narrow ? 66 : 60, C.slot, { r: 8 }),
            rect("d" + k, DOOR - (narrow ? 22 : 30), y + up - (narrow ? 18 : 24), narrow ? 44 : 60, narrow ? 36 : 48, C.board, { r: 6, stroke: p.owner ? C.yellow : C.edge, sw: 2 }),
            text("n" + k, narrow ? 18 : 28, y - (narrow ? 17 : 2), narrow ? name.replace("the list of ", "the ") : name, { size: 13 }),
            label("l" + k, narrow ? 346 : 28, y + (narrow ? -17 : 17), last, { anchor: narrow ? "end" : "start" }),
          ];
        }),
        Array.from({ length: 8 }, (_, i) => [
          rect("t" + i, X(i) - (narrow ? 20 : 36), OWN - 42, narrow ? 40 : 72, 74, i < n ? C.board : C.well, { r: 8, stroke: i < n ? C.edge : C.board, sw: 1.5, dash: i < n ? null : "4 5" }),
          label("tn" + i, X(i), OWN + 22, narrow ? i + 1 : `table ${i + 1}`, { anchor: "middle", fill: i < n ? C.dim : C.edge }),
        ]),
        narrow && label("own", 4, OWN + 50, "a table for each thread"),
        s.threads.map(t => {
          const [x, y] = at(t), waits = t.at === "queue";
          return chip("c" + t.i, x, y, t.i + 1, { w, h, size: 15, fill: t.at === "in" ? C.yellow : waits ? C.board : C.sheet,
            ink: waits ? C.dim : C.ink, ...(waits && { stroke: C.dim, dash: "4 4" }) });
        }),
      ], dur);
    }
    const about = () => n === 1 ? "One thread never waits, and each place is as it has left it."
      : remembers ? "A transaction asks for its lock on the table once, and then remembers it."
      : "A transaction asks for its lock on the table four times, and has it since the first.";
    async function step() {
      s.tick();
      if (s.ticks % 50 === 0) m.say(`After ${s.ticks} ticks: ${s.done} transactions. ${about()}`);
      draw(); await m.wait(460);
    }
    const reset = () => { s = meeting(n, remembers); m.say(about()); };
    const change = act => m.restart(() => { act(); reset(); draw(300); });
    m.choose(m.group("threads"), [[1, "1"], [2, "2"], [4, "4"], [8, "8"]], n, v => change(() => { n = v; }));
    m.choose(m.group("the lock on the table"), [[false, "asks each time"], [true, "remembers it"]], remembers, v => change(() => { remembers = v; }));
    m.speed();
    reset();
    draw(0);
    fits(m, [732, 412], [360, 412], is => { narrow = is; draw(0); });
    return step;
  },
});

let slimLeaf = false;

// `far` has the leaf, but is at the lock table or in its queue.
const leafHeld = story("leaf-held", {
  title: "A wait inside a wait",
  alt: "On the left the popular leaf with a queue below it, on the right the lock table with its own queue. In the old order, the thread that has the leaf stands in the queue of the lock table, and everybody who wants the leaf waits for that queue as well. In the new order, a thread that finds the leaf busy goes to the lock table first.",
  h: 372,
  steps: [
    { st: { leaf: "A", wants: ["B", "C"], locks: "X", queue: ["Y"] }, say: "A, B and C want to change rows on the same leaf. A was first and has its latch. X and Y work on other tables. X is at the lock table, and Y waits for it." },
    { st: { queue: ["Y", "A"], far: "A" }, say: "If A gets its lock on the table only now, it has to queue at the lock table, and it keeps the leaf meanwhile. B and C wait for A, A waits for Y, and Y waits for X." },
    { st: { wants: ["B", "C", "D"], locks: "Y", queue: ["A"] }, say: "The leaf is taken, but nobody works on it. X and Y have never heard of this table, and still they hold up everybody who wants it. Another thread, D, joins the queue." },
    { st: { locks: "A", queue: [] }, say: "At last A has its lock. Now it can change the row." },
    { st: { leaf: "B", wants: ["C", "D"], locks: null, far: null }, say: "A has given the leaf back, and B has it. If B needs its lock on the table now, everything starts again from the beginning." },
    { st: { leaf: "B", wants: ["D"], locks: "X", queue: ["C"] }, say: "With the new order, C doesn't stand there doing nothing. The leaf is busy, so C goes to the lock table first. It has nothing in its hands, and nobody waits for it there." },
    { st: { leaf: "C", wants: ["D"], locks: "X", queue: [], ready: "C" }, say: "When the leaf is free, C comes with its lock and keeps the leaf only for the change. One visit to the lock table is left: has somebody else locked this row? That can only be asked with the leaf in hand." },
  ],
  draw(s) {
    const slim = slimLeaf, L = slim ? 4 : 14, R = slim ? 186 : 380, [WL, WR] = slim ? [170, 170] : [350, 338];
    const pad = slim ? 10 : 16, gap = slim ? 52 : 80, mid = slim ? 85 : 176;
    const LEAF = [L + mid, 126], DOOR = [R + mid, 126], Q = i => L + (slim ? 33 : 96) + i * gap, QR = i => R + (slim ? 33 : 136) + i * gap;
    const at = {};
    for (const [i, t] of s.wants.entries()) at[t] = [Q(i), 290, "waits"];
    for (const [i, t] of s.queue.entries()) at[t] = [QR(i), 290, "waits"];
    if (s.locks) at[s.locks] = [DOOR[0], DOOR[1] + 42, "has"];
    if (s.leaf && s.far !== s.leaf) at[s.leaf] = [LEAF[0], LEAF[1] + 62, "has"];
    const idle = s.far && s.locks !== s.far;
    return [
      rect("lb", L, 14, WL, 228, C.slot, { r: 10 }), rect("rb", R, 14, WR, 228, C.slot, { r: 10 }),
      rect("lq", L, 254, WL, 72, C.slot, { r: 10 }), rect("rq", R, 254, WR, 72, C.slot, { r: 10 }),
      text("ln", L + pad, 40, "the popular leaf", { size: 13 }), text("rn", R + pad, 40, slim ? "the lock table" : "the lock table, for all tables", { size: 13 }),
      label("lw", L + pad, 348, "wait for the leaf"), label("rw", R + pad, 348, slim ? "wait for this table" : "wait for the lock table"),
      sheet("leaf", LEAF[0], LEAF[1] - 24, { w: 96, h: 70, main: "8", lit: !!s.leaf }),
      padlock("lock", LEAF[0] + 48, LEAF[1] + 8, {}),
      label("who", L + pad, 224, idle ? slim ? `${s.leaf} has it, but is away` : `belongs to ${s.leaf}, who isn't here` : `belongs to ${s.leaf}`, { fill: idle ? C.yellow : C.dim }),
      rect("door", DOOR[0] - 48, DOOR[1] - 58, 96, 134, C.board, { r: 8, stroke: s.locks ? C.yellow : C.edge, sw: 2 }),
      label("dn", DOOR[0], DOOR[1] - 30, "one at a", { anchor: "middle" }), label("dn2", DOOR[0], DOOR[1] - 14, "time", { anchor: "middle" }),
      s.far && line("holds", LEAF[0] + 66, LEAF[1] + 10, at[s.far][0] - 24, at[s.far][1], { stroke: C.yellow, dash: "5 6", bend: 20 }),
      Object.entries(at).map(([t, [x, y, how]]) => chip("t" + t, x, y, t, { w: 42, h: 34, size: 15, fill: how === "has" ? C.yellow : t === s.far ? C.pale : C.board,
        ink: how === "has" || t === s.far ? C.ink : C.dim, ...(how === "waits" && t !== s.far && { stroke: C.dim, dash: "4 4" }) })),
      s.ready && label("rd", LEAF[0] + (slim ? -pad : 32), LEAF[1] + (slim ? 36 : 67), "with its lock", { fill: C.yellow }),
    ];
  },
});
fits(leafHeld, [732, 372], [360, 372], is => { slimLeaf = is; leafHeld.redraw(0); });
