// Chapter 6: old versions of a row, and who may see which.
"use strict";

// The engine's test, as in ReadView::sees_trx_id: `low` is the next id when
// the view was opened, `up` the smallest id that was active then.
const sees = (v, id) => id < v.up || (id < v.low && !v.active.includes(id));

// One row that keeps changing, and up to three readers.
machine("chain", {
  title: "One row, read by several transactions",
  alt: "A row in its page, tied to its older versions in the undo log. Readers walk from the page to the right until they reach the version their view allows.",
  h: 382,
  setup(m) {
    const X = i => i ? 203 + i * 112 : 186, TOP = 86, LANE = 176, PITCH = 66, OLD = 4;
    const laneY = j => LANE + j * PITCH + 27;
    let next = 24, writer = null;
    let chain = [{ by: 23, val: 120 }];       // newest first; [0] is in the page
    let lanes = [null, null, null];           // open readers
    let walking = false, turn = 0;

    const open = () => lanes.filter(Boolean).sort((a, b) => a.id - b.id);
    const find = r => chain.findIndex(v => sees(r, v.by));
    const names = rs => rs.length === 1 ? `Reader ${rs[0].id}` : `Readers ${rs.slice(0, -1).map(r => r.id).join(", ")} and ${rs.at(-1).id}`;
    const index = r => chain.findIndex(v => v.by === r.at);

    function draw(dur) {
      const lit = by => lanes.some(r => r && r.at === by && r.got !== null);
      m.draw([
        meter("wr", 14, 40, "writer", writer ?? "-", { alert: writer !== null, size: 30 }),
        label("ws", 14, 98, writer ? "not committed" : "", { fill: C.yellow }),
        memory("ram", 126, 14, 120, 136),
        label("pl", 150, 34, "page"),
        rect("undo", 258, 14, 460, 136, C.slot, { r: 8 }),
        label("ul", 270, 34, "undo log"),
        lanes.map((r, j) => rect("lane" + j, 14, LANE + j * PITCH, 704, 54, C.slot, { r: 8, o: r ? 1 : .45 })),
        chain.map((v, i) => sheet("v" + v.by, X(i), TOP, {
          w: 90, h: 80, top: `by ${v.by}`, main: v.val, size: 28, lit: lit(v.by),
          state: i ? "old" : writer === v.by ? "new" : "clean",
          from: { y: TOP - 60 }, to: { y: TOP + 50, k: .7 },
        })),
        // The roll pointers. The newest one is tied when the old version has moved.
        chain.slice(1).map((v, i) => [
          line("t" + v.by, X(i) + 45, TOP + 6, X(i + 1) - 45, TOP + 6, { bend: -14, sw: 3, delay: i ? 0 : 800, from: { x2: X(i) + 46 } }),
          circle("ta" + v.by, X(i) + 45, TOP + 6, 4.5, C.held, { stroke: C.lilac, sw: 2, delay: i ? 0 : 800 }),
          circle("tb" + v.by, X(i + 1) - 45, TOP + 6, 4.5, C.held, { stroke: C.lilac, sw: 2, delay: i ? 0 : 800, from: { x: X(i) + 46 } }),
        ]),
        lanes.map((r, j) => {
          if (!r) return null;
          const i = index(r), y = laneY(j), dx = 20 - j * 20, x = i < 0 ? 124 : X(i) + dx;
          const hue = r.got !== null ? C.yellow : C.light;
          return [
            label("rn" + r.id, 24, y - 9, `reader ${r.id}`, { fill: C.light }),
            r.got !== null && text("rv" + r.id, 24, y + 16, r.got, { size: 24, fill: C.yellow }),
            walking && chain.slice(0, Math.max(0, i)).map((v, k) =>
              shape(`no${r.id}.${v.by}`, X(k) + dx, y, "M-5 -5L5 5M5 -5L-5 5", null, { stroke: C.dim, sw: 3 })),
            i >= 0 && line("beam" + r.id, x, y - 15, x, TOP + 44, { stroke: hue, sw: 2, dash: r.got !== null ? null : "3 6" }),
            lens("lens" + r.id, x, y, "", { fill: hue, from: { x: 60 }, to: { x: 60 } }),
          ];
        }),
      ], dur);
    }

    // Purge: versions older than the ones the open views need.
    function trim() {
      const need = Math.max(writer ? 1 : 0, ...open().map(find));
      const n = chain.length;
      chain = chain.slice(0, need + 1);
      return n - chain.length;
    }

    async function commit() {
      m.say(`Transaction ${writer} commits. Nothing moves, and the open readers keep the views they have.`);
      writer = null;
      trim();
      draw(); await m.wait(2200);
    }
    async function change() {
      if (writer) await commit();
      if (chain.length > OLD) await close();
      const by = next++, was = chain[0].val;
      let val = was;
      while (val === was) val = 10 * (2 + Math.floor(Math.random() * 18));
      writer = by;
      chain.unshift({ by, val });
      m.say(`Transaction ${by} writes ${val} into the page. The ${was} moves to the undo log, and the row keeps a pointer to it.`);
      draw(1000); await m.wait(2700);
    }
    async function openReader() {
      if (!lanes.includes(null)) await close();
      const id = next++, active = [...open().map(r => r.id), ...(writer ? [writer] : [])];
      const r = { id, low: next, up: Math.min(next, ...active), active, at: null, got: null };
      lanes[lanes.indexOf(null)] = r;
      m.say(`Reader ${id} opens its view. ${writer ? `Transaction ${writer} is still active, so its change will stay hidden from this reader.` : `It will see what is committed now, and nothing later.`}`);
      draw(); await m.wait(2600);
    }
    async function close() {
      const r = open()[0];
      if (!r) { m.say("No reader is open."); return m.wait(1500); }
      lanes[lanes.indexOf(r)] = null;
      const n = trim();
      m.say(`Reader ${r.id} ends. ${n ? `Nobody else needs the oldest ${n > 1 ? n + " versions" : "version"}, so ${n > 1 ? "they" : "it"} can go.` : "The versions stay, because someone may still need them."}`);
      draw(); await m.wait(2300);
    }
    async function read() {
      const rs = open();
      if (!rs.length) { m.say("No reader is open."); return m.wait(1500); }
      m.say(`${names(rs)} read${rs.length > 1 ? "" : "s"} the row. ${rs.length > 1 ? "Each starts" : "It starts"} at the page and follows the pointers to a version it may see.`);
      rs.forEach(r => { r.at = r.got = null; });
      walking = true;
      draw(400); await m.wait(500);
      for (let i = 0; rs.some(r => r.got === null); i++) {
        for (const r of rs) if (r.got === null) r.at = chain[i].by;
        draw(500); await m.wait(750);
        for (const r of rs) if (r.got === null && sees(r, chain[i].by)) r.got = chain[i].val;
        draw(250); await m.wait(450);
      }
      const vals = new Set(rs.map(r => r.got));
      m.say(rs.length === 1 ? `Reader ${rs[0].id} gets ${rs[0].got}${writer ? `, and didn't wait for ${writer}` : ""}.`
        : vals.size === 1 ? `${rs.length === 2 ? "Both" : "All three"} get ${rs[0].got}.`
        : `${rs.map((r, i) => `${i ? "reader" : "Reader"} ${r.id} gets ${r.got}`).join(", ")}. Same row, same moment, and all of them are right.`);
      await m.wait(3200);
      walking = false;
      draw(300);
    }

    const row = m.group("the row"), rd = m.group("readers");
    m.button(row, "change it", change, "go");
    m.button(rd, "open", openReader);
    m.button(rd, "read now", read);
    m.button(rd, "close", close);
    m.speed();
    m.say("The row says 120, written by transaction 23.");
    draw(0);

    const round = [change, openReader, commit, change, openReader, read, commit, read, close, change, commit, read, close];
    let begun = false;
    return async () => {
      if (!begun) { begun = true; await m.wait(900); return openReader(); }
      const act = round[turn++ % round.length];
      // Somebody at the buttons may have done this one already.
      if (act === commit && !writer || act === openReader && !lanes.includes(null) || (act === close || act === read) && !open().length) return;
      await act();
    };
  },
});

