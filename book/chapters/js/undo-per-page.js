// Chapter 7.3: a design that isn't built. Each data page has undo pages of
// its own. The rules of the variant are in undo-per-page.html.
"use strict";

const DX = [24, 259, 494], DY = 32, UY = 190;
const slot = { Ada: 0, Ines: 1, Mira: 0, Omar: 1, Theo: 0, Uma: 1 };
const rowsOf = (rows, p) => Object.values(rows).filter(r => HOME[r.name] === p);
/** From the right edge of a data page down to a record below it. */
const down = (id, x, y1, y2, i, o) => wire(id, `M${x + PAGE_W - 7} ${y1}C${x + PAGE_W + 8 + i * 9} ${y1 + 12} ${x + PAGE_W + 8 + i * 9} ${y2 - 12} ${x + PAGE_W - 10} ${y2}`, x + PAGE_W - 10, y2, o);
/** A page's pointer to its newest undo page. */
const hang = (id, x, y1, y2, o = {}) => line(id, x + 20, y1, x + 20, y2, { stroke: o.on ? C.yellow : C.lilac, sw: o.on ? 5 : 3 });

// ------------------------------------------------------- 1 and 3. scene24

{
  const NO = [70, 80, 90];
  const scene = s => {
    const { rows, recs } = replay(OPS24, s.row), shown = recs.slice(0, s.rec);
    // Where a record is in the undo page of its data page.
    const at = r => { const p = HOME[r.name], i = recs.filter(q => HOME[q.name] === p && q.no < r.no).length; return [DX[p] + 10, UY + 28 + i * 34, p]; };
    return [
      label("ld", 24, 20, "the table"),
      label("lw", 708, 20, s.who || "", { anchor: "end", fill: C.yellow }),
      [0, 1, 2].map(p => {
        const has = shown.some(r => HOME[r.name] === p) || s.kept && p !== 1;
        return [
          dataPage("d" + p, DX[p], DY, DATA_NO[p], rowsOf(rows, p).map(r => ({ ...r, fresh: s.mark === r.name }))),
          has && hang("h" + p, DX[p], DY + 104, UY),
          undoPage("u" + p, DX[p], UY, PAGE_W, 110, has ? `undo page ${NO[p]}, for page ${DATA_NO[p]}` : "no undo page", { ghost: !has }),
        ];
      }),
      // The chain of the transaction, from its newest record to its oldest.
      s.chain && shown.slice(1).map(r => {
        const [x1, y1, p] = at(r), [x2, y2, q] = at(recs[r.no - 1]), on = s.follow === r.no, W = PAGE_W - 20;
        const a = p < q ? x1 + W : x1, b = p === q ? x2 : p < q ? x2 : x2 + W, c = y1 + 13.5, d = y2 + 13.5;
        const path = p === q ? `M${a} ${c}C${a - 24} ${c} ${b - 24} ${d} ${b} ${d}`
          : p < q ? `M${a} ${c}C${a + 80} 322 ${b - 80} 322 ${b} ${d}` : `M${a} ${c}C${a - 80} ${c + 6} ${b + 80} ${d + 6} ${b} ${d}`;
        return wire("t" + r.no, path, b, d, { on, dash: "6 6" });
      }),
      Object.values(rows).map(r => r.ptr !== null && down(`p${r.name}${r.ptr}`, DX[HOME[r.name]], DY + ROW_Y(slot[r.name]) + 14.5, at(recs[r.ptr])[1] + 13.5, 1, { on: s.see === r.name })),
      shown.map(r => { const [x, y] = at(r); return undoRec("r" + r.no, x, y, PAGE_W - 20, says(r), { no: r.no, fresh: s.fresh === r.no }); }),
      s.touched !== undefined && [text("ct", 24, 340, s.touched, { size: 22 }), label("ctn", 46, 338, `undo page${s.touched === 1 ? "" : "s"} ${s.verb || "written"} so far`)],
    ];
  };

  story("beside", {
    title: "Transaction 24, with undo beside the data",
    alt: "Three data pages. When a row changes, its old version goes to an undo page right below its data page.",
    h: 356,
    steps: [
      { say: "The same accounts as in “One log per transaction”, and the same transaction. No data page has an undo page yet, because nothing old has to be kept.", st: { rec: 0, row: 0, who: "transaction 24", touched: 0 } },
      { say: "Transaction 24 is about to change Ada's row. Data page 7 would get an undo page, and remember its number. The old version goes in there.", st: { rec: 1, fresh: 0, touched: 1 } },
      { say: "Then the row changes and gets its pointer, just as it does in the engine.", st: { row: 1, fresh: null, mark: "Ada", see: "Ada" } },
      { say: "Theo is in data page 9. That one has a history of its own, so it needs an undo page of its own. Here the engine would have gone on in the page it already had.", st: { rec: 2, row: 2, fresh: 1, mark: "Theo", see: "Theo", touched: 2 } },
      { say: "The record for Uma's new row goes there as well. In this design it isn't the kind of change that matters, but the place.", st: { rec: 3, row: 3, fresh: 2, mark: "Uma", see: "Uma" } },
      { say: "And Ada's second change goes back to undo page 70. Each undo page now holds the history of one data page, and nothing else.", st: { rec: 4, row: 4, fresh: 3, mark: "Ada", see: "Ada" } },
      { say: "Transaction 24 commits. Data page 8 wasn't changed, so it has no undo page. The other two keep theirs until nobody needs the old versions.", st: { fresh: null, mark: null, see: null, who: "24 has committed" } },
    ],
    draw: scene,
  });

  story("find", {
    title: "Finding the way back",
    alt: "The same pages. A dashed chain ties the records of the transaction together, from undo page 70 to undo page 90 and back.",
    h: 356,
    steps: [
      { say: "This time 24 wants to take everything back. Its records are in the undo pages of other data pages. So each record would also say where the transaction's previous one is. This is the dashed chain.", st: { rec: 4, row: 4, kept: true, chain: true, who: "24 rolls back", touched: 0, verb: "read" } },
      { say: "The transaction knows its newest record, number 3. It is in undo page 70 and puts 90 back into Ada's row.", st: { row: 3, fresh: 3, mark: "Ada", see: null, touched: 1 } },
      { say: "From there the chain leads to undo page 90. Number 2 removes Uma's row.", st: { rec: 3, row: 2, fresh: 2, mark: null, touched: 2 } },
      { say: "Number 1 is in the same page and gives Theo's row its 110 back.", st: { rec: 2, row: 1, fresh: 1, mark: "Theo" } },
      { say: "Number 0 is in page 70 again. After that, all is as it was.", st: { rec: 1, row: 0, fresh: 0, mark: "Ada" } },
      { say: "Two undo pages, the same as in the engine, because 24 is so small. But if it had changed rows in a hundred data pages, it would have to visit a hundred undo pages.", st: { rec: 0, fresh: null, mark: null, who: "24 is over" } },
    ],
    draw: scene,
  });
}

