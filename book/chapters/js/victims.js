// "Making room": the search for a page that can go (src/buf/pool/evict.rs and
// evict_round in src/buf/pool/backend.rs), without and with a limit.
"use strict";

machine("search", {
  title: "The same search, without and with a limit",
  alt: "Two copies of the same list of pages, some of them changed. In both, four crabs need frames, and only one of them at a time can walk along the list. Without a limit, it passes every changed page until it finds an unchanged one, and the others wait. With a limit, it stops after eight changed pages and writes them.",
  h: 356,
  setup(m) {
    // A small world: a pool of 48 pages, a batch of 8 and four crabs. A look at a
    // page takes 1 unit of time, a write of a batch 14, and work with a page 8.
    const POOL = 48, BATCH = 8, WRITE = 14, WORK = 8, END = 420;
    const NAMES = ["without a limit", `stops after ${BATCH} changed`];
    const SHARES = [[.1, "1 in 10"], [.5, "half"], [.9, "9 in 10"]];
    const fig = document.getElementById("search");
    let share = .9, narrow = false, runs, now = 0;

    /** Runs one pool, and returns what there is to see at each moment. */
    function simulate(limited) {
      let seed = 11, no = 0, free = 0, found = 0, written = 0, longest = 0, holder = null;
      const next = () => (seed = seed * 48271 % 2147483647) / 2147483647;
      const page = () => ({ id: no++, changed: next() < share, busy: false });
      const list = Array.from({ length: POOL }, page), queue = [], frames = [];
      const crabs = Array.from({ length: 4 }, (_, i) => ({ does: "works", left: 1 + i * 3 }));
      const take = c => { found++; list.push(page()); c.does = "works"; c.left = WORK; };
      const wait = c => { c.does = "waits"; queue.push(c); };
      for (let t = 0; t < END; t++) {
        for (const c of crabs) {
          if (c.does === "works" && --c.left <= 0) wait(c);
          else if (c.does === "writes" && --c.left <= 0) {
            for (const p of c.batch) list.splice(list.indexOf(p), 1);
            free += c.batch.length - 1;
            written += c.batch.length;
            take(c);
          }
        }
        if (holder) {
          const c = holder, p = list[c.at];
          if (!p.busy && !p.changed) {
            list.splice(c.at, 1);
            holder = null;
            take(c);
          } else {
            longest = Math.max(longest, ++c.at);
            if (!p.busy && c.batch.length < BATCH) c.batch.push(p);
            if (c.at >= list.length || limited && c.batch.length === BATCH) {
              holder = null;
              if (c.batch.length) {
                for (const q of c.batch) q.busy = true;
                c.does = "writes"; c.left = WRITE;
              } else wait(c);
            }
          }
        }
        while (free && queue.length) { free--; take(queue.shift()); }
        if (!holder && queue.length) Object.assign(holder = queue.shift(), { does: "looks", at: 0, batch: [] });
        frames.push({ list: list.map(p => ({ ...p })), crabs: crabs.map(c => c.does), at: holder ? holder.at : null, found, written, longest });
      }
      return frames;
    }

    const PITCH = 14.3, LOOK = { works: C.violet, waits: C.dim, looks: C.yellow, writes: C.yellow };
    function lane(k, y, s, dur) {
      const cols = narrow ? 24 : POOL, w = narrow ? 356 : 704, x0 = narrow ? 2 : 14;
      const X = i => x0 + 16 + i % cols * PITCH, Y = i => y + 52 + Math.floor(i / cols) * 54;
      const low = y + (narrow ? 132 : 78), held = s.at !== null;
      const cx = i => narrow ? 36 + i * 95 : 452 + i * 80, cy = narrow ? low + 82 : low + 32;
      return [
        text("n" + k, x0, y + 12, NAMES[k], { size: 15 }),
        padlock("k" + k, x0 + w - 14, y + 10, { fill: held ? C.yellow : C.dim, open: !held, dur }),
        label("kt" + k, x0 + w - 34, y + 12, held ? "list locked" : "list free", { anchor: "end", fill: held ? C.yellow : C.dim }),
        rect("f" + k, x0, y + 28, w, narrow ? 102 : 48, C.slot, { r: 8 }),
        Array.from({ length: POOL - s.list.length }, (_, j) => s.list.length + j).map(i =>
          rect(`e${k}.${i}`, X(i) - 5.5, Y(i) - 14, 11, 28, null, { r: 2.5, stroke: C.edge, sw: 1, dash: "3 3", dur })),
        s.list.map((p, i) => rect(`p${k}.${p.id}`, X(i) - 5.5, Y(i) - (p.busy ? 19 : 14), 11, 28, p.changed ? C.yellow : C.sheet,
          { r: 2.5, from: { y: Y(i) - 34, o: 0 }, to: { y: Y(i) + 10 } })),
        held && Array.from({ length: s.at }, (_, i) => rect(`s${k}.${i}`, X(i) - PITCH / 2, Y(i) + 17, PITCH, 4, C.lilac, { r: 0, from: { o: 1 }, to: { dur: 60 } })),
        held && lens("l" + k, X(s.at), Y(s.at) + 6, "", { k: .6, dur: s.at && s.at % cols ? 65 : 0 }),
        [["passed", held ? s.at : 0, 0, held && s.at > BATCH], ["longest", s.longest, 88], ["frames found", s.found, 178], ["written", s.written, 296]].map(([name, v, x, alert], i) =>
          meter(`m${k}.${i}`, (narrow ? [2, 78, 160, 278][i] : x0 + x), low + 18, name, v, { size: 24, alert })),
        s.crabs.map((c, i) => [
          crab(`c${k}.${i}`, cx(i), cy - 6, { k: .8, fill: LOOK[c], sad: c === "waits", dur }),
          label(`ct${k}.${i}`, cx(i), cy + 20, c, { anchor: "middle", fill: c === "waits" ? C.dim : C.light }),
        ]),
      ];
    }
    function draw(t, dur) {
      now = t;
      const y = narrow ? 520 : 328, at = narrow ? [2, 124, 214] : [14, 146, 246];
      m.draw([
        lane(0, 18, runs[0][t], dur && 120), lane(1, narrow ? 272 : 176, runs[1][t], dur && 120),
        line("mid", narrow ? 2 : 14, narrow ? 260 : 160, narrow ? 358 : 718, narrow ? 260 : 160, { stroke: C.edge, sw: 1 }),
        [[C.sheet, "unchanged"], [C.yellow, "changed"], [C.lilac, "looked at"]].map(([c, s], i) => [
          c === C.lilac ? rect("q" + i, at[i], y + 14, 14, 4, c, { r: 0 }) : rect("q" + i, at[i], y, 9, 18, c, { r: 2 }),
          label("qt" + i, at[i] + 18, y + 14, s),
        ]),
        !narrow && label("qe", 718, y + 14, "the end of the list is at the left", { anchor: "end" }),
      ], dur);
    }

    const sum = () => {
      const [a, b] = runs.map(r => r.at(-1));
      const both = `In the same time, the crabs found ${a.found} frames without a limit and ${b.found} with it. The longest search passed ${a.longest} pages without it.`;
      return share < .5 ? `${both} With so few changed pages, the limit is hardly ever reached.`
        : `${both} ${share > .5 ? "The changed pages stay" : "Only half of the pages are changed, but they stay"} at the end of the list, where each search begins.`;
    };
    async function round() {
      const said = new Set();
      const once = (k, s) => { if (!said.has(k)) { said.add(k); m.say(s); } };
      m.say("Two copies of the same pool. Four crabs need frames for new pages. Only one crab at a time can walk along a list, because it is locked meanwhile.");
      draw(0, 300);
      await m.wait(3600);
      for (let t = 0; t < END; t++) {
        draw(t, 65);
        const [a, b] = runs.map(r => r[t]);
        if (b.crabs.includes("writes")) once("write", "Below, a crab has passed eight changed pages. It stops, unlocks the list, and writes them all at once. Then eight frames are free.");
        else if (a.at > 14) once("long", "Above, the search goes on past every changed page. The list stays locked, and the others have to wait.");
        if (t === 300 && share >= .5) once("again", "The changed pages stay where they are in the upper list. So the next search passes them again.");
        await m.wait(72);
      }
      m.say(sum());
      await m.wait(9000);
    }

    // With reduced motion nothing runs, so the end of the run is shown.
    const rest = () => { draw(calm.matches ? END - 1 : 0, 0); m.say(calm.matches ? sum() : "Two copies of the same pool, and four crabs that need room."); };
    const begin = () => { runs = [false, true].map(simulate); rest(); };
    m.choose(m.group("pages with changes"), SHARES, share, v => m.restart(() => { share = v; begin(); }));
    m.speed();
    begin();

    fig.classList.add("fits");
    const fit = () => {
      const is = fig.clientWidth < 600;
      if (is === narrow) return;
      narrow = is;
      m.stage.svg.setAttribute("viewBox", narrow ? "0 0 360 548" : "0 0 732 356");
      draw(now, 0);
    };
    new ResizeObserver(fit).observe(fig);
    fit();
    return round;
  },
});
