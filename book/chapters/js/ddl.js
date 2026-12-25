// Changing tables: six statements, step by step, and three ways to end each.
"use strict";

(() => {
  // What the engine has, in four places. A row or a tree is [text, state]:
  // "" is settled, "new" belongs to the open transaction, "gone" is a row that
  // is only marked as deleted.
  const START = {
    def: { name: "db/t", indexes: { p: ["PRIMARY", ""], b: ["by_b", ""] } },
    tables: { t: ["20 db/t", ""] },
    indexes: { p: ["20 PRIMARY", ""], b: ["20 by_b", ""] },
    file: ["db/t.ibd", ""], fileNo: 1,
    trees: { p: ["PRIMARY", ""], b: ["by_b", ""] },
    others: "read and write", lock: null, cursor: false, old: null, dead: false,
  };
  const NONE = { ...START, def: null, tables: {}, indexes: {}, file: null, trees: {}, others: "find no table" };
  const GONE = { ...NONE, say: "" };
  // TRUNCATE has two files for a while. `old` is the one that will go.
  const OLD = { no: 1, file: START.file, trees: START.trees };
  const EMPTY = {
    tables: { t: ["21 db/t", ""] }, indexes: { p: ["21 PRIMARY", ""], b: ["21 by_b", ""] },
    file: ["db/t.ibd", ""], fileNo: 2, trees: { p: ["PRIMARY", "", true], b: ["by_b", "", true] },
  };

  // `steps` run before the end. `commit` and `rollback` say what they do, and
  // `after` what is still done after the commit. `crash(n, committed, late)` is
  // the next start after a crash that came once n steps were done, and `late` of
  // those after the commit.
  const WORK = {
    create: {
      name: "CREATE TABLE", from: NONE, hello: "There is no table yet. CREATE TABLE will make db/t with two indexes.",
      steps: [
        { say: "The table gets number 20 and a file of its own. The file has a temporary name, made from the number of its tablespace.",
          st: { file: ["#ddl-21.ibd", "new"], fileNo: 1 } },
        { say: "SYS_TABLES gets a row for the table, and SYS_COLUMNS one for each column. The definition is in memory now, but only this transaction can see it.",
          st: { tables: { t: ["20 db/t", "new"] }, def: { name: "db/t", mine: true, indexes: {} } } },
        { say: "The first index: its rows, and then an empty tree. The tree is made and its first page noted in the row in one go, so no crash can come between the two.",
          st: { indexes: { p: ["20 PRIMARY", "new"] }, trees: { p: ["PRIMARY", "new", true] }, def: { name: "db/t", mine: true, indexes: { p: ["PRIMARY", "new"] } } } },
        { say: "The second index, in the same way. The statement is done. For everyone else the table still doesn't exist.",
          st: { indexes: { p: ["20 PRIMARY", "new"], b: ["20 by_b", "new"] }, trees: { p: ["PRIMARY", "new", true], b: ["by_b", "new", true] },
            def: { name: "db/t", mine: true, indexes: { p: ["PRIMARY", "new"], b: ["by_b", "new"] } } } },
      ],
      commit: { say: "The commit changes nothing in the tables, but from this moment on the others find db/t. The log is synced, and then the file gets its name.",
        st: { ...START, trees: { p: ["PRIMARY", "", true], b: ["by_b", "", true] } } },
      rollback: { say: "The rows are taken out again, the last one first. Taking out the row of an index also frees its tree. In the end the file is deleted, too.", st: NONE },
      crash: n => ({ say: (n === 1 ? "The system tables know nothing of the table yet, so there are no rows to undo."
        : n === 2 ? "The start undoes the rows." : "The start undoes the rows, and the trees with them.")
        + " Then it finds a file with a temporary name that no table uses, and deletes it.", st: NONE }),
    },
    index: {
      name: "CREATE INDEX", from: START, hello: "The table db/t has two indexes. CREATE INDEX will add a third one, by_c.",
      steps: [
        { say: "The table is locked in shared mode until the transaction ends. The others can read, but not write, so the new index can't miss a row.",
          st: { lock: "S", others: "only read" } },
        { say: "The rows of the index are written, and an empty tree is made. In the definition the index carries the number of this transaction, so the others don't use it.",
          st: { indexes: { ...START.indexes, c: ["20 by_c", "new"] }, trees: { ...START.trees, c: ["by_c", "new", true] },
            def: { name: "db/t", indexes: { ...START.def.indexes, c: ["by_c", "new"] } } } },
        { say: "Every row of the table gets an entry in the new tree. Nothing that existed before was touched.",
          st: { trees: { ...START.trees, c: ["by_c", "new"] } } },
      ],
      commit: { say: "The lock goes, and the others may use the index. A reader that started earlier may not: the index has no old versions, so the reader would miss rows.",
        st: { lock: null, others: "read and write", indexes: { ...START.indexes, c: ["20 by_c", ""] }, trees: { ...START.trees, c: ["by_c", ""] },
          def: { name: "db/t", indexes: { ...START.def.indexes, c: ["by_c", ""] } } } },
      rollback: { say: "The rows of the index are taken out, its tree is freed, and the definition is read again from the system tables. The table is as before.", st: START },
      crash: n => ({ say: n === 1 ? "Locks live in memory, so nothing is left to undo." : "The start undoes the rows of the index and frees its tree, before anyone can use the table.", st: START }),
    },
    rename: {
      name: "RENAME TABLE", from: START, hello: "The table db/t is going to be db/n.",
      steps: [
        { say: "The name is the key in SYS_TABLES. So the old row is marked as deleted, and one with the new name is inserted. Now nobody else finds the table, under either name.",
          st: { tables: { t: ["20 db/t", "gone"], n: ["20 db/n", "new"] }, def: { name: "db/t", mine: true, indexes: START.def.indexes }, others: "find neither name" } },
        { say: "The definition in memory gets the new name too. No tree and no row of the table was touched, and the file still has its old name.",
          st: { def: { name: "db/n", mine: true, indexes: START.def.indexes } } },
      ],
      commit: { say: "The others find the table under its new name. The log is synced, and then the file is renamed.",
        st: { tables: { n: ["20 db/n", ""] }, file: ["db/n.ibd", ""], def: { name: "db/n", indexes: START.def.indexes }, others: "read and write" } },
      rollback: { say: "The old row counts again, and the new one is taken out. Then the definition is read again. The file never had another name.", st: START },
      crash: () => ({ say: "The start undoes the rows. The file still has its old name, so nothing is left to do.", st: START }),
    },
    dropindex: {
      name: "DROP INDEX", from: { ...START, cursor: true }, hello: "The table db/t loses its index by_b. Someone else has a cursor open on that index, but no lock.",
      steps: [
        { say: "The table is locked exclusively until the transaction ends. This waits for everyone who has changed rows. Then the others can only read, without locks.",
          st: { lock: "X", others: "only read" } },
        { say: "In the definition the index is marked as dropped, so statements leave it alone. The cursor on it gets an error from its next read on.",
          st: { def: { name: "db/t", indexes: { p: ["PRIMARY", ""], b: ["by_b", "gone"] } } } },
        { say: "The row of the index moves to table 0, which no table has. It is now a note: this tree is waiting to be freed. The tree itself is untouched.",
          st: { indexes: { p: ["20 PRIMARY", ""], b: ["20 by_b", "gone"], o: ["0 by_b", "new"] } } },
      ],
      commit: { say: "The log is synced, whatever the settings say, and the index leaves the definition. But the cursor is still open and may be inside the tree, so the tree stays.",
        st: { lock: null, others: "read and write", def: { name: "db/t", indexes: { p: ["PRIMARY", ""] } }, indexes: { p: ["20 PRIMARY", ""], o: ["0 by_b", ""] } } },
      after: [
        { say: "The cursor is closed. Within about a second a background task frees the tree and deletes the note, and the pages can be used again.",
          st: { cursor: false, indexes: { p: ["20 PRIMARY", ""] }, trees: { p: ["PRIMARY", ""] } } },
      ],
      rollback: { say: "The row goes back to table 20, and the mark goes away. The tree was there all the time, with all its entries, so the index works again.", st: { ...START, cursor: true } },
      crash: (n, committed) => committed
        ? { say: "The drop is committed, so it stays. The start finds the note under table 0, and the background task frees the tree. No cursor has survived the crash.",
          st: { ...START, def: { name: "db/t", indexes: { p: ["PRIMARY", ""] } }, indexes: { p: ["20 PRIMARY", ""] }, trees: { p: ["PRIMARY", ""] } } }
        : { say: n < 3 ? "Locks and definitions live in memory, so nothing is left to undo." : "The start moves the row back to table 20. The tree is whole, and the index is back.", st: START },
    },
    drop: {
      name: "DROP TABLE", from: { ...START, cursor: true }, hello: "The table db/t is dropped. Someone else has a cursor open on it and has read a few rows, without a lock.",
      steps: [
        { say: "The table is locked exclusively until the transaction ends. This waits for everyone who has changed or locked rows. The cursor has no lock, so it isn't in the way.",
          st: { lock: "X", others: "only read" } },
        { say: "The rows of the indexes are marked as deleted, and one of them moves to table 0. The table has a file of its own, so this single note stands for the whole file.",
          st: { indexes: { p: ["20 PRIMARY", "gone"], b: ["20 by_b", "gone"], o: ["0 file 21", "new"] } } },
        { say: "The row in SYS_TABLES is marked as deleted, too. That is all the drop writes. The file and its trees are untouched.",
          st: { tables: { t: ["20 db/t", "gone"] } } },
        { say: "The definition is marked as dropped, and nobody finds the table any more. The cursor that is already open reads on as if nothing had happened.",
          st: { others: "find no table", def: { name: "db/t", indexes: { p: ["PRIMARY", "gone"], b: ["by_b", "gone"] } } } },
      ],
      commit: { say: "The log is synced, and the note is permanent. The definition and the lock go, and the name is free. But the cursor may be in the middle of a tree, so the file stays.",
        st: { def: null, lock: null, tables: {}, indexes: { o: ["0 file 21", ""] } } },
      after: [
        { say: "The cursor is closed. Now nobody uses the file any more, and only the note still knows about it.", st: { cursor: false } },
        { say: "A background task looks about once a second. It finds nobody at the table and deletes the file, with all the trees in it.", st: { file: null, trees: {} } },
        { say: "Last of all it deletes the note. Nothing is left of the table.", st: GONE },
      ],
      rollback: { say: "The rows count again, the note goes back to table 20, and the definition is read again. The file was there all the time, so the table is whole.", st: { ...START, cursor: true } },
      crash: (n, committed, late) => committed
        ? { say: late < 2 ? "The drop is committed, so it stays. The start finds the note, and the background task deletes the file and then the note. No cursor has survived the crash."
          : "The start finds the note, but no file. That counts as done, so only the note is deleted.", st: GONE }
        : { say: n === 1 ? "Locks live in memory, so nothing is left to undo."
          : "The start undoes the rows, however many the drop had changed. The file is whole, and the table is back.", st: START },
    },
    truncate: {
      name: "TRUNCATE", from: { ...START, cursor: true }, hello: "TRUNCATE empties db/t. Someone else has a cursor open on it and has read a few rows, without a lock.",
      steps: [
        { say: "The table is locked exclusively. This waits for everyone who has changed or locked rows, but not for the cursor.",
          st: { lock: "X", others: "only read" } },
        { say: "A second file is made beside the old one, with a temporary name. The old file is not touched.",
          st: { ...EMPTY, tables: START.tables, indexes: START.indexes, trees: {}, file: ["#ddl-22.ibd", "new"], old: OLD } },
        { say: "The table gets a new number, 21, and its row now names the new file.",
          st: { tables: { t: ["21 db/t", "new"] } } },
        { say: "Each index gets a new row and an empty tree in the new file. The old rows are marked as deleted, and one of them moves to table 0, as a note for the old file.",
          st: { indexes: { p: ["20 PRIMARY", "gone"], b: ["20 by_b", "gone"], o: ["0 file 21", "new"], q: ["21 PRIMARY", "new"], d: ["21 by_b", "new"] },
            trees: { p: ["PRIMARY", "new", true], b: ["by_b", "new", true] },
            def: { name: "db/t", mine: true, indexes: { p: ["PRIMARY", "new"], b: ["by_b", "new"] } } } },
        { say: "TRUNCATE commits by itself, as in 1.0.6, so you can't roll it back. Now db/t is the empty table. But the cursor may be in the middle of an old tree, so the old file stays.",
          st: { ...EMPTY, file: ["#ddl-22.ibd", ""], indexes: { ...EMPTY.indexes, o: ["0 file 21", ""] }, def: START.def, lock: null, others: "read and write" } },
      ],
      after: [
        { by: "read on", say: "The cursor asks for its next row. It is told that there is none, and from now on it belongs to the new table. If it were closed, that would do as well.", st: { cursor: "moved" } },
        { say: "Nobody uses the old file any more, so a background task deletes it, and then the note.", st: { old: null, indexes: EMPTY.indexes } },
        { say: "The name is free, and the new file gets it. Nothing is left of the old table.", st: { file: EMPTY.file } },
      ],
      crash: (n, committed, late) => committed
        ? { say: late < 2 ? "The statement had committed, so the table is empty. The start finds the note, and the background task deletes the old file. Then the new one gets its name."
          : "The table is empty, and the old file is gone. The start finds the new file under its temporary name and gives it the right one.", st: { ...START, ...EMPTY } }
        : { say: n === 1 ? "Locks live in memory, so nothing is left to undo."
          : (n === 2 ? "The system tables only know the old file." : "The start undoes the rows, and they lead to the old file again.")
            + " No table uses the new one, so it is deleted. The table has all its rows.", st: START },
    },
  };

  const f = frame("change", {
    title: "Changing a table, step by step",
    alt: "Four places from top to bottom: the definition of the table in memory, the rows in the system tables, and the file with the trees of the indexes. A statement changes them one after the other, and a commit, a rollback or a crash ends it.",
    h: 452,
  });

  const LOOK = { "": [C.sheet, C.ink], new: [C.yellow, C.ink], gone: [C.slot, C.dim] };
  const piece = (id, x, y, [s, look], w, o = {}) => {
    const [fill, ink] = LOOK[look];
    return chip(id, x, y, s, { w, h: 28, fill, ink, ...(look === "gone" && { stroke: C.edge, dash: "3 4" }), ...o });
  };
  /** A tree: its first page, and the leaves if it has rows. */
  const tree = (id, x, y, [name, look, empty]) => {
    const [fill] = LOOK[look];
    return group(id, x, y, [
      !empty && [-34, 0, 34].map((dx, i) => [
        line(`${id}.w${i}`, 0, 8, dx, 32, { stroke: C.edge }),
        rect(`${id}.l${i}`, dx - 14, 30, 28, 18, fill, { r: 3 }),
      ]),
      rect(id + ".r", -18, -10, 36, 20, fill, { r: 3 }),
      text(id + ".n", 0, 68, name, { size: 12, fill: C.lilac, anchor: "middle" }),
    ], { from: { k: .5 }, to: { k: .4 } });
  };

  // `q` and `d` are the rows of p and b in the new table of TRUNCATE. They are
  // below the old ones as long as those are there.
  const SLOT = { p: 340, b: 454, o: 568, c: 568, t: 84, n: 184, q: 340, d: 454 };
  // The trees in a file that has the place to itself, on the left and on the right.
  const TREE = { p: 270, b: 420, c: 570 };
  const LEFT = { p: 218, b: 338 }, RIGHT = { p: 510, b: 630 };
  const list = (o, make) => Object.entries(o).map(([k, v]) => make(k, v));

  /** A file with its trees. If there are two, each has its name inside. */
  function file(no, [name, look], trees, at) {
    const [x, w] = at === TREE ? [150, 552] : [at === LEFT ? 150 : 442, 260];
    const stroke = look === "new" ? C.yellow : C.edge;
    return [
      group("file" + no, 0, 0, [
        rect("fb" + no, x, 292, w, 132, C.board, { r: 8, stroke, sw: 2 }),
        at === TREE ? text("fn" + no, 30, 336, name, { size: 17, fill: C.light })
          : text("fi" + no, x + w / 2, 416, name, { size: 14, fill: C.light, anchor: "middle" }),
      ], { to: { y: 30 } }),
      list(trees, (k, v) => tree(`tree${no}.${k}`, at[k], 326, v)),
    ];
  }

  function draw(st, dur) {
    const at = st.old ? RIGHT : TREE;
    const cursor = (st.old && st.cursor !== "moved" ? LEFT : at).b;
    f.draw([
      memory("ram", 14, 14, 480, 112, { dead: st.dead }),
      label("dl", 30, 38, st.dead ? "" : "definition in memory"),
      st.def && group("def", 0, 0, [
        piece("def.t", 84, 76, [st.def.name, st.def.mine ? "new" : ""], 100),
        list(st.def.indexes, (k, v) => piece("def." + k, 210 + 100 * "pbc".indexOf(k), 76, v, 88)),
      ]),
      label("ol", 518, 38, "the others"),
      text("ot", 518, 66, st.dead ? "wait" : st.others, { size: 17, fill: C.light }),
      st.lock && padlock("lk", 530, 100, { k: .8 }),
      st.lock && label("lt", 550, 105, st.lock === "S" ? "table: shared" : "table: exclusive"),

      rect("sys", 14, 146, 704, 112, C.slot, { r: 10 }),
      label("sl", 30, 170, "SYS_TABLES"),
      label("si", 290, 170, "SYS_INDEXES"),
      line("sep", 264, 160, 264, 246, { stroke: C.edge, sw: 1.5 }),
      list(st.tables, (k, v) => piece("t." + k, SLOT[k], 206, v, 92, k === "n" ? { from: { x: SLOT.t, o: 0 } } : {})),
      list(st.indexes, (k, v) => piece("i." + k, SLOT[k], "qd".includes(k) ? 238 : 206, v, 104, k === "o" ? { from: { x: SLOT.b, o: 0 } } : {})),

      rect("disk", 14, 278, 704, 160, C.slot, { r: 10 }),
      label("fl", 30, 302, st.old ? "two files" : "file"),
      st.old && file(st.old.no, st.old.file, st.old.trees, LEFT),
      st.file && file(st.fileNo, st.file, st.trees, at),
      st.cursor && group("cur", cursor, 304, [
        shape("cur.a", 0, 0, "M-7 -8H7L0 3Z", C.lilac),
        text("cur.t", 12, 2, "cursor", { size: 12, fill: C.lilac }),
      ], { to: { y: 284 } }),
    ], dur);
  }

  // -------------------------------------------------------------- controls

  let work = WORK.create, st, done, late, phase;       // phase: open, committed, dead, over
  const pick = f.group("choose a statement");
  const choices = Object.entries(WORK).map(([k, w]) => f.button(pick, w.name, () => choose(k)));
  const go = f.group("go through it");
  const next = f.button(go, "next step", step, "go");
  const ends = f.group("and end it");
  const commit = f.button(ends, "commit", () => { phase = work.after ? "committed" : "over"; show(work.commit); });
  const undo = f.button(ends, "roll back", () => { phase = "over"; show(work.rollback); });
  const crash = f.button(ends, "crash", () => {
    const start = work.crash(done, phase === "committed" || phase === "over", late);
    phase = "dead";
    next.act = () => { phase = "over"; show(start); };
    show({ say: "The process is gone, and with it everything in memory. The system tables and the files are as the log and the disk have them.",
      st: { def: null, lock: null, cursor: false, dead: true } });
  });

  function show({ say, st: change }, dur) {
    st = { ...st, dead: false, ...change };
    draw(st, dur);
    f.say(say);
    const all = done === work.steps.length;
    next.textContent = phase === "dead" ? "restart" : phase === "committed" && !late ? work.after[0].by ?? "close the cursor" : phase === "over" ? "start again" : "next step";
    next.disabled = phase === "open" && all;
    commit.disabled = undo.disabled = phase !== "open" || !all || !work.commit;
    crash.disabled = !(phase === "committed" || phase === "open" && done > 0);
  }
  function step() {
    if (phase === "dead") return next.act();
    if (phase === "over") return choose(Object.keys(WORK).find(k => WORK[k] === work));
    if (phase === "committed") {
      const s = work.after[late++];
      if (late === work.after.length) phase = "over";
      return show(s);
    }
    const s = work.steps[done++];
    // TRUNCATE ends itself.
    if (done === work.steps.length && !work.commit) phase = "committed";
    show(s);
  }
  function choose(k, dur) {
    work = WORK[k];
    choices.forEach((b, i) => b.setAttribute("aria-pressed", Object.keys(WORK)[i] === k));
    phase = "open"; done = late = 0; st = {};
    show({ say: work.hello, st: work.from }, dur);
  }
  f.display.setAttribute("aria-live", "polite");
  choose("create", 0);
})();