// ------------------------------------------------------------ 2. the past

{
  const { rows, recs } = replay(OPS30, OPS30.length), NO = [70, 80, 90];
  const of = p => recs.filter(r => HOME[r.name] === p), H = 28 + 4 * 31 + 4;
  const oldest = n => of(HOME[n]).find(r => r.name === n);
  const found = p => rowsOf(rows, p).map(r => `${r.name} ${oldest(r.name).val}`).join(" and ");
  story("reach", {
    title: "The report again",
    alt: "Three data pages, each with its undo page below. The report reads one undo page for each data page and has all old versions of its rows.",
    h: 428,
    steps: [
      { say: "The same report as in “One log per transaction”, after the same transactions, 30 to 33. This time their undo records are sorted by data page.", st: { k: 0 } },
      { say: `The report reads data page 7 and then its undo page. All old versions are there. It goes through them once, from the newest to the oldest, and has ${found(0)}.`, st: { k: 1 } },
      { say: `The same for data page 8. One undo page gives it ${found(1)}, although three transactions wrote there.`, st: { k: 2 } },
      { say: `And page 9: ${found(2)}. That makes 3 trips to undo pages. With one log per transaction there were 9 for the same rows.`, st: { k: 3 } },
      { say: "There is one more advantage. The data page says at once where its whole history is. In the engine, a reader learns where the second undo page is only when it has read the first.", st: { k: 3, next: true } },
    ],
    draw: s => [
      label("ld", 24, 20, "the table"),
      [0, 1, 2].map(p => {
        const on = s.k === p + 1 && !s.next || s.next;
        return [
          dataPage("d" + p, DX[p], DY, DATA_NO[p], rowsOf(rows, p), { lit: on }),
          hang("h" + p, DX[p], DY + 104, UY, { on }),
          p < s.k && rowsOf(rows, p).map(r => chip("old" + r.name, DX[p] + 178, DY + ROW_Y(slot[r.name]) + 14.5, oldest(r.name).val, { w: 34, h: 22, size: 13, fill: on && !s.next ? C.yellow : C.old })),
          undoPage("u" + p, DX[p], UY, PAGE_W, H, `undo page ${NO[p]}, for page ${DATA_NO[p]}`, { lit: on }),
          of(p).map((r, i) => undoRec("r" + r.no, DX[p] + 10, UY + 28 + i * 31, PAGE_W - 20, says(r), { lit: on && !s.next && oldest(r.name) === r })),
        ];
      }),
      meter("m1", 24, 380, "trips to an undo page", s.k, { size: 22, alert: s.k === 3 }),
      meter("m2", 259, 380, "different undo pages", s.k, { size: 22 }),
      meter("m3", 494, 380, "data pages", s.k, { size: 22 }),
    ],
  });
}

