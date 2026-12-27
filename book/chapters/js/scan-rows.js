// "Several rows at once": how a scan takes rows from a page before they are
// asked for (Prebuilt in src/row/row0sel.rs), and what can go wrong with them.
"use strict";

// ------------------------------------------------------------- 1. batches

{
  const PER = 12, ROWS = 2 * PER, MOST = 15, SHORT = 5, HIGH = 392;
  const PX = i => 38 + i % PER * 58, PY = i => 78 + Math.floor(i / PER) * 78, CX = i => 34 + i * 47.4;
  machine("batches", {
    title: "The rows of a page, one by one and several at once",
    alt: "Two leaves with twelve rows each, and below them a row of places for copies. The scan visits a leaf, copies some rows, and gives them to the program one by one. Counters show the visits to pages and the rows that were copied for nothing.",
    h: HIGH,
    setup(m) {
      let many = true, short = false;
      let s;
      const fresh = () => { s = { given: 0, copied: 0, visits: 0, max: 0, wait: [], now: null, page: null, done: false }; };
      fresh();
      const again = act => v => m.restart(() => { act(v); fresh(); draw(300); });
      m.choose(m.group("a visit takes"), [[false, "one row"], [true, "up to 15 rows"]], many, again(v => { many = v; }));
      m.choose(m.group("the program"), [[false, "reads all rows"], [true, `stops after ${SHORT} rows`]], short, again(v => { short = v; }));
      m.speed();
      const draw = (ms = 350) => m.draw([
        [0, 1].map(p => {
          const on = s.page === p, y = PY(p * PER);
          return [
            rect("p" + p, 8, y - 26, 716, 52, C.board, { r: 8, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1.5 }),
            label("pn" + p, 14, y - 34, `leaf ${p + 1}` + (on ? ", latched" : ""), { fill: on ? C.yellow : C.dim, size: 13 }),
          ];
        }),
        Array.from({ length: ROWS }, (_, i) => chip("r" + i, PX(i), PY(i), i + 1, { w: 46, h: 32, size: 14, fill: i < s.given ? C.held : i < s.copied ? C.lilac : C.sheet, ink: i < s.given ? C.sheet : C.ink })),
        label("cn", 14, 220, "copies that wait", { size: 13 }),
        Array.from({ length: MOST }, (_, i) => rect("c" + i, CX(i) - 21, 230, 42, 36, C.slot, { r: 5, stroke: C.edge, sw: 1 })),
        s.wait.map((r, i) => chip("w" + r, CX(i), 248, r + 1, { w: 38, h: 30, size: 14, fill: C.yellow, from: { x: PX(r), y: PY(r), o: 1 }, to: { o: 0 } })),
        text("gn", 14, 310, "the program has", { size: 14, fill: C.lilac }),
        s.now !== null && chip("g" + s.now, 178, 305, s.now + 1, { w: 46, h: 32, size: 15, fill: C.sheet, from: { x: CX(0), y: 248, o: 1 }, to: { o: 0, x: 250 } }),
        text("a", 14, 372, `rows: ${s.given}`, { size: 15 }),
        text("b", 200, 372, `visits to a page: ${s.visits}`, { size: 15, fill: C.yellow }),
        s.done && text("d", 718, 372, `copied for nothing: ${s.copied - s.given}`, { size: 15, anchor: "end", fill: C.lilac }),
      ], ms);
      draw(0);
      return async () => {
        fresh(); draw(300);
        m.say(many ? "The scan begins. Nobody knows yet how many rows the program wants, so the first visits take one row each." : "The scan visits the page for each row. It latches the page, finds its place, copies one row, and notes where it was.");
        await m.wait(2400);
        const last = short ? SHORT : ROWS;
        while (s.given < last) {
          if (!s.wait.length) {
            // The first call finds a row. Each visit after it may take twice as
            // many rows as the one before, as far as the page goes.
            const take = s.visits < 1 || !many ? 1 : (s.max = Math.min(MOST, Math.max(1, s.max * 2)));
            const from = s.copied, page = Math.floor(from / PER), n = Math.min(take, (page + 1) * PER - from);
            s.page = page; s.visits++; draw(250);
            await m.wait(many ? 700 : 330);
            s.copied += n; s.wait = Array.from({ length: n }, (_, i) => from + i); draw(450);
            if (many && n > 1) m.say(n < take ? `This visit may take ${take} rows, but the page has only ${n} more. A visit never goes on to another page with rows in its hands.` : `This visit takes ${n} rows, twice as many as the one before.`);
            await m.wait(many ? 1000 : 450);
            s.page = null; draw(200);
            await m.wait(many ? 500 : 150);
          }
          s.now = s.wait.shift(); s.given++; draw(300);
          await m.wait(many ? 430 : 260);
        }
        s.done = true; draw(300);
        m.say(!many ? `${s.given} rows, and ${s.visits} visits to a page.` : short ? `The program stops after ${s.given} rows. ${s.copied - s.given === 0 ? "Nothing was" : s.copied - s.given === 1 ? "One row was" : s.copied - s.given + " rows were"} copied for nothing.`
          : `${s.given} rows with ${s.visits} visits. The version check and the copy are still made for each row, but all the rest only once for each visit.`);
        await m.wait(6500);
      };
    },
  });
}

