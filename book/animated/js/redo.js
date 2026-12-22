"use strict";

// The same commit, two ways: four pages to their places, or one append.
machine("race", {
  title: "Two ways to make a commit safe",
  alt: "Above, a light leaps to four places along the data file to write four pages. Below, records of the same changes join the log, a ribbon of light, in one go. A clock runs for each.",
  h: 406,
  setup(m) {
    // The changed pages, and where each of them stands in the data file.
    const PAGES = [["p52", 12], ["p7", 1], ["p88", 18], ["p31", 6]];
    const X = i => 59 + i * 88, SPOT = k => 45 + k * 34, PY = 74, FILE = 160, TICK = 150, HEAD = 588;
    // Each lane has a stage of its own, so neither restarts the other's
    // movements. Both follow the machine's clock.
    const lane = () => {
      const g = document.createElementNS(SVG, "g");
      m.stage.svg.append(g);
      return new Stage(g, 1, 1);
    };
    const A = lane(), B = lane(), advance = m.stage.advance.bind(m.stage);
    m.stage.advance = ms => { advance(ms); A.advance(ms); B.advance(ms); clocks(); };

    let a, b;
    const fresh = () => ({ t0: null, ms: 0, done: false });
    const resetA = () => { a = { ...fresh(), written: 0, at: SPOT(9), fly: null }; };
    const resetB = () => { b = { ...fresh(), where: "none", roll: false }; };
    // The numbers change every frame, without a new drawing.
    function show(stage, id, s) {
      const it = stage.items.get(id);
      if (!it) return;
      it.start.s = it.goal.s = it.cur.s = s;
      it.el.textContent = s;
    }
    const time = l => `${Math.round(l.ms)} ms`;
    function clocks() {
      for (const [l, st, id] of [[a, A, "ta.v"], [b, B, "tb.v"]]) {
        if (l.t0 === null || l.done) continue;
        l.ms = (m.stage.now - l.t0) / TICK;
        show(st, id, time(l));
      }
    }
    function drawA(dur) {
      A.draw([
        label("la", 20, 34, "write the four pages", { size: 14, fill: C.light }),
        PAGES.map(([name], i) => sheet("s" + i, X(i), PY, { w: 78, h: 54, main: name, size: 20, state: i < a.written ? "clean" : "new", lit: a.fly === i })),
        label("fl", 20, 121, "data file"),
        shelf("file", 14, 130, 704, 82, { at: a.at, on: a.fly !== null }),
        Array.from({ length: 20 }, (_, k) => {
          const i = PAGES.findIndex(p => p[1] === k);
          return rect("d" + k, SPOT(k) - 13, FILE - 18, 26, 36, i < 0 ? C.faint : i < a.written ? C.sheet : C.old, { r: 3 });
        }),
        a.fly !== null && sheet("f" + a.fly, SPOT(PAGES[a.fly][1]), FILE, { w: 78, h: 108, main: PAGES[a.fly][0], size: 26, state: "new", k: .333, from: { x: X(a.fly), y: PY, k: .7, o: 1 }, dur: 480 }),
        meter("ta", 622, 34, a.done ? "safe after" : "clock", time(a), { size: 26, alert: a.done }),
      ], dur);
    }
    function drawB(dur) {
      const on = b.where;
      B.draw([
        label("lb", 20, 254, "append to the log", { size: 14, fill: C.light }),
        ribbon("log", 14, 338, 704, { tip: on === "log" ? HEAD + 42 : HEAD - 4 * 54 - 32, on: b.roll }),
        on !== "none" && [...PAGES.map(p => p[0]), "commit"].map((s, i) => {
          const x = HEAD - (4 - i) * 54;
          return chip("r" + i, x, on === "log" ? 338 : 272, s, { w: 50, delay: i * 40, ride: "log", from: { y: 237, x }, to: { x: x - 200, dur: 500 } });
        }),
        label("bl", 20, 280, "log buffer"), label("tl", 20, 390, "log"),
        meter("tb", 622, 254, b.done ? "safe after" : "clock", time(b), { size: 26, alert: b.done }),
      ], dur);
    }
    async function pages() {
      resetA(); drawA(400); await m.wait(700);
      a.t0 = m.stage.now;
      for (let i = 0; i < 4; i++) {
        a.at = SPOT(PAGES[i][1]);
        drawA(620); await m.wait(680);          // go there
        a.fly = i; drawA(400); await m.wait(520); // write
        a.fly = null; a.written = i + 1;
      }
      a.ms = (m.stage.now - a.t0) / TICK; a.done = true;
      drawA(300);
    }
    async function log() {
      resetB(); drawB(400); await m.wait(200);
      b.where = "buffer"; drawB(400); await m.wait(500);
      b.t0 = m.stage.now;
      b.where = "log"; b.roll = true;
      drawB(520); await m.wait(700);
      b.ms = (m.stage.now - b.t0) / TICK; b.done = true; b.roll = false;
      drawB(300);
    }
    async function both() {
      m.say("One transaction has changed four pages, and wants to commit. Which way is it safe first?");
      await Promise.all([pages(), log()]);
      m.say(`The pages stand in four places, and each needs a write of its own: ${time(a)}. The log is one short write: ${time(b)}.`);
      await m.wait(4200);
    }
    const row = m.group("time a commit");
    m.button(row, "both", both, "go");
    m.button(row, "pages", async () => {
      m.say("Every page has a place of its own on the disk, and the engine has to go to each of them.");
      await pages(); await m.wait(2500);
    });
    m.button(row, "log", async () => {
      m.say("The records go to the end of the log together, so there is only one place to write to.");
      await log(); await m.wait(2500);
    });
    m.speed();
    resetA(); resetB(); drawA(0); drawB(0);
    m.draw([line("sep", 14, 226, 718, 226, { stroke: C.slot, sw: 3 })], 0);
    m.say("One transaction has changed four pages, and wants to commit.");
    return both;
  },
});

