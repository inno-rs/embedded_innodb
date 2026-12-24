// Below "Old versions": reading a table as of an earlier LSN.
"use strict";

// A log that can be wound back, and the table as it was there.
machine("wind", {
  title: "The table as of an LSN",
  alt: "A ribbon of log with commits on it and a reader that stands at one LSN. Below it are four rows with the values they had at that moment.",
  h: 372,
  setup(m) {
    const NOW = 640, SPAN = 1100, LOG = 118, ROWS = 268;
    const names = ["tea", "salt", "rice", "milk"];
    let now = 900, at = 900, floor = 900, keep = 700, turn = 0;
    // Newest last. The first one is what the table began with.
    let commits = names.map((row, i) => ({ row, val: [40, 15, 70, 25][i], lsn: 0 }));
    const X = lsn => NOW - (now - lsn) * 610 / SPAN;
    const past = row => commits.filter(c => c.row === row);

    function draw(dur) {
      const gone = at < floor;
      const left = Math.max(14, X(floor)), eye = Math.max(24, X(at));
      m.draw([
        rect("dark", 14, 66, left - 14, 104, C.slot, { r: 6 }),
        ribbon("log", 14, LOG, 704, { tip: NOW + 24 }),
        X(floor) >= 14 && line("fl", left, 62, left, 174, { stroke: C.dim, sw: 2, dash: "3 6" }),
        X(floor) >= 14 && label("ft", Math.max(110, left), 192, "history floor", { anchor: "middle" }),
        label("nl", NOW + 24, 170, "now", { anchor: "middle" }),
        label("nn", NOW + 24, 188, now, { anchor: "middle", fill: C.light }),
        commits.filter(c => c.lsn && X(c.lsn) > 44).map(c => {
          const on = c.lsn <= at, lost = c.lsn < floor;
          return chip("c" + c.lsn, X(c.lsn), LOG, `${c.row} ${c.val}`, {
            w: 62, h: 28, fill: lost ? C.board : on ? C.sheet : C.held, ink: lost ? C.dim : on ? C.ink : C.light,
            ride: "log", from: { x: NOW + 24, k: .5 },
          });
        }),
        line("cut", eye, 58, eye, 170, { stroke: gone ? C.dim : C.yellow, sw: 3 }),
        lens("eye", eye, 38, "", { fill: gone ? C.dim : C.yellow }),
        text("el", eye > 560 ? eye - 24 : eye + 28, 42, `as of ${at}`, { size: 16, fill: gone ? C.dim : C.yellow, anchor: eye > 560 ? "end" : "start" }),
        names.map((row, i) => {
          const all = past(row), seen = all.filter(c => c.lsn <= at), v = seen.at(-1), back = all.length - seen.length;
          const x = 100 + i * 177;
          return [
            // One node for each version, so that they change places.
            gone ? sheet("g" + row, x, ROWS, { w: 116, h: 84, top: row, main: "?", size: 32, state: "ghost" })
              : sheet(`r${row}${v.lsn}`, x, ROWS, { w: 116, h: 84, top: row, main: v.val, size: 32, state: back ? "old" : "clean", from: { y: ROWS - 34 }, to: { y: ROWS + 30 } }),
            label("b" + row, x, ROWS + 66, gone ? "" : back === 0 ? "as it is now" : back === 1 ? "1 version back" : `${back} versions back`, { anchor: "middle" }),
          ];
        }),
      ], dur);
    }

    function raise(to) {
      // The floor is always at a commit, and it never goes down.
      const was = floor;
      floor = Math.max(floor, commits.findLast(c => c.lsn <= to)?.lsn ?? 0);
      // What is overwritten at the floor can go.
      commits = commits.filter(c => c.lsn > floor || past(c.row).findLast(p => p.lsn <= floor) === c || X(c.lsn) > 44);
      return floor > was;
    }

    async function commit() {
      const row = names[Math.floor(Math.random() * names.length)], was = past(row).at(-1).val;
      let val = was;
      while (val === was) val = 5 * (1 + Math.floor(Math.random() * 19));
      const live = at === now;
      now += 130 + 10 * Math.floor(Math.random() * 6);
      commits.push({ row, val, lsn: now });
      if (live) at = now;
      const moved = raise(now - keep);
      fit();
      m.say(`A transaction changes ${row} from ${was} to ${val} and commits at LSN ${now}.${moved ? " Some old history can go, and the floor moves up." : ""}`);
      draw(900); await m.wait(2300);
    }
    const tell = () => {
      const n = commits.filter(c => c.lsn > at).length;
      m.say(at < floor ? `The versions of LSN ${at} are gone. The engine refuses: DB_MISSING_HISTORY.`
        : n === 0 ? `As of LSN ${at}, the reader sees every commit there is.`
        : `As of LSN ${at}. The reader skips the last ${n > 1 ? `${n} commits` : "commit"} and finds the values from before.`);
    };
    async function go(to) {
      at = Math.max(now - SPAN, Math.min(now, to));
      fit(); tell(); draw(900); await m.wait(3000);
    }

    const rd = m.group("read as of");
    const range = m.slider(rd, 0, 1, 1, "LSN to read at", v => {
      m.restart(() => { at = v; tell(); draw(120); m.jobs.push(() => m.wait(5000)); });
    });
    const fit = () => { range.min = now - SPAN; range.max = now; range.value = at; };
    m.button(m.group("others"), "commit a change", commit, "go");
    m.choose(m.group("bytes of log to keep"), [[300, "300"], [700, "700"], [1e9, "all"]], keep, v => {
      keep = v;
      if (raise(now - keep)) m.say(`Only the last ${keep} bytes of log are kept now. The floor moves up.`);
      draw();
    });
    m.speed();

    // Some history to begin with.
    for (const [row, val, lsn] of [["tea", 30, 1060], ["milk", 60, 1210], ["tea", 85, 1360], ["rice", 45, 1500]]) commits.push({ row, val, lsn });
    now = at = 1500;
    raise(now - keep);
    fit();
    m.say("Four rows, and the log of their changes. The reader stands at the end, in the present.");
    draw(0);

    const prev = n => (commits.filter(c => c.lsn).at(-1 - n) ?? commits.at(-1)).lsn;
    const round = [() => go(prev(1)), () => go(prev(3)), commit, commit, () => go(now), () => go(floor - 150), () => go(prev(2)), commit];
    return async () => {
      await m.wait(turn ? 200 : 1400);
      await round[turn++ % round.length]();
    };
  },
});

