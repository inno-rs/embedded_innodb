// "Readers without a shared lock": the mutex of the transaction system, and the
// slots for open read views (src/read/read0read.rs, src/trx/trx0trx.rs).
"use strict";

/** Lets a figure have a second layout for narrow screens. */
function fits(f, wide, slim, redraw) {
  f.fig.classList.add("fits");
  let narrow = false;
  new ResizeObserver(() => {
    const is = f.fig.clientWidth < 600;
    if (is === narrow) return;
    narrow = is;
    f.stage.svg.setAttribute("viewBox", `0 0 ${(is ? slim : wide).join(" ")}`);
    redraw(is);
  }).observe(f.fig);
}

// -------------------------------------------------------------- 1. threads

machine("threads", {
  title: "Four threads, and one lock for all",
  alt: "Four crabs go through the steps of a transaction again and again: begin, view, read, commit, close, leave. At first, all steps but the reading need the one lock, and three crabs wait most of the time. With copied views and without numbers for readers, nobody waits.",
  h: 376,
  setup(m) {
    // A step with the lock takes 3 units of time, one without it 1, and reading 6.
    const STEPS = ["begin", "view", "read", "commit", "close", "leave"], END = 260;
    const ENGINES = [[0, "as it was"], [1, "copied views"], [2, "and late numbers"]];
    let engine = 0, writes = false, narrow = false, run, now = 0;

    /** Runs the threads, and returns what there is to see at each moment. */
    function simulate() {
      let holder = null, ended = 0, done = 0, waited = 0;
      const queue = [], frames = [];
      const crabs = [0, 1, 2, 3].map(i => ({ writer: writes && i === 0, at: 0, n: 0, last: -1, does: "", left: 0 }));
      const needs = c => {
        const step = STEPS[c.at], listed = engine < 2 || c.writer;
        if (step === "read") return false;
        if (step === "view") return engine === 0 || c.last !== ended;
        return step === "close" ? engine === 0 : listed;
      };
      const enter = c => {
        if (needs(c)) { c.does = "waits"; queue.push(c); }
        else { c.does = "free"; c.left = STEPS[c.at] === "read" ? 6 : 1; }
      };
      const leave = c => {
        if (STEPS[c.at] === "view") c.last = ended;
        if (STEPS[c.at] === "commit" && (engine < 2 || c.writer)) ended++;
        if (++c.at === STEPS.length) { c.at = 0; c.n++; done++; }
        enter(c);
      };
      crabs.forEach(enter);
      for (let t = 0; t < END; t++) {
        if (!holder && queue.length) { holder = queue.shift(); holder.does = "holds"; holder.left = 3; }
        waited += queue.length;
        frames.push({ crabs: crabs.map(c => ({ ...c, locks: needs(c) })), holder: holder && crabs.indexOf(holder) + 1, done, share: Math.round(100 * waited / (4 * (t + 1))) });
        for (const c of crabs) {
          if (c.does === "waits" || --c.left > 0) continue;
          if (c === holder) holder = null;
          leave(c);
        }
      }
      return frames;
    }

    const INK = { waits: C.dim, holds: C.yellow, free: C.violet };
    // Which steps can need the lock at all, for the padlocks at the top.
    const locked = i => i === 1 || i !== 2 && (engine === 0 || i !== 4) && (engine < 2 || writes);
    function draw(t, dur) {
      now = t;
      const s = run[t], X = i => narrow ? 34 + i * 58 : 172 + i * 88, Y = i => 164 + i * 58;
      m.draw([
        padlock("lock", 26, 38, { open: !s.holder, fill: s.holder ? C.yellow : C.dim }),
        text("ln", 48, 30, "the one lock", { size: 14 }),
        label("lh", 48, 48, s.holder ? `thread ${s.holder} has it` : "free", { fill: s.holder ? C.yellow : C.dim }),
        meter("done", narrow ? 206 : 480, 24, "rows read", s.done, { size: 24 }),
        meter("wait", narrow ? 282 : 590, 24, narrow ? "waiting" : "time spent waiting", s.share + " %", { size: 24, alert: s.share > 20 }),
        STEPS.map((name, i) => [
          label("s" + i, X(i), 88, name, { anchor: "middle", fill: C.light }),
          locked(i) && padlock("p" + i, X(i), 112, { k: .6, fill: C.lilac }),
        ]),
        s.crabs.map((c, i) => [
          line("track" + i, X(0), Y(i), X(5), Y(i), { stroke: C.edge, sw: 2 }),
          !narrow && text("tn" + i, 14, Y(i) + 4, c.writer ? "1, changes" : `thread ${i + 1}`, { size: 13, fill: c.writer ? C.yellow : C.light }),
          STEPS.map((_, j) => circle(`d${i}.${j}`, X(j), Y(i), 4, C.edge)),
          crab(`c${i}.${c.n}`, X(c.at), Y(i) - 3, { k: .9, fill: INK[c.does], sad: c.does === "waits", dur, from: { x: X(0), o: 0 }, to: { dur: 60 } }),
        ]),
      ], dur);
    }

    const sum = () => {
      const s = run.at(-1), all = `${s.done} rows read, and ${s.share} percent of the time spent waiting. `;
      return all + (writes
        ? ["Nobody can get past the lock, whether there are changes or not.", "Everyone who ends moves the counter, so the copies are seldom good.", "The readers wait only when thread 1 has ended something and they need a new view."][engine]
        : ["All steps but one need the lock, so only one crab can move most of the time.", "Closing a view is free now. But each end moves the counter, so a view can seldom be copied.", "The readers have needed the lock once, for their first view. Since then they have copied it."][engine]);
    };
    async function round() {
      m.say(["Four threads read rows, each in a transaction of its own. A padlock marks a step that can need the lock.",
        "The same with slots. A new view is a copy, if no transaction has ended since the last one of this thread.",
        "Now a transaction that only reads gets no number, and isn't in the list."][engine] + (writes ? " Thread 1 also makes changes." : ""));
      for (let t = 0; t < END; t++) {
        draw(t, 110);
        await m.wait(130);
      }
      m.say(sum());
      await m.wait(8000);
    }

    // With reduced motion nothing runs, so the end of the run is shown.
    const begin = () => { run = simulate(); draw(calm.matches ? END - 1 : 0, 0); if (calm.matches) m.say(sum()); };
    m.choose(m.group("the engine"), ENGINES, engine, v => m.restart(() => { engine = v; begin(); }));
    m.choose(m.group("changes"), [[false, "nobody"], [true, "thread 1"]], writes, v => m.restart(() => { writes = v; begin(); }));
    m.speed();
    begin();
    fits(m, [732, 376], [360, 376], is => { narrow = is; draw(now, 0); });
    return round;
  },
});