// One mini-transaction, from the latch to the checkpoint.
(() => {
  const RECS = ["p7", "p12", "end"], HEAD = 588, D7 = 246, D12 = 548;
  story("mtr", {
    title: "One change, from memory to disk",
    alt: "Two pages in memory are latched and changed, their log records go to the log buffer and the log, and the pages go to the disk by way of the doublewrite area.",
    h: 482,
    steps: [
      { say: "A row has to move from page 7 to page 12. Both pages change or neither does, so the engine starts a mini-transaction.", st: {} },
      { say: "It latches both pages. Nobody else can read or change them for now.", st: { latch: 1 } },
      { say: "It changes them in memory, and notes each change in a private log that nobody else sees.", st: { moved: 1, log: "own" } },
      { say: "It commits: its records go to the shared log buffer in one piece, with an end marker. They take the positions from 8400 to 8520.", st: { log: "buf" } },
      { say: "Both pages join the flush list, which is sorted by oldest change. They are still latched, and that keeps the list in order.", st: { list: 1 } },
      { say: "The latches come off. Nothing has touched the disk so far.", st: { latch: 0 } },
      { say: "Now the user commits, and waits for one thing: the log has to be on disk up to 8520. The change is safe, although both pages on disk are out of date.", st: { log: "disk", roll: 1 } },
      { say: "Later the flusher takes page 7. First it checks the rule: the page's newest change, 8520, must already be in the log on disk.", st: { roll: 0, wal: 1 } },
      { say: "A copy goes to the doublewrite area, in case the power fails halfway through the real write.", st: { wal: 0, dw: 1 } },
      { say: "Then the page goes to its own place.", st: { dw: 0, home7: 1 } },
      { say: "Page 12 goes the same way. Nothing needs the log before 8520 any more, so the checkpoint moves there, and that stretch of the log can be used again.", st: { home12: 1, ck: 1 } },
    ],
    draw(s, i) {
      const rows = (page, moved) => (page === 7) === !moved ? "2 rows" : "1 row";
      const pg = (id, x, y, no, moved, o) => sheet(id, x, y, { w: 92, h: 70, top: "page " + no, main: rows(no, moved), size: 17, ...o });
      const dirty7 = s.moved && !s.home7, dirty12 = s.moved && !s.home12;
      const place = k => s.log === "own" ? [320 + k * 45, 84] : s.log === "buf" ? [HEAD - (2 - k) * 54, 184] : [HEAD - (2 - k) * 54, 242];
      return [
        memory("ram", 14, 14, 444, 140),
        rect("tray", 290, 42, 152, 72, C.slot, { r: 6 }),
        label("trayt", 298, 60, "private log"),
        pg("m7", 72, 78, 7, s.moved, { state: dirty7 ? "new" : "clean" }),
        pg("m12", 190, 78, 12, s.moved, { state: dirty12 ? "new" : "clean" }),
        // The row, on its way over.
        s.moved && i === 2 && chip("row", 190, 78, "row", { w: 40, fill: C.held, ink: C.light, o: 0, from: { x: 72, y: 78, o: 1 }, via: [131, 10], dur: 900 }),
        s.latch && [padlock("l7", 101, 74, { fill: C.held, from: { y: 44 } }), padlock("l12", 219, 74, { fill: C.held, from: { y: 44 } })],
        label("fl", 484, 34, "flush list"),
        s.list && dirty7 && chip("f7", 552, 60, "page 7: 8400", { w: 136, h: 30, size: 13, from: { x: 72, y: 78 } }),
        s.list && dirty12 && chip("f12", 552, dirty7 ? 98 : 60, "page 12: 8400", { w: 136, h: 30, size: 13, from: { x: 190, y: 78 } }),
        meter("cm", 640, 34, "commit", s.log === "disk" ? "safe" : "not yet", { size: 18 }),
        label("bl", 24, 188, "log buffer"),
        ribbon("log", 14, 242, 704, { tip: s.log === "disk" ? HEAD + 42 : HEAD - 138, on: !!s.roll }),
        label("tl", 24, 294, "log"),
        shape("ckm", s.ck ? HEAD + 27 : HEAD - 138, 274, "M0 0L6 9H-6Z", s.ck ? C.yellow : C.light),
        label("ck", s.ck ? HEAD + 27 : HEAD - 138, 298, `checkpoint ${s.ck ? 8520 : 8400}`, { anchor: "middle", fill: s.ck ? C.yellow : C.light }),
        s.log && RECS.map((r, k) => chip("r" + k, ...place(k), r, {
          w: s.log === "own" ? 41 : 50, ride: "log", o: s.log === "own" && k === 2 ? 0 : 1, delay: s.log === "disk" ? 0 : k * 100,
          ...(s.ck && { fill: C.board, ink: C.light }), from: { y: 78, x: k === 1 ? 190 : 72 },
        })),
        s.wal && note("wal", HEAD, 164, "8520 <= 8520", HEAD, 228, { anchor: "middle" }),
        label("dwt", 24, 338, "doublewrite"),
        shelf("dwa", 14, 348, 140, 112, { at: 84, on: !!s.dw }),
        label("dft", 188, 338, "data file"),
        shelf("file", 178, 348, 540, 112, { at: s.home12 ? D12 : D7, on: !!s.home7 }),
        // Other pages, which have nothing to do with this.
        [336, 398, 460, 636].map(x => rect("o" + x, x - 25, 356, 50, 70, C.faint)),
        pg("d7", D7, 391, 7, s.home7, { state: dirty7 ? "old" : "clean", lit: s.home7 && !s.home12 }),
        pg("d12", D12, 391, 12, s.home12, { state: dirty12 ? "old" : "clean", lit: s.home12 }),
        s.dw && pg("c7", 84, 391, 7, 1, { state: "new", from: { x: 72, y: 78, o: 1 }, to: { x: D7, y: 391, o: 0, dur: 700 } }),
        s.home12 && pg("c12", D12, 391, 12, 1, { state: "new", o: 0, from: { x: 190, y: 78, o: 1 }, via: [84, 420], dur: 1100 }),
      ];
    },
  });
})();

