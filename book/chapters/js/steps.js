// "Steps that never wait": the loop around a step, a split that runs on copies
// first, frames for two steps, and what happens after an error.
"use strict";

/** A page that stays in the pool without a latch: a pin in its corner. */
const pin = (id, x, y) => group(id, x, y, [
  line(id + ".n", 0, 3, 0, 15, { stroke: C.ink, sw: 2.5 }),
  circle(id + ".h", 0, 0, 8, C.lilac, { stroke: C.ink, sw: 2.5 }),
], { from: { y: y - 26 }, ease: "drop" });

// ------------------------------------------------------------- the loop

machine("step", {
  title: "A step and its loop",
  alt: "A step goes down a tree of three pages and latches each of them. If a page, a latch or room in the log is missing, it stops and gives all latches back. The loop waits, keeps the page pinned, and the step begins again.",
  h: 452,
  setup(m) {
    const PAGES = [["page 3", "root"], ["page 8", "inner"], ["page 21", "leaf"]];
    const X = i => 92 + i * 142, Y = 128;
    let kind = "page", s;
    const reset = () => {
      s = { tries: 0, there: [true, kind !== "two", kind !== "page" && kind !== "two"], other: kind === "latch", room: kind !== "log",
        latched: [], pinned: [], changed: false, stop: "", waits: false, reads: -1, inStep: false };
    };

    function draw(dur = 420) {
      m.draw([
        memory("pool", 14, 44, 452, 160),
        label("pl", 30, 34, "the buffer pool"),
        PAGES.map(([name, what], i) => s.there[i]
          ? sheet("p" + i, X(i), Y, { w: 98, h: 84, top: name, main: what, size: 16, state: s.changed && i === 2 ? "new" : "clean", from: { y: 380 } })
          : rect("no" + i, X(i) - 49, Y - 42, 98, 84, null, { stroke: C.edge, sw: 1.5, dash: "4 6" })),
        PAGES.map((_, i) => s.latched.includes(i) && padlock("k" + i, X(i) + 36, Y + 32, { fill: i === 2 ? C.yellow : C.lilac, k: 1.25 })),
        PAGES.map((_, i) => s.pinned.includes(i) && pin("n" + i, X(i) - 32, Y - 48)),
        s.other && [
          padlock("ok", X(2) + 36, Y + 32, { fill: C.yellow, k: 1.25 }),
          text("ot", 464, 226, "somebody else has it", { size: 12, anchor: "end", fill: C.yellow }),
        ],

        rect("step", 492, 44, 226, 74, s.inStep ? C.yellow : C.slot, { r: 8, stroke: s.inStep ? C.yellow : C.edge, sw: 1.5 }),
        text("st", 605, 76, "the step", { size: 16, anchor: "middle", fill: s.inStep ? C.ink : C.dim }),
        text("su", 605, 98, s.inStep ? "never waits" : "isn't running", { size: 12.5, anchor: "middle", fill: s.inStep ? C.ink : C.dim }),
        rect("loop", 492, 150, 226, 74, s.waits ? C.violet : C.slot, { r: 8, stroke: s.waits ? C.violet : C.edge, sw: 1.5, dash: s.waits ? "5 6" : null }),
        text("lt", 605, 182, "the loop", { size: 16, anchor: "middle", fill: s.waits ? C.sheet : C.dim }),
        text("lu", 605, 204, s.waits ? "waits" : s.inStep ? "has called the step" : "is ready", { size: 12.5, anchor: "middle", fill: s.waits ? C.sheet : C.dim }),
        s.stop && chip("stop", 605, 134, s.stop, { w: 190, h: 30, size: 13, fill: C.pale, stroke: C.ink, from: { y: 96 } }),

        label("fl", 30, 264, "the data file"),
        shelf("file", 14, 274, 452, 88, { at: s.reads >= 0 ? X(s.reads) : 440, on: s.reads >= 0 }),
        PAGES.map(([name], i) => chip("f" + i, X(i), 312, name, { w: 86, h: 36, size: 12.5, fill: s.there[i] ? C.edge : C.lilac, ink: s.there[i] ? C.light : C.ink })),
        label("ll", 508, 264, "the log"),
        rect("log", 492, 274, 226, 88, C.slot, { r: 8 }),
        rect("lf", 508, 296, s.room ? 96 : 194, 28, C.violet, { r: 4 }),
        rect("lr", 604, 296, s.room && (s.inStep || s.changed) ? 40 : 0, 28, C.yellow, { r: 4 }),
        rect("lo", 508, 296, 194, 28, null, { r: 4, stroke: C.edge, sw: 1.5 }),
        label("lz", 508, 348, !s.room ? "full" : s.inStep || s.changed ? "room for this step" : "has room"),

        meter("m1", 30, 394, "tries", s.tries),
        meter("m2", 150, 394, "latches of this step", s.latched.length),
        meter("m3", 350, 394, "pinned pages", s.pinned.length),
        meter("m4", 508, 394, "changes", s.changed ? "done" : "none", { alert: s.changed }),
      ], dur);
    }

    /** One try. Returns what is missing. */
    async function attempt() {
      s.tries++; s.inStep = true; s.stop = "";
      m.say(s.tries === 1 ? "The loop calls the step. It takes what it needs, if it is there." : "The step begins again, from its start.");
      draw(); await m.wait(1500);
      if (!s.room) return ["LogRoom", -1];
      for (let i = 0; i < 3; i++) {
        if (!s.there[i]) return [`Page(${PAGES[i][0].slice(5)})`, i];
        if (i === 2 && s.other) return ["PageLatch(21)", i];
        s.latched = [...s.latched, i];
        draw(); await m.wait(750);
      }
      return null;
    }
    async function step() {
      reset(); draw(); await m.wait(900);
      for (let missing; (missing = await attempt());) {
        const [name, i] = missing;
        s.stop = name;
        m.say(name === "LogRoom" ? "There is no room in the log, so it stops before it takes a single latch."
          : name === "PageLatch(21)" ? "Somebody else has the leaf latched. The step doesn't wait. It says what it needs."
            : `Page ${PAGES[i][0].slice(5)} isn't in memory. The step doesn't wait. It says what it needs.`);
        draw(); await m.wait(2600);
        s.inStep = false; s.latched = []; s.waits = true;
        m.say("Nothing has changed yet, so the step simply ends. All its latches are free, and others can use these pages. Now the loop waits.");
        draw(); await m.wait(2600);
        if (name === "LogRoom") { s.room = true; m.say("Old pages were written, and the log has room again."); }
        else if (name === "PageLatch(21)") { s.other = false; s.pinned = [...s.pinned, i]; m.say("The latch is free. The loop doesn't keep it, but it keeps the page in memory with a pin."); }
        else {
          s.reads = i; draw(); await m.wait(1300);
          s.there = s.there.map((t, j) => t || j === i); s.pinned = [...s.pinned, i]; s.reads = -1;
          m.say("The page is here. A pin keeps it in memory until the next try has ended. Everybody else may use it.");
        }
        draw(); await m.wait(2600);
        s.waits = false; s.stop = "";
      }
      m.say("Now it has everything. From here on nothing can be missing, so it makes its first change.");
      s.changed = true; draw(); await m.wait(2600);
      s.inStep = false; s.latched = []; s.pinned = [];
      m.say(s.tries === 1 ? "Done at the first try. The latches are given back."
        : `Done at try ${s.tries}. The latches and the pins are given back.`);
      draw(); await m.wait(3200);
    }
    m.choose(m.group("what is missing"), [["none", "nothing"], ["page", "a page"], ["two", "two pages"], ["latch", "a latch"], ["log", "room in the log"]], kind,
      v => m.restart(() => { kind = v; reset(); draw(0); m.jobs.push(step); }));
    m.speed();
    reset();
    m.say("A step wants to change a row in the leaf.");
    draw(0);
    return step;
  },
});

