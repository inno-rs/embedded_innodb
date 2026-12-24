// Chapter 7.1: one undo log per transaction, as in src/trx/trx0undo.rs.
"use strict";

const DX = [14, 259, 504], DY = 32;
const slot = { Ada: 0, Ines: 1, Mira: 0, Omar: 1, Theo: 0, Uma: 1 };
const side = p => p === 2 ? -1 : 1;
/** Where the pointer of a row begins. */
const rowEnd = name => { const p = HOME[name]; return [DX[p] + (side(p) > 0 ? PAGE_W - 7 : 7), DY + ROW_Y(slot[name]) + 14.5]; };
const pages = (rows, mark, lit) => DATA_NO.map((no, p) => dataPage("d" + p, DX[p], DY, no,
  Object.values(rows).filter(r => HOME[r.name] === p).map(r => ({ ...r, ...(mark === r.name && { fresh: true }) })), { side: side(p), lit: lit === p }));

// -------------------------------------------------- 1 and 3. write, roll back

// Updates go to page 40, in the order they were made, and inserts to page 41.
const RX = { 0: 24, 1: 174, 3: 324, 2: 514 }, RY = 230, RW = 138;
const scene24 = s => {
  const { rows, recs } = replay(OPS24, s.row), shown = recs.slice(0, s.rec);
  const old = r => s.free === true && r.ins;
  return [
    label("ld", 14, 20, "the table"),
    label("lw", 718, 20, s.who || "", { anchor: "end", fill: C.yellow }),
    pages(rows, s.mark),
    undoPage("u40", 14, 212, 460, 104, s.rec > 0 || s.kept ? "undo page 40: updates of 24" : "no undo page yet", { ghost: !s.rec && !s.kept, foot: true }),
    undoPage("u41", 504, 212, 214, 104, s.free ? "undo page 41: free again" : s.rec > 2 || s.kept ? "undo page 41: inserts of 24" : "no undo page yet", { ghost: s.free || !(s.rec > 2 || s.kept), foot: true }),
    Object.values(rows).map(r => {
      if (r.ptr === null) return null;
      const [x, y] = rowEnd(r.name), to = RX[r.ptr];
      return wire(`p${r.name}${r.ptr}`, `M${x} ${y}C${x + (side(HOME[r.name]) > 0 ? 44 : -34)} ${y + (side(HOME[r.name]) > 0 ? 85 : 104)} ${to + RW / 2} ${RY - 36} ${to + RW / 2} ${RY}`, to + RW / 2, RY, { on: s.see === r.name, o: old(recs[r.ptr]) ? .25 : 1 });
    }),
    shown.map(r => r.prev !== null && [
      shape("c" + r.no, 0, 0, `M${RX[r.no] + RW / 2} ${RY + 27}C${RX[r.no] + RW / 2} ${RY + 66} ${RX[r.prev] + RW / 2} ${RY + 66} ${RX[r.prev] + RW / 2} ${RY + 27}`, null, { stroke: s.see === "chain" ? C.yellow : C.lilac, sw: s.see === "chain" ? 3 : 2 }),
      circle("c" + r.no + "e", RX[r.prev] + RW / 2, RY + 27, 4, C.held, { stroke: s.see === "chain" ? C.yellow : C.lilac, sw: 2 }),
    ]),
    shown.map(r => undoRec("r" + r.no, RX[r.no], RY, RW, says(r), { no: r.no, fresh: s.fresh === r.no, ghost: old(r) })),
    s.list && [chip("hl", 100, 346, "log of 24", { w: 110, h: 28, fill: C.old, from: { y: 280 } }), label("hln", 168, 350, "is now in the history list")],
    s.count !== undefined && [text("ct", 14, 352, s.count, { size: 22 }), label("ctn", 36, 350, `undo page${s.count === 1 ? "" : "s"} read so far`)],
  ];
};

