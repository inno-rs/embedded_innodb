// "A scan from start to end": one large scan, and what each part of the engine
// does for it (src/row/row0rea.rs, src/buf/pool/rea.rs, src/buf/pool/scan.rs).
"use strict";

// ------------------------------------------------------ 1. Where the time goes

{
  // A small world: a page takes 9 units from the disk and 3 to read its rows, and
  // the disk can work on 4 pages at once. Areas of 4 pages for the linear way. The
  // tree is asked at the third leaf that the scan has moved to, for 2 pages at
  // first and for up to 6 later.
  const N = 16, READ = 9, WORK = 3, LANES = 4, AREA = 4;
  const WAYS = ["waits for each page", "the neighbours in the file ahead", "the next leaves of the tree ahead"];

  /** One scan: when each page is read, and when its rows are. */
  function run(way, ordered) {
    const free = Array(LANES).fill(0), reads = [], rows = [];
    let now = 0, window = 0, next = 0, until = 0;
    const ask = (p, t) => {
      if (p >= N || reads[p]) return;
      const lane = free.indexOf(Math.min(...free)), from = Math.max(t, free[lane]);
      free[lane] = from + READ;
      reads[p] = { lane, from, to: from + READ };
    };
    for (let p = 0; p < N; p++) {
      const come = now;
      if (way === 2 && (window ? p >= next : p >= 3 && !reads[p])) {
        ask(p, come);
        window = Math.min(6, window ? window * 2 : 2);
        until = Math.max(until, p);
        next = until + window / 2;
        for (let i = 1; i <= window; i++) ask(until + i, come);
        until += window;
      }
      ask(p, come);
      const from = Math.max(come, reads[p].to);
      rows.push({ come, from, to: now = from + WORK });
      // The first look at the last page of an area that was read in order.
      if (way === 1 && ordered && p % AREA === AREA - 1) for (let i = 1; i <= AREA; i++) ask(p + i, from);
    }
    return { reads, rows, end: now, waited: rows.reduce((n, r) => n + r.from - r.come, 0) };
  }

  const worlds = [true, false].map(ordered => WAYS.map((_, way) => run(way, ordered)));
  let ordered = true, still = false, shown = 0;
  const world = () => worlds[ordered ? 0 : 1], END = worlds[0][0].end;
  const X = t => 14 + t * 704 / END, Y = i => 26 + i * 124;
  const TIMES = [12, 36, 48, 60, () => world()[2].end, () => worlds[0][1].end, END];
  const at = i => typeof TIMES[i] === "function" ? TIMES[i]() : TIMES[i];
  const pct = r => Math.round(100 * r.waited / r.end);

  const f = story("time", {
    title: "Where the time of a scan goes",
    alt: "The same scan of 16 pages three times, along a line of time. Without help, it waits for each page. With its neighbours in the file read ahead, it waits only sometimes. With the next leaves of the tree read ahead, several pages are read at once and it hardly waits after the beginning.",
    h: 420, hold: 3600, dur: 1500,
    steps: [
      { st: { i: 0 }, say: "The same scan of 16 pages, three times. In each part, the upper bar is the scan, and below it are the pages that the disk is reading. The first page has to come from the disk, and the scan waits. Reading its rows is much quicker." },
      { st: { i: 1 }, say: "The next two pages go the same way, and in all three parts. Nobody knows yet that this will be a long scan." },
      { st: { i: 2 }, say: "Page 4 isn't in memory either, and the scan has kept going in one direction. So in the last part, the engine asks the tree for the next leaves. Two of them are on their way together with page 4." },
      { st: { i: 3 }, get say() { return ordered ? "In the middle part, the scan has come to the last page of an area that was read in order. Only now are the next four pages of the file read, all at once."
        : "In the middle part, the scan has come to the end of an area in the file, too. But its pages weren't read in order, so nothing happens. Without an order there are no neighbours to read."; } },
      { st: { i: 4 }, get say() { return `The last scan is over. The tree was asked again and again, for more pages each time, and the scan was waiting for ${pct(world()[2])}% of its time. Nearly all of that was at the beginning.`; } },
      { st: { i: 5 }, get say() { return ordered ? `Now the scan in the middle is done, too. It had to wait once in each area, because the next one is only read when the scan is already at its door. That makes ${pct(world()[1])}%.`
        : "If the leaves were in order, the scan in the middle would be done by now. Here it is no further than the first one, because the leaves are spread over the file."; } },
      { st: { i: 6 }, get say() { return `The first scan has waited for ${pct(world()[0])}% of its time. ${ordered ? "All three have read the same pages from the same disk." : "In the middle it is the same. Only the tree knows the order of the keys, so only the last way has helped."}`; } },
    ],
    draw(s) {
      const now = at(s.i), before = still || s.i < shown ? now : at(shown), D = 1500;
      shown = s.i;
      // Each bar grows while the line of time passes over it.
      const bar = (id, y, h, from, to, fill, o) => {
        if (from >= now) return null;
        const begin = Math.max(from, before), end = Math.min(to, now), one = D / Math.max(1, now - before);
        return rect(id, X(from) + .5, y, (end - from) * 704 / END - 1, h, fill, { r: 2, from: { w: 0, o: 1 }, ease: "linear", ...(end > before && { delay: (begin - before) * one, dur: (end - begin) * one }), ...o });
      };
      const nodes = [
        world().map((r, w) => [
          text("n" + w, 14, Y(w), WAYS[w], { size: 15 }),
          text("s" + w, 718, Y(w), now >= r.end ? `done, waited ${pct(r)}% of the time` : "", { size: 13, anchor: "end" }),
          rect("t" + w, 14, Y(w) + 10, 704, 20, C.slot, { r: 3 }),
          rect("d" + w, 14, Y(w) + 34, 704, LANES * 15 + 2, C.slot, { r: 3 }),
          r.rows.map((q, p) => [
            q.from > q.come && bar(`w${w}.${p}`, Y(w) + 16, 8, q.come, q.from, C.yellow),
            bar(`r${w}.${p}`, Y(w) + 11, 18, q.from, q.to, C.lilac),
          ]),
          r.reads.map((q, p) => [
            bar(`p${w}.${p}`, Y(w) + 36 + q.lane * 15, 13, q.from, q.to, C.sheet),
            q.from + 6 <= now && text(`q${w}.${p}`, X(q.from) + 5, Y(w) + 47 + q.lane * 15, p + 1, { size: 12, fill: C.ink }),
          ]),
        ]),
        WAYS.map((_, w) => line("now" + w, X(now), Y(w) + 8, X(now), Y(w) + 98, { stroke: C.yellow, sw: 1.5, ease: "linear", dur: still ? 0 : D })),
        rect("k1", 14, 402, 22, 8, C.yellow, { r: 2 }), label("l1", 44, 411, "the scan waits"),
        rect("k2", 176, 397, 14, 18, C.lilac, { r: 2 }), label("l2", 198, 411, "it reads rows"),
        rect("k3", 330, 400, 33, 13, C.sheet, { r: 2 }), label("l3", 371, 411, "the disk reads a page"),
        label("l4", 718, 411, "time goes right", { anchor: "end" }),
      ];
      return nodes;
    },
  });
  const row = f.group("the leaves in the file"), buttons = [];
  for (const [v, name] of [[true, "in order"], [false, "spread"]]) buttons.push([v, f.button(row, name, () => {
    ordered = v; still = true; f.redraw(300); still = false; press();
  })]);
  const press = () => buttons.forEach(([v, b]) => b.setAttribute("aria-pressed", v === ordered));
  press();
}

