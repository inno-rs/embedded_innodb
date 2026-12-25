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
                return rect(`c${c.id}b${b}`, -36, -34 + b * (B + 2), 72, B, gone ? C.slot : c.synced || off ? C.sheet : C.yellow, { r: 3, stroke: gone ? C.edge : null, sw: 1, dash: gone ? "3 4" : null });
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

// The number of a dropped table comes back while the log still names it. It
// takes two power cuts, and the fix changes only the number of the new file.
(() => {
  const f = frame("twice", {
    title: "One number, two tables",
    alt: "Memory with the highest file number, the log since the last checkpoint, and the data files. A table is dropped, the power fails, a new table is created, and the power fails again. If the new file has the number of the old one, the log changes the wrong file.",
    h: 404,
  });
  const LOG = 186, FILES = 334, OLD = 150, NEW = 340, SLOT = i => 190 + i * 130;
  const off = { engine: "no power", high: null };

  /** What there is after each step. `n` is the number of the new file. */
  const steps = fix => {
    const n = fix ? 8 : 7;
    return [
      { say: "This table is the newest one, so its file has the highest number, 7. It has row 1. A checkpoint is just done, so the log before it isn't needed any more.",
        engine: "running", high: 7, old: "row 1", log: [] },
      { say: "Row 2 is inserted and committed. The log has it, and the page can be written later.",
        log: ["fresh"] },
      { say: "The table is dropped, and its file is deleted. The log still names file 7. That does no harm, because there is no such file any more.",
        old: null, log: ["rest"] },
      { say: "The power fails for the first time.", ...off },
      { say: "The start reads the log from the checkpoint on. There is no file 7, so row 2 is skipped, and that is right. "
          + (fix ? "But the start keeps in mind that the log has named the number 7." : "Then it looks for the highest number among the tables that are left. It is 6."),
        engine: "started again", high: n - 1, log: ["skip"] },
      { say: `Somebody creates a table. Its file gets the number ${n}, and row 3 is inserted and committed. The next checkpoint isn't written yet.`,
        engine: "running", high: n, fresh: "empty", log: ["rest", "fresh", "fresh"] },
      { say: "A few milliseconds later the power fails again. So the log still has everything since the last checkpoint, for both tables.",
        ...off, log: ["rest", "rest", "rest"] },
      fix ? { say: "There is no file 7, so row 2 is skipped again. The changes of file 8 are made in file 8. The engine starts, and row 3 is there.",
        engine: "started again", high: 8, fresh: "row 3", log: ["skip", "fresh", "fresh"] }
        : { say: "The log says: row 2 goes into file 7. There is a file 7 now, but it is the wrong table. The change doesn't fit, and the start ends with DB_CORRUPTION, today and every time. Now switch the fix on.",
          engine: "can't start", high: null, bad: true, log: ["fresh", "rest", "rest"] },
    ];
  };

  const row = f.group("go step by step");
  const back = f.button(row, "<-", () => show(at - 1));
  const next = f.button(row, "next step", () => show(at === 7 ? 0 : at + 1), "go");
  back.setAttribute("aria-label", "Previous step");
  const pick = f.group("a new file gets");
  const picks = [["the highest number of a table, plus 1", false], ["a number that isn't in the log either", true]]
    .map(([s, v]) => f.button(pick, s, () => { fix = v; show(at); }));
  let at = 0, fix = false, seen = false;

  function show(i, dur = 800) {
    at = i;
    seen ||= i === 7;
    const all = steps(fix), s = Object.assign({}, ...all.slice(0, i + 1)), n = fix ? 8 : 7;
    // These belong to one step only.
    s.bad = all[i].bad;
    const names = ["7: row 2", `${n}: new page`, `${n}: row 3`], on = s.engine !== "no power" && !s.bad;
    const file = (id, x, no, rows, o) => rows
      ? sheet(id, x, FILES, { w: 100, h: 58, top: "file " + no, main: rows, size: 18, ...o })
      : sheet(id + "g", x, FILES, { w: 100, h: 58, top: "file " + no, main: "deleted", size: 14, state: "ghost" });
    f.draw([
      memory("tram", 14, 14, 440, 96, { dead: !on }),
      on ? [
        meter("high", 36, 42, i === 4 || i === 7 ? "highest number found" : "highest number", s.high),
        meter("next", 256, 42, "the next file gets", s.high + 1),
      ] : label("none", 234, 66, "nothing is in memory", { anchor: "middle" }),
      label("el", 486, 42, "the engine"),
      text("e" + s.engine, 486, 68, s.engine, { size: 17, fill: s.bad ? C.yellow : on ? C.light : C.dim }),

      ribbon("tlog", 14, LOG, 704, { tip: SLOT(s.log.length) - 28, on: i === 1 || i === 5 }),
      group("tck", 96, LOG, [rect("tck.r", -3, -19, 6, 38, C.sheet, { r: 2 })], { ride: "tlog" }),
      label("tcl", 96, LOG - 32, "checkpoint", { anchor: "middle" }),
      label("tl", 30, LOG + 46, "log"),
      s.log.map((state, k) => [
        chip("rec" + k + names[k], SLOT(k), LOG, names[k], {
          w: 104, ride: "tlog", fill: { fresh: C.yellow, rest: C.lilac, skip: C.slot }[state], ink: state === "skip" ? C.dim : C.ink,
          ...(state === "skip" && { stroke: C.edge, dash: "4 5" }), from: { y: LOG - 60, o: 0 } }),
        label("rl" + k, SLOT(k), LOG - 32, state === "skip" ? "skipped" : k ? "new table" : "old table", { anchor: "middle" }),
      ]),

      label("tfl", 30, 262, "data files"),
      shelf("tfile", 14, 272, 704, 116, { at: i > 4 ? NEW : OLD, on: i === 5 || i === 7 }),
      file("fold", OLD, 7, s.old),
      label("fo", OLD, 294, "old table", { anchor: "middle" }),
      s.fresh && [
        file("fnew" + n, NEW, n, s.fresh, { state: s.fresh === "row 3" || i === 5 ? "new" : "clean" }),
        label("fn", NEW, 294, "new table", { anchor: "middle" }),
      ],
      s.bad && [
        arrow("wrong", SLOT(0) + 18, LOG + 20, NEW - 60, FILES - 22, { stroke: C.yellow, sw: 3 }),
        cross("tx", NEW + 50, FILES - 28),
      ],
    ], dur);
    f.say(all[i].say);
    back.disabled = i === 0;
    next.textContent = i === 7 ? "start again" : "next step";
    picks.forEach((b, k) => { b.disabled = !seen; b.setAttribute("aria-pressed", fix === !!k); });
  }
  f.display.setAttribute("aria-live", "polite");
  show(0, 0);
})();