story("write", {
  title: "Transaction 24 writes",
  alt: "Three data pages above two undo pages. Each change first adds a record to an undo page, then the row gets the new value and a pointer to the record.",
  h: 366,
  steps: [
    { say: "Five accounts in three data pages. Beside each amount is the transaction that wrote it. Transaction 24 is about to move 30 from Ada to Theo.", st: { rec: 0, row: 0, who: "transaction 24" } },
    { say: "Before it touches Ada's row, it writes down what is there now: 120, by 12. For that it gets an undo page, number 40.", st: { rec: 1, fresh: 0 } },
    { say: "Only then does the row change. It now says 90, by 24, and it points to the undo record.", st: { row: 1, fresh: null, mark: "Ada", see: "Ada" } },
    { say: "Theo's row is in another data page. But the undo record goes into the same undo page, right behind the first one.", st: { rec: 2, row: 2, fresh: 1, mark: "Theo", see: "Theo" } },
    { say: "Now 24 opens an account for Uma. Inserts have a log of their own, so this record goes into undo page 41. Before the insert there was no row, so the record only says which one to remove.", st: { rec: 3, row: 3, fresh: 2, mark: "Uma", see: "Uma" } },
    { say: "Uma's 10 come from Ada. Ada's row changes again and points to the new record. That one took over the pointer the row had before, so it leads to the older record. This is the chain.", st: { rec: 4, row: 4, fresh: 3, mark: "Ada", see: "chain" } },
    { say: "Transaction 24 commits. Nobody needs the record of the insert any more, so page 41 is free again at once. The log of the updates has to stay, and joins the history list.", st: { fresh: null, mark: null, see: null, free: true, list: true, who: "24 has committed" } },
  ],
  draw: scene24,
});

story("back", {
  title: "Transaction 24 changes its mind",
  alt: "The same pages. The undo records are read from the newest to the oldest, and each one puts a row back.",
  h: 366,
  steps: [
    { say: "The same moment again, but this time 24 doesn't commit. All it needs is in its two logs. The numbers on the records tell in which order they were written.", st: { rec: 4, row: 4, kept: true, who: "24 rolls back", count: 0 } },
    { say: "Number 3 is the newest. It names the row, Ada, and what to put there: 90, by 24. The old pointer comes back as well.", st: { rec: 4, row: 3, fresh: 3, mark: "Ada", see: "Ada", count: 1 } },
    { say: "Number 2 is in the log of the inserts. It says that Uma's row has to go.", st: { rec: 3, row: 2, fresh: 2, mark: null, see: null, count: 2 } },
    { say: "Number 1 puts the 110 back into Theo's row.", st: { rec: 2, row: 1, fresh: 1, mark: "Theo", see: null } },
    { say: "And number 0 makes Ada's row what it was in the beginning: 120, by 12.", st: { rec: 1, row: 0, fresh: 0, mark: "Ada", see: null } },
    { say: "The logs are empty, and 24 ends. It read two undo pages. If it had changed rows in a hundred data pages, it would still be only as many as its records fill.", st: { rec: 0, row: 0, fresh: null, mark: null, who: "24 is over" } },
  ],
  draw: scene24,
});

// ------------------------------------------------------------- 2. one page