// ------------------------------------------------------ 2. The pool as a field

machine("frames", {
  title: "The frames of two pools while a scan runs through",
  alt: "Two fields of 72 frames. Users ask both for the same busy pages. In the left one, the pages of a scan spread over the whole field, and the busy pages disappear. In the right one, the scan uses the same nine frames again and again, and the busy pages stay.",
  h: 372,
  setup(m) {
    const COLS = 12, FRAMES = 72, RING = 9, AHEAD = 4, BUSY = 26, LONG = 200, SEEN = 40, YOUNG = 45;
    const X = (k, i) => 14 + k * 370 + i % COLS * 28, Y = i => 66 + Math.floor(i / COLS) * 32;
    let pools, seed, scan, spoke, runs = 0;
    const random = () => (seed = seed * 48271 % 2147483647) / 2147483647;
    const tell = s => { m.say(s); spoke = m.stage.now; };

    /** `list` has the common pages from the head to the end, `ring` the own pages
     *  of the scan, the oldest first. */
    function reset() {
      seed = 5; scan = null;
      pools = [false, true].map(own => ({ own, frames: Array.from({ length: FRAMES }, (_, i) => i * 29 % FRAMES), used: new Set(), ring: [], hits: Array(SEEN).fill(true), last: null,
        list: Array.from({ length: FRAMES }, (_, i) => i) }));
      draw(0);
      tell("The light pages are the busy ones. Users ask for them all the time, and find nearly all of them in memory.");
    }
    /** Puts `page` into the frame of `victim`. */
    function swap(p, victim, page) { p.frames[p.frames.indexOf(victim)] = page; p.used.delete(victim); }
    function toHead(p, page) {
      const i = p.list.indexOf(page);
      if (i < YOUNG / 4) return;
      p.list.splice(i, 1); p.list.unshift(page);
    }
    function user() {
      const page = Math.floor(BUSY * random() ** 1.5);
      for (const p of pools) {
        const hit = p.list.includes(page);
        if (!hit) { swap(p, p.list.pop(), page); p.list.splice(YOUNG, 0, page); }
        toHead(p, page);
        p.hits.push(hit); p.hits.shift();
        p.last = { page, hit };
      }
    }
    /** The scan needs `page` soon. */
    function bring(p, page) {
      if (p.own && p.ring.length >= RING) swap(p, p.ring.shift(), page);
      else swap(p, p.list.pop(), page);
      if (p.own) p.ring.push(page); else p.list.splice(YOUNG, 0, page);
    }
    /** The scan goes on by one page, which was read ahead some moves before. */
    function move() {
      const base = 1000 * scan.no;
      for (const p of pools) {
        if (scan.at === 0) for (let i = 0; i < AHEAD; i++) bring(p, base + i);
        const page = base + scan.at;
        p.used.add(page);
        if (!p.own) toHead(p, page);
        if (scan.at + AHEAD < LONG) bring(p, base + scan.at + AHEAD);
      }
      scan.at++;
    }
    const here = p => p.frames.filter(q => q < BUSY).length;
    const rate = p => Math.round(100 * p.hits.filter(Boolean).length / SEEN);

    function draw(dur) {
      m.draw([
        pools.map((p, k) => [
          text("n" + k, 14 + k * 370, 22, k ? "the scan has frames of its own" : "the scan is like everybody else", { size: 15 }),
          label("s" + k, 14 + k * 370, 42, scan ? `the scan is at page ${scan.at} of ${LONG}` : "no scan"),
          rect("b" + k, 8 + k * 370, 58, 344, 202, C.board, { r: 7, stroke: C.edge, sw: 2 }),
          p.frames.map((q, i) => {
            const mine = q >= 1000, now = scan && q === 1000 * scan.no + scan.at - 1, asked = p.last?.page === q;
            const small = mine && p.used.has(q) && !now, w = small ? 14 : 23, h = small ? 14 : 27;
            return rect(`f${k}.${i}`, X(k, i) + 14 - w / 2, Y(i) + 15 - h / 2, w, h, mine ? small ? C.old : C.yellow : q < BUSY ? C.sheet : C.edge,
              { r: 3, stroke: asked ? p.last.hit ? C.lilac : C.yellow : now ? C.light : C.board, sw: asked || now ? 4 : 0 });
          }),
          text("h" + k, 14 + k * 370, 288, `${here(p)} of ${BUSY} busy pages are here`, { size: 14 }),
          rect("g" + k, 14 + k * 370, 300, 332, 12, C.slot, { r: 3 }),
          rect("v" + k, 14 + k * 370, 300, 3.32 * rate(p), 12, C.lilac, { r: 3 }),
          label("r" + k, 14 + k * 370, 330, `the users find ${rate(p)}% in memory`, { fill: C.light, size: 13 }),
        ]),
        rect("k1", 14, 350, 12, 14, C.sheet, { r: 2 }), label("l1", 33, 362, "busy page"),
        rect("k2", 112, 350, 12, 14, C.edge, { r: 2 }), label("l2", 131, 362, "hardly used page"),
        rect("k3", 268, 350, 12, 14, C.yellow, { r: 2 }), label("l3", 287, 362, "the scan needs it now or soon"),
        rect("k4", 510, 353, 8, 8, C.old, { r: 2 }), label("l4", 526, 362, "the scan is done with it"),
      ], dur);
    }

    async function go(n) {
      if (!scan) { scan = { no: ++runs % 8 + 1, at: 0 }; tell("A scan begins. Its pages are yellow when they come in, and small and violet once it has read their rows."); }
      for (let i = 0; i < n && scan.at < LONG; i++) {
        move();
        if (scan.at % 4 === 0) user();
        const a = here(pools[0]), b = here(pools[1]);
        if (scan.at === 30) tell("On the left, each new page takes the frame of a page that was unused for longest. On the right, the scan gives back its own oldest page.");
        if (scan.at === 90) tell(`When the scan was at page 90, ${a} busy pages were still in the left pool, and ${b} in the right one. The scan reads the same pages in both pools.`);
        draw(130); await m.wait(130);
      }
      if (scan.at < LONG) return;
      // What is left of the ring goes to the end of the list.
      for (const p of pools) p.list.push(...p.ring.splice(0));
      tell(`When the scan ended, ${here(pools[0])} busy pages were still in the left pool, and ${here(pools[1])} in the right one. What the scan leaves behind is of no use to anybody.`);
      scan = null;
      draw(300);
      await m.wait(5200);
    }
    async function step() {
      if (scan) return m.wait(200);
      user(); draw(260); await m.wait(320);
      if (m.stage.now - spoke > 9000) tell(here(pools[0]) < BUSY - 4 ? "Now the users have to read their busy pages from the disk again, one by one." : "The light pages are the busy ones. Users ask for them all the time, and find nearly all of them in memory.");
    }
    const row = m.group("scan a large table");
    m.button(row, "all 200 pages", () => go(LONG), "go");
    m.button(row, "10 pages", () => go(10));
    m.instant(m.group("both pools"), "start again", () => m.restart(reset));
    m.speed();
    reset();
    return step;
  },
});