// ----------------------------------------------------------- 4. the clean-up

story("clean", {
  title: "A page is cleaned when someone comes by",
  alt: "Two data pages with undo pages full of old records. A transaction changes a row in the first one and clears its undo page on the way. The second one is visited by nobody.",
  h: 368,
  steps: [
    { say: "Some time later, all readers from before have gone. Nobody needs the old versions of data pages 7 and 8 any more, but they are still there.", st: { a: ["Ada 120, by 12", "Ines 90, by 15", "Ada 100, by 30"], ines: [70, 31, 1], who: "" } },
    { say: "Transaction 40 wants to change Ines's row. It has data page 7 in its hands anyway, so it would look into the undo page as well. No open view needs these three records.", st: { who: "transaction 40", look: true } },
    { say: "So it throws them out. There is no list to work through, and purge doesn't have to come here at all.", st: { a: [], look: false, ines: [70, 31, null] } },
    { say: "Then it does its own work, with an empty undo page in front of it.", st: { a: ["Ines 70, by 31"], ines: [75, 40, 0], fresh: true } },
    { say: "But nobody comes to data page 8. Its undo page would stay forever. So there would still have to be a purge in the background, and it would need a list of the pages where something is left.", st: { fresh: false, who: "", left: true } },
  ],
  draw: s => {
    const X = [110, 408];
    return [
      label("lw", 708, 20, s.who, { anchor: "end", fill: C.yellow }),
      dataPage("d0", X[0], DY, 7, [{ name: "Ada", val: 90, by: 32, ptr: s.a.length === 3 ? 2 : null }, { name: "Ines", val: s.ines[0], by: s.ines[1], ptr: s.ines[2], fresh: s.fresh }], { lit: s.look }),
      dataPage("d1", X[1], DY, 8, [{ name: "Mira", val: 110, by: 33, ptr: 1 }, { name: "Omar", val: 110, by: 32, ptr: 1 }]),
      hang("h0", X[0], DY + 104, UY, { on: s.look }), hang("h1", X[1], DY + 104, UY),
      undoPage("u0", X[0], UY, PAGE_W, 160, "undo page 70, for page 7", { lit: s.look }),
      undoPage("u1", X[1], UY, PAGE_W, 160, "undo page 80, for page 8", { lit: s.left }),
      s.a.map((t, i) => undoRec(`a${t}`, X[0] + 10, UY + 28 + i * 32, PAGE_W - 20, t, { fresh: s.fresh })),
      !s.a.length && label("em", X[0] + 107, UY + 86, "empty", { anchor: "middle" }),
      ["Mira 100, by 12", "Omar 80, by 19", "Omar 100, by 31", "Mira 130, by 30"].map((t, i) => undoRec(`b${i}`, X[1] + 10, UY + 28 + i * 32, PAGE_W - 20, t)),
    ];
  },
});

