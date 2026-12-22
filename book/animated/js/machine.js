// The cover: a small engine that moves money between accounts, one account
// per page. The power can go at any moment; the sum must survive.
"use strict";

(() => {
  const NAMES = ["Ada", "Mira", "Ines", "Omar", "Theo"];
  const TOTAL = NAMES.length * 100;
  const PX = i => 40 + i * 132, PW = 116, SLOT = 63, RX = 40, FIT = 14;

  sim("machine", {
    title: "A storage engine you can switch off",
    alt: "Five pages in memory, a redo log and the same five pages on disk. Transfers change pages in memory and append to the log. After a power cut the log is replayed.",
    h: 452,
    setup(s) {
      let mem = NAMES.map(() => ({ val: 100, lsn: 0, first: 0 }));
      let disk = NAMES.map(() => ({ val: 100, lsn: 0 }));
      let buf = [], file = [];       // log records: in memory, on disk
      let lsn = 0, trx = 0, open = null;
      let down = false, playing = !calm.matches, near = true, turn = 0, look = null;

      const sum = ps => ps.reduce((a, p) => a + p.val, 0);
      const append = r => { r.lsn = ++lsn; r.trx = trx; buf.push(r); return r.lsn; };
      const flushLog = () => { file.push(...buf); buf = []; };

      function change(i, by) {
        const p = mem[i], old = p.val;
        p.val += by;
        p.lsn = append({ page: i, old, val: p.val });
        p.first ||= p.lsn;
      }
      function writePage(i) {
        flushLog();                  // the log always goes first
        disk[i] = { val: mem[i].val, lsn: mem[i].lsn };
        mem[i].first = 0;
        checkpoint();
      }
      // Forget log that no dirty page needs. The figure keeps old values in
      // the log, so it also keeps the records of the open transaction.
      function checkpoint() {
        const need = mem.filter(p => p.first).map(p => p.first);
        if (open) need.push(open.start);
        const min = Math.min(Infinity, ...need);
        file = file.filter(r => r.lsn >= min);
      }
      const oldest = () => mem.reduce((b, p, i) =>
        p.first && (b < 0 || p.first < mem[b].first) ? i : b, -1);

      function beat() {
        look = null;
        const i = oldest();
        if (file.length + buf.length > FIT - 4 && i >= 0 && !open) {
          writePage(i); look = { disk: i };
          return s.say(`The log is filling up, so ${NAMES[i]}'s page is written to the data file. Log that no page needs any more is dropped.`);
        }
        if (!open) {
          if (i >= 0 && Math.random() < .3) {
            writePage(i); look = { disk: i };
            return s.say(`${NAMES[i]}'s page is written to the data file in the background. Nobody was waiting for it.`);
          }
          trx++;
          let a = Math.floor(Math.random() * 5);
          while (!mem[a].val) a = (a + 1) % 5;
          const b = (a + 1 + Math.floor(Math.random() * 4)) % 5;
          const n = Math.min(mem[a].val, 5 * (1 + Math.floor(Math.random() * 5)));
          open = { a, b, n, step: 1, start: lsn + 1 };
          change(a, -n); look = { mem: a };
          return s.say(`Transaction ${trx} takes ${n} from ${NAMES[a]}. The change is made in memory and described in the log buffer.`);
        }
        if (open.step === 1) {
          if (file.length + buf.length < FIT - 3 && Math.random() < .25) {
            open.step = 1.5;
            writePage(open.a); look = { disk: open.a };
            return s.say(`${NAMES[open.a]}'s page is written before the transaction is finished. That is allowed, because its log was written first.`);
          }
        }
        if (open.step < 2) {
          open.step = 2;
          change(open.b, open.n); look = { mem: open.b };
          return s.say(`Transaction ${trx} gives ${open.n} to ${NAMES[open.b]}. It is not committed yet. This is a good time to cut the power.`);
        }
        append({ commit: true });
        flushLog();
        open = null;
        s.say(`Transaction ${trx} commits. Only the log has to reach the disk, and it is one short write.`);
      }

      function nodes() {
        const out = [
          rect("m", 20, 14, 920, 208, down ? "#141a5c" : C.deep, { r: 5 }),
          text("mt", 40, 44, "Memory", { size: 20, weight: 750 }),
          text("mp", 712, 100, down && !mem ? "" : "Accounts add up to", { size: 17, fill: C.quiet }),
          mem && text("ms", 712, 136, sum(mem), { size: 38, weight: 800, fill: sum(mem) === TOTAL ? C.paper : C.dirty }),
          text("bt", 40, 164, "Log buffer", { size: 15, fill: C.quiet }),
          rect("d", 20, 234, 920, 208, "#ffffff", { r: 5, o: .13 }),
          text("dt", 40, 426, "Disk", { size: 20, weight: 750 }),
          text("ft", 40, 262, "Log file", { size: 15, fill: C.quiet }),
          text("dp", 712, 352, "Accounts add up to", { size: 17, fill: C.quiet }),
          text("ds", 712, 388, sum(disk), { size: 38, weight: 800, fill: sum(disk) === TOTAL ? C.paper : C.dirty }),
          !mem && text("off", 480, 112, "No power, no memory", { size: 26, anchor: "middle", weight: 700, fill: C.faint }),
        ];
        NAMES.forEach((name, i) => {
          if (mem) {
            const p = mem[i];
            out.push(
              rect("p" + i, PX(i), 58, PW, 82, p.first ? C.dirty : C.paper,
                { stroke: look?.mem === i ? C.redo : C.deep, sw: look?.mem === i ? 5 : 0, to: { y: 76 } }),
              text("pn" + i, PX(i) + 12, 82, name, { fill: C.ink, size: 17 }),
              text("pv" + i, PX(i) + 12, 120, p.val, { fill: C.ink, size: 32, weight: 800 }));
          }
          const q = disk[i];
          out.push(
            rect("q" + i, PX(i), 320, PW, 82, C.paper, { stroke: look?.disk === i ? C.dirty : C.stage, sw: look?.disk === i ? 5 : 0 }),
            text("qn" + i, PX(i) + 12, 344, name, { fill: C.ink, size: 17 }),
            text("qv" + i, PX(i) + 12, 382, q.val, { fill: C.ink, size: 32, weight: 800 }));
          // A copy of the page falls from memory to disk.
          if (look?.disk === i && mem) {
            const fall = (dy, node) => ({ ...node, o: 0, dur: 1100, from: { y: 58 + dy, o: 1 } });
            out.push(
              fall(0, rect("fly" + lsn + i, PX(i), 320, PW, 82, C.dirty)),
              fall(24, text("flyn" + lsn + i, PX(i) + 12, 344, name, { fill: C.ink, size: 17 })),
              fall(62, text("flyv" + lsn + i, PX(i) + 12, 382, q.val, { fill: C.ink, size: 32, weight: 800 })));
          }
        });
        const at = r => RX + [...file, ...buf].indexOf(r) * SLOT;
        for (const r of [...file, ...buf]) {
          const inFile = file.includes(r), lit = look?.rec === r;
          out.push(box("r" + r.lsn, at(r), inFile ? 270 : 172, SLOT - 5, 32,
            lit ? C.paper : r.gone ? C.faint : C.redo,
            r.commit ? "commit" : `${NAMES[r.page]} ${r.val}`,
            { size: 14, from: { y: 130, x: at(r) }, ink: r.gone ? C.paper : C.ink }));
        }
        return out;
      }

      const mine = t => t === turn;
      async function loop() {
        const t = ++turn;
        while (mine(t) && playing && near && !down) {
          beat(); s.draw(nodes(), 700);
          await wait(2100);
        }
      }

      async function cut() {
        turn++; down = true; look = null;
        const lost = buf.length;
        mem = null; buf = []; open = null;
        s.draw(nodes(), 500);
        const off = sum(disk) - TOTAL;
        s.say(`The power is out. ${lost ? `${lost} log record${lost > 1 ? "s" : ""} had not reached the disk and ${lost > 1 ? "are" : "is"} lost.` : "The whole log had reached the disk."} ${off ? `The data file is wrong by ${Math.abs(off)}.` : "The data file adds up this time, but it may be out of date."}`);
        power.textContent = "Restart";
      }

      async function restart() {
        mem = disk.map(p => ({ ...p, first: 0 }));
        s.say("The pages are read back as the disk has them.");
        s.draw(nodes()); await s.wait(1600);
        for (const r of file) {
          look = { rec: r };
          if (!r.commit) {
            const p = mem[r.page], stale = r.lsn > p.lsn;
            look.mem = r.page;
            if (stale) { p.val = r.val; p.lsn = r.lsn; p.first ||= r.lsn; }
            s.say(stale ? `Redo: ${NAMES[r.page]}'s page is older than this record, so the change is made again.`
              : `Redo: ${NAMES[r.page]}'s page already has this change, so the record is skipped.`);
          } else s.say(`Transaction ${r.trx} committed.`);
          s.draw(nodes(), 450); await s.wait(1000);
        }
        const done = new Set(file.filter(r => r.commit).map(r => r.trx));
        for (const r of file.filter(r => !r.commit && !done.has(r.trx)).reverse()) {
          r.gone = true; look = { mem: r.page };
          mem[r.page].val = r.old; mem[r.page].lsn = ++lsn; mem[r.page].first ||= lsn;
          s.say(`Undo: transaction ${r.trx} never committed, so ${NAMES[r.page]} goes back to ${r.old}.`);
          s.draw(nodes(), 600); await s.wait(1900);
        }
        look = null;
        mem.forEach((p, i) => { if (p.first) { disk[i] = { val: p.val, lsn: p.lsn }; p.first = 0; } });
        file = [];
        down = false;
        power.textContent = "Cut the power";
        s.draw(nodes());
        s.say(`Recovered. The accounts add up to ${sum(mem)} again: every committed transfer is there, and no half-finished one.`);
        await s.wait(2600);
      }

      const power = s.button("Cut the power", async () => {
        if (!down) return cut();
        await restart();
        loop();
      }, { cls: "hot" });
      const pause = s.button(playing ? "Pause" : "Play", async () => {
        playing = !playing;
        pause.textContent = playing ? "Pause" : "Play";
        if (playing) loop(); else turn++;
      }, { cls: "plain", when: () => !down });
      s.button("One step", async () => {
        playing = false; turn++; pause.textContent = "Play";
        beat(); s.draw(nodes(), 700);
      }, { cls: "plain", when: () => !down });

      s.say("Transfers run between five accounts. Each account has a page of its own.");
      s.draw(nodes(), 0);
      // Only run while the figure is on screen.
      new IntersectionObserver(([e]) => {
        const was = near; near = e.isIntersecting;
        if (near && !was && playing && !down) loop();
      }).observe(document.getElementById("machine"));
      setTimeout(loop, 900);
    },
  });
})();