story("share", {
  title: "One undo page, many small transactions",
  alt: "A long bar is an undo page. The logs of three transactions stand in it one after another. When it is more than three quarters full, it is not used again, and it is freed once purge has passed all three.",
  h: 372,
  steps: [
    { say: "Transaction 24 has just committed. Its log takes up only a little of undo page 40. The log of its insert is in page 41.", st: { up: [["24", 3]], ins: "24", hist: ["24"], page: "ready for the next one" } },
    { say: "Transaction 25 needs an undo page, and page 40 has room. So its log simply starts behind the one of 24, which must stay for now.", st: { up: [["24", 3], ["25", 2]], on: "25", page: "used by 25" } },
    { say: "25 also inserts a row. In page 41 it can start again from the top, because what 24 left there is of no use to anyone.", st: { ins: "25", insOn: true, on: null } },
    { say: "25 commits, and 26 is next. It changes many rows and goes past the mark at three quarters. While it runs, that doesn't matter. If the page were full, its log would go on in another page.", st: { up: [["24", 3], ["25", 2], ["26", 6]], on: "26", insOn: false, hist: ["25", "24"], page: "used by 26" } },
    { say: "At the commit it does. Page 40 is over the mark, so nobody gets it any more. The next transaction starts a new page.", st: { on: null, mark: true, hist: ["26", "25", "24"], page: "waits for purge" } },
    { say: "Purge takes the logs in the order of their commits. It is through with 24. The page has to stay, because 25 and 26 are in it as well.", st: { mark: false, gone: ["24"], hist: ["26", "25"] } },
    { say: "When it has passed 25 and 26 too, nothing in the page is needed. The whole page is given back in one go.", st: { up: [], gone: [], hist: [], page: "free" } },
  ],
  draw(s) {
    const L = 14, W = 704, Y = 50, H = 78, MARK = L + W * .75;
    let x = L + 66;
    return [
      label("n1", L, 32, `undo page 40, for updates: ${s.page}`, { fill: C.light, size: 13 }),
      rect("p1", L, Y, W, H, s.up.length ? C.board : C.slot, { r: 8, stroke: s.up.length ? C.violet : C.faint, sw: 1.5, dash: s.up.length ? null : "4 5" }),
      s.up.length > 0 && [rect("h1", L + 8, Y + 12, 50, H - 24, C.edge, { r: 4 }), label("h1t", L + 33, Y + 43, "page", { anchor: "middle", fill: C.light })],
      line("mk", MARK, Y - 10, MARK, Y + H + 10, { stroke: s.mark ? C.yellow : C.dim, sw: s.mark ? 3.5 : 2, dash: "5 6" }),
      label("mkt", MARK, Y + H + 28, "three quarters", { anchor: "middle", fill: s.mark ? C.yellow : C.dim }),
      s.up.map(([t, n]) => {
        const from = x, gone = s.gone?.includes(t), on = s.on === t, w = 41;
        x += 50 + n * w + 8;
        return [
          rect("lh" + t, from, Y + 12, 46, H - 24, gone ? C.slot : C.violet, { r: 4, ...(gone && { stroke: C.faint, sw: 1, dash: "3 4" }) }),
          text("lt" + t, from + 23, Y + 44, t, { size: 15, anchor: "middle", fill: gone ? C.dim : "#ffffff" }),
          Array.from({ length: n }, (_, i) => rect(`lr${t}.${i}`, from + 50 + i * w, Y + 12, w - 4, H - 24, gone ? C.slot : on ? C.yellow : C.old, { r: 4, delay: on ? i * 90 : 0, ...(gone && { stroke: C.faint, sw: 1, dash: "3 4" }) })),
        ];
      }),
      s.up.length > 0 && [rect("k1", L, 168, 14, 14, C.violet, { r: 3 }), label("k1t", L + 21, 180, "start of a log"), rect("k2", L + 146, 168, 14, 14, C.old, { r: 3 }), label("k2t", L + 167, 180, "undo record")],
      label("n2", L, 212, "undo page 41, for inserts", { fill: C.light, size: 13 }),
      rect("p2", L, 224, 340, 56, C.board, { r: 8, stroke: C.violet, sw: 1.5 }),
      rect("h2", L + 8, 233, 50, 38, C.edge, { r: 4 }), label("h2t", L + 33, 256, "page", { anchor: "middle", fill: C.light }),
      rect("ih", L + 66, 233, 46, 38, C.violet, { r: 4 }), text("it", L + 89, 257, s.ins, { size: 15, anchor: "middle", fill: "#ffffff" }),
      rect("ir", L + 116, 233, 37, 38, s.insOn ? C.yellow : C.old, { r: 4 }),
      label("n3", 396, 212, "history list, newest first", { fill: C.light, size: 13 }),
      rect("hb", 396, 224, 322, 56, C.slot, { r: 8 }),
      s.hist.map((t, i) => chip("hc" + t, 446 + i * 78 + (3 - s.hist.length) * 78, 252, t, { w: 62, h: 32, size: 15, fill: C.old, from: { x: 420 }, to: { x: 690, y: 330 } })),
      !s.hist.length && label("he", 557, 256, "empty", { anchor: "middle" }),
      rect("pb", 616, 312, 102, 40, C.board, { r: 6, stroke: C.edge, sw: 2 }), text("pt", 667, 337, "purge", { size: 14, anchor: "middle" }),
      arrow("pa", 667, 284, 667, 308, { stroke: s.gone?.length || s.page === "free" ? C.yellow : C.faint, sw: 3 }),
    ];
  },
});

// ------------------------------------------------------- 4. read the past

