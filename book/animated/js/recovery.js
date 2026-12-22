"use strict";

(() => {
  const PX = i => 32 + i * 168, PW = 150, PY = 196, RX = i => 32 + i * 130, RW = 120, RY = 56;
  const PAGES = ["ada", "mira", "ines", "omar"], NAME = { ada: "Ada", mira: "Mira", ines: "Ines", omar: "Omar" };
  const LOG = [
    [110, "T1: Ada 80"], [120, "T1: Mira 120"], [130, "T1 commits"], [140, "T2: Ines 60"], [150, "T2: Omar 1"],
  ];
  // Each page is drawn as two halves, so that a torn one can come apart.
  const card = (id, x, y, val, lsn, o = {}) => {
    const fill = o.dirty ? C.dirty : C.paper, t = o.torn ? 9 : 0, base = { r: 0, from: o.from };
    const line = o.lit ? { stroke: C.redo, sw: 5 } : { stroke: C.stage, sw: 0 };
    const shift = (dx, dy) => o.from && { from: { x: o.from.x + dx, y: o.from.y + dy } };
    return [
      rect(id + "b", x + t, y + 48 + t, PW, 48, fill, { ...base, ...line }),
      rect(id + "a", x, y, PW, 49, fill, { ...base, ...line }),
      o.lit && rect(id + "j", x + 2, y + 40, PW - 4, 16, fill, { r: 0 }),
      text(id + "n", x + 12, y + 27, o.name, { fill: C.ink, size: 18, ...shift(12, 27) }),
      text(id + "l", x + PW - 10, y + 27, lsn, { fill: C.ink, size: 15, mono: 1, weight: 500, anchor: "end", ...shift(PW - 10, 27) }),
      text(id + "v", x + 12 + t, y + 82 + t, val, { fill: C.ink, size: 30, weight: 800, ...shift(12, 82) }),
      o.torn && text(id + "e", x + PW - 10 + t, y + 80 + t, "90", { fill: C.ink, size: 15, mono: 1, weight: 500, anchor: "end" }),
    ];
  };

  story("recover", {
    title: "Restarting after a power cut",
    alt: "A log with records at 110 to 150 and four account pages. Recovery repairs a torn page, repeats the logged changes, and undoes the transaction that never committed.",
    h: 440,
    steps: [
      { say: "The power fails. Transaction 1 had moved 20 from Ada to Mira and committed. Transaction 2 had only taken 40 from Ines. The number in a page's corner is the log position of its last change.",
        st: { ada: [100, 90], mira: ["?", 120], ines: [100, 90], omar: [100, 90], torn: 1, sum: "?" } },
      { say: "The engine starts with the log. The newest checkpoint is at 100: every change before that is in the data files. There is log after it, so the last shutdown wasn't a clean one.", st: { ck: 1 } },
      { say: "Mira's page was being written when the power went. It begins with 120 and ends with 90, so it is half new, half old. The whole copy in the doublewrite area replaces it.",
        st: { torn: 0, fixed: 1, mira: [120, 120], sum: 420, on: "mira" } },
      { say: "Now the log is read to its end. The last group of records has no end marker, so it was cut off while it was being written. It is ignored, and new log will be written over it.", st: { cut: 1, on: 0, fixed: 0 } },
      { say: "Redo, record 110. Ada's page is at 90, older than the record, so the change is made again. This is the committed transfer that the data file had missed.", st: { rec: 0, on: "ada", ada: [80, 110], sum: 400 } },
      { say: "Record 120. Mira's page is at 120 already, so it has this change. The record is skipped.", st: { rec: 1, on: "mira" } },
      { say: "Record 140. Ines's page is older, so this change is made again too, although nobody committed it. Redo doesn't ask who committed. It only brings the pages up to date.", st: { rec: 3, on: "ines", ines: [60, 140], sum: 360 } },
      { say: "Now the pages are as they were at the crash, and that includes the undo log. It shows that transaction 2 was still active. Until it is undone, 40 is missing.", st: { rec: -1, on: 0, trx: 1 } },
      { say: "Transaction 2 is rolled back: Ines gets the 40 back. This is an ordinary change, so it is logged too, starting where the cut-off group was.", st: { undo: 1, on: "ines", ines: [100, 150], sum: 400 } },
      { say: "The accounts add up to 400. The committed transfer is there, and the unfinished one has been taken out.", st: { on: 0, done: 1 } },
    ],
    draw(s) {
      const hit = PAGES.indexOf(s.on);
      return [
        text("lt", 32, 34, "Log file", { size: 18 }),
        s.ck && [text("ckt", 112, 34, "read from checkpoint 100", { size: 15, fill: C.quiet }),
          rect("ckl", 20, 46, 5, 72, C.paper, { r: 0, from: { y: 0, o: 0 } })],
        LOG.map(([lsn, s2], i) => {
          if (i === 4 && s.undo) return null;
          const lost = i === 4;
          return [
            box("r" + lsn, RX(i), RY, RW, 38, C.redo, s2, { size: 16, stroke: s.rec === i ? C.paper : C.stage, sw: s.rec === i ? 5 : 0,
              o: lost && s.cut ? .3 : 1, dash: "none", to: { y: RY - 40 } }),
            text("l" + lsn, RX(i) + 2, RY + 60, lsn, { size: 14, mono: 1, weight: 500, fill: C.quiet }),
            // The cut-off group ends in a ragged edge.
            lost && [0, 1, 2].map(k => rect("rag" + k, RX(i) + RW - 12 + (k % 2) * 6, RY + k * 13, 14, 13, C.stage, { r: 0 })),
          ];
        }),
        s.undo && [box("r150u", RX(4), RY, RW, 38, C.undo, "undo: Ines 100", { size: 16, from: { x: PX(2), y: PY } }),
          text("l150u", RX(4) + 2, RY + 60, 150, { size: 14, mono: 1, weight: 500, fill: C.quiet })],
        !s.cut && text("mark", RX(5) + 6, RY + 25, "no end marker", { size: 16, fill: C.quiet }),
        s.cut && !s.undo && text("mark2", RX(5) + 6, RY + 25, "ignored", { size: 16, fill: C.quiet }),
        text("pt", 32, 180, "Pages", { size: 18 }),
        s.rec >= 0 && arrow("go", RX(s.rec) + RW / 2, RY + 44, PX(hit) + PW / 2, PY - 8, { stroke: C.redo, sw: 3 }),
        PAGES.map((p, i) => card(p, PX(i), PY, ...s[p], { name: NAME[p], torn: s.torn && p === "mira", lit: s.on === p,
          dirty: !s.done && ((p === "ada" && s[p][1] > 90) || (p === "ines" && s[p][1] > 90)) })),
        text("st", 716, 226, "Accounts add up to", { size: 17, fill: C.quiet }),
        text("sv", 716, 274, s.sum, { size: 48, weight: 800, fill: s.sum === 400 ? C.paper : C.dirty }),
        text("dt", 32, 346, "Doublewrite area", { size: 18 }),
        box("dwc", 32, 358, 206, 40, s.fixed ? C.paper : C.clean, "Mira 120, whole copy", { size: 17, o: s.fixed || s.torn ? 1 : .45 }),
        s.fixed && arrow("dwa", 212, 352, PX(1) + 46, PY + 104, { sw: 3 }),
        s.trx && [
          text("tt", 368, 346, "Transactions in the undo log", { size: 18, from: { y: 366 } }),
          box("t1", 368, 358, 190, 40, C.undo, "T1 committed", { size: 17, from: { x: 368, y: 390 } }),
          box("t2", 568, 358, 190, 40, s.undo ? C.undo : C.dirty, s.undo ? "T2 rolled back" : "T2 active", { size: 17, from: { x: 568, y: 390 } }),
        ],
      ];
    },
  });
})();