// -------------------------------------------------------------- 5. a split

story("cut", {
  title: "A data page splits",
  alt: "Data page 8 has four rows and an undo page. When it splits, two rows move to a new data page 12, and both point to the same undo page. Later page 12 gets an undo page of its own.",
  h: 428,
  steps: [
    { say: "Data page 8 has filled up. Two of its rows have old versions in undo page 80.", st: { left: ["Mira", "Nora", "Omar", "Paul"], right: [], own: false } },
    { say: "An account for Nils has to go between Mira and Nora. The page splits, and Omar and Paul move to a new data page 12. Their pointers still lead to undo page 80, because nothing has moved there.", st: { left: ["Mira", "Nils", "Nora"], right: ["Omar", "Paul"], fresh: "Nils", nils: true } },
    { say: "So page 12 must remember undo page 80 as well. Now two data pages share a history, and a report that reads page 12 finds records about Mira there too.", st: { fresh: null, share: true } },
    { say: "Paul's row changes. From now on page 12 has an undo page of its own, number 120. For what is older, that one refers to undo page 80.", st: { own: true, share: false, fresh: "Paul" } },
    { say: "Undo page 80 can only go when neither data page needs it. Then both of them, or their undo pages, have to be told. So somebody has to keep count of who refers to it.", st: { fresh: null, both: true } },
  ],
  draw: s => {
    const X = [110, 408], Y2 = 230, H = 172;
    const val = { Mira: [110, 33, 0], Nils: [50, 41, 0], Nora: [60, 21, null], Omar: [110, 32, 1], Paul: s.own ? [85, 42, 3] : [75, 22, null] };
    const mk = ns => ns.map(n => ({ name: n, val: val[n][0], by: val[n][1], ptr: val[n][2], fresh: s.fresh === n }));
    const recs = ["Mira 130, by 30", "Omar 100, by 31", ...(s.nils ? ["Nils: remove"] : [])];
    return [
      dataPage("d0", X[0], 14, 8, mk(s.left), { slots: 4 }),
      s.right.length > 0 && dataPage("d1", X[1], 14, 12, mk(s.right), { slots: 4 }),
      hang("h0", X[0], 186, Y2, { on: s.both }),
      undoPage("u0", X[0], Y2, PAGE_W, H, s.right.length ? "undo page 80, for 8 and 12" : "undo page 80, for page 8", { lit: s.share || s.both }),
      recs.map((t, i) => undoRec("a" + i, X[0] + 10, Y2 + 30 + i * 33, PAGE_W - 20, t, { fresh: s.nils && i === 2 && s.fresh === "Nils" })),
      s.right.length > 0 && !s.own && shape("s1", 0, 0, `M${X[1] + 20} 186C${X[1] + 20} 270 ${X[0] + PAGE_W + 60} 300 ${X[0] + PAGE_W} 340`, null, { stroke: s.share ? C.yellow : C.lilac, sw: s.share ? 5 : 3 }),
      s.own && [
        hang("h1", X[1], 186, Y2),
        undoPage("u1", X[1], Y2, PAGE_W, H, "undo page 120, for page 12"),
        undoRec("b0", X[1] + 10, Y2 + 30, PAGE_W - 20, "Paul 75, by 22", { fresh: s.fresh === "Paul" }),
        label("b1", X[1] + 12, Y2 + 114, "older: in undo page 80", { fill: s.both ? C.yellow : C.light }),
        arrow("s2", X[1] + 4, Y2 + 110, X[0] + PAGE_W + 6, Y2 + 110, { stroke: s.both ? C.yellow : C.lilac, sw: s.both ? 5 : 3 }),
      ],
    ];
  },
});
