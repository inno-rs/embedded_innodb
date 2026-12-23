// Chapter 10: the cover's restart, one step at a time, and the two places
// where a checkpoint is written.
"use strict";

(() => {
  /** A group that leaves in one piece: its parts don't fade before it does. */
  const whole = g => {
    const hold = k => { if (Array.isArray(k)) k.forEach(hold); else if (k) { k.to = { o: 1, dur: g.to.dur }; hold(k.kids); } };
    hold(g.kids);
    return g;
  };

  /** A sheet that was only half written: the upper half is new, the lower
   *  half is old, and they don't line up. (x, y): centre, as for sheet(). */
  function torn(id, x, y, { w = 86, h = 66, top = "", pos = "", end = "", main = "", size = 22, ...o } = {}) {
    const a = w / 2, b = h / 2, n = 6, s = w / n;
    const edge = i => `${a - i * s} ${i % 2 ? 6 : -2}`;
    const cut = Array.from({ length: n + 1 }, (_, i) => edge(i));
    return whole(group(id, x, y, [
      group(id + ".lo", 10, 8, [
        shape(id + ".lp", 0, 0, `M${cut.join("L")}V${b}H${a}Z`, C.old),
        main !== "" && text(id + ".lm", 9 - a, b - 8, main, { size, fill: C.ink }),
        text(id + ".le", a - 8, b - 8, end, { size: 12, fill: C.ink, anchor: "end" }),
      ], { from: { x: 0, y: 0, o: 1 } }),
      group(id + ".up", 0, 0, [
        shape(id + ".hp", 0, 0, `M${cut.join("L")}V${-b}H${a - 12}L${a} ${12 - b}Z`, C.sheet),
        shape(id + ".hf", 0, 0, `M${a - 12} ${-b}V${12 - b}H${a}Z`, C.lilac),
        text(id + ".ht", 9 - a, 17 - b, top, { size: 12, fill: C.ink }),
        text(id + ".hs", a - 14, 17 - b, pos, { size: 12, fill: C.held, anchor: "end" }),
      ]),
    ], { rot: 0, to: { y: y + 34, rot: 8, dur: 500 }, ...o }));
  }

  // -------------------------------------------------------------- recover

  const NAMES = ["Ada", "Mira", "Ines", "Omar"], X = i => 72 + i * 106;
  const MEM = 72, PARK = 158, ROW = 228, DISK = 394, COPY = 515, SCAN = 2800;
  // The log runs from the checkpoint to END, where the light stopped writing.
  const CKPT = 110, R = i => 190 + i * 84, END = 580;
  const PAGE = { w: 86, h: 66, size: 22 };
  // [log position, what the record says, the memory slot of its page]
  const LOG = [[110, "A=80", 0], [120, "M=120", 1], [130, "commit", 4], [140, "I=60", 2]];

  /** A page with the log position of its last change in the corner. */
  const page = (id, x, y, i, [val, pos], o = {}) => {
    const g = sheet(id, x, y, { ...PAGE, top: NAMES[i], main: val, ...o });
    g.kids.push(text(id + ".s", 29, -16, pos, { size: 12, fill: C.held, anchor: "end" }));
    // A page that comes from somewhere is solid all the way.
    if (o.from?.o) for (const k of g.kids) if (k) k.from = { o: 1 };
    return g;
  };

  story("recover", {
    title: "Restarting after a power cut",
    alt: "Memory above a ribbon of log records and four account pages on disk. A light goes back to the checkpoint and reads the log, a torn page is replaced by its copy, the logged changes are repeated, and the transaction that never committed is undone.",
    h: 478,
    steps: [
      { say: "The power is out and memory is empty. Transfer 1 moved 20 from Ada to Mira and committed. Transfer 2 had only taken 40 from Ines.",
        st: { light: END, sum: "?", dsum: "?" } },
      { say: "The power is back. The light goes back along the log to the last checkpoint. Everything before it is in the data file, and everything after it has to be checked.",
        st: { on: 1, light: CKPT } },
      { say: "Mira's page was being written when the power went: it starts at 120 and ends at 90. The whole copy in the doublewrite area takes its place.",
        st: { fixed: 1, dsum: 420 } },
      { say: "The log is read to its end, and each record is put with the page it changes. The last group has no end marker, so it was still being written.",
        st: { light: END, scan: 1 } },
      { say: "That group is dropped, as if it had never happened. The accounts in the other records are read, just as the disk has them.",
        st: { drop: 1, scan: 0, read: 1, sum: 420, light: R(4) - 26 } },
      { say: "Redo 110: Ada's page is at 90, which is older, so the change is made again. The committed transfer is whole.",
        st: { ada: 1, sum: 400 } },
      { say: "Redo 120: Mira's page is at 120 already. It has this change, so the record bounces off.",
        st: { mira: 1 } },
      { say: "Redo 140: Ines's page is older, so she loses 40 again, although nobody committed that. Redo doesn't ask. It only brings pages up to date.",
        st: { ines: 1, sum: 360 } },
      { say: "Redo 130 is transfer 1's commit, noted on a page of the undo log. Everything is now as it was at the crash, and transfer 2 is still open.",
        st: { undo: 1 } },
      { say: "Undo: the old value goes back to Ines's page. That is a change like any other, so it is logged, right where the dropped group was.",
        st: { ines: 2, undo: 2, sum: 400, light: END } },
      { say: "The accounts add up to 400. The engine is open for business, and the changed pages go to the disk when it suits.",
        st: { done: 1, dsum: 400 } },
    ],
    draw(s, step) {
      const record = (n, i, what, o) => {
        const c = chip("r" + n, R(i), ROW, what, { w: 72, ride: "log", ...o });
        c.kids.push(rect(`r${n}.e`, 29, -13, 7, 26, C.amber, { r: 2 }));
        return c;
      };
      const records = [
        group("ck", CKPT, ROW, [rect("ck.r", -3, -17, 6, 34, C.sheet, { r: 2 })], { ride: "log" }),
        // The darker end of a chip is the end marker of its group.
        LOG.map(([n, what], i) => record(n, i, what)),
        s.ines === 2 && record(150, 4, "I=100", { from: { x: X(2), y: MEM, o: 0 }, delay: 1000 }),
        // The last group, cut off while it was being written.
        !s.drop && whole(group("cut", R(4), ROW, [
          shape("cut.p", 0, 0, "M-32 -13H8L0 -6L10 0L2 6L8 13H-32Q-36 13 -36 9V-9Q-36 -13 -32 -13Z", C.yellow),
          text("cut.s", -28, 4.5, "O=", { size: 12, fill: C.ink }),
        ], { rot: 0, ride: "log", to: { y: ROW + 80, x: R(4) + 16, rot: 38, ease: "io", dur: 1700 } })),
      ];
      // Its light is drawn last, so that it passes over the records.
      const lit = [1, 3, 9].includes(step);
      const log = ribbon("log", 14, ROW, 704, { tip: s.light, end: s.drop && !(s.ines === 2) ? R(4) - 34 : END - 8, on: lit, flow: step === 1 ? -60 : lit ? 60 : 22 });
      const light = log.pop();
      Object.assign(light, s.scan ? { dur: SCAN, ease: "linear" } : step === 9 ? { delay: 1000 } : { dur: 1200 });

      const wait = done => step >= 3 && !done;
      const parked = LOG.map(([n, what, slot], i) => {
        const bounce = step === 6 && slot === 1;
        if (!wait([s.ada, s.mira && !bounce, s.ines, 0, s.undo][slot])) return null;
        return whole(group("p" + n, X(slot), bounce ? 118 : PARK, [
          chip(`p${n}c`, bounce ? 30 : 0, bounce ? 84 : 0, `${n} ${what}`, {
            w: slot === 4 ? 84 : 76, o: bounce ? 0 : 1, rot: bounce ? 50 : 0, from: { o: 1 },
            ...(bounce && { delay: 450, dur: 1000, ease: "io" }) }),
        ], {
          ...(s.scan && { from: { x: R(i), y: ROW, o: 0 }, delay: SCAN * (R(i) - CKPT) / (END - CKPT), dur: 700 }),
          ...(bounce && { dur: 450, ease: "out" }), to: { y: MEM + 20, k: .6, dur: 600 },
        }));
      });

      // A changed page is laid over the one before it when the record lands.
      const up = { from: { y: DISK, o: 1 } }, land = { from: { o: 0, k: 1.12 }, delay: 480, dur: 350 };
      const state = s.done ? "clean" : "new";
      const memPages = s.read && [
        page("m0", X(0), MEM, 0, [100, 90], up),
        page("m1", X(1), MEM, 1, [120, 120], { ...up, lit: step === 6 }),
        page("m2", X(2), MEM, 2, [100, 90], up),
        s.ada && page("m0b", X(0), MEM, 0, [80, 110], { state, lit: step === 5, ...land }),
        s.ines && page("m2b", X(2), MEM, 2, [60, 140], { state, lit: step === 7, ...land }),
        s.ines === 2 && page("m2c", X(2), MEM, 2, [100, 150], { state, lit: step === 9, ...land, delay: 750 }),
        s.undo && sheet("u", X(4), MEM, { ...PAGE, size: 14, top: "undo log", main: "T2 open", state, lit: step === 8, ...land }),
        s.undo === 2 && sheet("u2", X(4), MEM, { ...PAGE, size: 14, top: "undo log", main: "all done", state, ...land, delay: 750 }),
      ];
      const total = (id, y, n) => text(id + n + (n === 400 && step >= 9), 592, y, n, {
        size: 34, fill: n === 400 ? C.light : C.yellow, delay: step > 4 ? 300 : 0, dur: 300, to: { dur: 300 } });
      const busy = { 2: X(1), 4: X(2), 10: X(2) }[step];   // where the disk is at work
      const fall = { from: { y: MEM, o: 1 }, ease: "drop" };
      return [
        NAMES.map((_, i) => line("w" + i, X(i), 134, X(i), 342, { stroke: C.slot, sw: 5 })),
        memory("ram", 14, 14, 556, 116, { dead: !s.on }),
        label("sn", 592, 34, "sum of accounts"),
        total("sum", 71, s.sum),
        label("dn", 592, 362, "sum on disk"),
        total("dsum", 399, s.dsum),
        !s.on && label("off", 592, 98, "power off"),
        log, records, light,
        label("tl", 30, 272, "log"),
        [...LOG.map(l => l[0]), (!s.drop || s.ines === 2) && 150].map((n, i) => n && label("n" + n, R(i), 189, n, { anchor: "middle" })),
        step === 1 && note("ckn", CKPT + 14, 164, "checkpoint at 100", CKPT, ROW - 18),
        step === 3 && note("cutn", R(4) - 90, 280, "no end marker", R(4) + 4, ROW + 8).map(n => ({ ...n, delay: SCAN })),

        label("dl", 30, 332, "data file"),
        shelf("file", 14, 342, 432, 122, { on: !!busy, ...(busy && { at: busy }) }),
        label("dw", 476, 332, "doublewrite"),
        shelf("copy", 460, 342, 110, 122, { on: step === 2, ...(step === 2 && { at: COPY }) }),
        page("dc", COPY, DISK, 1, [120, 120], { o: s.fixed && step > 2 ? .5 : 1 }),
        page("d0", X(0), DISK, 0, [100, 90]),
        page("d2", X(2), DISK, 2, [100, 90]),
        page("d3", X(3), DISK, 3, [100, 90]),
        // Still drawn while it falls: a node that leaves ends up below the shelf.
        step < 3 && torn("d1t", X(1), DISK + (s.fixed ? 40 : 0), { top: "Mira", pos: 120, end: 90, main: "?", rot: s.fixed ? 9 : 0, o: s.fixed ? 0 : 1, dur: 800 }),
        s.fixed && page("d1", X(1), DISK, 1, [120, 120], { lit: step === 2, from: { x: COPY, o: 1 }, ...(step === 2 && { via: [(X(1) + COPY) / 2, DISK - 130], dur: 1200 }) }),
        s.done && [page("d0b", X(0), DISK, 0, [80, 110], fall), page("d2b", X(2), DISK, 2, [100, 150], { ...fall, delay: 250 })],
        step === 0 && [
          note("posn", 118, 302, "log position of its last change", 98, 358),
          note("tornn", 226, 328, "half new, half old", 204, 358),
        ],
        parked, memPages,
        // The old value, on its way from the undo log to the page.
        step === 9 && chip("back", X(2), MEM, "100", { fill: C.old, from: { x: X(4), y: MEM, o: 1 }, via: [X(3), MEM - 60], dur: 750, o: 0, ease: "io" }),
      ];
    },
  });

  // ---------------------------------------------------------------- slots

  machine("slots", {
    title: "Two places for a checkpoint",
    alt: "Two slots at the start of the first log file are written in turn. If the power fails during a write, that slot is torn and the other one is still good.",
    h: 220,
    setup(m) {
      const SX = [146, 414], Y = 112, W = 170, H = 84, WRITE = 2400;
      let slots = [{ no: 7, pos: 700 }, { no: 8, pos: 840 }];
      let writing = -1, down = false, busy = false, fresh = -1, look = -1, tip = SX[1];
      const best = () => slots[0].torn || (!slots[1].torn && slots[1].no > slots[0].no) ? 1 : 0;

      function draw(dur) {
        const w = writing, ink = w >= 0 && { dur: WRITE, ease: "linear" };
        m.draw([
          label("fl", 30, 38, "start of the first log file"),
          shelf("file", 14, 48, 540, 158, { at: tip, on: w >= 0 }).map(n => n.id === "file.at" ? { ...n, ...ink } : n),
          slots.map((p, i) => p.torn
            ? torn("t" + i + p.no, SX[i], Y, { w: W, h: H, top: "number " + p.no, end: "number " + (p.no - 2), main: "?", size: 28 })
            : sheet(`s${i}.${p.no}`, SX[i], Y, { w: W, h: H, top: "number " + p.no, main: p.pos, size: 28, state: fresh === i ? "new" : "clean", lit: look === i })),
          w >= 0 && rect("ink" + slots[w].no, SX[w] - W / 2, Y - H / 2, W, H, C.yellow, { from: { w: 0, o: 1 }, ...ink, to: { dur: 250 } }),
          meter("go", 592, 92, down ? "power off" : "start reading at", down ? "?" : slots[best()].pos, { size: 34 }),
        ], dur);
      }
      async function write() {
        const i = 1 - best(), last = slots[best()];
        fresh = look = -1; tip = SX[i] - W / 2;
        m.say(`Checkpoint ${last.no + 1} goes over the ${slots[i].torn ? "torn" : "older"} one. Until it is complete, number ${last.no} is the one that counts.`);
        draw(600); await m.wait(700);
        writing = i; tip = SX[i] + W / 2;
        draw(); await m.wait(WRITE + 50);
        slots[i] = { no: last.no + 1, pos: last.pos + 20 * (4 + Math.floor(Math.random() * 6)) };
        writing = -1; fresh = i;
        m.say(`Checkpoint ${slots[i].no} is complete. From now on, a restart would begin there.`);
        draw(300); await m.wait(1700);
      }
      function cut() {
        const w = writing, good = slots[best()];
        if (w >= 0) { slots[w] = { no: good.no + 1, torn: true }; tip = SX[w]; }
        writing = fresh = look = -1; down = true;
        draw(400);
        m.say(w >= 0 ? `The power went in the middle of number ${good.no + 1}. Its checksum is wrong, so it doesn't count. Number ${good.no} was not touched.`
          : "Nothing was being written, so both are good. Try it while the light is moving.");
      }
      async function restart() {
        busy = true; down = false; look = best();
        m.say(`The engine reads both and takes the valid one with the higher number: ${slots[look].no}.`);
        draw(500); await m.wait(3200);
        look = -1; busy = false;
      }

      const power = m.instant(m.group("power"), "cut the power", () => {
        if (busy) return;
        if (down) { power.disabled = true; m.jobs.push(async () => { await restart(); power.textContent = "cut the power"; power.disabled = false; }); }
        else { m.restart(cut); power.textContent = "restart"; }
      }, "go");
      m.button(m.group("log"), "write a checkpoint", async () => { if (!down) await write(); });
      m.speed();
      m.say("Checkpoints are written to two places in turn, so there is always one that is not being written.");
      draw(0);
      return async () => down ? m.wait(200) : write();
    },
  });
})();
