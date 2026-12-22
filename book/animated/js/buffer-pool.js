// Chapter 4: how a page is held in memory, and which pages get to stay.
"use strict";

// One page, two readers and a writer.
story("access", {
  title: "Three transactions want page 7",
  alt: "Five frames in memory above the data file. Page 7 is read into the free frame, shared by two readers, then changed by a writer who has it alone.",
  h: 410, middle: true,
  steps: [
    { say: "Four pages are in memory, and one frame is free. Page 7 is only on the disk.", st: { fix: 0, latch: "none" } },
    { say: "A wants to read page 7. The free frame gets its name before the read starts, so anyone else who asks now waits for this read instead of starting another.", st: { a: "waits", page: "loading" } },
    { say: "The page is here. A's fix keeps it in this frame. A's shared latch keeps its contents from changing.", st: { a: "reads", page: "in", fix: 1, latch: "shared" } },
    { say: "B wants to read it too, and finds it in memory. Readers share the latch.", st: { b: "reads", fix: 2 } },
    { say: "C wants to change the page. C gets a fix at once, but has to wait for the latch until A and B have finished.", st: { c: "waits", fix: 3 } },
    { say: "A and B let go. Now C has the latch alone and changes the page. Memory is ahead of the disk.", st: { a: "", b: "", c: "writes", fix: 1, latch: "exclusive", dirty: true } },
    { say: "C lets go as well. Nobody holds the page now, but its frame can't be reused yet. The change is only in memory.", st: { c: "", fix: 0, latch: "none" } },
    { say: "The page is copied to the disk. From here on its frame may be given to another page.", st: { dirty: false, copied: true } },
  ],
  draw(s) {
    const X = i => 98 + i * 134, Y = 156, CX = X(2), DISK = 332, size = { w: 102, h: 74, size: 28 };
    const who = [["a", "A", 206], ["b", "B", CX], ["c", "C", 526]];
    const busy = s.page === "loading" || s.copied;
    return [
      line("wire", CX, 216, CX, 284, { stroke: C.slot, sw: 5 }),
      memory("ram", 14, 98, 704, 118),
      [3, 12, null, 31, 40].map((p, i) => p && sheet("p" + p, X(i), Y, { ...size, main: p, o: .45 })),
      s.page !== "in" && [
        sheet("free", CX, Y, { ...size, state: "ghost" }),
        text("name", CX, Y + (s.page ? 10 : 6), s.page ? "7" : "free", { size: s.page ? 28 : 18, fill: C.lilac, anchor: "middle" }),
      ],
      who.map(([k, , x]) => s[k] && line("l" + k, x, 54, CX + (x - CX) * .2, Y - 40,
        { stroke: s[k] === "waits" ? C.faint : C.lilac, sw: 3, dash: s[k] === "waits" ? "3 8" : null })),
      shelf("file", 216, 284, 300, 112, { on: busy, ...(busy && { at: CX }) }),
      label("fl", 228, 274, "data file"),
      sheet("d7", CX, DISK, { ...size, main: "7", state: s.dirty ? "old" : "clean", lit: busy }),
      s.page === "in" && sheet("p7", CX, Y, { ...size, main: "7", state: s.dirty ? "new" : "clean", from: { y: DISK, o: 1 } }),
      s.copied && sheet("copy", CX, DISK, { ...size, main: "7", state: "new", o: 0, from: { y: Y, o: 1 }, ease: "drop" }),
      s.latch !== "none" && padlock("lock", CX + 32, Y + 17, { fill: s.latch === "shared" ? C.violet : C.held, k: 1.25, from: { y: Y - 20 } }),
      who.map(([k, name, x]) => s[k] && chip("c" + k, x, 38, `${name} ${s[k]}`,
        { w: 104, h: 34, size: 16, fill: s[k] === "waits" ? C.board : s[k] === "writes" ? C.yellow : C.sheet, ink: s[k] === "waits" ? C.light : C.ink, from: { y: 0 }, to: { y: 0 } })),
      meter("fix", 47, 262, "fix count", s.fix, { size: 40 }),
      meter("latch", 562, 262, "latch", s.latch, { size: 28, alert: s.latch === "exclusive" }),
    ];
  },
});

