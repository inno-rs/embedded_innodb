// Locks: a row, the gap before it, and two transactions in a circle.
"use strict";

machine("gaps", {
  title: "What a lock keeps out",
  alt: "Rows 10, 20, 30 and 40 stand on a rail in key order. Transaction A locks row 30, the gap before it, or both. Requests of other transactions roll in above the rail and drop. Each one lands, or bounces off the lock and waits on top of it until A commits.",
  h: 354, middle: true,
  setup(m) {
    const KEYS = [10, 20, 30, 40], X = k => 102 + (k - 10) * 17.6;
    const LANE = 42, LID = 188, Y = 262, GAP = X(25);
    // The four things others can try. `slot` is where they come down.
    const TRY = {
      ins25: { s: "insert 25", key: 25, slot: "gap", x: GAP, land: GAP - 21 },
      ins27: { s: "insert 27", key: 27, slot: "gap", x: GAP, land: GAP + 21 },
      ins35: { s: "insert 35", key: 35, slot: "gap40", x: X(35), land: X(35) },
      upd30: { s: "update 30", slot: "row", x: X(30) },
      gap30: { s: "lock gap", slot: "gap", x: GAP },
    };
    // The cases of lock_rec_has_to_wait that these requests can meet.
    const mustWait = r => r.slot === "row" ? a === "row" || a === "both"
      : r.slot === "gap" && r.key ? a === "gap" || a === "both" : false;
    const WHY = {
      ins: { row: "A locked row 30 but not the gap before it, so a new row may go in.",
        gap: "The gap is locked, and an insert has to wait for that.",
        both: "A's lock covers the gap as well as the row, so the insert waits." },
      ins35: "The gap between 30 and 40 belongs to row 40, and nobody has locked that one.",
      upd30: { row: "A has the row, so the update waits.",
        gap: "A gap lock says nothing about the row at its end. The update goes ahead.",
        both: "A's lock covers the row as well as the gap, so the update waits." },
      gap30: { row: "A locked the row, not the gap.",
        gap: "Now two transactions have the same gap locked. That is allowed, because a gap lock only keeps inserts out.",
        both: "Now two transactions have the same gap locked. That is allowed, because a gap lock only keeps inserts out." },
    };

    let a = null, open = false;     // A's lock; `open`: it is springing open
    let wait = [];                  // requests on top of the lock, in order
    let fresh = {};                 // what was granted last
    let move = null;                // the request that is on its way
    let hit = null, n = 0, plan = [], round = 0;

    const HOLDS = { row: "row 30", gap: "the gap", both: "row + gap" };

    function draw(dur) {
      const left = a === "row" ? X(30) - 51 : X(20) + 47, right = a === "gap" ? X(30) - 47 : X(30) + 51;
      const lock = (id, x) => padlock(id, x, LID + 37, { fill: C.lilac, open, from: { y: LID - 10 }, to: { y: LID } });
      const at = r => LID - 17 - 31 * wait.filter(q => q.slot === r.slot).indexOf(r);
      const req = r => chip("q" + r.n, r.x, r === move ? r.y : at(r), r.s, {
        w: 82, from: { x: -50, y: LANE }, to: r.key ? { y: Y, k: .6 } : { y: Y }, ease: r === move ? r.ease : "io", dur: r === move ? r.dur : undefined,
      });
      m.draw([
        // The rail that requests come in on.
        rect("lane", 14, LANE + 15, 704, 9, C.board, { r: 4 }),
        Array.from({ length: 16 }, (_, i) => group("ro" + i, 36 + i * 44, LANE + 27, [
          circle(`ro${i}.c`, 0, 0, 7, C.edge), circle(`ro${i}.d`, 3, 0, 1.8, C.well),
        ], { spin: move?.y === LANE ? 300 : 0 })),
        meter("ma", 14, 104, "A has locked", a && !open ? HOLDS[a] : "nothing", { size: 20 }),
        meter("mw", 718, 104, "waiting", wait.length, { size: 26, anchor: "end", alert: wait.length > 0 }),
        // The rail that the rows stand on.
        rect("rail", 14, Y + 34, 704, 9, C.board, { r: 4 }),
        KEYS.map(k => rect("tie" + k, X(k) - 5, Y + 43, 10, 9, C.board, { r: 1 })),
        label("ln", GAP, Y + 72, "the gap before 30", { anchor: "middle" }),
        label("lo", 14, Y + 72, "rows in key order"),
        // The lock: a lid over what it covers.
        a && rect("shade", left, LID, right - left, Y + 34 - LID, C.held, { r: 6, o: open ? 0 : .5, from: { o: 0 } }),
        KEYS.map(k => sheet("k" + k, X(k), Y, { w: 86, h: 66, main: k, size: 26, state: fresh.upd && k === 30 ? "new" : "clean" })),
        fresh.rows?.map(r => sheet("n" + r.key, r.land, Y, { w: 40, h: 66, main: r.key, size: 20, state: "new", from: { y: LID - 20, k: .7 }, to: { y: Y + 60, k: .6 }, ease: "drop" })),
        fresh.gap && [
          padlock("gb", GAP, Y + 1, { fill: C.yellow, from: { y: LID } }),
          text("gbt", GAP, Y + 25, "theirs", { size: 12, anchor: "middle", fill: C.yellow }),
        ],
        a && rect("lid", left, open ? LID - 26 : LID, right - left, 24, C.held, { r: 5, stroke: hit ? C.yellow : C.violet, sw: hit ? 4 : 2, o: open ? 0 : 1, from: { y: LID - 50 }, ease: open ? "out" : "drop" }),
        a && a !== "row" && lock("pg", GAP),
        a && a !== "gap" && lock("pr", X(30)),
        wait.map(req), move && req(move),
      ], dur);
    }
    const settle = () => { fresh = {}; hit = null; };
    /** Waits, but lets a request from the reader go first. */
    async function rest(ms) {
      for (let t = 0; t < ms && !m.jobs.length; t += 100) await m.wait(100);
    }

    async function lock(kind) {
      if (a) await commit();
      settle();
      a = kind; mark();
      m.say({ row: "Transaction A locks row 30, and nothing else.",
        gap: "Transaction A locks the gap between 20 and 30, but neither of the two rows.",
        both: "Transaction A locks row 30 and the gap before it. This is called a next-key lock." }[kind]);
      draw(600);
      await m.wait(700);
      await rest(1300);
    }

    async function attempt(id) {
      settle();
      if (wait.some(r => r.id === id)) {
        m.say(`Someone is already waiting to ${id === "upd30" ? "update row 30" : "insert " + TRY[id].key}. Let A commit first.`);
        draw(300);
        return rest(1600);
      }
      const r = move = { ...TRY[id], id, n: ++n, y: LANE, dur: 800 };
      m.say(`Another transaction wants to ${{ upd30: "update row 30", gap30: "lock the gap before 30, just as A might" }[id] || "insert row " + r.key}.`);
      draw(); await m.wait(850);
      if (mustWait(r)) {
        const top = LID - 17 - 31 * wait.filter(q => q.slot === r.slot).length;
        Object.assign(r, { y: top, ease: "drop", dur: 380 });
        draw(); await m.wait(390);
        hit = true;
        Object.assign(r, { y: top - 24, ease: "out", dur: 170 });
        draw(170); await m.wait(180);
        wait.push(r); move = null; hit = null;
        m.say(WHY[id === "upd30" ? id : "ins"][a]);
        draw(260); await m.wait(400);
      } else {
        Object.assign(r, { y: LID - 17, ease: "drop", dur: 350 });
        draw(); await m.wait(300);
        move = null;
        grant(r);
        m.say(!a ? "Nothing is locked here, so it goes straight ahead." : id === "ins35" ? WHY.ins35 : WHY[r.key ? "ins" : id][a]);
        draw(450); await m.wait(500);
      }
      await rest(2400);
    }
    function grant(r) {
      if (r.key) (fresh.rows ||= []).push(r);
      else if (r.id === "upd30") fresh.upd = true;
      else fresh.gap = true;
    }

    async function commit() {
      settle();
      if (!a) { m.say("A has nothing locked right now."); return rest(1200); }
      open = true;
      const k = wait.length;
      m.say(!k ? "A commits, and its lock springs open. Nobody was waiting." : wait.filter(r => r.key).length > 1
        ? "A commits, and its lock springs open. The inserts go in together, because inserts don't wait for each other."
        : `A commits, and its lock springs open. ${k > 1 ? "Everyone who waited goes" : "The one who waited goes"} ahead.`);
      draw(450); await m.wait(550);
      const go = wait;
      wait = []; a = null; open = false; mark();
      go.forEach(grant);
      draw(500); await m.wait(600);
      await rest(k ? 2200 : 900);
    }

    // What it does when nobody asks for anything.
    const ROUNDS = [
      ["both", "ins25", "upd30", "ins35", "ins27"],
      ["gap", "upd30", "ins25", "gap30"],
      ["row", "ins25", "upd30", "gap30"],
    ];
    async function step() {
      if (!plan.length) {
        const [kind, ...tries] = ROUNDS[round++ % ROUNDS.length];
        plan = [...tries.map(id => () => attempt(id)), commit];
        if (a !== kind || wait.length) plan.unshift(() => lock(kind));
      }
      await plan.shift()();
    }
    /** The reader takes over; the machine goes on by itself a while later. */
    const ask = act => async () => {
      plan = [() => rest(5000), ...(a || act !== commit ? [commit] : [])];
      await act();
    };

    const g1 = m.group("A locks"), g2 = m.group("others try"), g3 = m.group("A is done");
    const picks = [["row", "row 30"], ["gap", "the gap"], ["both", "both"]].map(([kind, s]) => [m.button(g1, s, ask(() => lock(kind))), kind]);
    const mark = () => picks.forEach(([b, kind]) => b.setAttribute("aria-pressed", a === kind));
    for (const [id, s] of [["ins25", "insert 25"], ["ins27", "insert 27"], ["ins35", "insert 35"], ["upd30", "update 30"], ["gap30", "lock the gap"]])
      m.button(g2, s, ask(() => attempt(id)));
    m.button(g3, "commit", ask(commit), "go");
    m.speed();
    a = "both"; mark();
    m.say("Transaction A has locked row 30 and the gap before it. This is called a next-key lock.");
    draw(0);
    return step;
  },
});

