// The cover: a small engine that moves money between accounts, one account
// per page. The power can go at any moment; the sum must survive.
"use strict";

machine("machine", {
  title: "A storage engine you can switch off",
  alt: "Five pages in memory above a ribbon of log records and the same five pages on disk. Transfers change pages in memory and append to the log. After a power cut, the log is played back.",
  h: 478,
  setup(m) {
    const NAMES = ["Ada", "Mira", "Ines", "Omar", "Theo"], TOTAL = 500;
    const X = i => 72 + i * 106, MEM = 72, BUF = 172, LOG = 228, DISK = 394, HEAD = 588, CELL = 54, FIT = 9;
    let mem = NAMES.map(() => ({ val: 100, lsn: 0, first: 0 }));
    let disk = NAMES.map(() => ({ val: 100, lsn: 0 }));
    let buf = [], file = [];        // log records: in memory, on the ribbon
    let lsn = 0, trx = 0, open = null, down = false, busy = false;
    let look = {};                  // what the next drawing points at

    const sum = ps => ps.reduce((a, p) => a + p.val, 0);
    const append = r => { r.lsn = ++lsn; r.trx = trx; buf.push(r); };

    function change(i, by) {
      const p = mem[i], old = p.val;
      p.val += by;
      append({ page: i, old, val: p.val });
      p.lsn = lsn;
      p.first ||= lsn;
    }
    // Forget the log that no changed page needs. This machine keeps old
    // values in the log, so it also keeps the open transaction's records.
    function checkpoint() {
      const need = mem.filter(p => p.first).map(p => p.first);
      if (open) need.push(open.start);
      const min = Math.min(Infinity, ...need);
      file = file.filter(r => r.lsn >= min);
    }
    const oldest = () => mem.reduce((b, p, i) => p.first && (b < 0 || p.first < mem[b].first) ? i : b, -1);

    function draw(dur) {
      const on = !down, kept = [...file];
      m.draw([
        NAMES.map((_, i) => line("w" + i, X(i), 134, X(i), 342, { stroke: C.slot, sw: 5 })),
        memory("ram", 14, 14, 556, 116, { dead: !mem }),
        meter("ms", 592, 34, "sum in memory", mem ? sum(mem) : "?", { alert: mem && sum(mem) !== TOTAL, size: 34 }),
        !mem && label("off", 592, 98, "power off"),
        ribbon("log", 14, LOG, 704, { tip: HEAD + 42, on: !!look.roll }),
        label("tl", 30, 272, "log"),
        [...kept, ...buf].map(r => {
          const row = r.lsn && file.includes(r) ? kept : buf, k = row.length - 1 - row.indexOf(r);
          const x = HEAD - k * CELL, y = row === kept ? LOG : BUF;
          return chip("r" + r.lsn, x, y, r.commit ? "commit" : `${NAMES[r.page][0]}=${r.val}`, {
            w: CELL - 4, fill: look.rec === r ? C.sheet : r.gone ? C.faint : C.yellow, ink: r.gone ? C.light : C.ink, ride: "log",
            from: r.page !== undefined ? { x: X(r.page), y: MEM } : { x, y: BUF - 40 },
            to: down ? { y: BUF + 30 } : { x: 60, dur: 700 },
          });
        }),
        label("bfl", 30, BUF + 4, on ? "log buffer" : ""),
        // The data file.
        label("dl", 30, 332, "data file"),
        shelf("file", 14, 342, 556, 122, { on: look.disk !== undefined, ...(look.disk !== undefined && { at: X(look.disk) }) }),
        disk.map((p, i) => sheet("d" + i, X(i), DISK, { w: 86, h: 66, top: NAMES[i], main: p.val, lit: look.disk === i, size: 22 })),
        meter("ds", 592, 362, "sum on disk", sum(disk), { alert: sum(disk) !== TOTAL, size: 34 }),
        mem && mem.map((p, i) => sheet("m" + i, X(i), MEM, { w: 86, h: 66, top: NAMES[i], main: p.val, state: p.first ? "new" : "clean", lit: look.mem === i, size: 22, to: { y: MEM + 40, k: .8 } })),
        // A copy of the page on its way to the disk.
        look.fall !== undefined && sheet("fall" + lsn + look.fall, X(look.fall), DISK, { w: 86, h: 66, top: NAMES[look.fall], main: disk[look.fall].val, state: "new", size: 22, o: .9, from: { y: MEM, o: 1 }, ease: "drop" }),
      ], dur);
    }

    async function flushLog() {
      if (!buf.length) return;
      file.push(...buf); buf = [];
      look = { ...look, roll: true };
      draw(500); await m.wait(650);
      look.roll = false;
    }
    async function writePage(i) {
      await flushLog();             // the log always goes first
      disk[i] = { val: mem[i].val, lsn: mem[i].lsn };
      mem[i].first = 0;
      checkpoint();
      look = { disk: i, fall: i };
      draw(800); await m.wait(950);
      look = {}; draw(300);
    }

    async function step() {
      if (down) return m.wait(200);
      const i = oldest();
      if (!open && i >= 0 && (file.length > FIT - 5 || Math.random() < .25)) {
        m.say(`${NAMES[i]}'s page is copied to the disk in the background. Nobody was waiting for it.`);
        await writePage(i);
        return m.wait(700);
      }
      trx++;
      let a = Math.floor(Math.random() * 5);
      while (!mem[a].val) a = (a + 1) % 5;
      const b = (a + 1 + Math.floor(Math.random() * 4)) % 5;
      const n = Math.min(mem[a].val, 5 * (1 + Math.floor(Math.random() * 5)));
      open = { a, b, n, start: lsn + 1 };
      change(a, -n); look = { mem: a };
      m.say(`Transfer ${trx}: take ${n} from ${NAMES[a]}. The page changes in memory, and a note of the change goes to the log buffer.`);
      draw(); await m.wait(1700);
      if (Math.random() < .25) {
        m.say(`${NAMES[a]}'s page goes to disk before the transfer is finished. That is allowed, because its log goes first.`);
        await writePage(a); await m.wait(700);
      }
      change(b, n); look = { mem: b };
      m.say(`Transfer ${trx}: give ${n} to ${NAMES[b]}. It isn't committed yet.`);
      draw(); await m.wait(1700);
      append({ commit: true }); look = {};
      m.say(`Transfer ${trx} commits. Only the log has to reach the disk, and that is one short write.`);
      draw(350); await m.wait(450);
      await flushLog();
      open = null; checkpoint();
      draw(); await m.wait(1000);
    }

    function cut() {
      const lost = buf.length, off = sum(disk) - TOTAL;
      down = true; look = {}; mem = null; buf = []; open = null;
      draw(500);
      m.say(`Memory is gone${lost ? `, with ${lost} log record${lost > 1 ? "s" : ""} that had not reached the disk` : ""}. The data file ${off ? `is off by ${Math.abs(off)}` : "adds up this time, but may be out of date"}. The log knows what is missing.`);
    }

    async function restart() {
      busy = true;
      mem = disk.map(p => ({ ...p, first: 0 }));
      m.say("The pages are read back, just as the disk has them.");
      draw(); await m.wait(1500);
      for (const r of file) {
        look = { rec: r, mem: r.page };
        if (r.commit) m.say(`Transfer ${r.trx} committed.`);
        else {
          const p = mem[r.page], stale = r.lsn > p.lsn;
          if (stale) { p.val = r.val; p.lsn = r.lsn; p.first ||= r.lsn; }
          m.say(stale ? `Redo: ${NAMES[r.page]} = ${r.val}. The page is older than this record.` : `Redo: ${NAMES[r.page]}'s page already has this change. Skip it.`);
        }
        draw(400); await m.wait(1000);
      }
      const done = new Set(file.filter(r => r.commit).map(r => r.trx));
      for (const r of file.filter(r => !r.commit && !done.has(r.trx)).reverse()) {
        const p = mem[r.page];
        r.gone = true; look = { mem: r.page };
        p.val = r.old; p.lsn = ++lsn; p.first ||= lsn;
        m.say(`Undo: transfer ${r.trx} never committed, so ${NAMES[r.page]} goes back to ${r.old}.`);
        draw(500); await m.wait(1900);
      }
      mem.forEach((p, i) => { if (p.first) { disk[i] = { val: p.val, lsn: p.lsn }; p.first = 0; } });
      file = []; look = {}; down = busy = false;
      draw();
      m.say(`Recovered: ${sum(mem)} again. Every committed transfer is there, and no half-finished one.`);
      await m.wait(3200);
    }

    const power = m.instant(m.group("power"), "cut the power", () => {
      if (busy) return;
      if (down) { power.disabled = true; m.jobs.push(async () => { await restart(); power.textContent = "cut the power"; power.disabled = false; }); } else { m.restart(cut); power.textContent = "restart"; }
    }, "go");
    m.speed();
    m.say("Transfers run between five accounts. Each account has a page of its own.");
    draw(0);
    return step;
  },
});