// The LRU list at work. The rules are those of the hash pool and of 1.0.6
// (buf_page_peek_if_too_old and its callers), for a pool of 16 frames.
machine("lru", {
  title: "A buffer pool under load",
  alt: "Requests for pages arrive from the left. Sixteen frames in two parts, young and old, hold the pages. Pages that are missing are read from the data file below and enter in the middle; the last page drops out at the right.",
  h: 438,
  setup(m) {
    const LEN = 16, YOUNG = 10, HOT = 5, SEEN = 10, SCAN = 24, MS = 10;
    const WINDOW = Math.floor(YOUNG / 4);   // a page moved this recently stays put
    const X = i => 45 + i * 42 + (i < YOUNG ? 0 : 12), Y = 214, GATE = 366, LANE = 74;
    const MID = X(YOUNG), FILE = 340, BASE = 130;
    // The data file: 3 rows of 50 pages. The big tables are in the last row.
    const tile = page => {
      const row = page > 99 ? 2 : Math.floor(page / 50), col = page > 99 ? Math.floor(page / 100) % 2 * 25 + page % 100 : page % 50;
      return [38 + col * 13.4, FILE + 16 + row * 17];
    };
    const TILES = [...Array(100).keys(), ...Array.from({ length: 50 }, (_, i) => 100 + i % 25 + 100 * Math.floor(i / 25))];
    // Tables 1, 3, 5... are drawn in the same place, and so are 2, 4, 6...
    const shown = page => page > 99 ? 100 * (2 - Math.floor(page / 100) % 2) + page % 100 : page;
    let recency = 0;
    let list, clock, queue, bag, past, no, served, scans, spoke, look, at;

    const tell = s => { m.say(s); spoke = m.stage.now; };
    function reset() {
      clock = 100; no = served = scans = 0; queue = []; bag = []; look = {}; at = 692;
      list = Array.from({ length: LEN }, (_, i) => i < HOT
        ? { page: i + 1, hot: true, clock, at: 1 }
        : { page: 20 + i * 3, clock: 0, at: 1 });
      past = Array.from({ length: SEEN }, (_, i) => ({ n: i - SEEN, miss: i === SEEN - 1 }));
      fill(); draw(0);
      tell("Five busy pages are asked for again and again. They are in memory, so their users hardly wait.");
    }
    /** What users ask for: the busy pages in turn, and now and then another. */
    function fill() {
      while (queue.length < 7) {
        no++;
        if (no % SEEN === 0) { queue.push({ n: no, page: 70 + Math.floor(Math.random() * 30) }); continue; }
        if (!bag.length) bag = [1, 2, 3, 4, 5].sort(() => Math.random() - .5);
        queue.push({ n: no, page: bag.pop(), hot: true });
      }
    }

    function draw(dur) {
      const misses = past.filter(p => p.miss).length;
      const page = p => sheet("p" + p.page, X(p === look.gone ? LEN - 1 : list.indexOf(p)), p === look.gone ? Y + 84 : Y, {
        k: p === look.gone ? .6 : 1, w: 37, h: 52, main: p.page, size: p.page > 99 ? 13 : 17,
        state: p.scan ? "new" : "clean", lit: look.lit === p, o: p.hot || p.scan || look.lit === p ? 1 : .45,
        via: look.hop === p ? [X(4), Y - 130] : null,
        from: { x: tile(p.page)[0], y: tile(p.page)[1], k: .25, o: 1 },
      });
      const ask = (r, x, y, o) => chip("q" + r.n, x, y, r.page, { k: 1, w: 50, size: 14, fill: r.scan ? C.yellow : C.sheet, from: { x: -40, o: 1 }, ...o });
      m.draw([
        rect("lane", 14, LANE - 20, 388, 40, C.slot, { r: 8 }),
        label("ll", 14, LANE - 30, "requests"),
        meter("hit", 430, 14, "hit rate", `${Math.round(100 * (SEEN - misses) / SEEN)}%`, { size: 34, alert: misses > 3 }),
        meter("avg", 566, 14, "average wait", `${(misses * MS / SEEN).toFixed(1)} ms`, { size: 34, alert: misses > 3 }),
        arrow("in", MID, 318, MID, 282, { stroke: C.edge, sw: 3 }),
        arrow("out", X(LEN - 1) - 24, 282, X(LEN - 1) - 24, 318, { stroke: C.edge, sw: 3 }),
        memory("ram", 14, 146, 704, 124),
        rect("ty", 21, 180, YOUNG * 42 + 6, 68, C.slot, { r: 6 }),
        rect("to", MID - 24, 180, (LEN - YOUNG) * 42 + 6, 68, C.slot, { r: 6 }),
        label("ly", 30, 170, "young part", { fill: C.light }), label("lo", MID - 20, 170, "old part", { fill: C.light }),
        label("li", MID + 14, 304, "new pages"), label("le", X(LEN - 1) - 37, 304, "evicted", { anchor: "end" }),
        label("lw", 430, 74, "wait of the last 10 requests"),
        line("base", 430, BASE + 3, 718, BASE + 3, { stroke: C.edge, sw: 2 }),
        past.map((p, i) => rect("b" + p.n, 434 + i * 28.6, BASE - (p.miss ? 46 : 4), 22, p.miss ? 46 : 4, p.miss ? C.yellow : C.lilac,
          { r: 2, from: { y: BASE, h: 0, o: 1 }, to: { dur: 200 } })),
        label("fl", 14, FILE - 10, "data file"),
        shelf("file", 14, FILE, 704, 84, { at, on: !!look.read }),
        TILES.map(n => {
          const [x, y] = tile(n);
          return rect("t" + n, x - 5, y - 6.5, 10, 13, n === look.read ? C.yellow : n > 0 && n <= HOT ? C.sheet : C.faint, { r: 1.5 });
        }),
        look.gone && page(look.gone), list.filter(p => p !== look.hop).map(page), look.hop && page(look.hop),
        queue.slice(0, 6).map((r, i) => ask(r, GATE - i * 62, LANE, { to: { x: -40 } })),
        look.ask && ask(look.ask, look.x, look.y, { k: look.read ? .25 : 1, to: { dur: 150 } }),
      ], dur);
    }

    /** The access itself: may the page move to the head? */
    function touch(p) {
      const i = list.indexOf(p), now = m.stage.now + 1;
      const move = recency && i >= YOUNG
        ? p.at > 0 && now - p.at >= recency
        : clock > p.clock + WINDOW;
      if (move) { list.splice(i, 1); list.unshift(p); p.clock = clock; } else p.at ||= now;
      return move && i > 0;
    }
    /** One request, from the gate to its page. Returns true for a hit. */
    async function serve() {
      const r = queue.shift(), quick = r.scan;
      fill();
      let p = list.find(p => p.page === r.page);
      const hit = !!p;
      if (hit) {
        look = { ask: r, x: X(list.indexOf(p)), y: Y - 40, lit: p };
        draw(380); await m.wait(400);
      } else {
        const [x, y] = tile(r.page), read = shown(r.page);
        at = x;
        look = { ask: r, x, y, read };
        if (!quick) {
          tell(r.hot ? `Busy page ${r.page} is no longer in memory. Its user waits for the disk.`
            : `Page ${r.page} isn't in memory. It has to be read from the disk, and that takes about ${MS} ms.`);
          draw(600); await m.wait(700);
        }
        const gone = list.pop(); clock++;
        p = { page: r.page, hot: r.hot, scan: r.scan, clock: 0, at: 0 };
        list.splice(YOUNG, 0, p);
        look = { read, gone, lit: quick ? null : p, ...(quick && { ask: r, x, y }) };
        draw(quick ? 170 : 600); await m.wait(quick ? 170 : 650);
      }
      if (!r.scan) { past.push({ n: r.n, miss: !hit }); past.shift(); }
      const moved = touch(p);
      look = { lit: quick ? null : p, hop: moved ? p : null, read: quick ? look.read : undefined };
      draw(quick ? 170 : 420); await m.wait(quick ? 130 : moved ? 480 : 260);
      if (!quick) { look = {}; draw(200); await m.wait(hit ? 160 : 500); }
      return hit;
    }

    async function scan() {
      const early = list.slice(YOUNG).some(p => p.hot) || list.filter(p => p.hot).length < HOT;
      let lost = 0;
      const user = async () => { if (!await serve()) lost++; };
      tell(`One query reads a table of ${SCAN} pages, each of them once.`);
      const table = 100 * (1 + scans++ % 9);
      // The users go on, but the scan is much faster than they are.
      const rows = Array.from({ length: SCAN }, (_, k) => ({ n: `s${scans}.${k}`, page: table + k, scan: true }));
      for (let k = 0; k < SCAN; k += 6) {
        queue.unshift(...rows.slice(k, k + 6));
        for (let j = 0; j < 6; j++) await serve();
        await user();
      }
      for (let k = 0; k < HOT; k++) await user();
      tell(lost < 2 ? "The scan is over, and the busy pages are still here. It only ever used the old part."
        : recency && early ? "Some busy pages were still in the old part when the scan began, so it pushed them out. Let them settle, then scan again."
        : `The scan pushed the busy pages out. ${lost} of the last ${HOT + SCAN / 6} requests had to wait for the disk.`);
      await m.wait(3600);
    }

    async function step() {
      await serve();
      if (m.stage.now - spoke > 5000) tell("The busy pages are in memory. A request that finds its page there waits for next to nothing.");
    }

    m.button(m.group("work"), "run a big scan", scan, "go");
    m.choose(m.group("lru_block_access_recency"), [[0, "0"], [1000, "1000 ms"]], recency, v => {
      recency = v;
      tell(v ? "A page in the old part now moves up only if it is used again, at least a second after its first use."
        : "This is the default. A page in the old part moves up on its very first use.");
    });
    m.instant(m.group("machine"), "start again", () => m.restart(reset));
    m.speed();
    reset();
    return step;
  },
});