// ------------------------------------------------------- 2. copy and 3. race

/** The two places that hold what a view is made of: the list of transactions
 *  behind the one lock, and the slot of a thread. */
function places(s, narrow) {
  const w = narrow ? 170 : 318, x1 = narrow ? 4 : 14, x2 = narrow ? 186 : 400, H = 174;
  const box = (k, x, name, held) => [
    rect(k, x, 12, w, H, C.slot, { r: 8, stroke: held ? C.yellow : C.edge, sw: held ? 2.5 : 1 }),
    text(k + "n", x + 12, 38, name, { size: 14 }),
    padlock(k + "l", x + w - 22, 37, { k: .8, open: !held, fill: held ? C.yellow : C.dim }),
  ];
  const ids = (k, x, y, list, fill) => list.map((id, i) => chip(k + id, narrow ? x + 13 + i * 30 : x + 20 + i * 40, y, id, { w: narrow ? 26 : 34, h: 22, size: 13, fill }));
  const view = (k, y, v, fill) => v.hides.length ? [
    label(k + "h", x2 + 12, y + 4, "hides"),
    ids(k, x2 + 56, y, v.hides, fill),
  ] : label(k + "h", x2 + 12, y + 4, "sees 22", { fill: C.light });
  return [
    box("big", x1, "the one lock", s.big), box("slot", x2, narrow ? "the slot" : "the slot of this thread", s.small),
    label("al", x1 + 12, 66, "running"),
    s.active.length ? ids("a", x1 + 68, 62, s.active, C.yellow) : text("none", x1 + 74, 66, "nobody", { size: 13 }),
    s.next && [label("nl", x1 + 12, 100, "next number"), text("nv", x1 + 100, 101, s.next, { size: 15 })],
    label("el", x1 + 12, 140, "ended so far"), text("ev", x1 + 108, 142, s.ended, { size: 20, fill: s.look ? C.yellow : C.light }),
    s.last ? [
      label("vl", x2 + 12, 62, "last view"),
      s.last.from && !narrow && label("vf", x2 + w - 12, 90, `and from ${s.last.from} on`, { anchor: "end" }),
      s.last.from && narrow && label("vf", x2 + 12, 112, `and from ${s.last.from} on`),
      view("v", 86, s.last, C.lilac),
      label("vc", x2 + w - 12, 62, `made at ${s.last.at}`, { anchor: "end", fill: s.look ? C.yellow : C.light }),
    ] : label("vl", x2 + 12, 62, "no view yet"),
    line("cut", x2 + 12, 126, x2 + w - 12, 126, { stroke: C.edge, sw: 1 }),
    label("ol", x2 + 12, 144, s.open ? "open view" : "no open view"),
    s.open && view("o", 162, s.open, s.lit ? C.yellow : C.sheet),
    s.answer && text("answer", narrow ? 180 : 366, narrow ? 208 : 104, s.answer, { size: 18, anchor: "middle", fill: C.yellow }),
  ];
}