// The visibility test, as a gate.
machine("view", {
  title: "The gate a version has to pass",
  alt: "A version with a transaction id rolls up to a gate that carries a read view. The gate lets it through to the reader or turns it back.",
  h: 372, middle: true,
  setup(m) {
    const LO = 10, HI = 32, VIEW = { up: 17, low: 27, active: [17, 22, 23] };
    const X = id => 36 + (id - LO) * 30, Y = 172, GATE = 366;
    let id = 20, at = 90, state = "wait", turn = 0;   // wait, ask, pass, back

    const why = id => id < VIEW.up ? `${id} is below 17, so it had committed before the view opened`
      : id >= VIEW.low ? `${id} started after the view opened`
      : VIEW.active.includes(id) ? `${id} was still active when the view opened`
      : `${id} is below 27 and not on the list, so it had already committed`;

    function draw(dur) {
      const ok = sees(VIEW, id), done = state === "pass" || state === "back";
      const hot = t => state !== "wait" && (id >= VIEW.low ? t === VIEW.low : t === id);
      m.draw([
        rect("rail", 30, Y + 48, 672, 8, C.board, { r: 4 }),
        rect("door", GATE - 8, 88, 16, state === "pass" ? 14 : Y - 40, state === "back" ? C.yellow : C.lilac, { r: 3 }),
        rect("sign", 216, 14, 300, 84, C.board, { r: 8, stroke: C.edge, sw: 2 }),
        label("al", 234, 38, "active", { fill: C.lilac }),
        VIEW.active.map((t, i) => chip("a" + t, 256 + i * 52, 66, t, { w: 44, h: 34, size: 16, fill: hot(t) ? C.yellow : C.held, ink: hot(t) ? C.ink : C.light })),
        label("nl", 446, 38, "next", { fill: C.lilac }),
        chip("n27", 468, 66, VIEW.low, { w: 44, h: 34, size: 16, fill: hot(VIEW.low) ? C.yellow : C.lilac }),
        lens("eye", 656, Y - 28, "reader", { fill: state === "pass" ? C.yellow : C.light, k: 1.5 }),
        sheet("s", at, Y, { w: 92, h: 84, top: "by", main: id, size: 34, lit: done && ok }),
        // Every id there is, and what the gate does with it.
        Array.from({ length: HI - LO + 1 }, (_, i) => {
          const t = LO + i, on = sees(VIEW, t), act = VIEW.active.includes(t);
          return chip("c" + t, X(t), 288, t, { w: 26, h: 36, fill: on ? C.sheet : act ? C.held : C.board, ink: on ? C.ink : C.light });
        }),
        rect("cur", X(id) - 15, 268, 30, 40, null, { stroke: C.yellow, sw: 4 }),
        [["z1", LO, 16, "all pass"], ["z2", 17, 26, "all but the active ones"], ["z3", 27, HI, "none pass"]].map(([k, a, b, s]) => [
          rect(k, X(a) - 13, 320, X(b) - X(a) + 26, 4, C.edge, { r: 2 }),
          label(k + "t", (X(a) + X(b)) / 2, 344, s, { anchor: "middle" }),
        ]),
      ], dur);
    }

    async function test() {
      const ok = sees(VIEW, id);
      at = 90; state = "wait";
      m.say(`A version written by transaction ${id} comes to the gate.`);
      draw(500); await m.wait(700);
      at = GATE - 62; state = "ask";
      draw(800); await m.wait(1100);
      state = ok ? "pass" : "back";
      m.say(ok ? `It passes. ${why(id)}.` : `Turned back. ${why(id)}. The reader tries the version before it.`);
      draw(250); await m.wait(350);
      at = ok ? 540 : 90;
      draw(900); await m.wait(3400);
    }

    const row = m.group("written by transaction"), show = make("output");
    const range = m.slider(row, LO, HI, id, "Transaction that wrote the version", v => {
      m.restart(() => { set(v); m.jobs.push(test, () => m.wait(1500)); });
    });
    row.append(show);
    const set = v => { id = v; range.value = v; show.textContent = v; };
    m.speed();
    set(id);
    m.say("When this view opened, 17, 22 and 23 were active, and 27 was the next id.");
    draw(0);

    const tour = [20, 22, 13, 29, 26, 17, 27, 16, 23, 24, 31, 11];
    return async () => { set(tour[turn++ % tour.length]); await test(); };
  },
});
