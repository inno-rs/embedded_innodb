// "When the disk says no": one operation fails, then the next one, and so on.
"use strict";

machine("fail", {
  title: "One failure after the other",
  alt: "Eight operations of a commit and a checkpoint. One of them fails. Below stand the memory of the engine, what the system has in its cache, and what is really on the disk. In the end the power fails, and the row is there or lost.",
  h: 452,
  setup(m) {
    // What is written: the log of the row, the copy of its page, the page
    // itself and the checkpoint. Each is synced before the next one begins.
    const THINGS = ["log", "copy", "page", "checkpoint"], WHOLE = ["the log", "the copy of the page", "the page", "the checkpoint"];
    const X = i => 212 + i * 138, OPX = i => 57 + i * 88, CACHE = 236, DISK = 348;
    let retry = false, next = 0, run = 0, results = Array(8).fill(null), dice = 0;
    let s;
    const reset = i => { s = { bad: i, at: -1, cache: Array(4).fill(null), disk: Array(4).fill(false), told: "", engine: "", power: true, alive: true }; run++; };
    const thing = (id, k, x, y, o) => k === 2 ? sheet(id, x, y, { w: 62, h: 56, main: "row", size: 15, ...o })
      : k === 1 ? sheet(id, x, y, { w: 62, h: 56, top: "copy", main: "row", size: 14, ...o })
      : chip(id, x, y, k ? "checkpoint" : "row, commit", { w: 104, h: 32, fill: o.state === "new" ? C.yellow : C.sheet, ...o });

    function draw(dur = 550) {
      m.draw([
        Array.from({ length: 8 }, (_, i) => {
          const bad = i === s.bad, on = i === s.at, r = results[i];
          return [
            rect("op" + i, OPX(i) - 41, 34, 82, 42, on ? C.yellow : i < s.at ? C.board : C.slot, { r: 5, stroke: bad ? C.yellow : C.slot, sw: 2, dash: bad ? "4 5" : null }),
            text("opa" + i, OPX(i), 52, i % 2 ? "sync" : "write", { size: 12, anchor: "middle", fill: on ? C.ink : C.light }),
            text("opb" + i, OPX(i), 68, THINGS[i >> 1], { size: 12, anchor: "middle", fill: on ? C.ink : C.light }),
            text("opr" + i, OPX(i), 94, r ?? "", { size: 12, anchor: "middle", fill: r === "lost" ? C.yellow : C.dim }),
            bad && s.at >= i && cross("cross" + i, OPX(i) + 37, 36, { k: .7 }),
          ];
        }),
        label("l0", 16, 22, "one of these fails"),
        text("st", 716, 22, s.engine, { size: 13, anchor: "end", fill: C.yellow }),
        rect("mem", 128, 110, 590, 74, s.alive ? C.board : C.slot, { r: 6, stroke: C.edge, sw: 2 }),
        label("l1", 16, 142, "the engine"), label("l1b", 16, 159, "in memory"),
        s.alive && sheet("row", 350, 147, { w: 62, h: 52, main: "row", size: 15, state: s.disk[2] ? "clean" : "new" }),
        label("tl", 520, 140, "the client was told"),
        text("tv", 520, 164, s.told || "nothing yet", { size: 18, fill: s.told ? C.yellow : C.dim }),
        rect("cache", 128, 198, 590, 76, C.slot, { r: 8, o: s.power ? 1 : .35 }),
        label("l2", 16, 228, "what a read"), label("l2b", 16, 245, "gives you"),
        s.power && s.cache.map((c, k) => c && thing("c" + run + k, k, X(k), CACHE, { state: c === "dirty" ? "new" : "clean", from: { y: 147 } })),
        s.power && s.cache.map((c, k) => c === "fake" && text("q" + k, X(k) + (k % 3 ? 40 : 58), CACHE + 5, "?", { size: 18, fill: C.yellow })),
        shelf("disk", 128, 296, 590, 110, { at: s.at < 0 ? 690 : X(s.at >> 1), on: s.busy }),
        label("l3", 16, 342, "what is"), label("l3b", 16, 359, "really there"),
        s.disk.map((d, k) => d ? thing("d" + run + k, k, X(k), DISK, { from: { y: CACHE, o: 1 } })
          : rect("hole" + k, X(k) - (k % 3 ? 31 : 52), DISK - (k % 3 ? 28 : 16), k % 3 ? 62 : 104, k % 3 ? 56 : 32, null, { r: 4, stroke: C.edge, sw: 1, dash: "3 5" })),
        text("end", 366, 436, s.verdict ?? "", { size: 16, anchor: "middle", fill: s.verdict?.startsWith("The row is lost") ? C.yellow : C.light }),
      ], dur);
    }
    const tell = async (say, ms = 2600) => { m.say(say); draw(); await m.wait(ms); };

    async function op(i, quick) {
      const k = i >> 1, sync = i % 2;
      s.at = i;
      if (sync) { s.cache[k] = "clean"; s.disk[k] = s.busy = true; } else s.cache[k] = "dirty";
      draw(); await m.wait(quick ? 550 : 800);
      s.busy = false;
    }
    async function verdict(there, say) {
      s.verdict = there ? "The row is there." : s.told === "ok" ? "The row is lost, and the client was told ok." : "The row isn't there. Nobody was told that it would be.";
      results[s.bad] = there ? "there" : s.told === "ok" ? "lost" : "not there";
      await tell(say, 4200);
    }
    async function cut(say) {
      s.power = s.alive = false; s.engine = "no power"; s.at = -1; s.busy = false;
      await tell(say, 2300);
    }

    async function fail(i) {
      reset(i);
      const k = i >> 1, sync = i % 2 === 1;
      await tell(`This time ${sync ? "the sync" : "the write"} of ${WHOLE[k]} fails. It is operation ${i + 1} of 8.`, 1900);
      for (let j = 0; j < i; j++) {
        await op(j);
        if (j === 1) { s.told = "ok"; draw(); await m.wait(300); }
      }
      s.at = i;
      if (sync) s.cache[k] = "fake";
      s.engine = "error";
      await tell(sync ? `The sync of ${WHOLE[k]} reports an error. Reading still gives the new data, but it isn't on the disk.`
        : `The write of ${WHOLE[k]} reports an error. Nothing was written.`, 3000);

      if (retry) {
        if (!sync) {
          s.engine = "try again"; s.cache[k] = "dirty";
          await tell("The engine writes it again, and that works. For a write, a second try is honest.", 2400);
          s.engine = "";
        } else {
          s.engine = "sync again: ok";
          await tell("The engine syncs again. The system has nothing left to write, so it says “ok”.", 3000);
          s.engine = "";
        }
        if (i < 2) {
          if (!sync) await op(1);
          s.told = "ok";
          await tell("The client is told that the row is committed.", 1800);
        } else for (let j = i + 1; j < 8; j++) await op(j, true);
        // Recovery reads the log only from the last checkpoint on.
        if (i > 1) await tell("The checkpoint says that the log before it isn't needed any more.", 2000);
        await cut("The power fails. What was only in the cache is gone.");
        if (i === 1) return verdict(false, "The log was never on the disk, and nobody will ever know why the row is missing.");
        if (i === 5) return verdict(false, "The page on the disk is old, and recovery begins at the checkpoint, so it doesn't look at the log of this row.");
        if (i === 3) return verdict(true, "The copy is missing, but the page itself is whole. If the power had failed while the page was written, nothing could have repaired it.");
        if (i === 7) return verdict(true, "The checkpoint is missing, so recovery starts at the older one, and finds the log of the row. It works for as long as nobody writes over that log.");
        return verdict(true, "A write that is repeated does no harm. The next sync takes care of it.");
      }

      if (i < 2) {
        s.told = "error"; s.engine = "the log takes nothing more";
        await tell("The client gets an error, and so does every commit after this one, until the engine is started again.", 3200);
        await cut("The power fails. What was only in the cache is gone.");
        // Some of it may have made it.
        const there = sync && dice++ % 2 === 1;
        if (there) { s.disk[0] = true; draw(); }
        return verdict(there, there ? "The log did reach the disk, though the sync had failed. That is allowed: an error from a commit means “don't know”."
          : "That is allowed. A commit with an error isn't promised.");
      }
      s.engine = i < 6 ? "no more writes to data files" : "the log takes nothing more";
      await tell(i < 6 ? "From now on the engine writes to no data file, and the checkpoint stays where it was. So the log of the row is still needed, and still there."
        : "The older checkpoint is still valid, and so is the log behind it. The engine writes nothing more to the log.", 4000);
      s.alive = false; s.engine = "the process ends"; await tell("The process ends. The power is still on, so the cache is still there.", 2400);
      s.alive = true; s.engine = "recovery"; s.bad = i;
      await tell(k === 2 ? "The next start reads the page. It looks up to date, but it can come from the cache. So recovery writes it again all the same."
        : "The next start finds the log of the row behind the last checkpoint. It writes the page again, whatever the page looks like.", 3400);
      const old = s.at;
      for (const j of [2, 3, 4, 5, 6, 7]) await op(j, true);
      s.at = old;
      await cut("Now the power fails, too.");
      return verdict(true, "Everything that recovery wrote had been synced, so the row is there.");
    }

    const step = async () => { const i = next; next = (next + 1) % 8; await fail(i); };
    m.button(m.group("test"), "let the next one fail", step, "go");
    m.choose(m.group("after an error, the engine"), [[false, "stops writing"], [true, "tries again"]], retry, v => {
      m.restart(() => {
        retry = v; next = 0; results.fill(null); reset(0); draw(400);
        m.say(v ? "This engine tries again after an error. That sounds sensible." : "This engine never trusts a file again after an error.");
        m.jobs.push(() => m.wait(2000));
      });
    });
    m.instant(m.group("the worst one"), "sync of the page", () => {
      m.restart(() => { next = 5; m.jobs.push(step); });
    });
    m.speed();
    reset(0); draw(0);
    m.say("One row is committed, and a checkpoint writes its page. That takes eight operations, and each of them fails once.");
    return step;
  },
});
