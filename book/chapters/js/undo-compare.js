// Chapter 7.4: the same work on both designs. `run` carries it out and
// counts; the figure only shows what `run` has recorded.
"use strict";

const DATA = 6, ROWS = 4, ROOM = 8, REUSE = 6;   // records in an undo page; from 6 on it isn't reused

/** What the transactions change, as [data page, row]. The fifth rolls back. */
const WORK = {
  every: { name: "a row in every page", trx: [0, 1, 0, 2, 3].map(r => Array.from({ length: DATA }, (_, p) => [p, r])) },
  busy: { name: "one busy page", trx: [[0, 1], [0, 2], [1, 3], [0, 3], [1, 2]].map(rs => rs.map(r => [2, r])) },
  single: { name: "one row each", trx: [[[0, 1]], [[4, 0]], [[2, 2]], [[5, 3]], [[1, 0]]] },
};

/** Runs a workload on both designs and returns a snapshot after each step. */
function run(work) {
  const rows = Array.from({ length: DATA }, () => Array.from({ length: ROWS }, () => []));   // undo records, oldest first
  // An undo page is { id, recs: [{ t, p, r }], open }. `open`: the next transaction may have it.
  const one = { pages: [], count: {} }, per = { pages: [], count: {} };
  let ids = 0;
  const steps = [], n = set => new Set(set).size;
  const snap = o => steps.push(structuredClone({ one, per, rows: rows.map(p => p.map(r => r.length)), ...o }));
  const page = (d, o) => { const u = { id: ids++, recs: [], ...o }; d.pages.push(u); return u; };
  const set = (k, a, b) => { one.count[k] = a; per.count[k] = b; };

  snap({ at: "start" });
  let sumOne = 0, sumPer = 0;
  work.trx.forEach((list, i) => {
    const t = i + 1, hitOne = [], hitPer = [];
    let u = one.pages.find(q => q.open) || page(one, {});
    for (const [p, r] of list) {
      // One log per transaction: at the end of the page it has.
      if (u.recs.length === ROOM) { u.open = false; u = page(one, { more: true }); }
      const a = { t, p, r, page: u.id };
      u.recs.push(a); hitOne.push(u.id);
      // Undo pages per data page: at the end of that page's newest one.
      let v = per.pages.findLast(q => q.of === p);
      if (!v || v.recs.length === ROOM) v = page(per, { of: p });
      v.recs.push({ t, p, r }); hitPer.push(v.id);
      rows[p][r].push({ one: u.id, per: v.id });
    }
    sumOne += n(hitOne); sumPer += n(hitPer);
    set("write", sumOne, sumPer);
    snap({ at: t < 5 ? "write" : "last", t, list, now: [n(hitOne), n(hitPer)], hot: [...hitOne, ...hitPer] });
    if (t < 5) { u.open = !u.more && u.recs.length < REUSE; return; }
    // The fifth one takes everything back, from the newest record.
    for (const [p, r] of [...list].reverse()) {
      rows[p][r].pop();
      one.pages.findLast(q => q.recs.at(-1)?.t === 5).recs.pop();
      per.pages.findLast(q => q.of === p && q.recs.at(-1)?.t === 5).recs.pop();
    }
    u.open = u.recs.length < REUSE;
    set("back", n(hitOne), n(hitPer));
    snap({ at: "back", t, list, hot: [...hitOne, ...hitPer] });
  });

  // The report wants every row as it was at the start. In the engine it
  // goes to an undo page for each version; here, to each undo page once.
  for (const [k, ps] of [["part", [2]], ["all", rows.map((_, p) => p)]]) {
    const recs = ps.flatMap(p => rows[p].flat()), a = recs.map(r => r.one), b = [...new Set(recs.map(r => r.per))];
    set(k, [a.length, n(a)], [b.length, n(b)]);
    snap({ at: k, hot: [...a, ...b], read: ps });
  }

  const used = d => d.pages.length;
  const before = [used(one), used(per)], clean = [n(one.pages.map(q => q.id)), n(per.pages.map(q => q.id))];
  set("space", ...before);
  snap({ at: "space" });
  rows.forEach(p => p.forEach(r => { r.length = 0; }));
  one.pages = one.pages.filter(q => q.open).map(q => ({ ...q, recs: [] }));
  per.pages = [];
  set("clean", ...clean);
  snap({ at: "clean" });
  return steps;
}

