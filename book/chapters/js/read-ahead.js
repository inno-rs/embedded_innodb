// "Reading ahead": the same scan without reading ahead, with the linear way of
// 1.0.6 (src/buf/pool/rea.rs), and with page numbers from the level above the
// leaves.
"use strict";

// The third way in the small world of the first figure: it begins at the third
// leaf that the scan has moved to, asks for 2 pages at first, and doubles that
// up to 8. In the engine it is 8 pages, and up to 256 or 1/16 of the pool.
const TREE = { after: 3, first: 2, limit: 8 };

/** Three of the ways beside each other: 0 page by page, 1 linear, 2 the tree, 3
 *  the tree and linear. With `searches`, the reader can also choose a program that
 *  looks up one row after the other. */
const race = (id, ways, searches, title, alt) => machine(id, {
  title, alt,
  h: 566,
  setup(m) {
    // A small world: areas of 8 pages, a page takes 1 unit of work, and the
    // disk needs 2 for a page, with up to 8 pages at once.
    const FILE = 40, LEAVES = 32, AREA = 8, WORK = 4, READ = 8, DEPTH = 8, SHORT = 12;
    const X = p => 23 + p * 17.6, LANE = i => 28 + i * 172, U = 704 / (LEAVES * (WORK + READ));
    const NAMES = ["page by page", "the linear way", "from the level above", "both"];
    let ordered = true, short = false, single = searches, runs;

    // Where each leaf is in the file. The second table was filled in random
    // order, and other pages of the file lie between its leaves.
    const spread = (() => {
      let seed = 11;
      const next = () => (seed = seed * 48271 % 2147483647) / 2147483647;
      const at = [...Array(FILE).keys()];
      for (let i = FILE - 1; i > 0; i--) { const j = Math.floor(next() * (i + 1)); [at[i], at[j]] = [at[j], at[i]]; }
      return at.slice(0, LEAVES);
    })();
    const place = () => ordered ? [...Array(LEAVES).keys()] : spread;

    /** Runs one scan, and returns what there is to see at each moment. */
    function simulate(way) {
      const at = place(), last = short ? SHORT : LEAVES, leafAt = p => at.indexOf(p);
      const state = Array(FILE).fill("disk"), done = {}, seen = {}, wanted = [], frames = [];
      let t = 0, leaf = 0, left = 0, window = 0, next = 0, until = 0, works = 0, waits = 0, missed = false;
      const bar = [];
      const ask = p => { if (state[p] === "disk") { state[p] = "asked"; wanted.push(p); } };
      /** The rule of 1.0.6, at the first access to page p. */
      function linear(p) {
        const low = p - p % AREA, high = low + AREA, desc = p === low;
        if (!desc && p !== high - 1) return;
        let fail = 0, before = null;
        for (let q = low; q < high; q++) {
          if (seen[q] === undefined) fail++;
          else { if (before !== null && (desc ? seen[q] > before : seen[q] < before)) fail++; before = seen[q]; }
        }
        if (fail > 1) return;
        const next = at[leafAt(p) + (desc ? -1 : 1)];
        if (next === undefined || next !== (desc ? low - 1 : high) || high + AREA > FILE) return;
        for (let q = next - next % AREA; q < next - next % AREA + AREA; q++) ask(q);
      }
      while (leaf < last || Object.keys(done).length) {
        for (const p of Object.keys(done)) if (done[p] <= t) { state[p] = "in"; delete done[p]; }
        if (leaf < last && !left) {
          const p = at[leaf];
          if (state[p] === "in") {
            left = WORK; seen[p] = t; state[p] = "now";
            if (way % 2) linear(p);
          } else { ask(p); missed = true; }
          // It asks when it comes to the leaf, before the leaf is there.
          if (way > 1 && !single && (window ? leaf >= next : leaf >= TREE.after && missed)) {
            window = Math.min(TREE.limit, window ? window * 2 : TREE.first);
            until = Math.max(until, leaf);
            next = until + window / 2;
            for (let i = until + 1; i <= until + window && i < LEAVES; i++) ask(at[i]);
            until += window;
          }
        }
        while (wanted.length && Object.keys(done).length < DEPTH) { const p = wanted.shift(); state[p] = "read"; done[p] = t + READ; }
        const busy = left > 0;
        if (leaf < last) {
          if (busy) works++; else waits++;
          if (bar.at(-1)?.busy === busy) bar.at(-1).n++; else bar.push({ busy, from: t, n: 1 });
        }
        frames.push({ state: [...state], leaf: Math.min(leaf, last - 1), works, waits, busy, over: leaf >= last, bar: bar.map(b => ({ ...b })) });
        if (busy && !--left) { state[at[leaf]] = "used"; leaf++; }
        t++;
      }
      const spare = state.filter(s => s === "in").length;
      frames.push({ ...frames.at(-1), state: [...state], over: true, spare });
      return frames;
    }

    const LOOK = { disk: C.edge, asked: C.edge, read: C.yellow, in: C.sheet, now: C.sheet, used: C.held };
    function draw(t, dur) {
      const at = place(), leaf = new Set(at);
      m.draw(ways.map((way, i) => {
        const y = LANE(i), f = runs[i][Math.min(t, runs[i].length - 1)], idle = t < 0;
        const s = idle ? { state: Array(FILE).fill("disk"), leaf: 0, works: 0, waits: 0, bar: [] } : f;
        const pct = s.works + s.waits ? Math.round(100 * s.waits / (s.works + s.waits)) : 0;
        return [
          text("n" + i, 14, y, NAMES[way], { size: 15 }),
          text("w" + i, 718, y, idle ? "" : s.over ? `done, ${pct}% of its time was waiting${s.spare ? `, ${s.spare} pages for nothing` : ""}` : s.busy ? "works" : "waits", { size: 13, anchor: "end", fill: s.over ? C.light : s.busy ? C.lilac : C.yellow }),
          rect("f" + i, 14, y + 44, 704, 56, C.slot, { r: 8 }),
          s.state.map((k, p) => {
            const mine = leaf.has(p), up = k === "in" || k === "now" || k === "used";
            return rect(`p${i}.${p}`, X(p) - 6.5, y + (up ? 50 : 56), 13, up ? 34 : 28, mine ? LOOK[k] : k === "disk" || k === "asked" ? C.well : LOOK[k],
              { r: 2.5, stroke: C.yellow, sw: k === "now" ? 3 : 0 });
          }),
          lens("l" + i, X(at[s.leaf]), y + 28, "", { fill: s.busy || idle || s.over ? C.light : C.dim, k: .62, dur: 170 }),
          rect("b" + i, 14, y + 112, 704, 14, C.slot, { r: 3 }),
          s.bar.map((b, j) => rect(`b${i}.${j}`, 14 + b.from * U, y + 112, b.n * U, 14, b.busy ? C.lilac : C.yellow, { r: 0, from: { w: 0, o: 1 } })),
        ];
      }).concat([
        [[C.lilac, "it works", 14], [C.yellow, "it waits", 118]].map(([c, s, x], i) => [rect("k" + i, x, 540, 14, 14, c, { r: 2 }), label("kt" + i, x + 22, 552, s)]),
        [[C.yellow, "being read", 244], [C.sheet, "ready", 372], [C.held, "used", 464]].map(([c, s, x], i) => [rect("q" + i, x, 538, 9, 18, c, { r: 2 }), label("qt" + i, x + 17, 552, s)]),
        label("kh", 718, 552, "time goes right", { anchor: "end" }),
      ]), dur);
    }

    async function round() {
      draw(-1, 300);
      const order = ordered ? "in the order of their keys" : "in random order";
      m.say(searches ? (single ? `A program looks up one row after the other, by rising key. The leaves lie in the file ${order}.` : `One scan of the whole table. The leaves lie in the file ${order}.`)
        : short ? `Three times the same scan. It stops after ${SHORT} pages.` : ordered ? "Three times the same scan and the same disk. The rows of this table lie in the file in the order of their keys."
        : "Three times the same scan and the same disk. The leaves of this table are spread over the file, with other pages in between.");
      await m.wait(3200);
      const n = Math.max(...runs.map(r => r.length));
      const said = new Set();
      const once = (k, s) => { if (!said.has(k)) { said.add(k); m.say(s); } };
      for (let t = 0; t < n; t++) {
        draw(t, 65);
        const on = runs.map(r => r[Math.min(t, r.length - 1)]);
        if (searches) {
          if (t === 2) once("start", "All three begin in the same way: they ask for a page, and wait for it.");
          else if (single && ordered && on[0].state.filter(s => s === "read").length > 2) once("linear", "A whole area was read in order, so the linear way asks for the next one. It doesn't matter to it who reads. The tree isn't asked, because nobody scans.");
          else if (!single && on[2].state.filter(s => s === "read").length > 2) once("tree", "Now the tree is asked in the second and the third row, and several leaves are read at once.");
          else if (single && !ordered && t === 60) once("none", "The next page is somewhere else each time, and no area is read in order.");
        } else if (t === 2) once("start", "All three begin in the same way: they ask for a page, wait for it, and read its rows.");
        else if (on[2].state.filter(s => s === "read").length > 2) once("new", "The third scan has looked into the level above. It knows its next pages and asks for several of them at once.");
        else if (on[1].state.filter(s => s === "read").length > 2) once("linear", "The second scan has read a whole area in order. Now the next area is read, all of it at once.");
        await m.wait(72);
      }
      m.say(searches ? (single
        ? ordered ? "To the tree, these are single rows, and it reads nothing ahead. With both ways, the linear one helps as much as if it were alone."
          : "Here nobody can help. The engine sees single rows, and their pages are all over the file."
        : ordered ? "The tree is ahead of the scan, and the linear way finds hardly anything left to read. Both together are as fast as the tree alone."
          : "The linear way never starts here. The tree does all the work, and nothing is lost by having both.")
        : short ? "The scan has stopped early. The pages that were read ahead and not used cost the disk some work, and they have a place in memory that others could use."
        : ordered ? "The linear way helps a table that is in order. It starts late, though, and at each new area the scan waits a little."
          : "Here the linear way never starts. In the order of the file, there is nothing to see. The third way takes the order from the tree.");
      await m.wait(7000);
    }

    const again = act => v => m.restart(() => { act(v); runs = ways.map(simulate); draw(-1, 300); });
    m.choose(m.group("the leaves in the file"), [[true, "in order"], [false, "spread"]], ordered, again(v => { ordered = v; }));
    if (searches) m.choose(m.group("who reads"), [[true, "searches by rising key"], [false, "a scan"]], single, again(v => { single = v; }));
    else m.choose(m.group("the scan"), [[false, "reads the whole table"], [true, `stops after ${SHORT} pages`]], short, again(v => { short = v; }));
    m.speed();
    runs = ways.map(simulate);
    m.say(searches ? "The same pages, read in three ways." : "The same scan, three times.");
    draw(-1, 0);
    return round;
  },
});

