// "When the power fails": what a disk still has of writes without a sync.
"use strict";

machine("power", {
  title: "Commits, and a disk that loses power",
  alt: "Five commits are written as stacks of four blocks. Synced stacks stand on the shelf and survive a power cut. The others are lost, torn or whole.",
  h: 416,
  setup(m) {
    const N = 5, X = i => 160 + i * 118, TOLD = 52, WRITTEN = 142, DISK = 292, B = 15;
    let sync = true, list = [], off = false, life = 0;

    // Recovery reads the log up to the first commit that isn't whole.
    const upTo = () => { let i = 0; while (i < list.length && list[i].left === 4) i++; return i; };

    function draw(dur = 600) {
      const good = upTo();
      m.draw([
        rect("dark", 14, 96, 704, 94, off ? C.well : C.board, { r: 8, stroke: off ? C.board : C.edge, sw: 2 }),
        label("l1", 24, TOLD - 6, "the client"), label("l1b", 24, TOLD + 12, "was told"),
        label("l2", 28, WRITTEN - 4, "written,"), label("l2b", 28, WRITTEN + 14, "not synced"),
        shelf("disk", 14, 216, 704, 138, { at: X(Math.max(0, list.length - 1)), on: list.some(c => c.busy) }),
        label("l3", 28, DISK - 26, "on the disk"),
        list.map((c, i) => {
          const verdict = !off ? "" : c.told ? (i < good ? "kept" : "promise broken") : i < good ? "survived too" : "never promised";
          return [
            c.told && chip("t" + c.id, X(i), TOLD, "ok " + (i + 1), { w: 62, h: 32, size: 14, fill: off && i >= good ? C.yellow : C.sheet, from: { y: WRITTEN } }),
            group("c" + c.id, X(i), off || c.synced ? DISK : WRITTEN, [
              Array.from({ length: 4 }, (_, b) => {
                const gone = off && b >= c.left;
                return rect(`c${c.id}b${b}`, -36, -34 + b * (B + 2), 72, B, gone ? C.slot : c.synced || off ? C.sheet : C.yellow, { r: 3, stroke: gone ? C.faint : null, sw: 1, dash: gone ? "3 4" : null });
              }),
            ], { from: { y: WRITTEN - 40 }, ease: "io" }),
            off && text("v" + c.id, X(i), 384, verdict, { size: 12, anchor: "middle", fill: verdict === "promise broken" ? C.yellow : C.light, delay: 500 }),
          ];
        }),
        off && text("cut", 366, 150, "no power", { size: 22, anchor: "middle", fill: C.dim }),
      ], dur);
    }

    async function cut() {
      if (off) return;
      if (!list.length) { m.say("Nothing has been written yet, so there is nothing to lose."); return m.wait(2000); }
      off = true;
      // Of each write without a sync, the first blocks may have made it.
      for (const c of list) { c.busy = false; if (!c.synced) c.left = Math.floor(Math.random() * 5); }
      const good = upTo(), told = list.filter(c => c.told).length, broken = Math.max(0, told - good);
      m.say(broken ? `The power fails. ${broken} confirmed ${broken > 1 ? "commits are" : "commit is"} gone. The check after the restart finds that, and prints the seed.`
        : sync ? "The power fails. Every confirmed commit is still there, so the check passes."
        : "The power fails, and by luck nothing that was promised is lost. The next seed won't be so kind.");
      draw(900); await m.wait(5200);
      off = false; list = []; draw(400); await m.wait(700);
    }

    async function commit() {
      if (list.length === N) return cut();
      const c = { id: ++life, left: 4 }, i = list.length + 1;
      // A step at which the power fails, or a button is pressed, ends this.
      list.push(c);
      m.say(`Commit ${i}: its log is written. The system says "done", but it is only in memory.`);
      draw(); await m.wait(1300);
      if (m.jobs.length) return;
      if (sync) {
        c.synced = c.busy = true;
        m.say(`Commit ${i}: fsync. Now its log is on the disk.`);
        draw(700); await m.wait(1200);
        c.busy = false;
        if (m.jobs.length) return draw();
      }
      c.told = true;
      m.say(sync ? `Commit ${i} is safe, and only now the client is told so.` : `Commit ${i}: the client is told "ok", though nothing was synced.`);
      draw(500); await m.wait(1100);
    }

    m.button(m.group("the plug"), "cut the power", cut, "go");
    m.choose(m.group("before a commit is confirmed"), [[true, "sync"], [false, "forget to sync"]], sync, v => {
      m.restart(() => {
        sync = v; off = false; list = [];
        m.say(v ? "The log is synced before a commit is confirmed." : "The sync is left out. Commits are quicker now.");
        draw(400); m.jobs.push(() => m.wait(1600));
      });
    });
    m.speed();
    m.say("An engine at work. Every commit writes four blocks of log.");
    draw(0);

    return async () => { if (list.length > 2 && Math.random() < .35) await cut(); else await commit(); };
  },
});
