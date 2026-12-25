// "A call that is given up": a call that is dropped at a step, and the task
// that takes it over (src/trx/trx0finish.rs).
"use strict";

machine("drop", {
  title: "Drop a call",
  alt: "A call has three or four steps, and your code polls it. When the call is dropped, a background task takes it over. It finishes an insert or a commit, and undoes a new table or an insert that would have to wait for a lock. The next call waits until the task is done.",
  h: 424,
  setup(m) {
    const INSERT = [["lock", "the table"], ["the row, in", "the table"], ["its entry in", "the first index"], ["its entry in", "the second index"]];
    const CALLS = {
      insert: { name: "insert a row", steps: INSERT },
      wait: { name: "insert a row", steps: INSERT, lock: 3, keep: 1 },
      create: { name: "create a table", steps: [["entries in", "the catalog"], ["a file for", "the table"], ["an empty tree", "in the file"]], keep: 0 },
      commit: { name: "commit", steps: [["mark it as", "committed"], ["release", "its locks"], ["write the log", "to the disk"]] },
    };
    const X = i => 104 + i * 175, Y = 166;
    let kind = "insert", s, rounds = 0;
    const reset = () => { s = { done: 0, at: -1, running: false, dropped: false, undo: false, blocked: false, next: null }; };

    function draw(dur = 420) {
      const c = CALLS[kind], commit = kind === "commit";
      const target = s.at >= 0 ? s.at : Math.max(0, s.done - 1);
      m.draw([
        chip("you", 104, 30, "your code", { w: 150, h: 34, size: 14, fill: s.dropped ? C.edge : C.sheet, ink: s.dropped ? C.lilac : C.ink }),
        text("ys", 194, 35, s.dropped ? "has dropped the call" : s.running ? "polls the call" : s.done ? "has the answer" : "calls the engine", { size: 13, fill: C.dim }),
        memory("mem", 14, 84, 704, 150),
        label("l1", 30, 110, `the call: ${c.name}`),
        c.steps.map(([a, b], i) => {
          const done = i < s.done, on = i === s.at;
          return [
            rect("b" + i, X(i) - 76, Y - 34, 152, 72, done ? C.yellow : C.slot, { r: 7, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1.5 }),
            text("t" + i, X(i), Y - 2, a, { size: 13.5, anchor: "middle", fill: done ? C.ink : C.light }),
            text("u" + i, X(i), Y + 17, b, { size: 13.5, anchor: "middle", fill: done ? C.ink : C.light }),
          ];
        }),
        s.blocked && padlock("k", X(s.at) + 60, Y - 30, { k: 1.4 }),
        s.running && !s.dropped && arrow("poll", 104, 50, X(target), Y - 42, { sw: 2.5, stroke: C.yellow }),
        rect("task", 28, 290, 208, 46, s.dropped && s.running ? C.violet : C.well, { r: 7, stroke: s.dropped && s.running ? C.violet : C.faint, sw: 1.5, dash: s.dropped && s.running ? null : "4 6" }),
        text("tt", 132, 318, "a background task", { size: 14, anchor: "middle", fill: s.dropped && s.running ? C.sheet : C.dim }),
        s.running && s.dropped && arrow("take", 132, 286, X(target), Y + 46, { sw: 2.5, stroke: s.undo ? C.lilac : C.yellow }),
        s.running && s.dropped && text("tw", 250, 318, s.undo ? "undoes the call" : "goes on with the call", { size: 13, fill: C.dim }),
        s.next && chip("next", 600, 313, commit ? "somebody else" : "the next call", { w: 180, h: 38, size: 14, fill: s.next === "waits" ? C.lilac : C.yellow, from: { y: 350 } }),
        meter("m1", 28, 372, "the answer", s.dropped ? "nobody hears it" : s.running ? "not yet" : s.done ? "ok" : "-", { size: 20 }),
        meter("m2", 280, 372, commit ? "the transaction" : "the changes", outcome(), { size: 20, alert: !s.running && s.done > 0 }),
        meter("m3", 510, 372, commit ? "somebody else" : "the next call", s.next || "-", { size: 20 }),
      ], dur);
    }
    function outcome() {
      if (kind === "commit") return s.done ? "is committed" : "is open";
      if (s.undo) return s.running ? "are taken back" : "none";
      return s.done === CALLS[kind].steps.length ? "all of them" : s.done ? "some of them" : "none yet";
    }
    /** Waits, but ends early if the call is dropped meanwhile. */
    async function pause(ms) {
      const was = s.dropped;
      for (let t = 0; t < ms && s.dropped === was; t += 60) await m.wait(60);
    }
    function drop() {
      if (!s.running || s.dropped) { m.say(s.running ? "The call is already dropped." : "No call is running at the moment. Start one first."); return; }
      s.dropped = true;
      m.say(s.blocked ? "Your code drops the call while it waits. A task takes it over, and it doesn't go on waiting."
        : "Your code drops the call. A background task takes it over, at the very point where it was.");
      draw();
    }
    /** Runs the chosen call. By itself, the figure drops it at step `at`. */
    async function run(at) {
      const c = CALLS[kind], n = c.steps.length;
      reset();
      m.say(`Your code calls: ${c.name}. Drop the call whenever you like.`);
      s.running = true; s.at = 0; draw();
      await pause(900);
      for (let i = 0; i < n; i++) {
        s.at = i; draw();
        if (i === at && !s.dropped) { await pause(700); if (!s.dropped) drop(); }
        if (i === c.lock) {
          s.blocked = true; draw();
          if (!s.dropped) {
            m.say("Another transaction has just inserted the same value into this unique index. So the insert has to wait until that one has ended.");
            await pause(6000);
          }
          if (s.dropped) { await m.wait(1300); break; }
          s.blocked = false;
          m.say("The other transaction was rolled back, so the insert can go on."); draw();
        } else if (!s.dropped) m.say(`Step ${i + 1}: ${c.steps[i].join(" ")}.`);
        await pause(1500);
        if (s.dropped) await m.wait(1100);
        s.done = i + 1; draw();
        if (s.dropped && !s.next && kind !== "commit") {
          await m.wait(700);
          s.next = "waits";
          m.say("Your code makes the next call in the same transaction. It has to wait until the task is done.");
          draw(); await m.wait(1500);
        }
      }
      if (s.dropped && c.keep !== undefined) {
        m.say(s.blocked ? "Here the insert would have to wait for another transaction. Nobody needs the result, so it gives up, and what it has done is taken back."
          : "The table is complete, but nobody has got the answer. So the task takes everything back, the last step first.");
        s.blocked = false; s.undo = true; s.next ??= "waits"; draw();
        await m.wait(2200);
        while (s.done > c.keep) { s.at = s.done - 1; s.done--; draw(); await m.wait(800); }
      }
      s.running = false; s.at = -1;
      if (!s.dropped) m.say("The call has ended, and your code has the answer. Try it again and drop it.");
      else {
        s.next = kind === "commit" ? "sees the rows" : "runs";
        m.say(kind === "commit" ? "The commit is finished, although nobody has waited for it. Everybody else sees the rows."
          : kind === "create" ? "There is no table and no file. The next call runs, and the transaction goes on as if nothing had been called."
            : kind === "wait" ? "The row is gone from the table and from the index. Only the lock on the table stays, until the transaction ends. Now the next call runs."
              : "The row is there, in the table and in both indexes. Now the next call runs, and sees it.");
      }
      draw(); await m.wait(4200);
    }
    m.choose(m.group("the call"), [["insert", "insert"], ["wait", "insert that waits"], ["create", "create table"], ["commit", "commit"]], kind,
      v => m.restart(() => { kind = v; reset(); draw(0); m.jobs.push(() => run()); }));
    m.instant(m.group("your code"), "drop the call", drop, "go");
    m.speed();
    reset();
    m.say("Your code calls the engine and waits. Drop the call at any step.");
    draw(0);
    // Without a reader, every second call is dropped.
    return () => run(++rounds % 2 ? 1 : undefined);
  },
});