// --------------------------------------------------------------- 2. cases

{
  const CASES = {
    change: [
      { say: "The program has row 20. The rows 30 and 40 wait as copies. The position of the cursor is on 40, the last row that was read.", st: { now: 20, wait: [30, 40], pos: 40 } },
      { say: "Now the same transaction changes row 30. A transaction must see its own changes, but the copy is the row as it was.", st: { fresh: 30 } },
      { say: "The next move notices that the transaction has changed something since the visit. It doesn't look for what it was. It throws all waiting copies away, and sets the position to the row that the program has.", st: { wait: [], pos: 20, sets: true } },
      { say: "Then it goes on from 20, and finds row 30 as it is now.", st: { now: 30, pos: 30, sets: false } },
    ],
    turn: [
      { say: "The program has row 20, and 30 and 40 wait. The position is on 40.", st: { now: 20, wait: [30, 40], pos: 40 } },
      { say: "The program turns round and asks for the row before. One step back from the position would give it 30. But it is on 20, so it wants 10.", st: { back: 30 } },
      { say: "So the copies are thrown away, and the position goes back to 20.", st: { back: null, wait: [], pos: 20, sets: true } },
      { say: "One step back from there is 10. That is right.", st: { now: 10, pos: 10, sets: false } },
    ],
    stop: [
      { say: "The program has row 40, and no copy waits. The position is on 40.", st: { now: 40, wait: [], pos: 40 } },
      { say: "It asks for the next row. The visit goes to the second leaf, which has to be read from the disk first. While it waits, the cursor is between two places.", st: { pos: null, busy: true } },
      { say: "The program doesn't want to wait any longer and drops the call. If the cursor stayed like this, it would have lost row 40, and nobody would know where the scan has to go on.", st: { dropped: true } },
      { say: "So a visit keeps the old row and the old position until it has ended. If it is dropped, it puts both back.", st: { dropped: false, busy: false, pos: 40, sets: true } },
      { say: "The next call begins again from 40, and finds 50.", st: { now: 50, pos: 50, sets: false } },
    ],
  };
  const KEYS = [10, 20, 30, 40, 50, 60], X = k => 118 + (k / 10 - 1) * 88 + (k > 40 ? 26 : 0);
  machine("cases", {
    title: "Three things that can happen while rows wait",
    alt: "Two leaves with the rows 10 to 60, the copies that wait, the row that the program has, and a mark for the position of the cursor. In each case the copies are thrown away or the old position is put back.",
    h: 318,
    setup(m) {
      let which = "change", at = 0, s = {};
      const draw = (ms = 600) => m.draw([
        label("l0", 14, 30, "the leaves", { size: 13 }),
        rect("p0", X(10) - 38, 46, 340, 56, C.board, { r: 8, stroke: C.edge, sw: 1.5 }),
        rect("p1", X(50) - 38, 46, 164, 56, C.board, { r: 8, stroke: s.busy ? C.yellow : C.edge, sw: s.busy ? 3 : 1.5, dash: s.busy ? "5 5" : null }),
        KEYS.map(k => chip("k" + k, X(k), 74, k, { w: 64, h: 34, size: 16, fill: s.fresh === k ? C.yellow : C.sheet, o: s.busy && k > 40 ? .25 : 1 })),
        s.pos && group("pos", X(s.pos), 122, [
          shape("pos.a", 0, 0, "M0 -16L9 0H-9Z", s.sets ? C.yellow : C.lilac), text("pos.t", 0, 16, "position", { size: 13, anchor: "middle", fill: s.sets ? C.yellow : C.lilac }),
        ]),
        s.busy && text("bz", X(50) + 44, 138, "from the disk", { size: 13, anchor: "middle", fill: C.yellow }),
        text("l1", 14, 197, "copies wait", { size: 14, fill: C.lilac }),
        [0, 1, 2].map(i => rect("c" + i, 158 + i * 84, 172, 72, 40, C.slot, { r: 6, stroke: C.edge, sw: 1 })),
        s.wait.map((k, i) => chip("w" + k, 194 + i * 84, 192, k, { w: 64, h: 32, size: 16, fill: s.fresh === k ? C.old : C.lilac, to: { y: 232, o: 0, dur: 500 } })),
        s.fresh && s.wait.includes(s.fresh) && text("od", 440, 197, `row ${s.fresh} is out of date`, { size: 14, fill: C.yellow }),
        text("l2", 14, 269, "the program has", { size: 14, fill: C.lilac }),
        chip("n" + s.now, 194, 264, s.now, { w: 64, h: 34, size: 16, fill: s.fresh === s.now ? C.yellow : C.sheet, from: { x: X(s.now), y: 74, o: 0 } }),
        s.back && [arrow("ba", X(s.pos) - 8, 150, X(s.back) + 6, 150, { stroke: C.yellow, sw: 3 }), cross("bx", X(s.back) - 20, 150)],
        s.dropped && [text("dt", 256, 269, "has dropped the call", { size: 14, fill: C.yellow }), cross("dx", X(50) + 126, 48)],
        text("st", 718, 304, `${at + 1} of ${CASES[which].length}`, { size: 12, anchor: "end", fill: C.dim }),
      ], ms);
      const put = i => { at = i; s = Object.assign({}, ...CASES[which].slice(0, i + 1).map(c => c.st)); };
      m.choose(m.group("what happens"), [["change", "a row is changed"], ["turn", "the scan turns round"], ["stop", "the program gives up"]], which, v => m.restart(() => { which = v; put(0); draw(300); }));
      m.speed();
      put(0); draw(0);
      return async () => {
        for (let i = 0; i < CASES[which].length; i++) {
          put(i); draw(i ? 700 : 300); m.say(CASES[which][i].say);
          await m.wait(Math.max(3600, CASES[which][i].say.length * 50));
        }
        await m.wait(1500);
      };
    },
  });
}