// ---------------------------------------------------------- the copies

{
  const PAGES = [["page 5", "8 11", "8 9 11"], ["page 8", "a b c d", "a b"], ["page 11", "e f", "e f"], ["page 0", "9 free", "9 taken"], ["page 9", "", "c d x"], ["page 1", "8 full", "8 half"]];
  const WHAT = ["the page above", "the full leaf", "its neighbour", "free pages", "the new page", "the bitmap"];
  const X = i => 72 + i * 118, UP = 116, LOW = 302;
  story("copies-first", {
    title: "A split on copies",
    alt: "The lower row has the pages of a secondary index, the upper row copies of them. The split runs on the copies first, stops because page 0 is missing, begins again, latches the new page and the bitmap page, and then runs on the pages themselves.",
    h: 408,
    steps: [
      { st: { there: [0, 1, 2, 5], latch: [], copy: [], done: [], real: [], light: -1, want: false },
        say: "Page 8 is full, and the row x has to go into it. This is a secondary index with the whole tree latched. Which pages will the split need?" },
      { st: { latch: [0, 1, 2] }, say: "The step begins with the pages that it knows: the full leaf, its neighbour and the page above. It latches them." },
      { st: { want: true }, say: "From here on it works only on copies. A split needs a new page, so it begins with page 0, which knows the free ones. But page 0 isn't in memory." },
      { st: { want: false, latch: [], light: 3 }, say: "So it stops, and gives its latches back. If it had made copies already, they would simply be thrown away. The loop reads page 0." },
      { st: { there: [0, 1, 2, 3, 5], light: -1, latch: [0, 1, 2, 3], copy: [0, 1, 2, 3] }, say: "The step begins again. Now page 0 is there. The step latches it, too, and copies all four pages. Page 0 says that page 9 is free." },
      { st: { copy: [0, 1, 2, 3, 4], done: [0, 1, 2, 3, 4] }, say: "On the copies, page 9 is taken, c, d and x move there, and the page above gets a pointer to it. Now the step knows every page that the split needs." },
      { st: { there: [0, 1, 2, 3, 4, 5], latch: [0, 1, 2, 3, 4] }, say: "The run on copies ends by latching the new page in the pool. Until now it was only a number. If two were needed, both would get their frames together." },
      { st: { latch: [0, 1, 2, 3, 4, 5] }, say: "The bitmap page for the insert buffer comes last. The copies had left it out, because its number follows from those of the leaves." },
      { st: { copy: [], done: [] }, say: "The copies have done their work, and are thrown away. Nothing has changed so far, and everything is latched." },
      { st: { real: [0, 1, 2, 3, 4, 5] }, say: "Now the same split runs on the pages themselves. It takes the same path and finds every page, so it can't stop any more." },
      { st: { latch: [] }, say: "The whole split goes into the log as one group, and the latches are given back. Page 11 has changed as well, because page 9 is its left neighbour now." },
    ],
    draw(s) {
      return [
        rect("top", 10, 34, 712, 142, null, { r: 10, stroke: C.edge, sw: 1.5, dash: "5 7" }),
        label("tl", 22, 25, "copies, which only this step can see"),
        s.copy.map(i => {
          const [name, before, after] = PAGES[i], done = s.done.includes(i);
          return sheet("c" + i, X(i), UP, { w: 100, h: 84, top: name, main: done ? after : before, size: 13.5, state: done ? "new" : "clean",
            from: { y: i === 4 ? UP - 40 : LOW, o: .4 }, to: { y: UP - 60, dur: 500 } });
        }),
        memory("pool", 10, 224, 712, 146),
        label("pl", 22, 214, "the pages in the buffer pool"),
        PAGES.map(([name, before, after], i) => {
          if (!s.there.includes(i)) return [
            rect("no" + i, X(i) - 50, LOW - 42, 100, 84, null, { stroke: s.light === i || s.want && i === 3 ? C.yellow : C.edge, sw: 1.5, dash: "4 6" }),
            s.light === i && light("li", X(i), LOW, true),
          ];
          const real = s.real.includes(i);
          return sheet("p" + i, X(i), LOW, { w: 100, h: 84, top: name, main: real ? after : before, size: 13.5, state: real ? "new" : i === 4 ? "ghost" : "clean" });
        }),
        s.latch.map(i => padlock("k" + i, X(i) + 38, LOW + 34, { k: 1.15 })),
        WHAT.map((w, i) => label("w" + i, X(i), 392, w, { anchor: "middle", size: 11.5 })),
      ];
    },
  });
}