// The log files are used in a circle: a closed ribbon of light. The part that
// is still needed is woven, the rest is only thread.
machine("ring", {
  title: "The log goes round",
  alt: "A closed ribbon of light. A glowing point writes the log around it, and the checkpoint follows as pages are written to disk. When the point catches up with the checkpoint, writers wait.",
  h: 424,
  setup(m) {
    const CX = 196, CY = 208, R = 128, SIZE = 960, STEP = 60, FULL = 840, N = 8, FILE = 346, PARTS = 96;
    const X = k => 462 + (k % 4) * 70, Y = k => 72 + (k >> 2) * 74, D = k => 445 + k * 35;
    let lsn, first, hold = false, queue, hit, fall, beat, writing;
    const reset = () => { lsn = 120; first = Array(N).fill(0); queue = 1; hit = fall = null; beat = 0; writing = false; };
    const dirty = () => first.map((o, k) => [o, k]).filter(([o]) => o).sort((p, q) => p[0] - q[0]);
    const ck = () => dirty()[0]?.[0] ?? lsn;
    const age = () => lsn - ck();
    const full = () => age() + STEP > FULL;

    // The ribbon is painted here, for every frame. Whole waves around the
    // circle, so that the ends meet. Angles are in turns, from the top.
    let phase = 0, flow = .4;
    const el = (tag, props) => {
      const e = document.createElementNS(SVG, tag);
      for (const k in props) e.setAttribute(k, props[k]);
      silk.append(e);
      return e;
    };
    const silk = document.createElementNS(SVG, "g");
    m.stage.svg.append(silk);
    const parts = Array.from({ length: PARTS }, () => el("path", { "stroke-width": .8 }));
    // Waves around the circle, height, speed, width of the line, opacity.
    const threads = [[3, 5, 1, 1.6, .85], [5, 15, 1.4, 1.2, .5], [7, 11, -1.1, 1.2, .4]].map(t =>
      [t, el("path", { fill: "none", stroke: C.lilac, "stroke-width": t[3], opacity: t[4] })]);
    const swellAt = (a, [n, amp, v] = threads[0][0]) => amp * Math.sin(n * a * 2 * Math.PI + phase * v);
    const at = (a, r) => { const q = (a - .25) * 2 * Math.PI; return [CX + r * Math.cos(q), CY + r * Math.sin(q)]; };
    const spot = (a, r) => at(a, r).map(v => v.toFixed(1)).join(" ");
    const soft = t => { t = Math.max(0, Math.min(1, t)); return t * t * (3 - 2 * t); };
    function weave(ms) {
      flow += ((writing ? 3 : .5) - flow) * Math.min(1, ms / 300);
      if (!calm.matches) phase += flow * ms / 1000;
      const { a0, a1 } = m.stage.items.get("live").cur, span = a1 - a0;
      const edge = (a, side) => spot(a, R + swellAt(a) + side * 21 * soft((a - a0) / .05) * soft((a1 - a) / .04));
      parts.forEach((p, i) => {
        const a = a0 + span * i / PARTS, b = a0 + span * (i + 1) / PARTS;
        const colour = mix(C.held, C.violet, i / PARTS);
        p.setAttribute("d", span < .001 ? "" : `M${edge(a, 1)}L${edge(b, 1)}L${edge(b, -1)}L${edge(a, -1)}Z`);
        p.setAttribute("fill", colour); p.setAttribute("stroke", colour);
      });
      for (const [t, e] of threads)
        e.setAttribute("d", "M" + Array.from({ length: 120 }, (_, i) => spot(i / 120, R + swellAt(i / 120, t))).join("L") + "Z");
      // What lies on the ribbon moves with it.
      for (const [id, it] of m.stage.items) {
        const point = id === "wp";
        if (!point && !(id.startsWith("bead") && it.goal.t === "group")) continue;
        let { x, y, k = 1 } = it.cur;
        if (point) [x, y] = at(a1, R + swellAt(a1));
        else {
          const dx = x - CX, dy = y - CY, r = Math.hypot(dx, dy), near = Math.max(0, 1 - Math.abs(r - R) / 45);
          const s = 1 + near * swellAt(Math.atan2(dy, dx) / 2 / Math.PI + .25) / r;
          x = CX + dx * s; y = CY + dy * s;
        }
        it.el.setAttribute("transform", `translate(${x} ${y}) scale(${k})`);
      }
    }
    const advance = m.stage.advance.bind(m.stage);
    m.stage.advance = ms => { advance(ms); weave(ms); };

    function draw(dur) {
      const block = full(), glow = writing ? C.yellow : C.lilac;
      m.draw([
        // Not visible: it moves the two ends of the woven part.
        arc("live", CX, CY, R, ck() / SIZE, lsn / SIZE, null, 0),
        group("ck", CX, CY, [
          line("ck.l", 0, -R - 25, 0, -R + 25, { stroke: C.light, sw: 3 }),
          shape("ck.f", 0, -R + 27, "M0 0L8 13H-8Z", C.light),
        ], { rot: ck() / SIZE * 360 }),
        // A bead for each changed page, at its oldest change.
        first.map((o, k) => {
          const [x, y] = at((o + STEP / 2) / SIZE, R);
          return o && chip("bead" + k + "." + o, x, y, "p" + (k + 1), { w: 28, h: 24, from: { x: X(k), y: Y(k), o: 1 }, to: { k: .3 } });
        }),
        group("wp", CX, CY - R, [
          circle("wp.3", 0, 0, writing ? 34 : 18, glow, { o: .13 }),
          circle("wp.2", 0, 0, writing ? 20 : 11, glow, { o: .25 }),
          circle("wp.1", 0, 0, 5, C.sheet),
        ]),
        text("pc", CX, CY + 6, `${Math.round(age() / SIZE * 100)}%`, { size: 36, anchor: "middle", fill: age() > 700 ? C.yellow : C.light }),
        label("pct", CX, CY + 30, "of the log", { anchor: "middle" }), label("pcu", CX, CY + 47, "is needed", { anchor: "middle" }),
        circle("hk", 26, 22, 5, C.sheet), label("hn", 38, 26, "end of log"),
        text("hv", 20, 47, lsn, { size: 16 }),
        shape("kk", 26, 373, "M0 0L6 9H-6Z", C.light), label("kn", 38, 382, "checkpoint"),
        text("kv", 20, 403, ck(), { size: 16 }),
        memory("ram", 416, 16, 302, 176),
        first.map((o, k) => sheet("p" + k, X(k), Y(k), { w: 62, h: 60, top: "p" + (k + 1), main: o || "", size: 15, state: o ? "new" : "clean", lit: hit === k })),
        label("wl", 416, 240, block ? "writers waiting" : "writers"),
        Array.from({ length: queue }, (_, i) => circle("w" + i, 426 + i * 28, 262, 9, block ? C.old : C.yellow, { from: { x: 470 + i * 28 } })),
        label("fl", 612, 240, "flusher"),
        text("fs", 612, 267, hold ? "held back" : "running", { size: 16, fill: hold ? C.yellow : C.light }),
        label("dl", 416, 304, "data file"),
        shelf("file", 416, 314, 302, 86, { on: fall !== null, ...(fall !== null && { at: D(fall) }) }),
        first.map((o, k) => sheet("d" + k, D(k), FILE, { w: 31, h: 40, main: "p" + (k + 1), size: 12, state: o ? "old" : "clean", lit: fall === k })),
        fall !== null && sheet("fall" + beat, D(fall), FILE, { w: 62, h: 60, top: "p" + (fall + 1), state: "new", k: .5, o: 0, from: { x: X(fall), y: Y(fall), k: 1, o: 1 }, ease: "drop", dur: 700 }),
      ], dur);
    }
    async function flush() {
      const [, k] = dirty()[0], old = ck();
      first[k] = 0; fall = k; hit = null; beat++;
      draw(600);
      m.say(ck() > old ? `Page ${k + 1} is on disk. The checkpoint moves up from ${old} to ${ck()}, and that much of the log is free again.`
        : `Page ${k + 1} is on disk, but another page needs the log from the same place.`);
      await m.wait(900);
      fall = null;
    }
    async function write(k) {
      while (full()) {
        queue = Math.min(5, queue + 1); hit = null;
        draw(400);
        m.say(hold ? "The loop is nearly full, and the log ahead is still needed. Every writer has to wait until the flusher runs."
          : "The loop is nearly full. Writers wait while the oldest changed page goes to disk.");
        await m.wait(900);
        if (!hold) await flush();
      }
      const at = lsn, again = first[k];
      lsn += STEP; first[k] ||= at; hit = k; beat++;
      queue = Math.max(1, queue - 1); writing = true;
      draw(700);
      m.say(again ? `Page ${k + 1} changes again. It keeps its old number, ${again}, because that change still isn't on disk.`
        : `Page ${k + 1} changes at ${at}. The log from there on is needed until the page is on disk.`);
      await m.wait(700);
      writing = false; draw(300);
      await m.wait(400);
    }
    async function step() {
      await write(Math.floor(Math.random() * N));
      // The flusher starts long before the loop is full.
      if (!hold && (age() > 550 || beat % 3 === 0) && dirty().length > 1) await flush();
    }
    m.button(m.group("writer"), "change a page", () => write(Math.floor(Math.random() * N)), "go");
    m.choose(m.group("flusher"), [[false, "run"], [true, "hold back"]], false, v => { hold = v; draw(200); });
    m.speed();
    m.instant(m.group("log"), "start again", () => m.restart(() => { reset(); draw(400); m.say("The woven part of the log describes changes that aren't in the data file yet."); }));
    reset(); draw(0); weave(0);
    m.say("The woven part of the log describes changes that aren't in the data file yet.");
    return step;
  },
});