// ---------------------------------------------------------------- 3. lost

{
  const A = [10, 20, 30], B = [40, 50], C3 = [60, 70], OTHER = [42, 44, 46], W = 44;
  const AX = 14, BX = 302, CX = 586;
  story("lost", {
    title: "A merge behind the back of the scan",
    alt: "Three leaves. The scan has read the rows of the first one ahead. Then the second leaf is merged into the first. With the position behind the last row, the scan goes on to the third leaf and loses two rows. With the position on the last row it finds them.",
    h: 356, hold: 5000,
    steps: [
      { say: "Three leaves. The three dashed rows belong to a transaction that hasn't committed, so our scan doesn't return them. The scan has the rows 10, 20 and 30 as copies, and the first leaf has no more.", st: {} },
      { say: "Where is the cursor now? The old rule put it behind the last row of the leaf. The new one leaves it on the last row, 30. Both also note a counter of the page, which is 7.", st: { pins: true } },
      { say: "The other transaction is rolled back, and its rows disappear. The second leaf is nearly empty now.", st: { gone: true } },
      { say: "So it is merged into its left neighbour. 40 and 50 come behind 30. The first leaf hasn't lost or moved a row, so its counter still says 7.", st: { merged: true } },
      { say: "The program has used up the copies and asks for the next row. Both rules look at the counter. It is the same, so they trust the place that they have noted.", st: { looks: true } },
      { say: "With the old rule, the cursor is behind the last row, so it goes on to the next leaf and finds 60. The rows 40 and 50 are lost, without any error.", st: { old: [60, 70] } },
      { say: "With the new rule, the cursor is on 30, and it is still right to be there. One step further is 40. No row is lost.", st: { new: [40, 50, 60, 70] } },
    ],
    draw(s) {
      const y = 92, at = (x, i) => x + 30 + i * W, wa = 5 * W + 20;
      const rows = s.gone ? B : [40, ...OTHER, 50], inA = s.merged ? [...A, ...B] : A;
      const spot = k => { const i = inA.indexOf(k); return i >= 0 ? at(AX, i) : C3.includes(k) ? at(CX, C3.indexOf(k)) : at(BX, rows.indexOf(k)); };
      const pin = (id, x, name, below, on) => group(id, x, below ? y + 44 : y - 46, [
        shape(id + ".a", 0, 0, below ? "M0 -14L9 2H-9Z" : "M0 14L9 -2H-9Z", on), text(id + ".t", 0, below ? 18 : -10, name, { size: 13, anchor: "middle", fill: on }),
      ]);
      const list = (id, y, name, more, bad) => [
        text(id + ".n", 14, y + 5, name, { size: 14, fill: C.lilac }),
        [...A, ...(more ?? [])].map((k, i) => chip(`${id}.${k}`, 160 + i * W, y, k, { w: 38, h: 30, size: 14, fill: i < 3 ? C.lilac : C.yellow, from: { x: spot(k), y: 92, o: 0 } })),
        more && bad && [cross(id + ".x", 160 + 5 * W, y), text(id + ".l", 160 + 5 * W + 26, y + 5, "40 and 50 are missing", { size: 14, fill: C.yellow })],
      ];
      const end = AX + 8 + inA.length * W + 6;
      return [
        rect("a", AX, y - 28, wa, 56, C.board, { r: 8, stroke: s.looks ? C.yellow : C.edge, sw: 1.5 }),
        text("ac", AX + 2, y - 40, "counter 7", { size: 13, fill: s.looks ? C.yellow : C.dim }),
        rect("b", BX, y - 28, wa + 24, 56, s.merged ? C.well : C.board, { r: 8, stroke: C.edge, sw: 1.5, dash: s.merged ? "4 5" : "none" }),
        s.merged && label("bf", BX + (wa + 24) / 2, y + 5, "free", { anchor: "middle", size: 14 }),
        rect("c", CX, y - 28, 2 * W + 16, 56, C.board, { r: 8, stroke: C.edge, sw: 1.5 }),
        [...A, ...B, ...C3].map(k => chip("k" + k, spot(k), y, k, { w: 38, h: 34, size: 15, fill: s.merged && B.includes(k) ? C.yellow : A.includes(k) ? C.lilac : C.sheet })),
        !s.gone && OTHER.map(k => chip("k" + k, spot(k), y, k, { w: 38, h: 34, size: 15, fill: C.well, ink: C.dim, stroke: C.edge, dash: "4 4" })),
        s.pins && !s.old && pin("po", end + 4, "old", false, C.lilac),
        s.old && pin("po", at(CX, 0), "old", false, C.yellow),
        s.pins && pin("pn", s.new ? at(AX, 3) : at(AX, 2), "new", true, s.new ? C.yellow : C.lilac),
        label("fh", 14, 212, "what the scan returns", { size: 13 }),
        list("fo", 248, "old rule", s.old, true), list("fn", 304, "new rule", s.new),
      ];
    },
  });
}
