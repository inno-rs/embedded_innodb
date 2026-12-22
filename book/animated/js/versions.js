"use strict";

// One row, its older versions, and a reader that needs one of them.
story("chain", {
  title: "Mira's balance, in three versions",
  alt: "A row in its page, and older versions of it in the undo log. A reader follows roll pointers from the newest version to the one its view can see.",
  h: 430,
  steps: [
    { say: "Mira has 120. The row also stores who wrote it last, transaction 12, which committed long ago.", st: { v: [12] } },
    { say: "Transaction 24 changes the balance to 80, right there in the page. First it saves the old value in an undo record, and the row's roll pointer now leads to it.", st: { v: [24, 12], open: 24 } },
    { say: "A reader arrives and opens a read view. The view notes that 24 is still active and that the next transaction will be 28.", st: { view: 1 } },
    { say: "Transaction 24 commits. The reader's view is a snapshot, so it doesn't change: 24 stays on its list.", st: { open: 0 } },
    { say: "Transaction 31 sets the balance to 50. Another undo record is written, and the chain gets longer.", st: { v: [31, 24, 12], open: 31 } },
    { say: "Now the reader looks at the row. The page says 31 wrote it. That is not below 28, so 31 started after the view was opened. Not visible.", st: { at: 31, no: [31] } },
    { say: "It follows the roll pointer and rebuilds the version before: 80, written by 24. That one is on the view's list of active transactions. Not visible either.", st: { at: 24, no: [31, 24] } },
    { say: "One more step back: 120, written by 12. That is below 24, the oldest transaction active back then, so it had committed. The reader gets 120, and it never waited for anyone.", st: { at: 12, yes: 12 } },
    { say: "A second reader starts now, while 31 is still active. Its view has 24 as finished, so for the same row it gets 80. Both answers are right.", st: { second: 1 } },
  ],
  draw(s) {
    const VAL = { 12: 120, 24: 80, 31: 50 }, W = 236, Y = 62, H = 134;
    const X = i => 40 + i * 322, xOf = id => X(s.v.indexOf(id));
    const card = (id, i) => {
      const x = X(i), old = i > 0, lit = s.at === id || (s.second && id === 24);
      // Versions the reader has passed step back.
      const dim = s.no?.includes(id) && !lit ? .55 : 1;
      // A new version comes in from above; the one it replaces moves right.
      const t = (key, dx, dy, str, o) => text(`${key}${id}`, x + dx, Y + dy, str, { fill: C.ink, o: dim, from: { y: Y + dy - 50 }, ...o });
      return [
        rect("v" + id, x, Y, W, H, old ? C.undo : C.paper, { o: dim, stroke: lit ? C.dirty : C.stage, sw: lit ? 6 : 0, from: { y: Y - 50 } }),
        t("n", 16, 30, "Mira", { size: 18 }),
        t("b", 16, 72, VAL[id], { size: 38, weight: 800 }),
        t("w", 16, 98, `written by ${id}`, { size: 17 }),
        t("p", 16, 121, id === 12 ? "roll pointer: its insert" : "roll pointer", { size: 15, weight: 500 }),
        i + 1 < s.v.length && arrow("a" + id, x + 104, Y + 116, X(i + 1) - 4, Y + 116, { stroke: C.dirty, sw: 3 }),
        s.open === id && text("open" + id, x + W, Y - 14, `${id} is active`, { size: 16, anchor: "end", fill: C.lock }),
      ];
    };
    const rx = s.at ? xOf(s.at) : 40;
    return [
      text("pt", X(0), Y - 14, "In the page", { size: 17, fill: C.quiet }),
      s.v.length > 1 && text("ut", X(1), Y - 14, "In the undo log", { size: 17, fill: C.quiet }),
      s.v.map(card),
      s.view && [
        box("r", rx, 248, 104, 38, C.dirty, "Reader", { size: 19, from: { y: 330 } }),
        s.at && arrow("ra", rx + 52, 246, rx + 52, Y + H + 6, { stroke: C.dirty, sw: 3 }),
        s.at && text("verdict", rx + 118, 274, s.yes ? "gets 120" : "not visible", { size: 19, weight: 750 }),
        rect("vp", 40, 312, 620, 98, C.deep, { r: 5 }),
        text("v0", 58, 341, "The reader's view", { size: 18, weight: 750 }),
        text("v1", 58, 368, "Below 24: visible", { size: 17 }),
        text("v2", 58, 394, "28 or above: not visible", { size: 17 }),
        text("v3", 330, 368, "Active when it opened: 24", { size: 17 }),
        text("v4", 330, 394, "Anything else in between: visible", { size: 17 }),
      ],
      s.second && [
        box("r2", X(1), 248, 150, 38, C.dirty, "Second reader", { size: 19, from: { y: 330 } }),
        arrow("ra2", X(1) + 75, 246, X(1) + 75, Y + H + 6, { stroke: C.dirty, sw: 3 }),
        text("ver2", X(1) + 164, 274, "gets 80", { size: 19, weight: 750 }),
      ],
    ];
  },
});

