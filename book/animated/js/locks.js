"use strict";

// Record and gap locks on a short stretch of an index.
sim("gaps", {
  title: "What does a lock stop?",
  middle: true,
  alt: "Four rows with keys 10, 20, 30 and 40 on a line. Transaction A locks row 30, the gap before it, or both. Transaction B then tries to insert, update or lock.",
  h: 316,
  setup(s) {
    const KEYS = [10, 20, 30, 40], X = k => 40 + (k - 5) * 22, W = 78, Y = 118, H = 62;
    const NAME = { rec: "record lock", gap: "gap lock", next: "next-key lock" };
    let a = "next", b = null;
    // The cases of lock_rec_has_to_wait that these requests can meet. A's
    // lock and every request of B are exclusive.
    const TRY = {
      ins25: {
        at: 25, label: "insert 25", waits: () => a !== "rec",
        why: { rec: "A locked row 30 but not the gap before it, so new rows may go in there.",
          gap: "An insert into the gap has to wait for a gap lock on it.",
          next: "A next-key lock covers the gap too, so the insert has to wait." },
      },
      ins35: {
        at: 35, label: "insert 35", waits: () => false,
        why: { rec: "The gap between 30 and 40 belongs to row 40, and A has no lock there.",
          gap: "This is a different gap. The one between 30 and 40 belongs to row 40, and A has no lock there.",
          next: "A next-key lock reaches back from its row, not forward. The gap between 30 and 40 belongs to row 40." },
      },
      upd30: {
        at: 30, label: "update 30", waits: () => a !== "gap",
        why: { rec: "A has the row itself, so B has to wait.",
          gap: "A gap lock says nothing about the row at its end, so B may lock and change row 30.",
          next: "A next-key lock covers the row as well as the gap, so B has to wait." },
      },
      gap30: {
        at: 25, label: "lock the gap", waits: () => false,
        why: { rec: "A locked the row, not the gap.",
          gap: "Both now hold an exclusive lock on the same gap. Gap locks only stop inserts, never each other. From here on, neither of them can insert into it.",
          next: "A gap lock never waits, not even for another exclusive lock on the same gap. It only stops inserts." },
      },
    };
    function nodes() {
      const g0 = X(20) + W / 2 + 6, g1 = X(30) - W / 2 - 6;
      const lockGap = a !== "rec", lockRow = a !== "gap";
      const t = b && TRY[b], waits = t?.waits();
      const inserted = b?.startsWith("ins") && !waits;
      const bx = t && X(t.at);
      return [
        arrow("line", 30, Y + H / 2, 930, Y + H / 2, { stroke: C.faint, head: false, sw: 3 }),
        // The gap keeps its node, so a change of lock kind moves the edges.
        rect("lk", lockGap ? g0 : X(30) - W / 2 - 9, Y - 12, lockGap ? (lockRow ? X(30) + W / 2 + 9 - g0 : g1 - g0) : W + 18, H + 24, C.lock, { r: 5 }),
        b === "gap30" && rect("lkb", g0 + 9, Y - 3, g1 - g0 - 18, H + 6, C.stage, { r: 4, stroke: C.paper, dash: "7 6", sw: 3, o: 1 }),
        KEYS.map(k => box("k" + k, X(k) - W / 2, Y, W, H, b === "upd30" && k === 30 && !waits ? C.dirty : C.paper, k, { size: 26, weight: 800 })),
        text("al", (lockGap && lockRow ? (g0 + X(30) + W / 2) / 2 : lockGap ? (g0 + g1) / 2 : X(30)), Y - 28, `A: exclusive ${NAME[a]}`, { size: 19, anchor: "middle", fill: C.lock, weight: 750 }),
        t && [
          b.startsWith("ins")
            ? box("bi" + t.at, bx - 33, waits ? Y + H + 30 : Y + 5, 66, H - 10, C.dirty, t.at, { size: 24, weight: 800, from: { y: 262, x: bx - 33 } })
            : null,
          !inserted && arrow("ba" + b, bx, waits && b.startsWith("ins") ? Y + H + 28 : 236, bx, Y + H + (waits ? 14 : 8), { stroke: waits ? C.lock : C.paper, sw: 3 }),
          text("bt" + b, bx, 290, `B: ${t.label}`, { size: 19, anchor: "middle", weight: 750 }),
          text("br" + b + waits, bx + 92, 290, waits ? "waits" : "granted", { size: 19, weight: 750, fill: waits ? C.lock : C.undo }),
        ],
      ];
    }
    function lock(kind) {
      a = kind; b = null;
      s.draw(nodes());
      s.say({ rec: "A has locked row 30 and nothing else.",
        gap: "A has locked the space between 20 and 30, but neither of those rows. The lock is stored on row 30.",
        next: "A has locked row 30 and the space before it. A range scan under repeatable read takes this kind of lock." }[kind]);
    }
    async function attempt(id) {
      b = null; s.draw(nodes(), 200); await s.wait(180);
      b = id;
      s.draw(nodes());
      s.say(`${TRY[id].waits() ? "B waits." : "B goes ahead."} ${TRY[id].why[a]}`);
      await s.wait(300);
    }
    s.button("A: lock row 30", () => lock("rec"));
    s.button("A: lock the gap before 30", () => lock("gap"));
    s.button("A: lock both (next-key)", () => lock("next"));
    s.bar.append(make("span", { style: "flex-basis:100%" }));
    s.button("B: insert 25", () => attempt("ins25"), { cls: "hot" });
    s.button("B: insert 35", () => attempt("ins35"), { cls: "hot" });
    s.button("B: update 30", () => attempt("upd30"), { cls: "hot" });
    s.button("B: lock the gap before 30", () => attempt("gap30"), { cls: "hot" });
    s.draw(nodes(), 0);
    s.say("A has locked row 30 and the space before it. Choose something for B to try.");
  },
});

