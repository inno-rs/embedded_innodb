// Foreign keys: what a check looks for and locks, and what happens to it when
// the other table is renamed, dropped or truncated while it waits.
"use strict";

(() => {
  /** A figure with a choice of cases, each a list of steps. Each step changes
   *  some of the state (`st`), which starts as `from`. */
  function cases(id, { from, list, draw, ...opts }) {
    const f = frame(id, opts);
    let now, at, st;
    const row = f.group("choose what happens");
    const picks = list.map(c => f.button(row, c.name, () => choose(c)));
    const next = f.button(f.group("go through it"), "next step", () => at === now.steps.length ? choose(now) : step(), "go");
    function show(s, dur) {
      st = { ...st, probe: null, ...s.st };
      f.draw(draw(st), dur);
      f.say(s.say);
      next.textContent = at === now.steps.length ? "start again" : "next step";
    }
    const step = () => show(now.steps[at++]);
    function choose(c, dur) {
      now = c; at = 0; st = from;
      picks.forEach((b, i) => b.setAttribute("aria-pressed", list[i] === c));
      show({ say: c.hello }, dur);
    }
    f.display.setAttribute("aria-live", "polite");
    choose(list[0], 0);
  }

  const lock = (id, x, y, mode) => padlock(id, x, y, { k: .8, fill: mode === "X" ? C.yellow : C.lilac, from: { y: y - 16, o: 0 } });
  const row = (id, x, y, main, state, w = 66) => sheet(id, x, y, { w, h: 54, main, size: 18, state: state || "clean" });

  // ------------------------------------------------------- one check, slowly

  const PX = { 10: 250, 20: 400, 30: 550 }, CX = { a: 212, b: 288, c: 550, d: 400 };
  const PY = 108, CY = 286;
  // The gap before parent 30, and the one before child c, which has parent 30.
  const GAP = { p: [437, 513, PY], c: [325, 513, CY] };
  const START = {
    p: { 10: "", 20: "", 30: "" }, c: { a: ["10 a"], b: ["10 b"], c: ["30 c"] },
    pt: "", ct: "", locks: {}, gap: null, probe: null, bad: null,
  };
  const HIT = { "p10": "X" };                              // the parent that is deleted
  const deleted = { p: { ...START.p, 10: "ghost" }, pt: "IX", locks: HIT };
  const LAST = "The next entry has another parent, so that was the last one. The gap before it is locked, and no new child of 10 can come in.";
  const SEARCH = "The check looks for 10 in the index of the children. It locks the first entry, a, in shared mode.";

  cases("check", {
    title: "One foreign key check",
    alt: "The parents 10, 20 and 30 in the upper row, and the index of their children in the lower one. A check looks from one row into the other, and leaves locks on what it finds, or on the gap where it finds nothing.",
    h: 356, middle: true, from: START,
    list: [
      { name: "insert a child of 20", hello: "Someone inserts child d, whose parent is 20. Is there a parent 20?", steps: [
        { say: "Before d goes into the index of the children, the check looks for 20 in the index of the parents.",
          st: { ct: "IX", pt: "IS", probe: ["d", 20] } },
        { say: "There it is. The check locks this one record in shared mode. Whoever wants to delete parent 20 now has to wait until this transaction ends.",
          st: { locks: { p20: "S" } } },
        { say: "Now the entry may go in.", st: { c: { ...START.c, d: ["20 d", "new"] } } },
      ] },
      { name: "insert a child of 25", hello: "Someone inserts a child whose parent is 25. There is no such parent.", steps: [
        { say: "The check looks for 25 and comes to 30, the first parent after it.", st: { ct: "IX", pt: "IS", probe: ["d", 25] } },
        { say: "It locks the gap before 30. So “there is no 25” stays true until the transaction ends, because nobody can insert it.",
          st: { gap: "p" } },
        { say: "The insert fails with DB_NO_REFERENCED_ROW, and what it had done is undone. The transaction can go on. It keeps the lock.",
          st: { bad: "DB_NO_REFERENCED_ROW" } },
      ] },
      { name: "delete parent 20", hello: "Someone deletes parent 20. It has no children, but the engine doesn't know that yet.", steps: [
        { say: "First the parent is locked exclusively and marked as deleted.", st: { p: { ...START.p, 20: "ghost" }, pt: "IX", locks: { p20: "X" } } },
        { say: "Then the check looks for 20 in the index of the children, and comes to an entry with parent 30.", st: { ct: "IS", probe: ["d", 20, true] } },
        { say: "No child, so nothing is in the way. The gap is locked, and until the transaction ends nobody can add a child of 20 there.", st: { gap: "c" } },
      ] },
      { name: "delete 10: refuse", hello: "Someone deletes parent 10, which has the children a and b. The constraint has no action for that.", steps: [
        { say: "The parent is locked exclusively and marked as deleted.", st: deleted },
        { say: SEARCH, st: { ct: "IS", probe: ["a", 10, true], locks: { ...HIT, ca: "S" } } },
        { say: "One child is enough. The delete fails with DB_ROW_IS_REFERENCED, and the mark is taken off the parent. The locks stay.",
          st: { p: START.p, bad: "DB_ROW_IS_REFERENCED" } },
      ] },
      { name: "delete 10: cascade", hello: "The same delete, but the constraint says ON DELETE CASCADE.", steps: [
        { say: "The parent is locked exclusively and marked as deleted.", st: deleted },
        { say: SEARCH, st: { ct: "IS", probe: ["a", 10, true], locks: { ...HIT, ca: "S" } } },
        { say: "Then a's row is locked exclusively and deleted, as if someone had asked for it. If a had children of its own, they would be checked now.",
          st: { ct: "IX", c: { ...START.c, a: ["10 a", "ghost"] }, locks: { ...HIT, ca: "X" } } },
        { say: "The check goes on to the next entry, and b is deleted in the same way.",
          st: { c: { ...START.c, a: ["10 a", "ghost"], b: ["10 b", "ghost"] }, locks: { ...HIT, ca: "X", cb: "X" } } },
        { say: LAST, st: { gap: "c" } },
      ] },
      { name: "delete 10: set null", hello: "Again the same delete, now with ON DELETE SET NULL.", steps: [
        { say: "The parent is locked exclusively and marked as deleted.", st: deleted },
        { say: SEARCH, st: { ct: "IS", probe: ["a", 10, true], locks: { ...HIT, ca: "S" } } },
        { say: "Row a is locked exclusively and loses its parent. In the index, its old entry is marked, and it gets a new one among those without a parent.",
          st: { ct: "IX", c: { ...START.c, a: ["10 a", "ghost"], na: ["- a", "new"] }, locks: { ...HIT, ca: "X" } } },
        { say: "The same happens to b. Both rows stay in the table.",
          st: { c: { ...START.c, a: ["10 a", "ghost"], b: ["10 b", "ghost"], na: ["- a", "new"], nb: ["- b", "new"] }, locks: { ...HIT, ca: "X", cb: "X" } } },
        { say: LAST, st: { gap: "c" } },
      ] },
    ],
    draw(s) {
      const x = { ...CX, na: 52, nb: 128 };
      const [k, key, down] = s.probe || [];
      const px = key === 25 ? 475 : PX[key], cx = key === 25 ? 475 : CX[k];
      const g = s.gap && GAP[s.gap];
      return [
        label("lp", 14, 26, "parents"),
        s.pt && label("tp" + s.pt, 718, 26, `table lock ${s.pt}`, { anchor: "end" }),
        rect("rp", 170, PY + 32, 548, 8, C.board, { r: 4 }),
        label("lc", 14, 216, "children, by parent"),
        s.ct && label("tc" + s.ct, 718, 216, `table lock ${s.ct}`, { anchor: "end" }),
        rect("rc", 14, CY + 32, 704, 8, C.board, { r: 4 }),
        Object.entries(PX).map(([p, at]) => row("p" + p, at, PY, p, s.p[p])),
        Object.entries(s.c).map(([c, [t, state]]) => row("c" + c, x[c], CY, t, state)),
        g && group("gap" + s.gap, 0, 0, [
          rect("gr", g[0], g[2] - 27, g[1] - g[0], 54, C.held, { r: 5, o: .5 }),
          lock("gl", (g[0] + g[1]) / 2, g[2] + 2, "S"),
        ]),
        Object.entries(s.locks).map(([at, m]) => lock(`l${at}${m}`, at[0] === "p" ? PX[at.slice(1)] : x[at.slice(1)], (at[0] === "p" ? PY : CY) - 42, m)),
        s.probe && [
          line("pr", down ? px : cx, down ? PY + 46 : CY - 34, down ? cx : px, down ? CY - 60 : PY + 48, { stroke: C.yellow, sw: 2.5, head: true }),
          chip("pk", (px + cx) / 2 + 52, 182, `${key}?`, { w: 56, h: 28, size: 15, fill: C.yellow, ink: C.ink }),
        ],
        s.bad && [chip("bad", 366, 186, s.bad, { w: 250, h: 32, size: 15 }), cross("cross", 491, 170)],
      ];
    },
  });

  // ------------------------------------------------ meanwhile, another table

  const FREE = "The other transaction ends, and b is free. The check takes the latch again and asks for table 7. ";
  cases("meanwhile", {
    title: "The other table changes while a check waits",
    alt: "On the left a delete with a cascade, which waits for a row. On the right the table with the children, which has a number and a name. Another statement renames, drops or truncates it.",
    h: 330,
    from: { name: "children", no: 7, users: 1, b: "", c: "", held: true, task: "waits for b", other: null, says: "", ix: true, gone: false },
    list: [
      { name: "RENAME TABLE", hello: "Parent 10 is being deleted, with a cascade. Child a is gone already, but someone else has locked b. So the check waits, and has given back its latch on the definitions.", steps: [
        { say: "Someone renames the table. This needs the latch, which is free, and no lock on the table. So it is done and committed at once.",
          st: { name: "kids", other: "RENAME TABLE", says: "done" } },
        { say: FREE + "The table has another name, but still its number. And there is b.", st: { held: false, task: "goes on" } },
        { say: "Child b is deleted as well. Nobody is left without a parent.", st: { b: "ghost", task: "done", users: 0 } },
      ] },
      { name: "DROP TABLE", hello: "The same delete, and the same wait for b.", steps: [
        { say: "Someone drops the table. DROP TABLE first locks the table of the parents, and the delete has its intention lock there. So the drop waits.",
          st: { other: "DROP TABLE", says: "waits for the parents" } },
        { say: FREE + "The table is still there, and whole.", st: { held: false, task: "goes on" } },
        { say: "Child b is deleted, and the check is done. The drop still waits, because locks stay until the transaction ends.", st: { b: "ghost", task: "done", users: 0 } },
        { say: "The transaction with the delete commits. Now the table is dropped, and nobody uses its trees any more, so they go at once.", st: { task: "committed", ix: false, gone: true, says: "done" } },
      ] },
      { name: "TRUNCATE", hello: "The same delete, and the same wait for b.", steps: [
        { say: "Someone truncates the table. For that the whole table has to be locked, but the cascade has its intention lock there. So TRUNCATE waits.",
          st: { other: "TRUNCATE", says: "waits for the table" } },
        { say: FREE + "Nothing has happened to it.", st: { held: false, task: "goes on" } },
        { say: "Child b is deleted, and the check is done. TRUNCATE still waits, because locks stay until the transaction ends.", st: { b: "ghost", task: "done", users: 0 } },
        { say: "The transaction with the delete commits. Now TRUNCATE gets its lock and empties the table, which gets a new number.",
          st: { task: "committed", ix: false, no: 8, b: null, c: null, says: "done" } },
      ] },
    ],
    draw: s => [
      label("l1", 14, 28, "delete parent 10"),
      rect("box", 14, 44, 250, 130, C.slot, { r: 10 }),
      row("p", 66, 104, "10", "ghost"),
      text("task", 114, 100, s.task, { size: 17, fill: s.task === "waits for b" ? C.dim : C.light }),
      s.users > 0 && label("l1b", 114, 124, "needs table 7"),
      label("l2", 14, 214, "someone else"),
      rect("box2", 14, 230, 250, 86, C.slot, { r: 10 }),
      s.other && group("other", 0, 0, [
        text("on", 34, 266, s.other, { size: 17, fill: C.light }),
        label("os", 34, 294, s.says),
      ], { from: { x: -40 } }),
      s.task !== "committed" && s.task !== "done" && line("uses", 268, 108, 312, 108, { ...(s.task === "waits for b" ? { stroke: C.dim, dash: "4 6" } : { stroke: C.yellow }), sw: 2.5, head: true }),
      !s.gone && group("tab", 0, 0, [
        rect("tb", 322, 44, 396, 272, C.board, { r: 10, stroke: C.edge, sw: 2 }),
        chip("num" + s.no, 380, 80, `table ${s.no}`, { w: 84, h: 28, fill: C.edge, ink: C.light }),
        text("name", 436, 86, s.name, { size: 20, fill: s.name === "kids" ? C.yellow : C.light }),
        s.no === 7 && row("ka", 400, 176, "a", "ghost", 80),
        s.b !== null && row("kb", 520, 176, "b", s.b, 80),
        s.c !== null && row("kc", 640, 176, "c", s.c, 80),
        s.no === 7 && [label("ka.t", 400, 224, "of 10", { anchor: "middle" }), label("kb.t", 520, 224, "of 10", { anchor: "middle" }), label("kc.t", 640, 224, "of 30", { anchor: "middle" })],
        s.held && [padlock("hb", 520, 134, { k: .8, to: { y: 116 } }), label("hl", 538, 139, "someone else")],
        label("us", 346, 276, "checks that use it"),
        text("un", 346, 300, s.users, { size: 17, fill: s.users ? C.yellow : C.light }),
        label("ls", 540, 276, "table locks"),
        text("lk", 540, 300, s.no === 8 ? "none" : s.held ? "IX, IX" : "IX", { size: 17, fill: C.light }),
      ], { to: { y: 40 } }),
    ],
  });
})();