// ------------------------------------------------------ 3. Whole rows by an index

{
  const FRAMES = 16, YOUNG = 10, OTHERS = 8, LEAVES = 22;
  const NAME = p => p < 100 ? "abcdefgh"[p] ?? "" : p - 100 + 1;
  const seeded = seed => () => (seed = seed * 48271 % 2147483647) / 2147483647;
  const pick = seeded(21), ENTRIES = Array.from({ length: 90 }, () => 100 + Math.floor(LEAVES * pick()));

  /** The two lists after each entry of the index. */
  function lists(gentle) {
    const next = seeded(9), out = [];
    let list = Array.from({ length: FRAMES }, (_, i) => i < OTHERS ? i : i + 40), found = 0, asked = 0;
    const head = p => { const i = list.indexOf(p); if (i >= YOUNG / 4) { list.splice(i, 1); list.unshift(p); } };
    const need = p => { const is = list.includes(p); if (!is) { list.pop(); list.splice(YOUNG, 0, p); } return is; };
    out.push({ list: [...list], found, asked });
    ENTRIES.forEach((p, n) => {
      const was = need(p), i = list.indexOf(p);
      if (!gentle) head(p);
      else if (was && i >= YOUNG) { list.splice(i, 1); list.splice(YOUNG, 0, p); }
      if (n % 3 === 2) { const q = Math.floor(OTHERS * next()); asked++; if (need(q)) found++; head(q); }
      out.push({ list: [...list], found, asked });
    });
    return out;
  }
  const both = [lists(false), lists(true)];
  const left = (k, n) => both[k][n].list.filter(p => p < OTHERS).length;
  const again = n => ENTRIES.slice(0, n).includes(ENTRIES[n]);
  const back = ENTRIES.findIndex((_, n) => n > 3 && again(n));

  story("rows", {
    title: "An index scan that comes back to its pages",
    alt: "A leaf of an index names leaves of the table in no order. Two lists of 16 pages show what happens in the pool. In the upper one, each use by the scan moves a leaf to the head, and the pages of the others fall out at the end. In the lower one, the leaf moves only to the middle, and the pages of the others stay.",
    h: 388, hold: 4200, dur: 800,
    steps: [
      { st: { n: 0 }, say: "Above are the next entries of the index, each with the number of the table leaf that has its row. Below is the list of the pool, once with the ordinary rule and once with the new one. The pages a to h belong to other users." },
      { st: { n: 1 }, say: `The first row is on leaf ${NAME(ENTRIES[0])}. The page enters the list in the middle. With the ordinary rule, its first use takes it to the head. With the new rule it stays in the middle.` },
      { st: { n: 4 }, say: "A few rows later. The others use their pages as well, and those move to the head in both lists." },
      { st: { n: back + 1 }, say: `Now the scan comes back to leaf ${NAME(ENTRIES[back])}. In both lists it is still there, and nothing has to be read. The new rule moves it to the middle again, so that it can wait there for its next row.` },
      { st: { n: 20 }, say: `After 20 rows. In the upper list, the leaves of the scan are among the busy pages now, and ${left(0, 20)} of the 8 pages of the others are left. In the lower one it is ${left(1, 20)}.` },
      { st: { n: 44 }, say: `After 44 rows. The upper list is full of leaves that look popular, only because one scan is so fast. The others have ${left(0, 44)} pages there, and ${left(1, 44)} in the lower list.` },
      { st: { n: 72 }, say: `After 72 rows, the others have found ${both[0][72].found} of their ${both[0][72].asked} pages in the upper pool, and ${both[1][72].found} in the lower one. The price is that the scan has less room, and has to read some leaves again.` },
    ],
    draw(s) {
      const X = i => 36 + i * 44, Y = [196, 324];
      return [
        text("it", 14, 22, "the index, in the order of its keys", { size: 15 }),
        rect("ib", 8, 36, 716, 62, C.board, { r: 7, stroke: C.edge, sw: 1.5 }),
        ENTRIES.map((p, n) => n >= s.n - 3 && n < s.n + 13 && chip("e" + n, X(n - s.n + 3), 67, NAME(p),
          { w: 36, h: 38, size: 15, fill: n < s.n - 1 ? C.held : n === s.n - 1 ? C.yellow : C.sheet, ink: n < s.n - 1 ? C.sheet : C.ink, from: { x: X(n - s.n + 7), o: 0 } })),
        s.n > 0 && label("ie", X(2), 116, "this row", { anchor: "middle", fill: C.yellow }),
        label("in", X(4) - 18, 116, "the next rows"),
        both.map((b, k) => {
          const { list } = b[s.n];
          return [
            text("n" + k, 14, Y[k] - 42, k ? "the new rule: only to the middle" : "the ordinary rule: to the head", { size: 15 }),
            text("c" + k, 718, Y[k] - 42, `pages of the others: ${left(k, s.n)} of ${OTHERS}`, { size: 14, anchor: "end" }),
            memory("m" + k, 8, Y[k] - 28, 716, 56),
            line("o" + k, X(YOUNG) - 22, Y[k] - 27, X(YOUNG) - 22, Y[k] + 40, { stroke: C.yellow, sw: 1.5, dash: "3 5" }),
            list.map((p, i) => chip(`p${k}.${p}`, X(i), Y[k] - 4, NAME(p), {
              w: 36, h: 34, size: 14, fill: p >= 100 ? C.yellow : p < OTHERS ? C.sheet : C.edge, from: { x: X(YOUNG), y: Y[k] + 34, o: 0 }, to: { x: X(FRAMES), dur: 250 } })),
          ];
        }),
        label("a1", 14, 251, "head, the young part"), label("a2", X(YOUNG) - 14, 251, "middle, the old part"), label("a3", 718, 251, "end", { anchor: "end" }),
        label("f", 14, 380, "yellow: a leaf that the scan brought in"),
      ];
    },
  });
}