/** A story about these places, with a choice between several courses. */
function told(id, { plans, choice, start, draw, h, ...o }) {
  const keys = Object.keys(plans), states = {};
  for (const key of keys) {
    let last = start;
    states[key] = plans[key].map(([, st]) => last = { ...last, look: false, answer: null, ...st });
  }
  let key = keys[0], narrow = false;
  const steps = plans[key].map(([say]) => ({ say }));
  const f = story(id, { ...o, h, steps, hold: 4200, draw: (_, i) => [places(states[key][i], narrow), draw(states[key][i], narrow)] });
  fits(f, [732, h], [360, h], is => { narrow = is; f.redraw(0); });
  if (keys.length < 2) return;
  const row = f.group(choice);
  const mark = () => bs.forEach((b, i) => b.setAttribute("aria-pressed", keys[i] === key));
  const bs = keys.map(k => f.button(row, k, () => {
    key = k;
    plans[key].forEach(([say], i) => { steps[i].say = say; });
    mark();
    f.redraw();
  }));
  mark();
}

told("copy", {
  title: "When is the last view still good?", h: 262,
  alt: "On the left the list of running transactions and a counter of those that have ended. On the right the slot of a thread with its last view. As long as the counter hasn't moved, a new view is a copy. When transaction 22 ends, the counter moves and the next view is made from the list.",
  start: { active: [20, 22], next: 24, ended: 7, last: null, open: null, crab: "home" },
  draw: (s, narrow) => {
    const [x, y] = { home: [narrow ? 180 : 361, 232], big: [narrow ? 89 : 173, 216], slot: [narrow ? 271 : 559, 216] }[s.crab];
    return crab("me", x, y, { fill: s.big || s.small ? C.yellow : C.violet, k: 1 });
  },
  plans: { all: [
    ["Transactions 20 and 22 are running and have changed something. Seven others have ended so far. A reader comes, and its slot is still empty.", {}],
    ["So it needs the one lock. It writes down who is running, which number comes next, and that the counter shows 7. The slot keeps this view for later.",
      { big: true, crab: "big", last: { hides: [20, 22], from: 24, at: 7 }, open: { hides: [20, 22] }, lit: true }],
    ["The reader is done, and closes its view. That takes only the small lock of the slot. The last view stays there.",
      { big: false, small: true, crab: "slot", open: null, lit: false }],
    ["Meanwhile, transaction 24 has begun. The old view doesn't know it. But it hides everything from 24 on, so it hides 24 as well.",
      { small: false, crab: "home", active: [20, 22, 24], next: 25 }],
    ["The same thread opens its next view. The counter still shows 7, and the last view was made at 7. So a copy will do, and the one lock isn't touched.",
      { small: true, crab: "slot", look: true, answer: "7 = 7", open: { hides: [20, 22] }, lit: true }],
    ["The view is closed again. Then transaction 22 commits, and the counter moves to 8. From now on, new views must see what 22 has changed.",
      { small: false, crab: "home", active: [20, 24], ended: 8, open: null, lit: false }],
    ["The next view. The last one was made at 7, but the counter shows 8. A copy would hide 22, and that would be wrong.",
      { small: true, crab: "slot", look: true, answer: "7 ≠ 8" }],
    ["So the reader takes the one lock and makes a new view. It hides 20 and 24, and everything from 25 on. This one can be copied until the next transaction ends.",
      { small: false, big: true, crab: "big", last: { hides: [20, 24], from: 25, at: 8 }, open: { hides: [20, 24] }, lit: true }],
  ] },
});

