// Chapter 9: old versions ride a belt to the shredder, and readers stop it.
"use strict";

machine("history", {
  title: "The history list and purge",
  alt: "Three rows on a memory board. Each update sends the old version onto a conveyor belt that ends in a shredder. An open reader is a lens clamped to the belt: nothing behind it may go on. A chart shows the length of the list.",
  h: 474,
  setup(m) {
    const ROW = i => 65 + i * 77, W = 64, H = 54, GAP = 70;
    const FIRST = 174, STOP = 563, BELT = 190, TOP = 220, SHRED = 650, FULL = 60;
    const LEFT = 58, RIGHT = 536, FLOOR = 446, TALL = 96, SPAN = 60000, PX = (RIGHT - LEFT) / SPAN;
    const rows = ["Ada", "Mira", "Ines"].map(name => ({ name, val: 100, fresh: 0 }));
    let trx = 20, belt = [];        // oldest first; `trx` replaced the version
    let readers = [], names = 0;    // oldest first; sees what is below `low`
    let every = 1600, due = 0, auto = 0, touched = false, quiet = 0;
    let strips = [], ate = -9999, moving = true;
    let past = [{ t: 0, n: 3 }], spans = [];

    // The rule. A version may go once the transaction that replaced it is
    // below the limit of the oldest view.
    const limit = () => readers.length ? readers[0].low : trx + 1;
    const free = v => v.trx < limit();
    // Of each row, a reader needs the first version replaced after it began.
    const read = () => new Set(readers.flatMap(r => rows.map(row => belt.find(v => v.row === row && v.trx >= r.low))));
    const spare = () => { const used = read(); return belt.filter(v => !free(v) && !used.has(v)).length; };

    // ---- drawing
    const gear = Array.from({ length: 10 }, (_, i) => {
      const p = (r, a) => `${(r * Math.cos(a)).toFixed(1)} ${(r * Math.sin(a)).toFixed(1)}`, a = i * Math.PI / 5;
      return `${i ? "L" : "M"}${p(18, a)}L${p(24, a + .12)}L${p(24, a + .32)}L${p(18, a + .44)}`;
    }).join("") + "Z";

    function version(v, sp, used) {
      const held = !free(v) && !used.has(v), last = v === belt[0], show = last || sp > 46;
      const s = sheet("v" + v.trx, v.x, BELT, {
        w: W, h: H, state: "old", top: show ? v.row.name : "", main: show ? v.val : "", size: 19,
        ease: v.fresh ? "io" : "linear",
        from: { x: 69, y: ROW(rows.indexOf(v.row)), o: 1 },
        to: { x: SHRED, y: 306, o: 1, dur: 480, via: [SHRED + 6, BELT - 8] },
      });
      const [paper, fold, ...words] = s.kids;
      paper.stroke = C.violet;
      // It is whole from the page to the shredder: no fading in or out.
      s.kids.forEach(k => { if (k) Object.assign(k, { from: { o: 1 }, to: { o: 1, dur: 480 } }); });
      if (held) { paper.fill = C.held; fold.fill = C.violet; words.forEach(w => { if (w) w.fill = C.light; }); }
      return s;
    }

    function lenses(ms) {
      // The clamp sits in front of the first version its reader holds.
      const at = readers.map(r => {
        const i = belt.findIndex(v => v.trx >= r.low);
        if (i < 0) return Math.min(FIRST - 34, ...belt.map(v => v.x - 37));
        return i && belt[i - 1].x - belt[i].x < 400 ? Math.min(belt[i].x + 35, belt[i - 1].x - 35) : belt[i].x + 36;
      });
      const xs = [...at];
      for (let i = xs.length - 1, min = 146; i >= 0; i--) { xs[i] = Math.max(xs[i], min); min = xs[i] + 40; }
      for (let i = 0, max = 599; i < xs.length; i++) { xs[i] = Math.min(xs[i], max); max = xs[i] - 40; }
      return readers.map((r, i) => {
        const fill = i ? C.light : C.yellow, x = at[i], o = { ease: "linear", dur: ms };
        return [
          line(r.name + "l", xs[i], 126, x, 150, { stroke: fill, sw: 3.5, ...o }),
          line(r.name + "p", x, 150, x, TOP + 3, { stroke: fill, sw: 3.5, ...o }),
          rect(r.name + "c", x - 6, TOP - 2, 12, 9, fill, { r: 2, ...o }),
          lens(r.name, xs[i], 112, "", { fill, ...o }),
          text(r.name + "n", xs[i], 90, r.name, { size: 13, fill, anchor: "middle", ...o }),
        ];
      }).reverse();
    }

    function chart(ms) {
      const now = m.stage.now, from = now - SPAN - 2000;
      while (past.length > 1 && past[1].t < from) past.shift();
      spans = spans.filter(s => (s.b ?? now) > from);
      const max = [10, 20, 40, 60].find(v => v >= Math.max(...past.map(p => p.n))) || 60;
      const X = t => (Math.max(t, now - SPAN - 1000) * PX).toFixed(1), Y = n => (FLOOR - n / max * TALL).toFixed(1), end = X(now + ms);
      let d = `M${X(past[0].t)} ${Y(past[0].n)}`;
      for (const p of past.slice(1)) d += `H${X(p.t)}V${Y(p.n)}`;
      d += `H${end}`;
      const bands = spans.map(s => `M${X(s.a)} ${FLOOR - TALL}H${s.b === undefined ? end : X(s.b)}V${FLOOR}H${X(s.a)}Z`).join("");
      return [
        rect("cb", 14, 300, 560, 160, C.slot, { r: 8 }),
        // Drawn in time, and slid to the left as time goes by.
        group("ct", RIGHT - (now + ms) * PX, 0, [
          shape("cr", 0, 0, bands, C.board),
          shape("ca", 0, 0, `${d}V${FLOOR}H${X(past[0].t)}Z`, C.held, { o: .55 }),
          shape("cl", 0, 0, d, null, { stroke: C.lilac, sw: 2.5 }),
        ], { from: { x: RIGHT - now * PX, o: 1 }, ease: "linear", dur: ms }),
        rect("cm1", 16, 330, LEFT - 16, 126, C.slot, { r: 0 }), rect("cm2", RIGHT, 330, 36, 126, C.slot, { r: 0 }),
        line("cf", LEFT, FLOOR, RIGHT, FLOOR, { stroke: C.edge, sw: 1.5 }),
        line("cg", LEFT, FLOOR - TALL, RIGHT, FLOOR - TALL, { stroke: C.edge, sw: 1, dash: "2 6" }),
        label("cmx", LEFT - 8, FLOOR - TALL + 4, max, { anchor: "end" }), label("cz", LEFT - 8, FLOOR + 4, 0, { anchor: "end" }),
        label("ch", 28, 324, "history length, last minute"),
        rect("ck", 432, 314, 12, 12, C.board, { r: 2, stroke: C.edge, sw: 1 }), label("ckt", 452, 324, "a reader open"),
        circle("cd", RIGHT, +Y(belt.length), 5, belt.length > 10 ? C.yellow : C.light, { dur: 150 }),
      ];
    }

    function draw(ms) {
      const now = m.stage.now, used = read(), sp = belt.length > 1 ? belt[0].x - belt[1].x : GAP, busy = now - ate < 1200;
      strips = strips.filter(s => now < s.t1);
      m.draw([
        memory("ram", 14, 14, 110, 258),
        rows.map((r, i) => r.gone
          ? sheet("g" + i, 69, ROW(i), { w: 86, h: 66, main: "gone", state: "ghost", size: 14 })
          : group("p" + i, 69, ROW(i), [
            sheet(`p${i}s`, 0, 0, { w: 86, h: 66, top: r.del ? "deleted" : r.name, main: r.del ? r.name : r.val, state: r.fresh > 0 ? "new" : r.del ? "ghost" : "clean", size: 22 }),
            r.del && line(`p${i}x`, -37, 15, r.name.length * 13.2 - 31, 15, { stroke: r.fresh > 0 ? C.ink : C.dim, sw: 2 }),
          ], { to: { k: .6 } })),
        meter("mu", 420, 34, "held for nobody", spare(), { size: 34 }),
        meter("mh", 592, 34, "history length", belt.length, { size: 34, alert: belt.length > 10 }),
        // The belt.
        rect("bt", 134, TOP, 472, 24, C.slot, { r: 12, stroke: C.edge, sw: 3 }),
        Array.from({ length: 8 }, (_, i) => group("w" + i, 146 + i * 64, TOP + 12, [
          circle(`w${i}a`, 0, 0, 7.5, C.dim), circle(`w${i}b`, 3.5, 0, 2.2, C.well)], { spin: moving ? 420 : 0 })),
        label("bl", 146, 268, "history list"),
        [...belt].reverse().map(v => version(v, sp, used)),
        lenses(ms),
        strips.map(s => rect(s.id, s.x, 420, 6, s.h, C.old, { r: 1, from: { y: 300, o: 1 }, ease: "linear", delay: Math.max(0, s.t0 - now), dur: s.t1 - Math.max(now, s.t0) })),
        // The shredder.
        shape("sh", SHRED, 250, "M-62 0H62L52 14H-52Z", C.edge),
        rect("sb", 592, 262, 116, 84, C.board, { r: 6, stroke: C.edge, sw: 2 }),
        rect("sw", 598, 284, 104, 54, C.well, { r: 5 }),
        [-1, 1].map(s => group("dr" + s, SHRED + s * 22, 311, [
          shape("dg" + s, 0, 0, gear, s < 0 ? C.dim : C.lilac), circle("dc" + s, 0, 0, 7, C.well)], { spin: s * (busy ? -330 : -40), rot: s < 0 ? 0 : 18 })),
        label("sl", SHRED, 279, "purge", { anchor: "middle", fill: C.light }),
        rect("bn", 592, 412, 116, 48, C.board, { r: 6, stroke: C.edge, sw: 2 }),
        chart(ms),
      ], ms);
    }

    // ---- what happens
    const tell = (s, ticks = 6) => { m.say(s); quiet = ticks; };
    const log = () => { if (past.at(-1).n !== belt.length) past.push({ t: m.stage.now, n: belt.length }); };
    const send = row => belt.push({ row, val: row.val, trx: ++trx, x: FIRST, fresh: true });

    function update() {
      const live = rows.filter(r => !r.del && !r.gone), row = live[Math.floor(Math.random() * live.length)];
      send(row);
      const by = 5 * (1 + Math.floor(Math.random() * 5));
      row.val += Math.random() < .5 && row.val > by ? -by : by;
      row.fresh = 2;
    }
    function erase() {
      const live = rows.filter(r => !r.del && !r.gone), row = live[Math.floor(Math.random() * live.length)];
      belt.forEach(v => { v.fresh = false; });
      send(row);
      belt.at(-1).del = true;
      move(GAP);
      Object.assign(row, { del: true, fresh: 2 });
      tell(`${row.name}'s row is deleted. It is only marked, and stays where it is until no reader can still ask for it.`, 7);
    }
    function open() {
      const r = { name: "R" + ++names, low: trx + 1 };
      if (!readers.length) spans.push({ a: m.stage.now });
      readers.push(r);
      tell(readers.length > 1
        ? `${r.name} starts reading too. ${readers[0].name} is still the oldest, so it still sets the limit.`
        : `${r.name} starts reading. Every version replaced from now on has to stay, in case ${r.name} asks for it.`);
    }
    function close() {
      const r = readers.shift(), n = belt.filter(free).length;
      if (!readers.length) spans.at(-1).b = m.stage.now;
      const then = readers.length ? ` ${readers[0].name} is the oldest now.` : "";
      tell(`${r.name} is finished.${then} ${n ? `${n} old version${n > 1 ? "s" : ""} may go.` : "Nothing can go yet."}`);
    }

    // Everything moves up to whatever is in front of it.
    function move(pull) {
      const sp = Math.min(GAP, (STOP - FIRST) / Math.max(1, belt.length - 1));
      moving = !belt.length || free(belt[0]) || belt[0].x < STOP;
      belt.forEach((v, i) => { if (!v.fresh) v.x = Math.max(v.x, Math.min(STOP - i * sp, v.x + pull)); });
    }

    async function tick() {
      // A long free pile goes quickly.
      const loose = belt.filter(free).length, ms = loose > 6 ? 260 : 800;
      belt.forEach(v => { v.fresh = false; });
      rows.forEach(r => { r.fresh--; });

      // Purge: from the oldest, and never past the limit.
      for (let n = Math.ceil(loose / 12); n > 0 && belt.length && free(belt[0]) && belt[0].x > STOP - 30; n--) {
        const v = belt.shift();
        ate = m.stage.now;
        if (v.del) {
          Object.assign(v.row, { del: false, gone: 6 });
          tell(`Nobody can see ${v.row.name}'s row any more. Purge removes the record itself.`);
        }
        for (let i = 0; i < 7; i++) strips.push({ id: `s${v.trx}.${i}`, x: 618 + i * 10, h: 24 + Math.random() * 12, t0: ate + 380 + Math.random() * 260, t1: ate + 1150 + Math.random() * 350 });
      }
      for (const r of rows) if (r.gone && !--r.gone) Object.assign(r, { val: 100, fresh: 2 });

      due -= ms;
      if (due <= 0 && belt.length < FULL) { update(); due = every; }
      if (belt.length >= FULL && !quiet) tell(`The belt is full, so the updates stop here. In the engine the list would go on growing. Close ${readers[0]?.name ?? "the reader"}.`);

      move(ms < 800 ? 140 : GAP);

      if (!touched && --auto <= 0) {
        if (readers.length) { close(); auto = 14; } else { open(); auto = 26; }
      }
      if (quiet > 0) quiet--;
      else if (belt.length < FULL) {
        const n = spare();
        m.say(!readers.length ? "Nobody is reading, so each old version goes to the shredder."
          : n ? `${readers[0].name} holds the belt. ${n} of the ${belt.length} versions on it ${n > 1 ? "are" : "is"} read by nobody, and still can't go.`
            : `${readers[0].name} holds the belt. The versions behind it have to wait.`);
      }
      log(); buttons(); draw(ms);
      await m.wait(ms);
    }

    // ---- controls
    const ask = act => async () => {
      touched = true;
      act(); log(); buttons(); draw(300);
      await m.wait(300);
      // With reduced motion nothing runs by itself, so show what follows.
      if (calm.matches) for (let i = 0; i < 10; i++) await tick();
    };
    const people = m.group("readers");
    const more = m.button(people, "open one", ask(() => readers.length < 3 && open()), "go");
    const less = m.button(people, "close oldest", ask(() => readers.length && close()));
    const kill = m.button(m.group("a row"), "delete", ask(() => alive() > 1 && belt.length < FULL && erase()));
    m.choose(m.group("updates"), [[1600, "slow"], [800, "fast"]], every, v => { every = v; due = Math.min(due, v); });
    m.speed();
    const alive = () => rows.filter(r => !r.del && !r.gone).length;
    function buttons() {
      more.disabled = readers.length > 2;
      less.disabled = !readers.length;
      kill.disabled = alive() < 2;
    }

    for (let i = 0; i < 3; i++) { update(); belt.forEach((v, k) => { v.x = STOP - 130 - k * GAP; v.fresh = false; }); }
    rows.forEach(r => { r.fresh = 0; });
    auto = 5;
    log(); buttons(); draw(0);
    m.say("Each update sends the version it replaced onto the belt. At the end of the belt is purge.");
    quiet = 4;
    return tick;
  },
});