// A tree is freed twice, and in between its slot has gone to somebody else.
// The fix changes only the moment at which the slot is given back.
(() => {
  const f = frame("owners", {
    title: "One page, two owners",
    alt: "Above those who use pages, in the middle two pages of the data file, below the slots that say which pages belong together. An index is freed, the power fails, a transaction gets the slot and the page, and then the index is freed again. If the slot had been given back too early, the page of the transaction is freed, and a new index gets it as well.",
    h: 400,
  });
  const ROOT = 110, LEAF = 330, USERS = 44, PAGES = 178, SLOTS = 334, S = { 5: 220, 6: 440 };

  /** What there is after each step. `n` is the slot of the transaction. */
  const steps = fix => {
    const n = fix ? 6 : 5;
    return [
      { say: "An index was dropped, but its two pages are still there. Page 8 is its root, and page 4 has the entries. Slot 5 says that page 4 belongs to this index, and the root says that slot 5 is the right one.",
        engine: "running", user: "dropped index", root: "root", leaf: "entries", slots: { 5: "page 4" }, names: true, owner: "the index" },
      { say: fix ? "The pages of the index are freed in several small steps. Page 4 is free now. Slot 5 is empty, but it stays, because the root still names it."
          : "The pages of the index are freed in several small steps. Page 4 is free now, and so is slot 5. The root is still there, and it still names slot 5.",
        leaf: null, slots: fix ? { 5: "empty" } : {}, owner: "nobody" },
      { say: "The power fails before the last step, which frees the root.", engine: "no power", user: null },
      { say: `After the start, a transaction needs a page for its undo log. It gets page 4, and slot ${n} says so. ${fix ? "Slot 5 isn't free, so nobody else can get it." : "Both were free, so that is right."}`,
        engine: "started again", trx: true, leaf: "undo log", slots: fix ? { 5: "empty", 6: "page 4" } : { 5: "page 4" }, owner: "the transaction" },
      fix ? { say: "Now the engine goes on with the dropped index. Slot 5 has no pages. It is freed together with the root, in one step, so nothing can name it any more.",
        engine: "running", root: null, slots: { 6: "page 4" }, names: false }
        : { say: "Now the engine goes on with the dropped index. The root says slot 5, so everything in slot 5 is freed. But that is the page of the transaction, which doesn't notice.",
          engine: "running", root: null, slots: {}, names: false, owner: "nobody (wrong)", bad: true },
      fix ? { say: "Somebody creates an index. It gets page 8, which is really free. Each page has one owner.",
        user: "new index", root: "root", to: ROOT }
        : { say: "Somebody creates an index. Page 4 counts as free, so it becomes the root. Now the index and the transaction write to the same page. In the run that found this, the next start ended with DB_CORRUPTION. Now switch the fix on.",
          user: "new index", leaf: "root", to: LEAF, owner: "two at once", bad: true },
    ];
  };
  const LAST = 5;

  const row = f.group("go step by step");
  const back = f.button(row, "<-", () => show(at - 1));
  const next = f.button(row, "next step", () => show(at === LAST ? 0 : at + 1), "go");
  back.setAttribute("aria-label", "Previous step");
  const pick = f.group("slot 5 is freed");
  const picks = [["before the root", false], ["together with the root", true]]
    .map(([s, v]) => f.button(pick, s, () => { fix = v; show(at); }));
  let at = 0, fix = false, seen = false;

  function show(i, dur = 800) {
    at = i;
    seen ||= i === LAST;
    const all = steps(fix), s = Object.assign({}, ...all.slice(0, i + 1)), was = Object.assign({}, ...all.slice(0, i));
    // These belong to one step only.
    s.bad = all[i].bad;
    const on = s.engine !== "no power", changed = k => i > 0 && s[k] !== was[k];
    const page = (id, x, no, main, k) => sheet(id, x, PAGES, { w: 104, h: 62, top: "page " + no, main: main || "free", size: 16,
      state: !main ? "ghost" : changed(k) ? "new" : "clean" });
    const user = (id, x, name, k) => chip(id, x, USERS, name, { w: 122, h: 32, size: 13, fill: changed(k) ? C.yellow : C.lilac });
    f.draw([
      shelf("ofile", 14, 116, 440, 122, { at: s.leaf && changed("leaf") ? LEAF : ROOT, on: on && i > 0 }),
      label("ofl", 28, 134, "data file"),
      label("osl", 28, SLOTS + 46, "slots, which say what belongs together"),
      page("oroot", ROOT, 8, s.root, "root"),
      page("oleaf", LEAF, 4, s.leaf, "leaf"),
      s.user && user("ou" + s.user, ROOT, s.user, "user"),
      s.user && arrow("oua" + s.user, s.to === LEAF ? ROOT + 50 : ROOT, USERS + 20, s.to === LEAF ? LEAF - 40 : ROOT, PAGES - 36, { stroke: s.bad ? C.yellow : C.lilac }),
      s.trx && [
        user("otrx", LEAF, "transaction", "trx"),
        arrow("otrxa", LEAF, USERS + 20, LEAF, PAGES - 36, { stroke: s.bad ? C.yellow : C.lilac }),
      ],
      [5, 6].map(k => {
        const has = s.slots[k], x = S[k];
        return [
          chip("os" + k, x, SLOTS, `slot ${k}: ${has || "free"}`, { w: 124, h: 32, size: 13,
            fill: !has ? C.slot : i && has !== was.slots[k] ? C.yellow : C.lilac, ink: has ? C.ink : C.dim, ...(!has && { stroke: C.edge, dash: "4 5" }) }),
          has === "page 4" && arrow("osa" + k, x + (LEAF - x) * .2, SLOTS - 20, LEAF + (x - LEAF) * .2, PAGES + 36),
        ];
      }),
      s.names && [
        arrow("onames", ROOT + 14, PAGES + 36, S[5] - 24, SLOTS - 20),
        label("onl", ROOT + 28, 282, "names slot 5", { anchor: "end" }),
      ],
      meter("oe", 486, 42, "the engine", s.engine, { size: 17 }),
      meter("oo", 486, 160, "page 4 belongs to", s.owner, { size: 20, alert: s.bad }),
      s.bad && cross("ox", LEAF + 52, PAGES - 31),
    ], dur);
    f.say(all[i].say);
    back.disabled = i === 0;
    next.textContent = i === LAST ? "start again" : "next step";
    picks.forEach((b, k) => { b.disabled = !seen; b.setAttribute("aria-pressed", fix === !!k); });
  }
  f.display.setAttribute("aria-live", "polite");
  show(0, 0);
})();