const say = (s, kind) => {
  const pages = k => `${k} undo page${k === 1 ? "" : "s"}`, c = (k, i) => [s.one, s.per][i].count[k];
  const trips = ([a, b]) => `${a} trip${a === 1 ? "" : "s"} to ${pages(b)}`;
  switch (s.at) {
    case "start": return "Both sides have the same six data pages with four rows each. A report begins now. It will want to see everything as it is at this moment, so all old versions have to be kept.";
    case "write": return `Transaction ${s.t} changes ${s.list.length === 1 ? "one row" : `${s.list.length} rows`} and commits. On the left its undo goes to ${pages(s.now[0])}, on the right to ${s.now[1]}.${s.t === 1 ? " The number in each undo record is the data page it belongs to." : ""}`;
    case "last": return `Transaction 5 changes ${s.list.length === 1 ? "one row" : `${s.list.length} rows`} as well, but it won't commit. Its undo goes to ${pages(s.now[0])} on the left and to ${s.now[1]} on the right.`;
    case "back": return `It rolls back. On the left it reads ${pages(c("back", 0))}, on the right ${c("back", 1)}. ${c("back", 0) === c("back", 1) ? "There is no difference, because all it did was in one place." : "The data pages that it repairs are the same on both sides."}`;
    case "part": return `Now the report reads data page 3 only. On the left that takes ${trips(c("part", 0))}, on the right ${trips(c("part", 1))}. ${{ every: "Every version was in the log of another transaction.", busy: "All these versions belong to the same few rows.", single: "With a single old version there is nothing to gain." }[kind]}`;
    case "all": return `Then it reads the whole table: ${trips(c("all", 0))} on the left, ${trips(c("all", 1))} on the right. ${{ every: "The left has fewer undo pages, but the report returns to each of them again and again.", busy: "Only data page 3 has a history, so nothing is added.", single: "The left is better off here, because all versions fit in one page." }[kind]}`;
    case "space": return `This is the space it took: ${pages(c("space", 0))} on the left and ${c("space", 1)} on the right. ${{ every: "On both sides there is some room left in them.", busy: "The history of the busy page fits in one of them, and the other is empty since the rollback.", single: "On the right, each of them holds one record at most. The rest is empty." }[kind]}`;
    case "clean": return `The report is done, and all old versions can go. A purge visits ${pages(c("clean", 0))} on the left and ${c("clean", 1)} on the right, where the data pages have to change too. The left keeps an empty page for the next transaction.`;
  }
};

(() => {
  const LINES = [["write", "undo pages written, in total"], ["back", "read by the rollback"], ["part", "report on page 3: trips"], ["all", "report on all: trips"], ["space", "undo pages in use"], ["clean", "visited by a purge"]];
  const SIDE = [14, 380], W = 338, TILE = 50, STEP = 57.5;
  const show = v => v === undefined ? "-" : Array.isArray(v) ? `${v[0]} to ${v[1]}` : v;

  function draw(s) {
    const touched = (p, r) => s.list?.some(([a, b]) => a === p && b === r) && ["write", "last", "back"].includes(s.at);
    return [
      [["one log per transaction", s.one], ["undo pages per data page", s.per]].map(([name, d], side) => {
        const x0 = SIDE[side], X = i => x0 + i * STEP, k = side ? "b" : "a", seen = {};
        return [
          text(k + "h", x0, 24, name, { size: 14 }), label(k + "h2", x0 + W, 24, side ? "not built" : "this engine", { anchor: "end" }),
          s.rows.map((rs, p) => [
            rect(`${k}d${p}`, X(p), 38, TILE, 78, C.sheet, { r: 4, stroke: s.read?.includes(p) ? C.yellow : C.sheet, sw: s.read?.includes(p) ? 4 : 1 }),
            text(`${k}n${p}`, X(p) + TILE / 2, 53, p + 1, { size: 12, anchor: "middle", fill: C.ink }),
            rs.map((v, r) => rect(`${k}r${p}.${r}`, X(p) + 6, 59 + r * 13, TILE - 12, 10, touched(p, r) ? C.yellow : v ? C.old : "#ffffff", { r: 2, stroke: touched(p, r) ? C.amber : C.lilac, sw: 1 })),
          ]),
          label(k + "u", x0, 140, "undo pages"),
          d.pages.map((u, i) => {
            const col = side ? u.of : i, row = side ? (seen[u.of] = (seen[u.of] ?? -1) + 1) : 0, x = X(col), y = 150 + row * 76, hot = s.hot?.includes(u.id);
            return [
              rect(`u${u.id}`, x, y, TILE, 70, C.board, { r: 5, stroke: hot ? C.yellow : C.violet, sw: hot ? 4 : 1.5, from: { y: y - 20 } }),
              u.recs.map((r, j) => chip(`u${u.id}.${j}`, x + 14.5 + (j % 2) * 21, y + 11 + Math.floor(j / 2) * 16, r.p + 1, { w: 19, h: 14, size: 12, fill: r.t === s.t && s.at !== "back" ? C.yellow : C.old })),
            ];
          }),
        ];
      }),
      LINES.map(([key, name], i) => {
        const y = 322 + i * 27, a = s.one.count[key], b = s.per.count[key], on = { write: "write", last: "write" }[s.at] === key || s.at === key;
        return [
          rect("lb" + key, 14, y - 18, 704, 24, i % 2 ? C.well : C.slot, { r: 4 }),
          text("ln" + key, 366, y, name, { size: 13, anchor: "middle", fill: on ? C.yellow : C.dim }),
          text("la" + key, 183, y, show(a), { size: 16, anchor: "middle", fill: on ? C.yellow : a === undefined ? C.faint : C.light }),
          text("lz" + key, 549, y, show(b), { size: 16, anchor: "middle", fill: on ? C.yellow : b === undefined ? C.faint : C.light }),
        ];
      }),
    ];
  }

  // Another workload is another story in the same place, at the same step.
  function tell(kind, at = 0) {
    const steps = run(WORK[kind]).map(s => ({ st: { hot: null, list: null, read: null, t: null, ...s }, say: say(s, kind) }));
    const f = story("both", {
      title: "The same work on both designs",
      alt: "On the left, one undo log per transaction, and on the right, undo pages per data page. Five transactions change rows in six data pages, one rolls back, and a report reads the old versions. A list below counts the undo pages.",
      h: 470, middle: true, steps, draw,
    });
    const row = f.group("each transaction changes");
    f.panel.prepend(f.panel.lastChild);
    for (const k in WORK) f.button(row, WORK[k].name, () => {
      f.cancel();
      const now = f.fig.querySelectorAll(".track .past").length - 1;
      tell(k, now);
      f.fig.querySelector("[aria-pressed=true]").focus();
    }).setAttribute("aria-pressed", k === kind);
    if (at) f.fig.querySelectorAll(".track button")[at].click();
  }
  tell("every");
})();

