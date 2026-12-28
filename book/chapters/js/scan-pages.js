// "Pages of its own": the same requests in two pools. In the upper one, a scan
// uses the pool like everybody else. In the lower one, it has a few pages of its
// own, and a page can move to the others if it was used often enough.
"use strict";

machine("own", {
  title: "The same scan in two pools",
  alt: "Two pools with room for 24 pages. Users ask both for the same pages, while a scan reads a table. In the upper pool, the pages of the scan push out those of the users. In the lower one they stay in four places at the right end. A curve below shows the hit rate of the users in each pool.",
  h: 486,
  setup(m) {
    const FRAMES = 24, OWN = 4, ROWS = 30, SEEN = 40, PAST = 150, FADE = 80, BIG = FRAMES;
    const X = i => 28 + i * 29.4, Y = i => 82 + i * 150, LOW = 470, HIGH = 376;
    let counter = true, limit = true, pools, past, queue, scan, turn, seed, tables = 0, spoke;

    const random = () => (seed = seed * 48271 % 2147483647) / 2147483647;
    /** A user's page: 30 pages, and the first ones are asked for most. */
    const wanted = () => 1 + Math.floor(ROWS * random() ** 2.6);
    const tell = s => { m.say(s); spoke = m.stage.now; };

    const fresh = own => ({ own, list: [], mine: [], uses: new Map(), added: 0, hits: [], read: 0 });
    function count(p, page) {
      p.uses.set(page, Math.min(15, (p.uses.get(page) || 0) + 1));
      if (++p.added < FADE) return;
      p.added = 0;
      for (const [k, n] of p.uses) p.uses.set(k, n >> 1);
    }
    const uses = (p, page) => p.uses.get(page) || 0;
    /** Into the middle: the old part is 3/8 of the list. */
    const enter = (p, page) => p.list.splice(Math.floor(p.list.length * 5 / 8), 0, page);
    /** A use of a page in the common part. A page near the head stays where it is. */
    function touch(p, page) {
      const i = p.list.indexOf(page);
      if (i < FRAMES * 5 / 8 / 4) return;
      p.list.splice(i, 1); p.list.unshift(page);
      count(p, page);
    }
    /** One request in one pool. Returns true for a hit. */
    function use(p, page, byScan) {
      const own = p.own && byScan && scan && (!limit || scan.size > BIG);
      const inList = p.list.includes(page), hit = inList || p.mine.includes(page);
      if (own || !hit || p.mine.includes(page)) count(p, page);
      if (hit) { if (inList && !own) touch(p, page); return true; }
      if (byScan) p.read++;
      if (own && p.list.length + p.mine.length >= FRAMES) {
        if (p.mine.length < OWN) p.list.pop();
        else {
          const last = p.mine.pop();
          if (counter && uses(p, last) > uses(p, p.list.at(-1))) { p.list.pop(); enter(p, last); }
        }
        p.mine.unshift(page);
        return false;
      }
      if (p.list.length + p.mine.length >= FRAMES) p.list.pop();
      enter(p, page);
      // Without a setting, the first use already moves it to the head.
      touch(p, page);
      return false;
    }
    function user() {
      const page = wanted();
      for (const p of pools) { p.hits.push(use(p, page, false)); if (p.hits.length > SEEN) p.hits.shift(); }
      past.push(pools.map(rate));
      if (past.length > PAST) past.shift();
      return page;
    }
    const rate = p => p.hits.filter(Boolean).length / Math.max(1, p.hits.length);

    function reset() {
      seed = 7; past = []; scan = null; turn = 0;
      pools = [fresh(false), fresh(true)];
      for (let i = 0; i < 400; i++) user();
      for (const p of pools) p.read = 0;
      draw(null, null, 0);
      tell("Users ask both pools for the same pages. Most of these pages are in memory.");
    }

    function draw(asked, read, dur) {
      const curve = k => "M" + past.map((r, i) => `${(14 + i * 704 / (PAST - 1)).toFixed(1)} ${(LOW - r[k] * (LOW - HIGH)).toFixed(1)}`).join("L");
      m.draw([
        pools.map((p, k) => {
          const all = [...p.list, ...p.mine], y = Y(k);
          return [
            text("n" + k, 14, y - 46, k ? "the scan has pages of its own" : "the scan is like everybody else", { size: 15 }),
            text("h" + k, 718, y - 46, `hit rate of the users ${Math.round(100 * rate(p))}%`, { size: 15, anchor: "end" }),
            text("r" + k, 718, y + (k ? 68 : 52), scan ? `read for the scan: ${p.read}` : "", { size: 12, anchor: "end", fill: C.dim }),
            memory("m" + k, 8, y - 32, 716, 60),
            k === 1 && p.mine.length > 0 && rect("own", X(FRAMES - p.mine.length) - 15, y - 25, p.mine.length * 29.4, 42, C.slot, { r: 5, stroke: C.yellow, sw: 1.5, dash: "4 4" }),
            all.map((page, i) => chip(`c${k}.${page}`, X(i), y - 4, page > 99 ? page % 100 + 1 : page, {
              w: 25, h: 32, size: 12, fill: page > 99 ? C.yellow : C.sheet, o: 1,
              ...((page === asked || page === read) && { stroke: C.lilac }),
              from: { y: y + 40, o: 0 }, to: { y: y + 40, dur: 200 },
            })),
            k === 1 && counter && all.map((page, i) => (i >= all.length - OWN - 1) && label("u" + page, X(i), y + 50, uses(p, page), { anchor: "middle", fill: p.mine.includes(page) ? C.yellow : C.light, dur: 0 })),
          ];
        }),
        counter && label("ul", X(FRAMES - OWN - 1) - 20, Y(1) + 50, "how often it was counted", { anchor: "end" }),
        rect("back", 14, HIGH, 704, LOW - HIGH, C.slot, { r: 4 }),
        label("top", 14, HIGH - 8, "hit rate of the users, up to 100%"),
        shape("a", 0, 0, curve(0), null, { stroke: C.old, sw: 2.5, dash: "5 5" }),
        shape("b", 0, 0, curve(1), null, { stroke: C.sheet, sw: 2.5 }),
        line("ka", 390, HIGH - 12, 418, HIGH - 12, { stroke: C.old, dash: "5 5", sw: 2.5 }), label("kat", 424, HIGH - 8, "like everybody else"),
        line("kb", 588, HIGH - 12, 616, HIGH - 12, { stroke: C.sheet, sw: 2.5 }), label("kbt", 622, HIGH - 8, "its own pages"),
      ], dur);
    }

    /** `rounds` scans of a table with `size` pages, two pages for each request of a
     *  user, or without any users. */
    async function run(size, rounds, alone) {
      const base = 100 * (1 + tables++ % 8);
      scan = { size };
      for (const p of pools) p.read = 0;
      const own = !limit || size > BIG;
      tell(rounds === 1 ? `A scan reads a table of ${size} pages, each of them once.` : `The same table of ${size} pages is scanned ${rounds} times${alone ? ", and the users have gone home" : ""}.`);
      const before = pools.map(rate);
      const low = [1, 1];
      let moved = false;
      for (let r = 0; r < rounds; r++) {
        for (let i = 0; i < size; i++) {
          const page = base + i;
          const inList = pools[1].list.length;
          for (const p of pools) use(p, page, true);
          const asked = i % 2 && !alone ? user() : null;
          pools.forEach((p, k) => { low[k] = Math.min(low[k], rate(p)); });
          if (!moved && own && r > 0 && pools[1].list.some(q => q >= base && q < base + size) && inList) {
            moved = true;
            tell("A page of the scan was counted more often than the last one of the others. It takes that place, in the middle of the list.");
          }
          const ms = rounds > 1 ? 95 : 150;
          draw(asked, page, ms); await m.wait(ms);
        }
        // The pages of a scan that is over are the next to go.
        pools[1].list.push(...pools[1].mine); pools[1].mine = [];
      }
      const pct = n => Math.round(100 * n) + "%";
      tell(!own ? `This table fits into memory, so the scan has no pages of its own, and both pools do the same. The scans read ${pools[1].read} pages from the disk.`
        : rounds === 1 ? `The scan is over. The hit rate of the users fell to ${pct(low[0])} in the upper pool, and to ${pct(low[1])} in the lower one. It was ${pct(before[0])} before.`
        : alone ? `Without pages of its own, the scans had to read ${pools[0].read} pages. With them it was ${pools[1].read}${counter ? ", because some pages of the table have earned a place" : ", because every page was thrown away again"}.`
        : `The scans had to read ${pools[0].read} pages in the upper pool, and ${pools[1].read} in the lower one. The hit rate of the users is ${pct(rate(pools[0]))} and ${pct(rate(pools[1]))} now.`);
      await m.wait(5200);
      scan = null;
    }

    async function step() {
      draw(user(), null, 260); await m.wait(320);
      if (m.stage.now - spoke > 7000) tell("Users ask both pools for the same pages. Most of these pages are in memory.");
    }

    const work = m.group("scan a table of");
    m.button(work, "60 pages", () => run(60, 1), "go");
    m.button(work, "28 pages, 8 times, alone", () => run(28, 8, true));
    m.button(work, "18 pages, 5 times", () => run(18, 5));
    m.choose(m.group("a page can earn a place"), [[true, "yes"], [false, "no"]], counter, v => m.restart(() => { counter = v; reset(); }));
    m.choose(m.group("its own pages for"), [[true, "big tables"], [false, "all tables"]], limit, v => m.restart(() => { limit = v; reset(); }));
    m.speed();
    reset();
    return step;
  },
});