{
  // Each of the four transactions filled an undo page, with other tables too.
  const UNDO = [[30, 40], [31, 42], [32, 45], [33, 47]], X = i => 14 + i * 181, Y = 214, W = 161;
  const { rows, recs } = replay(OPS30, OPS30.length);
  const spot = {};
  UNDO.forEach(([t], u) => recs.filter(r => r.trx === t).forEach((r, i) => { spot[r.no] = [u, X(u) + 8, Y + 28 + i * 31]; }));
  const names = ["Ada", "Ines", "Mira", "Omar", "Theo"];
  // The versions from the newest undo record back to the one that is wanted.
  const way = n => { const w = []; for (let r = rows[n].ptr; r !== null; r = recs[r].prev) w.push(r); return w; };
  const trips = k => names.slice(0, k).flatMap(way);
  const list = ps => ps.length > 1 ? `${ps.slice(0, -1).join(", ")} and then ${ps.at(-1)}` : ps[0];
  story("past", {
    title: "A report reads five old rows",
    alt: "Three data pages with five rows above four undo pages. For each row the report follows the pointers into one or two undo pages.",
    h: 418,
    steps: [
      { say: "Transactions 30 to 33 have moved money between the accounts. They changed rows of other tables too, so each has filled an undo page of its own. A report that began before them wants the old amounts.", st: { k: 0 } },
      ...names.map((n, i) => {
        const w = way(n), at = w.map(r => UNDO[spot[r][0]][1]), last = recs[w.at(-1)];
        return { say: `${n}: ${rows[n].val} is too new. The pointer leads to undo page ${list(at)}, where the report finds ${last.val}. ${["That is a trip to two pages for one row.", "", "Page 40 again, for another row.", "", ""][i]}`.trim(), st: { k: i + 1 } };
      }),
      { say: `The report has its five rows. It read 3 data pages and went to an undo page ${trips(5).length} times. There are ${new Set(trips(5).map(r => spot[r][0])).size} of them, and it came back to most of them later.`, st: { k: 6 } },
    ],
    draw(s) {
      const now = names[s.k - 1], w = now ? way(now) : [], all = trips(Math.min(s.k, 5));
      return [
        label("ld", 14, 20, "the table"),
        pages(rows, null, now && HOME[now]),
        names.slice(0, s.k).map(n => chip("old" + n, DX[HOME[n]] + 182 - 4 * (side(HOME[n]) > 0), DY + ROW_Y(slot[n]) + 14.5, recs[way(n).at(-1)].val, { w: 34, h: 22, size: 13, fill: n === now ? C.yellow : C.old })),
        UNDO.map(([t, no], u) => [
          undoPage("u" + no, X(u), Y, W, 126, `undo page ${no}`, { lit: w.some(r => spot[r][0] === u) }),
          recs.filter(r => r.trx === t).map(r => undoRec("r" + r.no, spot[r.no][1], spot[r.no][2], W - 16, says(r), { lit: w.includes(r.no) })),
          Array.from({ length: 3 - recs.filter(r => r.trx === t).length }, (_, i) => undoRec(`o${no}.${i}`, X(u) + 8, Y + 28 + (2 - i) * 31, W - 16, "another table", { other: true })),
        ]),
        w.map((r, i) => {
          const [u, x, y] = spot[r], cy = y + 13.5;
          if (!i) {
            // Down through the gap to the left of the undo page.
            const [a, b] = rowEnd(now), gx = X(u) - 10;
            return wire(`go${now}`, `M${a} ${b}C${a + side(HOME[now]) * 30} 160 ${gx} 140 ${gx} 205V${cy - 8}Q${gx} ${cy} ${gx + 8} ${cy}H${x}`, x, cy, { on: true });
          }
          // Back to an older page: straight to the neighbour, or below the others.
          const [pu, px, py] = spot[w[i - 1]], from = px, cp = py + 13.5, to = x + W - 16, g1 = X(pu) - 10, g2 = X(u + 1) - 10, low = Y + 136;
          return wire(`go${now}${i}`, pu - u === 1 ? `M${from} ${cp}L${to} ${cy}`
            : `M${from} ${cp}H${g1 + 8}Q${g1} ${cp} ${g1} ${cp + 8}V${low - 8}Q${g1} ${low} ${g1 - 8} ${low}H${g2 + 8}Q${g2} ${low} ${g2} ${low - 8}V${cy + 8}Q${g2} ${cy} ${g2 - 8} ${cy}H${to}`, to, cy, { on: true });
        }),
        meter("m1", 14, 372, "trips to an undo page", all.length, { size: 22, alert: s.k > 5 }),
        meter("m2", 250, 372, "different undo pages", new Set(all.map(r => spot[r][0])).size, { size: 22 }),
        meter("m3", 486, 372, "data pages", new Set(names.slice(0, s.k).map(n => HOME[n])).size, { size: 22 }),
      ];
    },
  });
}