// ----------------------------------------------------------- history store

story("store", {
  title: "Moving what is still needed",
  alt: "On the left, undo pages with the logs of transactions 30 to 33. Purge takes the old versions that a report still needs and puts them into a sorted table on the right. Then the undo pages are free.",
  h: 356,
  steps: [
    { say: "Two reports are open. One began before transaction 30, the other after 31. Between them they need all of these versions, so purge has to stop here, and the logs pile up.", st: { left: [0, 1, 2, 3], in: [] } },
    { say: "With a history store, purge would go on. It takes the oldest log, that of transaction 30, and moves its old versions into a table of their own.", st: { in: [0, 1, 2], now: 0 } },
    { say: "Now nothing in this undo page is needed, and it is free.", st: { left: [1, 2, 3], now: null } },
    { say: "The other logs follow in the order of their commits. Each version goes to its place in the table, which is sorted by row and then by age.", st: { left: [], in: [0, 1, 2, 3, 4, 5, 6, 7, 8] } },
    { say: "The versions of a row are side by side now, and those of its neighbours come right after. A report that reads a range of rows would find their past in the same order, on a few pages next to each other.", st: { mark: true } },
  ],
  draw(s) {
    const { recs } = replay(OPS30, OPS30.length), logs = [30, 31, 32, 33];
    // LSNs of the commits that made each version, made up for the figure.
    const LSN = { 12: 210, 15: 260, 19: 340, 30: 510, 31: 560, 32: 640, 33: 700 };
    const sorted = [...recs].sort((a, b) => a.name.localeCompare(b.name) || LSN[a.by] - LSN[b.by]);
    const spot = r => { const i = logs.indexOf(r.trx), k = recs.filter(q => q.trx === r.trx && q.no < r.no).length; return [14 + (i % 2) * 172 + 8, 34 + Math.floor(i / 2) * 146 + 28 + k * 31]; };
    const HX = 408, HY = i => 66 + i * 29;
    return [
      logs.map((t, i) => undoPage("l" + t, 14 + (i % 2) * 172, 34 + Math.floor(i / 2) * 146, 160, 130, s.left.includes(i) ? `log of ${t}` : "free", { ghost: !s.left.includes(i), lit: s.now === i })),
      rect("hs", HX - 12, 14, 322, 326, C.slot, { r: 8, stroke: s.mark ? C.yellow : C.violet, sw: s.mark ? 3 : 1.5 }),
      label("hsn", HX, 34, "history store", { fill: C.light, size: 13 }),
      ["row", "from LSN", "amount"].map((t, i) => label("hh" + i, HX + [0, 90, 200][i] + 8, 56, t)),
      !s.in.length && label("hse", HX + 149, 190, "empty", { anchor: "middle" }),
      line("way", 352, 178, 390, 178, { head: true, stroke: s.in.length ? C.yellow : C.faint, sw: 3 }),
      recs.map(r => {
        const inside = s.in.includes(r.no), i = sorted.indexOf(r);
        const [x, y] = inside ? [HX, HY(i)] : spot(r), fresh = inside && s.now === 0 || s.mark && r.name === "Ada";
        return group("v" + r.no, x, y, [
          rect(`v${r.no}.r`, 0, 0, inside ? 298 : 144, 26, fresh ? C.yellow : C.old, { r: 4 }),
          text(`v${r.no}.n`, 8, 18, r.name, { size: 13, fill: C.ink }),
          inside && text(`v${r.no}.l`, 98, 18, LSN[r.by], { size: 13, fill: C.ink }),
          text(`v${r.no}.v`, inside ? 238 : 88, 18, r.val, { size: 13, fill: C.ink, anchor: "end" }),
        ]);
      }),
    ];
  },
});