race("scans", [0, 1, 2], false, "One scan, three ways",
  "Three rows show the same file while the same scan runs through it: page by page, with the linear way, and with page numbers from the level above. Pages light up while they are read. A bar below each row shows when the scan works and when it waits.");
race("race", [1, 2, 3], true, "The two ways alone, and both",
  "Three rows show the same file while a program looks up its rows by rising key, or scans it: with the linear way, with page numbers from the level above, and with both. A bar below each row shows when the program works and when it waits.");

story("hints", {
  title: "The next pages, from the level above",
  alt: "A row of leaves, and above it two pages that list their numbers. A scan moves along the leaves. A task copies the next numbers from above and has those leaves read. Then a leaf is split, and the scan finds the new one by itself.",
  h: 430, hold: 4200,
  steps: [
    { say: "A scan goes along the leaves, from one to the next. It follows the links between them. So far it knows only one page ahead, and has to wait for each.",
      st: { at: 2, have: 1, asked: 2, task: null, copied: [] } },
    { say: "This is the third leaf it has moved to in the same direction, and the leaf isn't in memory. So this is a scan that is worth some help.",
      st: { at: 3, asked: 3, have: 2 } },
    { say: "A task in the background takes a key from this leaf and searches the tree from the root down, but only to the level above the leaves.",
      st: { task: "root" } },
    { say: "There it finds the numbers of the next leaves, in the order of the keys. It copies them and lets go of the page at once.",
      st: { task: "left", have: 3, copied: [4, 5, 6, 7] } },
    { say: "Now all these leaves are read at the same time. It doesn't matter where they are in the file.",
      st: { task: null, asked: 7 } },
    { say: "The scan goes on, and the next leaves are there already.",
      st: { at: 5, have: 7 } },
    { say: "Half of them are used. The task comes back for twice as many. The first page has no more, so it lets go of it and goes on with its neighbour.",
      st: { task: "right", copied: [8, 9, 10, 11, 12, 13, 14, 15] } },
    { say: "Eight more leaves are on their way. Like this, the scan is always a little behind its pages.",
      st: { task: null, asked: 15 } },
    { say: "Now somebody inserts rows, and leaf 63 is split. The new leaf 88 isn't on the list, because the list is a copy from before.",
      st: { at: 6, split: true, have: 11 } },
    { say: "That does no harm. The scan follows the links, not the list, and the link of 63 leads to 88. This leaf was only just made, so it is still in memory. If it weren't, the scan would read it by itself and wait once.",
      st: { at: 7.5, have: 15 } },
    { say: "After that it is back among the pages that are ready. No row was left out, and none came twice.",
      st: { at: 8, fresh: true } },
  ],
  draw(s) {
    const NO = [17, 42, 9, 58, 23, 71, 35, 63, 12, 80, 27, 49, 66, 31, 5, 74], P = 44, X = i => 36 + i * P, Y = 288;
    const nums = (id, x0, from, n, on) => [
      rect(id, x0 - 23, 130, n * P - 2, 48, C.board, { r: 7, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1.5 }),
      Array.from({ length: n }, (_, k) => {
        const i = from + k, hit = s.copied.includes(i) && s.task;
        return [
          rect(id + "c" + i, X(i) - 18, 138, 36, 32, hit ? C.yellow : C.sheet, { r: 4 }),
          text(id + "t" + i, X(i), 159, NO[i], { size: 13.5, anchor: "middle", fill: C.ink }),
          line(id + "l" + i, X(i), 172, X(i), Y - 26, { stroke: C.edge, sw: 1.2 }),
        ];
      }),
    ];
    const tx = { root: 366, left: 310, right: 560 }[s.task];
    return [
      rect("root", 316, 28, 100, 42, C.board, { r: 7, stroke: s.task === "root" ? C.yellow : C.edge, sw: s.task === "root" ? 3 : 1.5 }),
      text("rt", 366, 54, "root", { size: 14, anchor: "middle" }),
      line("r1", 346, 70, 212, 130, { stroke: C.edge, sw: 1.5 }), line("r2", 386, 70, 542, 130, { stroke: C.edge, sw: 1.5 }),
      label("ll", 14, 112, "the level above the leaves"),
      nums("a", X(0), 0, 9, s.task === "left"), nums("b", X(9), 9, 7, s.task === "right"),
      s.task && chip("task", s.task === "root" ? 500 : tx, s.task === "root" ? 49 : 104, s.task === "root" ? "a task searches" : "copies numbers", { w: 136, h: 28, size: 13, fill: C.yellow, from: { y: 20 } }),
      line("chain", X(0), Y, X(15), Y, { stroke: C.edge, sw: 2 }),
      NO.map((n, i) => {
        const used = i < s.at, here = i === s.at, reading = i > s.have && i <= s.asked;
        return sheet("s" + i, X(i), Y, { w: 37, h: 46, main: n, size: 13.5, lit: here || reading,
          state: reading ? "ghost" : i <= s.have ? "clean" : "ghost", o: used ? .5 : 1 });
      }),
      s.split && [
        line("n1", X(7), Y + 24, X(7.5) - 6, Y + 52, { stroke: C.yellow, sw: 2 }), line("n2", X(7.5) + 6, Y + 52, X(8), Y + 24, { stroke: C.yellow, sw: 2 }),
        sheet("new", X(7.5), Y + 74, { w: 37, h: 46, main: 88, size: 13.5, state: "new", lit: s.at === 7.5, o: s.at > 7.5 ? .5 : 1, from: { x: X(7), y: Y } }),
      ],
      lens("scan", X(s.at) + (s.at === 8 ? 14 : 0), s.at === 7.5 ? Y + 120 : Y + 48, "", { k: .8 }),
      label("w", 14, 414, s.have < s.at ? "the scan waits" : "the scan works", { size: 14, fill: s.have < s.at ? C.yellow : C.light }),
      label("q", 718, 414, `${s.asked - s.have} ${s.asked - s.have === 1 ? "leaf is" : "leaves are"} being read`, { size: 14, anchor: "end" }),
    ];
  },
});