// The visibility test, one transaction id at a time.
sim("view", {
  title: "Is this version visible?",
  alt: "Transaction ids from 10 to 32 with one read view. Ids below 17 are visible, 17, 22 and 23 are not because they were active, and ids from 27 are not because they started later.",
  h: 250,
  setup(s) {
    const LO = 10, HI = 32, UP = 17, LOW = 27, ACTIVE = [17, 22, 23], P = 40, X = id => 21 + (id - LO) * P, Y = 100;
    // ReadView::sees_trx_id, with its reasons.
    const test = id => {
      if (id < UP) return [true, `${id} is below ${UP}, the oldest transaction that was active, so it had finished when the view opened.`];
      if (id >= LOW) return [false, `${id} is not below ${LOW}, the next id to be given out, so it started after the view opened.`];
      if (ACTIVE.includes(id)) return [false, `${id} is on the list of transactions that were active when the view opened.`];
      return [true, `${id} is between ${UP} and ${LOW} but not on the active list, so it had finished when the view opened.`];
    };
    const span = (id, a, b, label) => [
      rect(id, X(a), Y + 58, (b - a + 1) * P - 5, 5, C.quiet, { r: 2 }),
      text(id + "t", X(a), Y + 88, label, { size: 16, fill: C.quiet }),
    ];
    function show(id, dur = 220) {
      const [seen, why] = test(id), x = X(id) + 17;
      s.draw([
        Array.from({ length: HI - LO + 1 }, (_, i) => {
          const t = LO + i, on = test(t)[0], act = ACTIVE.includes(t);
          return box("t" + t, X(t), Y, P - 5, 46, on ? C.paper : act ? C.lock : C.deep, t,
            { size: 18, ink: on || act ? C.ink : C.quiet, stroke: t === id ? C.dirty : C.stage, sw: t === id ? 5 : 0 });
        }),
        arrow("m", x, 58, x, Y - 6, { stroke: C.dirty, sw: 3 }),
        text("mt", Math.max(90, Math.min(870, x)), 46, seen ? "visible" : "not visible", { size: 22, weight: 800, anchor: "middle", fill: C.dirty }),
        span("a", LO, UP - 1, "finished before"),
        span("b", UP, LOW - 1, "check the list: 17, 22 and 23 were active"),
        span("c", LOW, HI, "started later"),
      ], dur);
      s.say(`${seen ? "Visible." : "Not visible."} ${why}${seen ? "" : " The reader follows the roll pointer to the version before."}`);
      return seen;
    }
    const range = make("input", { type: "range", min: LO, max: HI, value: 20 });
    const out = make("output", { textContent: 20 });
    range.oninput = () => { out.textContent = range.value; show(+range.value); };
    range.style.maxWidth = "52vw";
    s.bar.append(make("label", { style: "flex-wrap: wrap" }, "Row last written by transaction", range, out));
    show(20, 0);
  },
});
