// "Who writes the log": the way of a commit, as in Log::write_to
// (src/log/log0log.rs) and in log_write_up_to of 1.0.6.
"use strict";

machine("writers", {
  title: "The way of a commit",
  alt: "On the left, clients that commit. In the middle, a task and a thread for the disk, which are only woken if they are needed. Below, the log, where each piece shows how many commits one write has served.",
  h: 404,
  setup(m) {
    const CX = 84, CY = i => 112 + i * 48, TASK = [330, 136], DISK = [560, 136], LOG = 356, TIP = 600;
    let way = "now", n = 1, awake, waits, at, busy, done, writes, commits, woken;

    const reset = () => {
      awake = new Set(Array.from({ length: n }, (_, i) => "c" + i));
      waits = new Set(); at = null; busy = false; done = []; writes = 0; commits = 0; woken = 0;
    };
    const place = who => who === "task" ? TASK : who === "disk" ? DISK : [CX, CY(+who[1])];
    const person = (id, name, [x, y], w) => chip(id, x, y, name, { w, h: 34, size: 13,
      fill: awake.has(id) ? C.yellow : C.slot, ink: awake.has(id) ? C.ink : C.dim, ...(!awake.has(id) && { stroke: C.edge }) });

    function draw(dur = 450) {
      const helpers = way !== "c106";
      m.draw([
        meter("m1", 14, 20, "commits", commits, { size: 20 }),
        meter("m2", 200, 20, "writes", writes, { size: 20 }),
        meter("m3", 386, 20, "threads woken", woken, { size: 20 }),
        label("l1", 24, 88, n > 1 ? "clients" : "the client"),
        Array.from({ length: n }, (_, i) => [
          person("c" + i, "client " + (i + 1), [CX, CY(i)], 112),
          waits.has("c" + i) && label("w" + i, CX + 68, CY(i) + 4, "waits"),
        ]),
        helpers ? [person("task", "the task", TASK, 130), person("disk", "thread for the disk", DISK, 190)]
          : label("no", 445, 140, "1.0.6 needs nobody else", { anchor: "middle" }),
        label("l2", 24, 316, "the log"),
        ribbon("log", 14, LOG, 704, { tip: TIP, on: busy }),
        done.map((d, i) => chip("d" + d.no, TIP - 62 - (done.length - 1 - i) * 112, LOG, d.n === 1 ? "1 commit" : d.n + " commits",
          { w: 98, h: 26, ride: "log", from: { x: TIP }, fill: i === done.length - 1 && busy ? C.yellow : C.sheet })),
        at && circle("go", ...at, 8, C.pale, { stroke: C.well, sw: 3 }),
      ], dur);
    }
    /** `from` goes to sleep, and `to` is woken. */
    async function wake(from, to, say) {
      if (say) m.say(say);
      at = place(from); draw(150); await m.wait(200);
      at = place(to); draw(550); await m.wait(550);
      awake.delete(from); awake.add(to); woken++;
      draw(200); await m.wait(say ? 1100 : 500);
    }
    /** Clients that come while others write. They sleep until they are served. */
    function join(late) {
      for (const c of late) { awake.delete(c); waits.add(c); }
    }
    /** One write that serves `group`, by its first client or by the task. */
    async function write(group, late, byTask, say) {
      const [first, ...rest] = group;
      if (byTask) {
        if (awake.has(first)) await wake(first, "task", say);
        else {
          // It has been waiting since its client came.
          m.say(say);
          awake.add("task"); woken++; draw(300); await m.wait(1600);
        }
        waits.add(first);
        await wake("task", "disk", "The task may not wait for the disk, so it wakes a thread that may.");
      } else {
        const slept = group.filter(c => !awake.has(c));
        m.say(say);
        for (const c of slept) { awake.add(c); waits.delete(c); woken++; }
        draw(); await m.wait(slept.length ? 1800 : 1100);
        join(rest);
      }
      at = [TIP, LOG]; busy = true; writes++;
      done = [...done, { no: writes, n: group.length }].slice(-5);
      m.say(group.length > 1 ? `This write takes the log of all ${group.length} who wait.`
        : late.length ? `The log of client ${+first[1] + 1} is being written. Meanwhile, ${late.length} others want to commit, and have to wait.`
          : byTask ? "This thread writes the log." : "The client writes the log, and nobody has to be woken.");
      join(late);
      draw(500); await m.wait(late.length || group.length > 1 ? 2400 : 1400);
      busy = false; at = null; draw(200);
      if (byTask) await wake("disk", "task", "The log is written, and the thread tells the task.");
      // Everybody who sleeps has to be woken, but nobody who has written.
      const asleep = byTask ? group : rest;
      for (const c of asleep) { awake.add(c); waits.delete(c); woken++; }
      awake.delete("task");
      commits += group.length;
      m.say(byTask ? `The task tells ${group.length > 1 ? `all ${group.length} clients` : "the client"}. ${group.length > 1 ? "They were served" : "It was served"} by one write.`
        : rest.length ? `The write is done, and the ${rest.length} who slept are woken.` : "The commit is done.");
      draw(400); await m.wait(1700);
    }
    async function step() {
      const all = Array.from({ length: n }, (_, i) => "c" + i), byTask = way === "task" || way === "now" && n > 1;
      const say = way === "now" && n === 1 ? "The client is alone, so it goes to the log by itself."
        : way === "now" ? writes ? "The last write was for several clients, so client 1 leaves this one to a task."
          : "There are several clients, so client 1 leaves the write to a task."
          : byTask ? "The client doesn't write. It wakes the task and goes to sleep." : `Client 1 goes to the log by itself.`;
      await write(["c0"], all.slice(1), byTask, say);
      if (n > 1) {
        await write(all.slice(1), [], byTask, byTask ? "Now the next task has its turn. It writes for all who came in the meantime."
          : "Everybody who slept is woken. The first of them writes, and the others sleep again.");
      }
      await m.wait(500);
    }

    const change = act => m.restart(() => { act(); reset(); m.say("Everybody is awake, and about to commit."); draw(300); });
    m.choose(m.group("who writes"), [["c106", "1.0.6"], ["task", "always a task"], ["now", "this engine now"]], way, v => change(() => { way = v; }));
    m.choose(m.group("clients"), [[1, "1"], [4, "4"]], n, v => change(() => { n = v; }));
    m.speed();
    reset();
    m.say("Everybody is awake, and about to commit.");
    draw(0);
    return step;
  },
});