machine("latches", {
  title: "Why the scan doesn't look by itself",
  alt: "A split holds the latch on the upper page and wants the leaf. If the scan holds the leaf and wants the upper page, both wait for ever. If a task looks into the upper page instead, the scan goes on and nobody is stuck.",
  h: 372,
  setup(m) {
    let task = false, s;
    const reset = () => { s = { up: null, leaf: null, scan: "reads", split: "idle", look: "idle", stuck: false, x: 366 }; };
    function draw(dur = 600) {
      const box = (id, y, name, holder) => [
        rect(id, 256, y, 220, 62, C.board, { r: 8, stroke: holder ? (holder === "split" ? C.yellow : C.lilac) : C.edge, sw: holder ? 3 : 1.5 }),
        text(id + "t", 366, y + 37, name, { size: 15, anchor: "middle" }),
        holder && padlock(id + "k", 468, y + 6, { fill: holder === "split" ? C.yellow : C.lilac, k: 1.4 }),
      ];
      const who = (id, x, y, name, what, wait, dy = 38) => [
        chip(id, x, y, name, { w: 132, h: 36, size: 14, fill: wait ? C.dim : C.sheet }),
        label(id + "w", x, y + dy, what, { size: 13, anchor: "middle", fill: wait ? C.yellow : C.dim }),
      ];
      const wants = (id, x1, y1, x2, y2) => arrow(id, x1, y1, x2, y2, { stroke: C.yellow, sw: 2.5, dash: "5 7" });
      const holds = (id, x1, y1, x2, y2, c) => line(id, x1, y1, x2, y2, { stroke: c, sw: 3 });
      const W = { idle: "", holds: "changes the page", reads: "reads rows", waits: "waits for the leaf", up: "waits for the page above", done: "is done", copies: "copies numbers", next: "is on the next leaf" };
      m.draw([
        box("up", 60, "the page above", s.up), box("leaf", 236, "the leaf", s.leaf),
        line("tree", 366, 122, 366, 236, { stroke: C.edge, sw: 1.5 }),
        s.split !== "idle" && who("sp", 104, 91, "a split", W[s.split], s.split === "waits", -28),
        who("sc", 104, 267, "the scan", W[s.scan], s.scan === "up"),
        s.look !== "idle" && who("ta", 628, 91, "a task", W[s.look], s.look === "up"),
        s.up === "split" && holds("h1", 170, 91, 256, 91, C.yellow),
        s.up === "task" && holds("h3", 562, 91, 476, 91, C.lilac),
        s.leaf === "scan" && holds("h2", 170, 267, 256, 267, C.lilac),
        s.leaf === "split" && holds("h4", 150, 109, 256, 246, C.yellow),
        s.split === "waits" && wants("w1", 150, 112, 254, 240),
        s.scan === "up" && wants("w2", 150, 246, 254, 116),
        s.look === "up" && wants("w3", 562, 91, 482, 91),
        s.stuck && cross("x", 366, 180, { k: 1.4 }),
      ], dur);
    }
    async function round() {
      const say = (t, change, ms) => { m.say(t); Object.assign(s, change); draw(); return m.wait(ms); };
      reset();
      await say("The scan reads the rows of a leaf, and holds a shared latch on it meanwhile.", { leaf: "scan" }, 2600);
      await say("Somebody else has to split this leaf. A split begins further up, so it already has the latch on the page above.", { split: "holds", up: "split" }, 3200);
      await say("It also needs the leaf. It has to wait until the scan is done with it. That is normal, and doesn't take long.", { split: "waits" }, 3400);
      if (!task) {
        await say("Now the scan wants to look into the page above, to find its next pages. It keeps the leaf meanwhile.", { scan: "up" }, 3200);
        await say("The split waits for the scan, and the scan waits for the split. Neither will ever let go.", { stuck: true }, 6000);
      } else {
        await say("The scan leaves the question to a task, and goes on with its rows. The task has to wait for the page above, but it holds nothing that others need.", { look: "up" }, 3800);
        await say("The scan is done with this leaf, and moves on to the next one.", { leaf: null, scan: "next" }, 2200);
        await say("So the split gets the leaf, and can finish.", { leaf: "split", split: "holds" }, 2400);
        await say("The latches are free. Now it is the turn of the task.", { leaf: null, up: "task", split: "done", look: "copies" }, 2600);
        await say("It copies the numbers and lets go. Nobody was stuck, and the scan has never waited for the page above.", { up: null, look: "done" }, 5200);
      }
    }
    m.choose(m.group("who looks into the page above"), [[false, "the scan itself"], [true, "a task in the background"]], task,
      v => m.restart(() => { task = v; reset(); draw(300); }));
    m.speed();
    reset();
    m.say("A scan on a leaf, and the page above it.");
    draw(0);
    return round;
  },
});