// ---------------------------------------------------------- the frames

machine("frames", {
  title: "Frames for two steps",
  alt: "Four frames are free, and two steps need three each. If they take them one by one, each has two and waits for the other for ever. If a step gets all or none, the first one takes three, and the second waits without any until they are free again.",
  h: 376,
  setup(m) {
    const F = i => 306 + (i % 2) * 120, G = i => 118 + (i >> 1) * 92;
    let all = true, own, state;
    const reset = () => { own = [null, null, null, null]; state = ["", ""]; };
    const has = w => own.flatMap((o, i) => o === w ? [i] : []);
    const SEAT = (w, k) => [w ? 626 : 106, 118 + k * 62];

    function draw(dur = 500) {
      m.draw([
        memory("pool", 186, 54, 360, 212),
        label("pl", 200, 44, "free frames"),
        own.map((_, i) => rect("hole" + i, F(i) - 44, G(i) - 26, 88, 52, C.slot, { r: 5, stroke: C.edge, sw: 1.5, dash: "4 6" })),
        [0, 1].map(w => [
          text("n" + w, SEAT(w, 0)[0], 40, w ? "step B" : "step A", { size: 16, anchor: "middle" }),
          text("s" + w, SEAT(w, 0)[0], 60, state[w] || "needs three frames", { size: 12, anchor: "middle", fill: state[w] === "waits" ? C.yellow : C.dim }),
          [0, 1, 2].map(k => rect(`seat${w}${k}`, SEAT(w, k)[0] - 44, SEAT(w, k)[1] - 26, 88, 52, null, { r: 5, stroke: state[w] === "waits" ? C.dim : C.edge, sw: 1.5, dash: "4 6" })),
        ]),
        own.map((o, i) => {
          const [x, y] = o === null ? [F(i), G(i)] : SEAT(o, has(o).indexOf(i));
          const used = o !== null && state[o] === "creates its pages";
          return chip("f" + i, x, y, used ? "new page" : "frame", { w: 88, h: 52, size: 13, fill: used ? C.yellow : C.lilac });
        }),
        meter("m0", 40, 306, "A has", `${has(0).length} of 3`),
        meter("m1", 320, 306, "free", has(null).length),
        meter("m2", 560, 306, "B has", `${has(1).length} of 3`),
      ], dur);
    }
    const take = w => { const i = own.indexOf(null); if (i < 0) return false; own[i] = w; return true; };

    async function oneByOne() {
      m.say("Each step takes a frame whenever it needs the next one.");
      draw(); await m.wait(1800);
      for (let i = 0; i < 4; i++) { take(i % 2); draw(); await m.wait(800); }
      state = ["waits", "waits"];
      m.say("Each has two frames and needs one more. A waits for B, and B waits for A. Neither gives anything back, so this never ends.");
      draw(); await m.wait(7000);
    }
    async function allOrNone() {
      m.say("Each step asks for all its frames at once.");
      draw(); await m.wait(1800);
      for (let i = 0; i < 3; i++) take(0);
      m.say("There are three for A.");
      draw(); await m.wait(1700);
      state = ["creates its pages", "waits"];
      m.say("B finds only one. It doesn't take it, stops, and says that it needs three. A has all that it needs, so it gets to its end.");
      draw(); await m.wait(4600);
      own = [null, null, null, null]; state[0] = "is done";
      m.say("A is done and its latches are free. Its pages can be written and evicted, and then their frames are free again.");
      draw(); await m.wait(3000);
      for (let i = 0; i < 3; i++) take(1);
      m.say("Now three are free, and the loop hands them to B together.");
      state[1] = "begins again"; draw(); await m.wait(1700);
      state[1] = "creates its pages"; draw(); await m.wait(3400);
    }
    async function step() {
      reset(); draw(); await m.wait(700);
      await (all ? allOrNone() : oneByOne());
    }
    m.choose(m.group("a step gets"), [[false, "one frame at a time"], [true, "all or none"]], all,
      v => m.restart(() => { all = v; reset(); draw(0); m.jobs.push(step); }));
    m.speed();
    reset();
    m.say("Two steps need three frames each, and four are free.");
    draw(0);
    return step;
  },
});