{
  const old = { hides: [22], at: 7 };
  const first = "Transaction 22 has changed a row and hasn't ended yet. The version from before is in the undo log. The slot keeps a view from earlier. It hides 22.";
  told("race", {
    title: "Purge and a reader at the same slot", h: 330, choice: "who comes first",
    alt: "A reader wants to copy a view that hides transaction 22, and purge wants to remove the version from before 22. If the reader is first, purge finds its view and keeps the version. If purge is first, the reader sees that the counter has moved and makes a new view. If the reader compares before it locks the slot, it ends up without the version that it needs.",
    start: { active: [22], ended: 7, last: old, open: null, purge: "home", reader: "home", version: true },
    draw: (s, narrow) => {
      const mid = narrow ? 180 : 361, off = narrow ? 52 : 80;
      const at = (who, place) => ({
        home: [who === "purge" ? (narrow ? 34 : 70) : (narrow ? 326 : 652), 272],
        big: [narrow ? 89 : 173, 210], slot: [narrow ? 271 : 559, 210],
      })[place];
      const one = (who, held) => {
        const [x, y] = at(who, s[who]);
        return [
          crab(who, x, y, { fill: held ? C.yellow : C.violet, sad: s.lost && who === "reader" }),
          label(who + "n", x, y + 30, who, { anchor: "middle", fill: C.light }),
        ];
      };
      return [
        s.version && line("ptr", mid - off + 40, 274, mid + off - 42, 274, { stroke: C.lilac, sw: 2, head: true }),
        sheet("new", mid - off, 274, { w: 78, h: 58, top: "by 22", main: "120", state: s.active.length ? "new" : "clean", lit: s.reads === "new" }),
        s.version ? sheet("old", mid + off, 274, { w: 78, h: 58, top: "older", main: "90", state: "old", lit: s.reads === "old", to: { y: 330, o: 0 } })
          : [rect("gone", mid + off - 39, 245, 78, 58, null, { r: 3, stroke: C.edge, sw: 1.5, dash: "4 5" }), label("gonet", mid + off, 278, "removed", { anchor: "middle" })],
        label("newt", mid - off, 320, "in the page", { anchor: "middle" }), label("oldt", mid + off, 320, "undo log", { anchor: "middle" }),
        one("purge", s.purge !== "home"), one("reader", s.reader !== "home" && (s.small || s.big)),
        s.lost && cross("lost", mid + off, 252, { k: .8 }),
      ];
    },
    plans: {
      "the reader": [
        [first, {}],
        ["The reader locks its slot and looks at the counter. It shows 7, and the last view was made at 7. So a copy will do.",
          { small: true, reader: "slot", look: true, answer: "7 = 7" }],
        ["It puts its view into the slot, and only then unlocks it. This view hides 22, so the reader needs the version from before.",
          { small: false, reader: "home", open: old, lit: true }],
        ["Now 22 commits, and the counter moves to 8. That comes too late for this reader, and that is fine. Its view stays as it is.",
          { active: [], ended: 8, lit: false }],
        ["Purge has the one lock and looks into all slots. Here it finds a view that hides 22. So somebody still needs the old version.",
          { big: true, small: true, purge: "slot", lit: true }],
        ["Purge leaves the version where it is, and the reader finds it. When the view is closed, purge can remove it.",
          { big: false, small: false, purge: "home", lit: false, reads: "old" }],
      ],
      purge: [
        [first, {}],
        ["22 commits. It leaves the list, and the counter moves to 8. All new views must see its change.",
          { active: [], ended: 8 }],
        ["Purge has the one lock and looks into all slots. There is no open view in this one. The last view is only a model for copies, and purge doesn't mind it.",
          { big: true, small: true, purge: "slot" }],
        ["So nobody needs the version from before 22, and purge removes it. Now the reader comes. Its slot still has a view that would need this version.",
          { big: false, small: false, purge: "home", version: false }],
        ["The reader locks its slot and looks at the counter. It shows 8, but the view was made at 7. So it mustn't be copied.",
          { small: true, reader: "slot", look: true, answer: "7 ≠ 8" }],
        ["The reader takes the one lock and makes a new view. This one sees 22, so the version in the page is the right one. Nobody misses the old one.",
          { small: false, big: true, reader: "big", last: { hides: [], at: 8 }, open: { hides: [] }, lit: true, reads: "new" }],
      ],
      "the reader, but too early": [
        [first, {}],
        ["This reader breaks the rule. It compares before it has locked the slot. The counter shows 7, so it decides to take a copy.",
          { reader: "slot", look: true, answer: "7 = 7" }],
        ["Before it gets any further, 22 commits. The counter moves to 8. The reader has already looked, and doesn't notice.",
          { active: [], ended: 8 }],
        ["Purge has the one lock and looks into the slot. There is no open view, because the reader hasn't put its copy there yet.",
          { big: true, small: true, purge: "slot", reader: "home" }],
        ["So purge removes the version from before 22.",
          { big: false, small: false, purge: "home", version: false }],
        ["Now the reader puts its copy into the slot. It hides 22, so the reader looks for the version from before, and that is gone.",
          { small: true, reader: "slot", open: old, lit: true, lost: true }],
      ],
    },
  });
}