machine("deadlock", {
  title: "Two transactions, each waiting for the other",
  alt: "Transactions A and B and rows 10 and 20 form a ring. Each transaction locks one row and then asks for the other one, which closes a circle of waits. A detector runs round the ring and finds it. A balance scale compares the two transactions, the lighter one is rolled back and the other goes on.",
  h: 412,
  setup(m) {
    const CX = 212, CY = 206, R = 134, SX = 588, ARM = 78;
    // Places on the ring, in turns from the top. Waits run clockwise.
    const AT = { 20: 0, B: .25, 10: .5, A: .75 };
    const px = (t, r = R) => CX + r * Math.sin(t * 2 * Math.PI), py = (t, r = R) => CY - r * Math.cos(t * 2 * Math.PI);
    const before = { A: 0, B: 3 };  // rows changed before the figure starts
    let val = { 10: 100, 20: 100 }, saved, own, wait, undo, rows, dead, look, runs = 0;

    // One on the table, one for its rows on this page, and the one it asked
    // for later, which stays a lock of its own when it is granted.
    const locks = t => 1 + (undo[t] ? 1 : 0) + (wait[t] ? 1 : 0);
    const weight = t => undo[t] + locks(t);

    function reset() {
      saved = { ...val }; own = {}; wait = {}; rows = {}; dead = null; look = {};
      undo = { ...before };
    }

    // One pan of the scale, with a block for everything it weighs.
    function pan(t, x, y) {
      const gone = dead === t;
      const blocks = gone ? [] : [...Array.from({ length: locks(t) }, (_, i) => ["l" + i, 1]), ...Array.from({ length: undo[t] }, (_, i) => ["u" + i, 0])];
      return group("pan" + t, x, y, [
        line(`pan${t}.a`, 0, 0, -38, 108, { stroke: C.metal, sw: 2 }), line(`pan${t}.b`, 0, 0, 38, 108, { stroke: C.metal, sw: 2 }),
        blocks.map(([id, held], i) => rect(`pan${t}.${id}`, -34 + (i % 3) * 23, 93 - Math.floor(i / 3) * 15, 21, 13, held ? C.held : C.old,
          { r: 2, stroke: held ? C.violet : C.old, sw: 1.5, from: { y: 30 }, ease: "drop" })),
        rect(`pan${t}.p`, -42, 108, 84, 7, C.metal, { r: 3 }),
        text(`pan${t}.n`, 0, 140, gone ? t : `${t} ${weight(t)}`, { size: 22, anchor: "middle", fill: look.weigh === t ? C.yellow : gone ? C.faint : C.light }),
      ]);
    }

    function draw(dur) {
      const lean = Math.max(-15, Math.min(15, ((dead === "B" ? 0 : weight("B")) - (dead === "A" ? 0 : weight("A"))) * 4)) * Math.PI / 180;
      const bx = ARM * Math.cos(lean), by = ARM * Math.sin(lean);
      // A row points to its owner, and a transaction to the row it waits for.
      const link = (from, to, how) => {
        const a0 = AT[from] + .058, a1 = AT[from] + .25 - .058, id = from + "-" + to;
        if (how === "has") return [
          arc("h" + id, CX, CY, R, a0, a1, C.held, 11, { from: { a1: a0 }, to: { a1: a0 } }),
          padlock("p" + id, px(a0 + .067), py(a0 + .067), { fill: C.lilac, k: 1.25, from: { k: .4 }, to: { k: .4 } }),
        ];
        if (how === "waits") return [
          arc("w" + id, CX, CY, R, a0, a1 - .012, C.yellow, 5, { dash: "9 8", from: { a1: a0 }, to: { a1: a0 } }),
          shape("t" + id, px(a1), py(a1), "M-11 -9L6 0L-11 9Z", C.yellow, { rot: a1 * 360, delay: 450, from: { k: .2 }, dur: 250 }),
          text("s" + id, px(a0 + .067, R - 28), py(a0 + .067, R - 28) + 4, "waits", { size: 13, fill: C.yellow, anchor: from === "A" ? "start" : "end" }),
        ];
      };
      const who = t => group("who" + t, px(AT[t]), py(AT[t]), [
        circle(`who${t}.c`, 0, 0, 36, dead === t ? C.slot : C.board, { stroke: look.at === t ? C.yellow : dead === t ? C.faint : C.edge, sw: look.at === t ? 5 : 3 }),
        text(`who${t}.t`, 0, 11, t, { size: 32, anchor: "middle", fill: dead === t ? C.faint : C.light }),
      ]);
      m.draw([
        circle("ring", CX, CY, R, null, { stroke: C.slot, sw: 11 }),
        [["20", "B"], ["10", "A"]].map(([k, next]) => link(k, next, own[k] === next && "has")),
        link("A", "20", own[20] === "A" ? "has" : wait.A && "waits"),
        link("B", "10", own[10] === "B" ? "has" : wait.B && "waits"),
        [20, 10].map(k => sheet("r" + k, px(AT[k]), py(AT[k]), { w: 86, h: 66, top: "row " + k, main: val[k], size: 22, state: rows[k] ? "new" : "clean" })),
        who("A"), who("B"),
        look.dead && chip("dd", px(AT[look.dead]) + (look.dead === "A" ? 4 : -4), CY + 58, "DB_DEADLOCK", { w: 98, from: { y: CY + 30 } }),
        look.mid && text("mid" + look.mid, CX, CY + 5, look.mid, { size: 16, anchor: "middle", fill: look.alert ? C.yellow : C.light }),
        // The detector.
        look.scan && group("det" + look.scan.n, CX, CY, [
          arc(`det${look.scan.n}.a`, 0, 0, R, -.09, 0, C.light, 4),
          circle(`det${look.scan.n}.c`, 0, -R, 10, C.light, { stroke: C.violet, sw: 4 }),
        ], { rot: look.scan.to * 360, from: { rot: look.scan.from * 360, o: 1 }, ease: "linear", dur: look.scan.dur }),
        // The scale.
        rect("post", SX - 5, 74, 10, 250, C.edge, { r: 3 }), rect("foot", SX - 62, 320, 124, 11, C.edge, { r: 5 }),
        line("beam", SX - bx, 74 - by, SX + bx, 74 + by, { stroke: C.metal, sw: 8 }),
        circle("pivot", SX, 74, 9, C.lilac),
        pan("A", SX - bx, 74 - by), pan("B", SX + bx, 74 + by),
        label("wl", SX, 36, "weight", { anchor: "middle" }),
        rect("k1", 478, 366, 21, 13, C.old, { r: 2 }), label("k1t", 507, 377, "undo record"),
        rect("k2", 622, 366, 21, 13, C.held, { r: 2, stroke: C.violet, sw: 1.5 }), label("k2t", 651, 377, "lock"),
      ], dur);
    }

    /** `t` has the lock on row `k` and changes the row. */
    function change(t, k, by) { own[k] = t; undo[t]++; rows[k] = t; val[k] += by; }
    async function scan(from, turns) {
      look = { scan: { n: ++runs, from: AT[from], to: AT[from] + turns, dur: turns * 2400 } };
      draw(300); await m.wait(turns * 2400 + 100);
      look = {};
    }
    function commit(t) {
      for (const k of [10, 20]) if (own[k] === t) { delete own[k]; delete rows[k]; }
      saved = { ...val }; wait = {}; undo[t] = 0;
    }

    async function round() {
      reset();
      // Each moves money the other way. The amounts keep both rows near 100.
      const amt = { A: val[10] > 100 ? 30 : 10, B: 20 };
      const FIRST = { A: 10, B: 20 }, THEN = { A: 20, B: 10 };
      const had = ["A", "B"].filter(t => before[t]);
      m.say(`A and B will change the same two rows, in opposite order. ${had.length > 1 ? "Both have changed 3 other rows before." : had.length ? `${had[0]} has changed 3 other rows before.` : "Neither has changed anything yet."}`);
      draw(); await m.wait(2600);
      change("A", 10, -amt.A);
      m.say(`A locks row 10 and takes ${amt.A} from it.`);
      draw(); await m.wait(1700);
      change("B", 20, -amt.B);
      m.say(`B locks row 20 and takes ${amt.B} from it. Nobody is in anyone's way yet.`);
      draw(); await m.wait(1900);
      wait.A = true;
      m.say("A asks for row 20. B has it, so A waits. The engine looks where that wait leads.");
      draw(); await m.wait(1000);
      await scan("A", .5);
      look = { at: "B", mid: "no circle" };
      m.say("It leads to B, and B isn't waiting for anyone. So A can safely wait.");
      draw(300); await m.wait(2200);
      look = {}; wait.B = true;
      m.say("Now B asks for row 10. The engine looks again, starting from B.");
      draw(); await m.wait(1000);
      await scan("B", 1);
      look = { at: "B", mid: "a circle", alert: true };
      m.say("It comes back to B. Each waits for the other, and that would never end.");
      draw(300); await m.wait(2600);
      const [wa, wb] = [weight("A"), weight("B")], out = wa < wb ? "A" : "B", stay = out === "A" ? "B" : "A";
      look = { weigh: out, at: out, mid: "a circle", alert: true };
      m.say(wa === wb ? `Both weigh ${wa}. On a tie, the one who asked last has to go, and that is B.`
        : `One has to go. A weighs ${wa} and B weighs ${wb}, so ${out} has less work to lose${out === "A" ? ", although B closed the circle" : ""}.`);
      draw(400); await m.wait(3400);
      // Roll the lighter one back.
      const k = FIRST[out];
      val[k] = saved[k]; delete own[k]; delete rows[k]; wait = { [stay]: true }; dead = out;
      look = { dead: out };
      m.say(`${out} is rolled back. Row ${k} is ${val[k]} again, ${out}'s locks are gone, and its program gets DB_DEADLOCK.`);
      draw(700); await m.wait(3000);
      wait = { [stay]: "granted" }; change(stay, THEN[stay], amt[stay]);
      m.say(`${stay} gets row ${k}, adds ${amt[stay]} to it and can finish.`);
      draw(); await m.wait(2300);
      commit(stay);
      m.say(`${stay} commits, and its locks open.`);
      draw(); await m.wait(1500);
      dead = null; look = {}; undo[out] = 0;
      change(out, FIRST[out], -amt[out]); change(out, THEN[out], amt[out]);
      m.say(`${out}'s program runs its transaction again. This time nobody is in the way.`);
      draw(); await m.wait(2300);
      commit(out);
      m.say("Both are done. The deadlock cost one of them a second try, and nothing else.");
      draw(); await m.wait(2400);
    }

    // Changing the weights starts a new round, also when nothing runs by itself.
    const again = t => v => { before[t] = v; m.restart(() => { val = { 10: 100, 20: 100 }; reset(); draw(400); m.jobs.push(round); }); };
    m.choose(m.group("A changed before"), [[0, "0 rows"], [3, "3 rows"]], before.A, again("A"));
    m.choose(m.group("B changed before"), [[0, "0 rows"], [3, "3 rows"]], before.B, again("B"));
    m.speed();
    reset();
    m.say("A and B will change the same two rows, in opposite order. B has changed 3 other rows before.");
    draw(0);
    return round;
  },
});