// ------------------------------------------------------ the safety net

machine("fails", {
  title: "Something goes wrong in a step",
  alt: "A step latches pages, changes them and hands its changes to the log. An error before the first change goes to the statement. An error after it stops the engine, and the log gets nothing. A longer file may stay, although the statement fails.",
  h: 400,
  setup(m) {
    const SPLIT = [["latch", "page 8"], ["latch", "page 9"], ["change", "page 8"], ["change", "page 9"]];
    const CASES = {
      none: { steps: SPLIT, at: 9 },
      before: { steps: SPLIT, at: 1 },
      after: { steps: SPLIT, at: 3 },
      stays: { steps: [["latch", "page 0"], ["make the", "file longer"], ["find room", "for the row"]], at: 2, whole: true },
    };
    const X = i => 98 + i * 178;
    let kind = "before", done, at, end;
    const reset = () => { done = 0; at = -1; end = ""; };
    const changes = i => CASES[kind].steps[i][0] !== "latch" && CASES[kind].steps[i][0] !== "find room";

    function draw(dur = 420) {
      const c = CASES[kind], halted = end === "halt";
      const n = c.steps.filter((_, i) => i < done && changes(i)).length;
      m.draw([
        memory("mem", 14, 42, 704, 142, { dead: halted }),
        label("ml", 28, 32, halted ? "the step, in memory. The engine has stopped" : "the step, in memory"),
        c.steps.map(([a, b], i) => {
          const d = i < done, on = i === at, ch = d && changes(i);
          return [
            rect("b" + i, X(i) - 78, 70, 156, 76, ch ? (halted ? C.amber : C.yellow) : d ? C.lilac : C.slot, { r: 7, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1.5 }),
            text("t" + i, X(i), 103, a, { size: 13.5, anchor: "middle", fill: d ? C.ink : C.light }),
            text("u" + i, X(i), 123, b, { size: 13.5, anchor: "middle", fill: d ? C.ink : C.light }),
            on && end && i === c.at && cross("x", X(i) + 62, 74),
          ];
        }),
        label("rl", 28, 222, "the log"),
        ribbon("log", 14, 262, 704, { tip: end === "ok" || end === "keep" ? 400 : 250, on: end === "ok" || end === "keep" }),
        [0, 1].map(i => chip("old" + i, 96 + i * 72, 262, "before", { w: 62, fill: C.old, ride: "log" })),
        (end === "ok" || end === "keep") && c.steps.map((_, i) => changes(i) && chip("rec" + i, 270 + (i % 2) * 76, 262, c.steps[i][1], { w: 70, size: 9.5, ride: "log", from: { x: X(i), y: 108 } })),
        meter("m1", 28, 326, "changes in memory", n, { alert: n > 0 && end !== "ok" && end !== "keep" }),
        meter("m2", 260, 326, "the statement", { ok: "goes on", error: "fails", keep: "fails", halt: "fails" }[end] || "runs", { size: 22 }),
        meter("m3", 470, 326, "the engine", halted ? "stops" : "runs", { size: 22, alert: halted }),
      ], dur);
    }
    async function step() {
      const c = CASES[kind];
      reset(); m.say(kind === "stays" ? "The file is full, and a row needs a new page." : "A step latches what it needs, and then makes its changes."); draw(); await m.wait(1600);
      for (let i = 0; i < c.steps.length; i++) {
        at = i; draw(); await m.wait(900);
        if (i === c.at) {
          end = kind === "before" ? "error" : kind === "after" ? "halt" : "keep";
          m.say({
            before: "Page 9 can't be read. Nothing has changed yet, so the statement gets the error, and everybody else goes on.",
            after: "Page 9 turns out to be damaged, but page 8 has changed already. The engine stops. The log gets nothing of this, so the next start finds page 8 as it was.",
            stays: "The disk is full, so the file has grown too little. The statement fails. But a longer file is right in itself, and the code has said so. It stays, and the engine goes on.",
          }[kind]);
          draw(); await m.wait(6800);
          return;
        }
        done = i + 1; draw(); await m.wait(800);
      }
      at = -1; end = "ok";
      m.say("Everything went well. The log gets all changes of the step as one group.");
      draw(); await m.wait(4200);
    }
    m.choose(m.group("an error comes"), [["none", "not at all"], ["before", "before the first change"], ["after", "after it"], ["stays", "after a change that may stay"]], kind,
      v => m.restart(() => { kind = v; reset(); draw(0); m.jobs.push(step); }));
    m.speed();
    reset();
    m.say("Choose when something goes wrong.");
    draw(0);
    return step;
  },
});
