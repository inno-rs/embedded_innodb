// "Without a redo log": the same work with and without a log, up to a
// shutdown or a crash (IN_USE_WITHOUT_LOG in src/srv/srv0engine.rs).
"use strict";

machine("run", {
  title: "With and without a log",
  alt: "Four pages in memory and in the data file, page 0 of the file, and the log. Without a log, page 0 has a mark while the engine runs. After a normal shutdown the file is complete and the mark is gone. After a crash the mark is still there, and the next start is refused.",
  h: 482,
  setup(m) {
    const N = 4, X = p => 226 + p * 132, MEM = 168, DISK = 336;
    let log = false, s, backup, busy, rounds = 0;
    const reset = () => {
      s = { up: true, refused: false, mem: [1, 1, 1, 1], disk: [1, 1, 1, 1], saved: [1, 1, 1, 1], lsn: 5000, start: 5000, stamp: log ? "5000" : "in use", rows: 4 };
      backup = { disk: [1, 1, 1, 1], lsn: 5000, rows: 4 };
      busy = null;
    };
    const dirty = p => s.up && s.mem[p] !== s.disk[p];
    const mark = () => s.stamp === "in use";

    function draw(dur = 420) {
      const n = Math.max(0, s.lsn - s.start), tip = Math.min(640, 200 + n * .5), logging = busy === "log";
      m.draw([
        meter("m1", 14, 20, "the engine", s.up ? `runs ${log ? "with" : "without"} a log` : s.refused ? "refuses to start" : "stopped", { size: 19, alert: s.refused }),
        meter("m2", 330, 20, "rows committed", s.rows, { size: 19 }),
        meter("m3", 520, 20, "a commit waits for", log ? "the log" : "nothing", { size: 19, alert: !log }),
        memory("mem", 14, 84, 704, 150, { dead: !s.up }),
        label("l1", 30, 110, "pages in memory"),
        s.up && s.mem.map((v, p) => sheet("p" + p, X(p), MEM, { w: 92, h: 76, top: `page ${p + 1}`, main: `${v}`, size: 24, state: dirty(p) ? "new" : "clean", to: { o: 0 } })),
        shelf("file", 14, 268, 704, 134, { at: busy === 0 ? 86 : busy > 0 ? X(busy - 1) : 692, on: typeof busy === "number" }),
        label("l2", 30, 290, "the data file"),
        sheet("d0", 86, DISK, { w: 100, h: 76, top: "page 0", main: s.stamp, size: 16, state: mark() ? "new" : "clean", lit: busy === 0 }),
        s.disk.map((v, p) => sheet("d" + (p + 1), X(p), DISK, { w: 92, h: 76, top: `page ${p + 1}`, main: `${v}`, size: 24, lit: busy === p + 1 })),
        label("l3", 14, 446, "the log"),
        log && s.up ? ribbon("log", 84, 442, 634, { tip, on: logging, flow: logging ? 150 : 22 })
          : [line("rest", 84, 442, 718, 442, { stroke: C.faint, sw: 2, dash: "4 6" }),
            text("restt", 401, 432, s.up || mark() ? "not written" : n ? "the log of the last run" : "begins where the pages are", { size: 12.5, anchor: "middle", fill: C.dim })],
      ], dur);
    }
    async function write(p) {
      busy = p + 1; s.disk[p] = s.mem[p]; draw(300); await m.wait(520); busy = null;
    }
    async function insert() {
      if (!s.up) { m.say("The engine doesn't run, so nobody can insert anything. Start it first."); await m.wait(1200); return; }
      const p = Math.floor(Math.random() * N);
      // `saved`: the pages with all commits, which is what the log can restore.
      const commit = () => { s.saved = [...s.mem]; s.lsn += 60; s.rows++; };
      s.mem[p]++;
      if (log) {
        busy = "log";
        m.say(`A row goes to page ${p + 1}, and its log to the disk. The commit waits for that.`);
        draw(300); await m.wait(1300); busy = null; commit();
      } else { commit(); m.say(`A row goes to page ${p + 1}, in memory. The commit is done, and nothing was written.`); }
      draw(300); await m.wait(log ? 400 : 900);
      // Now and then the flusher writes a page.
      const old = [0, 1, 2, 3].filter(dirty);
      if (old.length > 2) {
        const q = old[Math.floor(Math.random() * old.length)];
        m.say(`In the background, page ${q + 1} is written to the data file. The others have to wait.`);
        await write(q); draw(); await m.wait(700);
      }
    }
    async function shutdown() {
      if (!s.up) { m.say("The engine doesn't run."); await m.wait(1000); return; }
      m.say("A normal shutdown. First, all pages that have changed go to the data file.");
      draw(); await m.wait(900);
      for (let p = 0; p < N; p++) if (dirty(p)) await write(p);
      s.start = s.lsn;
      m.say(log ? "Everything is in the data file, so the log isn't needed any more. This is a checkpoint."
        : `Now the log files are set to begin again at ${s.lsn}, where the pages are.`);
      draw(); await m.wait(1700);
      busy = 0; s.stamp = `${s.lsn}`;
      m.say(log ? `Last, page 0 gets the position ${s.lsn}.` : `Last, page 0 gets the position ${s.lsn} in place of the mark. The files are complete.`);
      draw(); await m.wait(1700);
      busy = null; s.up = false; backup = { disk: [...s.disk], lsn: s.lsn, rows: s.rows };
      draw(); await m.wait(700);
    }
    const crash = () => {
      if (!s.up) { m.say("The engine doesn't run, so there is nothing in memory to lose."); return; }
      m.restart(() => {
        const lost = [0, 1, 2, 3].filter(dirty).length;
        s.up = false; busy = null;
        m.say(`The power is gone, and the memory with it. ${lost === 0 ? "Every page had been written." : lost === 1 ? "One page wasn't in the file yet." : `${lost} pages weren't in the file yet.`} ${log ? "But the log has every commit." : "And there is no log."}`);
        draw(); m.jobs.push(() => m.wait(2600));
      });
    };
    async function start() {
      if (s.up) { m.say("The engine is already running."); await m.wait(1000); return; }
      s.refused = false; busy = 0;
      m.say("The engine starts, and looks at page 0.");
      draw(); await m.wait(1500);
      busy = null;
      if (mark()) {
        s.refused = true;
        m.say("Page 0 still has the mark. So the engine ran without a log and never came to a shutdown. Some pages are old, some are new, and nobody knows which. The start fails with DB_CORRUPTION.");
        draw(); await m.wait(4200); return;
      }
      s.up = true;
      const old = s.lsn > s.start;
      s.mem = [...s.disk];
      if (old) {
        m.say("The log goes on after the last checkpoint, so there was a crash. Recovery repeats what the pages lack.");
        draw(); await m.wait(1800);
        s.mem = [...s.saved];
        draw(700); await m.wait(1800);
        if (!log) for (let p = 0; p < N; p++) if (dirty(p)) await write(p);
      }
      if (!log) {
        s.start = s.lsn; s.stamp = "in use"; busy = 0;
        m.say("Before anything is changed, page 0 gets the mark. It stays until a normal shutdown.");
        draw(); await m.wait(2000); busy = null;
      } else m.say(old ? "Every row is there again." : "The files are complete, so there is nothing to repair.");
      draw(); await m.wait(1300);
    }
    async function restore() {
      if (s.up) { m.say("The engine runs. A backup is only needed if a start is refused."); await m.wait(1400); return; }
      Object.assign(s, { disk: [...backup.disk], saved: [...backup.disk], lsn: backup.lsn, start: backup.lsn, stamp: `${backup.lsn}`, rows: backup.rows, refused: false });
      m.say("The files are replaced by a copy from the last normal shutdown. All rows since then are lost.");
      draw(); await m.wait(2400);
    }
    /** The other mode, by way of a shutdown and a start. */
    const change = v => m.restart(() => {
      busy = null;
      if (s.up) s.mem = [...s.saved];   // not a commit that was interrupted
      m.jobs.push(async () => {
        if (s.up && v !== log) await shutdown();
        log = v;
        draw();
        if (mark() || s.refused) { m.say("The last run left the mark on page 0. A log doesn't help with that now. Restore the backup first."); await m.wait(2500); } else if (!s.up) await start();
      });
    });
    m.choose(m.group("the log"), [[false, "off"], [true, "on"]], log, change);
    const row = m.group("the engine");
    m.button(row, "insert rows", async () => { for (let i = 0; i < 4; i++) await insert(); }, "go");
    m.button(row, "shut down", shutdown);
    m.instant(row, "cut the power", crash);
    m.button(row, "start", start);
    m.button(row, "restore the backup", restore);
    m.speed();
    reset();
    m.say("The engine runs without a log. The number on a page counts its rows, and yellow pages have changed.");
    draw(0);
    return async () => {
      if (s.refused) return restore();
      if (!s.up) return start();
      if (++rounds % 7) return insert();
      return rounds % 2 ? crash() : shutdown();
    };
  },
});