// Commits are in one order and ids in another. A view needs the ids.
machine("order", {
  title: "From an LSN to a view",
  alt: "Commits on the log, tied to their transaction ids below, which are in another order. A reader at an LSN gets a view that lists the ids it must not see.",
  h: 398,
  setup(m) {
    const LOG = 96, IDS = 256, FIRST = 18, LAST = 26;
    const commits = [[21, 1200], [23, 1330], [22, 1500], [20, 1640], [25, 1790]].map(([id, lsn]) => ({ id, lsn }));
    const ACTIVE = 24, OLD = 19;               // 24 is still at work; up to 19, all have committed before
    const X = lsn => 60 + (lsn - 1100) * .74, IX = id => 116 + (id - FIRST) * 62.5;
    let at = 1560, turn = 0;

    // As in ReadView::as_of.
    const view = () => {
      const seen = commits.filter(c => c.lsn <= at).map(c => c.id);
      const next = Math.max(OLD, ...seen) + 1;
      const list = [...commits.filter(c => c.lsn > at).map(c => c.id), ACTIVE].filter(id => id < next).sort();
      return { next, list, sees: id => id < next && !list.includes(id) };
    };

    function draw(dur) {
      const v = view(), eye = X(at);
      m.draw([
        ribbon("log", 14, LOG, 704, { tip: X(1900) }),
        label("ll", 20, 62, "commits, by LSN"),
        commits.map(c => {
          const on = c.lsn <= at;
          return [
            line("w" + c.id, X(c.lsn), LOG + 18, IX(c.id), IDS - 24, { stroke: on ? C.lilac : C.faint, sw: on ? 3 : 2, dash: on ? null : "4 6" }),
            chip("c" + c.id, X(c.lsn), LOG, c.id, { w: 46, h: 32, size: 18, fill: on ? C.sheet : C.held, ink: on ? C.ink : C.light, ride: "log" }),
          ];
        }),
        line("cut", eye, 44, eye, 134, { stroke: C.yellow, sw: 3 }),
        lens("eye", eye, 26, "", { fill: C.yellow }),
        text("el", eye > 540 ? eye - 24 : eye + 28, 30, `as of ${at}`, { size: 16, fill: C.yellow, anchor: eye > 540 ? "end" : "start" }),
        label("il", 20, IDS + 4, "ids"),
        Array.from({ length: LAST - FIRST + 1 }, (_, i) => {
          const id = FIRST + i, on = v.sees(id), listed = v.list.includes(id);
          return chip("i" + id, IX(id), IDS, id, { w: 46, h: 36, size: 18, fill: on ? C.sheet : listed ? C.held : C.board, ink: on ? C.ink : C.light, stroke: listed ? C.yellow : null });
        }),
        rect("zl", IX(FIRST) - 23, IDS + 26, IX(v.next - 1) - IX(FIRST) + 46, 4, C.lilac, { r: 2 }),
        rect("zr", IX(v.next) - 23, IDS + 26, IX(LAST) - IX(v.next) + 46, 4, C.faint, { r: 2 }),
        rect("sign", 116, 306, 500, 76, C.board, { r: 8, stroke: C.edge, sw: 2 }),
        label("sl", 134, 330, "the view: hide these", { fill: C.lilac }),
        v.list.length ? v.list.map((id, i) => chip("h" + id, 156 + i * 52, 356, id, { w: 44, h: 32, size: 16, fill: C.held, ink: C.light, stroke: C.yellow, from: { y: IDS } }))
          : label("none", 134, 361, "none", { fill: C.light }),
        label("sn", 408, 330, "and all from here on", { fill: C.lilac }),
        chip("next", 430, 356, v.next, { w: 44, h: 32, size: 16, fill: C.lilac }),
      ], dur);
    }
    const names = ids => ids.length > 1 ? `${ids.slice(0, -1).join(", ")} and ${ids.at(-1)}` : ids[0];
    const tell = () => {
      const { next, list } = view(), last = commits.filter(c => c.lsn <= at).map(c => c.id);
      if (!last.length) return m.say("None of these had committed yet. Everything from 20 on is hidden.");
      m.say(`${next - 1} is the highest id that had committed, so everything from ${next} on is hidden. ${list.length
        ? `${names(list)} ${list.length > 1 ? "have lower ids" : "has a lower id"} but had not committed, so ${list.length > 1 ? "they go" : "it goes"} on the list.`
        : "No lower id was missing."}`);
    };

    const row = m.group("read as of"), show = make("output");
    const range = m.slider(row, 1110, 1870, at, "LSN to read at", v => {
      m.restart(() => { set(v); tell(); draw(150); m.jobs.push(() => m.wait(6000)); });
    });
    row.append(show);
    const set = v => { at = v; range.value = v; show.textContent = v; };
    m.speed();
    set(at); tell();
    draw(0);

    const tour = [1420, 1250, 1150, 1700, 1850, 1560];
    return async () => {
      await m.wait(turn ? 0 : 5000);
      set(tour[turn++ % tour.length]);
      tell(); draw(1000); await m.wait(6000);
    };
  },
});