// ------------------------------------------------------ 4. The way of one page

{
  const RING = 10, CX = 372, CY = 214, R = 98;
  // The place of leaf n in the ring. The leaf that takes the place of an older
  // one is 10 further.
  const place = n => { const a = ((n % RING) / RING - .25) * 2 * Math.PI; return [CX + R * Math.cos(a), CY + R * Math.sin(a)]; };
  story("journey", {
    title: "The way of leaf 47",
    alt: "A task finds the number of leaf 47 in the level above the leaves. The oldest page of the scan makes room, leaf 47 is read from the disk into the ring of the scan, the scan comes to it and copies its rows, and in the end it is given back or stays in the common part.",
    h: 432, hold: 4600, dur: 900,
    steps: [
      { st: { at: 41, first: 37, last: 46, where: "disk", listed: false, rows: [], phase: "" }, say: "The scan is on leaf 41. In its ring are the leaves 37 to 40, which it is done with, and 42 to 46, which are ready for it. Leaf 47 is still on the disk." },
      { st: { listed: true, phase: "asked for" }, say: "Half of the last request is used, so a task looks into the level above the leaves. There it finds the numbers of the next ones, and 47 is the first of them." },
      { st: { first: 38, phase: "room is made" }, say: "All places of the scan are taken. So it gives back its oldest page, leaf 37. That one has no changes, so nothing has to be written. The other users of the pool don't notice any of this." },
      { st: { last: 47, where: "ring", fresh: true, phase: "read" }, say: "Leaf 47 is read into this place. It belongs to the scan from the start, and it is marked as not used yet. As long as it has this mark, the scan gives it back only if nothing else is left." },
      { st: { at: 46, first: 43, last: 52, listed: false, phase: "waits for the scan" }, say: "The scan goes on, and newer leaves take the places of those that it is done with. Leaf 47 isn't needed yet, but it is there." },
      { st: { at: 47, fresh: false, phase: "used" }, say: "Now the scan follows the link from 46 to 47. The page is in memory, so it doesn't wait. This is what everything before was for." },
      { st: { rows: [1, 2, 3, 4, 5], phase: "its rows are copied" }, say: "While it is there, it copies several rows, up to 15 in one visit. The program gets them one by one, and the page is free for others in the meantime." },
      { st: { at: 53, first: 47, last: 56, rows: [], phase: "the oldest" }, say: "Six leaves later, 47 is the oldest page of the scan. When the next one comes in, it is its turn to go." },
      { st: { first: 48, last: 57, where: "gone", phase: "given back" }, say: "Normally it is simply given back, and its place has leaf 57 now. It was in memory only for a moment, and nobody had to leave for it." },
      { st: { where: "common", phase: "or kept" }, say: "But if somebody has changed it, it goes to the common part and stays. With the setting “counted”, it also stays if it was used more often than the page that would be evicted next." },
    ],
    draw(s) {
      const nums = [47, 48, 49, 50];
      const ring = Array.from({ length: s.last - s.first + 1 }, (_, i) => s.first + i).filter(n => n !== 47 || s.where === "ring");
      const me = { disk: [92, 338], ring: place(47), gone: null, common: [628, 344] }[s.where];
      const [sx, sy] = place(s.at), dx = sx - CX, dy = sy - CY;
      const page = (n, x, y, o) => sheet("p" + n, x, y, { w: 46, h: 42, size: 14, main: n, ...o });
      return [
        text("ph", CX, 24, s.phase ? `leaf 47: ${s.phase}` : "", { size: 15, anchor: "middle", fill: C.yellow }),
        label("ul", 14, 24, "the level above", { size: 13, fill: C.lilac }),
        rect("up", 14, 36, 176, 46, C.board, { r: 7, stroke: s.listed ? C.yellow : C.edge, sw: s.listed ? 3 : 1.5 }),
        nums.map((n, i) => chip("u" + n, 38 + i * 42.5, 59, n, { w: 36, h: 30, size: 13, fill: s.listed && n === 47 ? C.yellow : C.sheet })),
        s.listed && chip("task", 92, 108, "a task looks here", { w: 156, h: 28, size: 13, fill: C.yellow, from: { y: 150 } }),
        label("dl", 14, 284, "on the disk", { size: 13, fill: C.lilac }),
        shelf("disk", 14, 294, 176, 100, { at: 92, on: s.phase === "read" }),
        page("disk", 92, 338, { main: 47, state: s.where === "disk" ? "clean" : "ghost" }),
        s.phase === "read" && arrow("in", 190, 312, 256, 268, { stroke: C.yellow, sw: 2.5 }),
        circle("ring", CX, CY, R, null, { stroke: C.edge, sw: 38, o: .55 }), circle("ring2", CX, CY, R, null, { stroke: C.lilac, sw: 1.2, o: .6 }),
        text("rn", CX, CY - 2, "the pages", { size: 13, anchor: "middle" }), text("rm", CX, CY + 16, "of the scan", { size: 13, anchor: "middle" }),
        s.last - s.first < RING - 1 && rect("hole", place(37)[0] - 23, place(37)[1] - 21, 46, 42, C.slot, { r: 4, stroke: C.dim, sw: 1.5, dash: "4 5" }),
        ring.map(n => page(n, ...place(n), {
          state: n < s.at ? "old" : "clean", lit: n === 47 || n === s.at,
          from: n === 47 ? { x: 92, y: 338, o: 1 } : { x: CX + (place(n)[0] - CX) * 1.45, y: CY + (place(n)[1] - CY) * 1.45, o: 0 }, to: { x: CX, y: CY, k: .3 } })),
        s.where === "ring" && s.fresh && label("fl", place(47)[0] - 32, place(47)[1] + 5, "not used yet", { fill: C.yellow, anchor: "end" }),
        lens("scan", CX + dx * 1.42, CY + dy * 1.42, "", { k: 1.05 }),
        label("gl", 548, 24, "the program", { size: 13, fill: C.lilac }),
        rect("prog", 548, 36, 170, 46, C.slot, { r: 7, stroke: C.edge, sw: 1.5 }),
        s.rows.map((r, i) => chip("r" + r, 568 + i * 32.5, 59, r, { w: 27, h: 30, size: 13, fill: C.yellow, from: { x: place(47)[0], y: place(47)[1], o: 1 } })),
        s.rows.length > 0 && label("rl", 548, 100, "copies of its rows"),
        label("cl", 548, 284, "the common part", { size: 13, fill: C.lilac }),
        memory("com", 540, 296, 184, 96),
        [0, 1].map(i => sheet("o" + i, 574 + i * 108, 344, { w: 46, h: 42, main: "ab"[i], size: 14 })),
        s.where === "common" ? page(47, ...me, { state: "new", from: { x: place(47)[0], y: place(47)[1], o: 0 } }) : sheet("o2", 628, 344, { w: 46, h: 42, main: "c", size: 14 }),
        s.where === "gone" && label("bye", 14, 416, "the file has the same bytes"),
        rect("q1", 236, 408, 12, 14, C.old, { r: 2 }), label("q1t", 255, 420, "the scan is done with it"),
        rect("q2", 446, 408, 12, 14, C.sheet, { r: 2 }), label("q2t", 465, 420, "ready"),
      ];
    },
  });
}

// ------------------------------------------------------ 5. Beside the original

chart("original", {
  title: "One scan beside InnoDB 1.0.6",
  alt: "Microseconds for each row of a scan of a table of ten times the pool, in this engine and in InnoDB 1.0.6, for a table that was filled in order and one that was filled in random order.",
  source: RESULTS.scanStory,
  who: { ours: { name: "this engine", fill: C.sheet, mark: "circle" }, c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" } },
  pick: [{ name: "the file before the scan", options: [["disk", "only on the disk"], ["cache", "in the memory of the system"]] }],
  view: where => ({
    table: where, kind: "bars", max: 17,
    title: "Microseconds for each row, shorter is better",
    say: where === "disk" ? "If the leaves are spread over the file, reading ahead by the tree makes the largest difference. Point at a row for its numbers."
      : "Now no page has to come from the disk itself. The scan is still faster than the original, but the distance in the second table is much smaller. Point at a row for its numbers.",
  }),
});