const RULES = {
  off: { name: "off", fill: C.old, mark: "triangle" },
  own: { name: "own", fill: C.sheet, mark: "circle" },
  counted: { name: "counted", fill: C.violet, mark: "square" },
};

chart("gain", {
  title: "What the pages of a scan bring, simulated",
  alt: "By the size of the scanned table, how many of the single rows are found in memory, and how often scans have to read the whole table, for the three settings.",
  source: RESULTS.scanPages,
  who: RULES,
  pick: [
    { name: "what is counted", options: [["hits", "single rows beside the scans"], ["alone", "20 scans alone"]] },
    { name: "the pool", options: [["64 MB", "64 MB"], ["1 GB", "1 GB"]] },
  ],
  view: (what, pool) => ({
    table: `${what}, ${pool}`, kind: "bars", max: what === "hits" ? 100 : 20,
    title: what === "hits" ? "Single rows found in memory, in percent, by the size of the scanned table" : "How often the table was read from the disk in 20 scans. Shorter is better",
    say: what === "hits" ? "For tables that fit into memory, all three are the same. Above that size, a scan with pages of its own leaves the others nearly alone. Point at a row for its numbers."
      : "If a table is larger than the pool, only the counter saves reads. Point at a row for its numbers.",
  }),
});

chart("engine", {
  title: "What the pages of a scan bring in the engine",
  alt: "How many single rows are looked up each second beside scans, and how fast scans are alone, for the three settings.",
  source: RESULTS.scanPagesEngine,
  who: RULES,
  pick: [
    { name: "what is measured", options: [["lookups", "single rows beside the scans"], ["alone", "scans alone"]] },
    { name: "the pool", options: [["64 MB", "64 MB"], ["1 GB", "1 GB"]], start: "1 GB" },
  ],
  view: (what, pool) => ({
    table: `${what}, ${pool}`, kind: "bars", max: what === "lookups" ? 16000 : 700,
    title: what === "lookups" ? "Single rows looked up per second, by what is scanned beside them" : "MB per second that the scans read, by what is scanned",
    say: what === "lookups" ? "With pages of its own, a scan leaves far more of the memory to the others. Point at a row for its numbers."
      : "Alone, a scan is about as fast with all three. Point at a row for its numbers.",
  }),
});