// ------------------------------------------------------------- the speed

const WAYS = {
  off: { name: "off", fill: C.old, mark: "triangle" },
  linear: { name: "linear", fill: C.violet, mark: "square" },
  tree: { name: "the tree alone", fill: C.sheet, mark: "circle", hollow: true },
  both: { name: "both", fill: C.sheet, mark: "circle" },
};

chart("speed", {
  title: "One scan, and each way alone",
  alt: "The speed of scans from the disk without reading ahead, with the linear way and with the tree, for tables in order and in random order.",
  source: RESULTS.ahead,
  who: WAYS,
  pick: [
    { name: "the leaves in the file", options: [["in order", "in order"], ["random", "in random order"]] },
    { name: "the backend", options: [["std", "std"], ["io_uring", "io_uring"]] },
  ],
  view: (order, backend) => ({
    table: `${order}, ${backend}`, kind: "bars", max: 660,
    title: `MB of rows per second, ${order === "random" ? "leaves in random order" : "leaves in order"}, ${backend}`,
    say: order === "random" ? "Now the linear way never starts, and is as slow as no reading ahead. The scale stays the same. Point at a row for its numbers."
      : "Both ways help much, and the tree more. Only the scans of 75 rows gain little, because they are over so soon. Point at a row for its numbers.",
  }),
});

chart("together", {
  title: "The two ways alone, and both",
  alt: "The speed of scans, of searches for single rows and of the building of an index, without reading ahead, with the linear way, with the tree alone and with both.",
  source: RESULTS.both,
  who: WAYS,
  pick: [{ name: "what reads", options: [["rows", "single rows"], ["scans", "scans"], ["scans, 20 MB", "scans, small pool"], ["building", "a new index"]] }],
  view: what => ({
    table: what, kind: "bars", ...(what.startsWith("scans") && { max: 660 }),
    title: { rows: "MB of rows per second, looked up one by one", scans: "MB of rows per second, scans", "scans, 20 MB": "MB of rows per second, scans, pool of 20 MB",
      building: "Seconds to build an index. Shorter is better" }[what],
    say: { rows: "In the first two cases, the tree alone is as slow as no reading ahead, or a little slower. In the last one, nothing helps, and the tree costs a little. Point at a row for its numbers.",
      scans: "For scans, it hardly matters whether the linear way works beside the tree. Point at a row for its numbers.",
      "scans, 20 MB": "With a small pool the rounds differ more. Point at a row for its numbers.",
      building: "In random order, only the tree helps. Point at a row for its numbers." }[what],
  }),
});