chart("speed", {
  title: "Transactions of one row",
  alt: "Transactions per second before and after the change, with a write or a sync at each commit.",
  source: RESULTS.logWriter,
  who: {
    before: { name: "this engine, always a task", fill: C.sheet, mark: "circle", hollow: true },
    after: { name: "the client, if it is alone", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "at each commit", options: [["2", "write (2)"], ["1", "write and sync (1)"]] }],
  view: table => ({ table, kind: "bars", title: "Transactions per second",
    say: table === "2" ? "With one client, there are more than four times as many as before. With more clients, there is no difference."
      : "The disk needs about a millisecond for the sync. One client gains a tenth." }),
});

chart("short", {
  title: "A commit that never waits before the write",
  alt: "Transactions per second with the ordinary commit, with the short one, and with InnoDB 1.0.6, with a write or a sync at each commit.",
  source: RESULTS.shortCommit,
  who: {
    before: { name: "the ordinary commit", fill: C.sheet, mark: "circle", hollow: true },
    after: { name: "tries it without waiting", fill: C.sheet, mark: "circle" },
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
  },
  pick: [{ name: "at each commit", options: [["2", "write (2)"], ["1", "write and sync (1)"]] }],
  view: table => ({ table, kind: "bars", title: "Transactions per second",
    say: table === "2" ? "One client commits about a fifth more. The ranges are wide because of a few single runs that were very slow."
      : "The disk decides, and all three are equally fast. The ranges are wide because of a few single runs that were very slow." }),
});