// Two transactions that wait for each other.
story("deadlock", {
  title: "Two transactions, each waiting for the other",
  alt: "Transaction A holds row 10 and waits for row 20. Transaction B holds row 20 and asks for row 10. A is rolled back and B continues.",
  h: 372,
  steps: [
    { say: "Two transactions start. They will change the same two rows, but in opposite order.", st: { a: "has changed nothing", b: "has changed 3 other rows", v10: 100, v20: 100 } },
    { say: "A locks row 10 and changes it.", st: { a10: "hold", v10: 80, a: "has changed 1 row" } },
    { say: "B locks row 20 and changes it. Nobody is in anyone's way yet.", st: { b20: "hold", v20: 70, b: "has changed 4 rows" } },
    { say: "A asks for row 20. B has it, so A waits. Before it goes to sleep, the engine checks whether B is waiting for A. It isn't.", st: { a20: "wait" } },
    { say: "B asks for row 10. The engine checks again, starting from B: B would wait for A, and A waits for B. That is a circle, and it would never end.", st: { b10: "wait", ring: 1 } },
    { say: "One of them has to go. The engine adds up undo records and locks: A has 1 + 3, B has 4 + 3. A is the lighter one, so A is the victim, although B closed the circle.", st: { weigh: 1 } },
    { say: "A is rolled back. Row 10 gets its old value from undo, A's locks are gone, and its caller gets DB_DEADLOCK.", st: { a10: 0, a20: 0, v10: 100, ring: 0, dead: 1, a: "rolled back", b10: "ask" } },
    { say: "B gets row 10 and carries on. A's caller can start its transaction again, and this time it will simply wait for its turn.", st: { b10: "hold", v10: 70, weigh: 0, b: "has changed 5 rows" } },
  ],
  draw(s) {
    const T = { a: [30, "Transaction A"], b: [710, "Transaction B"] };
    const row = (k, y, v, dirty) => [
      rect("r" + k, 385, y, 190, 84, dirty ? C.dirty : C.paper, { stroke: C.stage, sw: 0 }),
      text("rk" + k, 401, y + 32, `Row ${k}`, { fill: C.ink, size: 19 }),
      text("rv" + k, 401, y + 66, v, { fill: C.ink, size: 28, weight: 800 }),
    ];
    const who = (t, note, weight) => [
      rect("t" + t, T[t][0], 130, 220, 112, C.deep, { r: 5, stroke: s.ring ? C.lock : C.deep, sw: 3, o: t === "a" && s.dead ? .55 : 1 }),
      text("tn" + t, T[t][0] + 16, 162, T[t][1], { size: 22, weight: 800 }),
      text("ts" + t, T[t][0] + 16, 188, note, { size: 17, fill: C.quiet }),
      s.weigh && text("tw" + t, T[t][0] + 16, 224, weight, { size: 19, weight: 750, fill: C.dirty }),
    ];
    // An arrow from a transaction to a row: solid if held, dashed if waiting.
    const link = (id, how, x1, y1, x2, y2, side) => how && [
      arrow("l" + id, x1, y1, x2, y2, { stroke: how === "hold" ? C.paper : C.lock, sw: how === "hold" ? 5 : 4, dash: how === "hold" ? null : "9 8", head: how !== "hold" }),
      text("lt" + id, (x1 + x2) / 2 + side * 6, (y1 + y2) / 2 + (y2 < y1 ? -14 : 28), how === "hold" ? "has it" : how === "wait" ? "waits" : "next in line",
        { size: 17, anchor: side < 0 ? "end" : "start", fill: how === "hold" ? C.paper : C.lock }),
    ];
    return [
      row(10, 40, s.v10, s.a10 === "hold" || s.b10 === "hold"),
      row(20, 250, s.v20, s.b20 === "hold"),
      who("a", s.a, "1 undo record + 3 locks = 4"), who("b", s.b, "4 undo records + 3 locks = 7"),
      link("a10", s.a10, 252, 152, 383, 82, -1), link("a20", s.a20, 252, 220, 383, 290, -1),
      link("b20", s.b20, 708, 220, 577, 290, 1), link("b10", s.b10, 708, 152, 577, 82, 1),
      s.dead && text("dead", 140, 270, "DB_DEADLOCK", { size: 20, weight: 800, anchor: "middle", fill: C.lock, from: { y: 250 } }),
    ];
  },
});
