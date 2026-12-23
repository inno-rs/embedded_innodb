// Chapter 5: from a page number to a frame, with a hash table or an array.
"use strict";

// One lookup, both ways. The frames hold pages 9, 2, 11, 7 and 4. The hash
// function is the page number times two, modulo 8, so 11 and 7 collide.
story("lookup", {
  title: "In which frame is page 7?",
  alt: "A hash table with eight slots, an array with twelve entries, and six frames that hold pages in no particular order. Page 7 is looked up in both.",
  h: 442,
  steps: [
    { say: "Five pages are in memory, in the order in which they happened to arrive. A query wants page 7. Which frame is it in?", st: { want: 7 } },
    { say: "First the hash table. It turns the page number into a slot. This one doubles the number and keeps the remainder after dividing by 8, so page 7 belongs in slot 6.", st: { way: "hash", slot: 6 } },
    { say: "Slot 6 holds page 11, which came first and belongs in the same slot. So the search goes on to the next one.", st: { miss: true } },
    { say: "Slot 7 says page 7, and it is in frame 4. The page number has to be stored too, or nobody could tell whose slot this is.", st: { slot: 7, miss: false, frame: 4 } },
    { say: "Now the array. It has an entry for every page of the file, in order. Page 7 is entry 7. There is nothing to calculate and nothing to compare.", st: { way: "array", slot: null, frame: null, entry: 7 } },
    { say: "Entry 7 says frame 4. That was the whole lookup.", st: { frame: 4 } },
    { say: "Page 5 isn't in memory, and one look tells: its entry is 0. Frames are numbered from 1, so 0 can mean that there is no frame.", st: { want: 5, entry: 5, frame: null } },
    { say: "The page is read into the free frame, and the frame's number goes into the entry. The next query will find it.", st: { frame: 6, loaded: true } },
  ],
  draw(s) {
    const SX = i => 60 + i * 87.4, EX = i => 42.5 + i * 58.8, FX = i => 82 + (i - 1) * 113.5;
    const HY = 128, AY = 248, FY = 370;
    const frames = { 9: 1, 2: 2, 11: 3, 7: 4, 4: 5, ...(s.loaded && { 5: 6 }) };
    const slots = [4, null, 9, s.loaded ? 5 : null, 2, null, 11, 7];
    const dim = way => s.way && s.way !== way ? .35 : 1;
    const from = s.way === "hash" ? [SX(s.slot), HY + 24] : [EX(s.entry), AY + 22];
    return [
      label("lr", 14, 38, "wanted"),
      chip("want" + s.want, 118, 34, `page ${s.want}`, { w: 92, h: 32, size: 16, fill: C.yellow }),
      s.way === "hash" && text("sum", 190, 40, "7 x 2 = 14,  14 mod 8 = 6", { size: 16, fill: C.light }),
      label("lh", 14, 92, "hash table: page and frame", { o: dim("hash") }),
      slots.map((p, i) => group("s" + i, SX(i), HY, [
        rect(`s${i}.r`, -40, -22, 80, 44, i === s.slot ? C.edge : C.slot, { r: 5, stroke: i === s.slot ? C.yellow : C.edge, sw: i === s.slot ? 3 : 1 }),
        p && [text(`s${i}.p`, -20, 6, p, { size: 17, anchor: "middle" }), line(`s${i}.l`, 0, -12, 0, 12, { stroke: C.faint, sw: 1 }),
          text(`s${i}.f`, 20, 6, frames[p], { size: 17, anchor: "middle", fill: C.lilac })],
      ], { o: dim("hash") })),
      slots.map((_, i) => label("sn" + i, SX(i), HY + 40, i, { anchor: "middle", o: dim("hash") })),
      label("la", 14, 212, "array: only the frame", { o: dim("array") }),
      Array.from({ length: 12 }, (_, p) => {
        const on = p === s.entry && s.way === "array", f = frames[p] || 0;
        return [
          rect("e" + p, EX(p) - 28, AY - 20, 56, 40, on ? C.edge : C.slot, { r: 4, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1, o: dim("array") }),
          text("ef" + p, EX(p), AY + 6, f, { size: 17, anchor: "middle", fill: on ? C.light : f ? C.lilac : C.faint, o: dim("array") }),
          label("en" + p, EX(p), AY + 36, p, { anchor: "middle", o: dim("array"), fill: on ? C.yellow : C.dim }),
        ];
      }),
      s.way === "hash" && chip("probe", SX(s.slot), HY - 38, s.miss ? "not 7" : s.frame ? "7, yes" : "7?", { w: 60, size: 13, fill: s.miss ? C.board : C.yellow, ink: s.miss ? C.light : C.ink, from: { x: 118, y: 34, o: 1 } }),
      memory("ram", 14, 322, 704, 98),
      [1, 2, 3, 4, 5, 6].map(f => label("fn" + f, FX(f) - 48, 346, f, { size: 14, fill: f === s.frame ? C.yellow : C.lilac })),
      sheet("free", FX(6) + 6, FY - 2, { w: 62, h: 64, state: "ghost" }),
      Object.entries(frames).map(([p, f]) => sheet("p" + p, FX(f) + 6, FY - 2, { w: 62, h: 64, main: p, size: 24, lit: f === s.frame, state: "clean", from: { y: 470, o: 1 }, ease: "io" })),
      s.frame && line("go" + s.way + s.want, from[0], from[1], FX(s.frame) + 6, FY - 38, { stroke: C.yellow, sw: 2.5, head: true, bend: 0, from: { x2: from[0], y2: from[1], o: 1 } }),
    ];
  },
});

// Same pages, same cache, two layouts. A slot of the hash table is a page
// number and a frame (16 bytes, 4 to a cache line). An entry of the array is
// 8 bytes, 8 to a line. The hash table is half empty, with linear probing.
machine("lines", {
  title: "What the processor has to fetch",
  alt: "A hash table of 24 cache lines on the left, an array of 6 cache lines on the right. Lookups light up the lines they touch, and each side counts how many it had to fetch.",
  h: 440,
  setup(m) {
    const PAGES = 48, SLOTS = 96, KEEP = 2, SEEN = 24;
    const table = Array(SLOTS).fill(null), probes = [];
    for (let p = 0; p < PAGES; p++) {
      let i = (p * 2654435761 >>> 0) % 4294967296 * SLOTS / 4294967296 | 0;
      const path = [i];
      while (table[i] !== null) path.push(i = (i + 1) % SLOTS);
      table[i] = p; probes[p] = path;
    }
    const HX = l => 14 + (l % 3) * 116, HY = l => 160 + Math.floor(l / 3) * 33;
    const AX = 412, AY = l => 160 + l * 44;
    let order = false, next = 0, near, past, look, spoke;

    function reset() {
      near = { h: [], a: [] }; past = []; look = {}; next = 0; spoke = -1e9;
      draw(0);
      m.say("Both tables know the same 48 pages. The bright lines are in the processor's cache. All others have to come from main memory.");
    }
    /** Touches a line; returns whether it had to be fetched. */
    function touch(k, l) {
      const had = near[k].includes(l);
      near[k] = [l, ...near[k].filter(x => x !== l)].slice(0, KEEP);
      return !had;
    }
    const sum = k => past.reduce((a, p) => a + p[k], 0);

    function draw(dur) {
      const cell = (id, x, y, w, h, s, on, hot) => [
        rect(id, x, y, w, h, on ? C.yellow : hot ? C.lilac : C.slot, { r: 2 }),
        s !== null && text(id + ".t", x + w / 2, y + h / 2 + 4, s, { size: 11, anchor: "middle", fill: on || hot ? C.ink : C.dim }),
      ];
      const lineBox = (id, x, y, w, h, k, l) => rect(id, x, y, w, h, near[k].includes(l) ? C.violet : C.board, { r: 5, stroke: look[k]?.includes(l) ? C.yellow : C.edge, sw: look[k]?.includes(l) ? 3 : 1 });
      m.draw([
        text("nh", 14, 34, "hash table", { size: 20 }), text("na", AX, 34, "array", { size: 20 }),
        meter("mh", 14, 58, `lines fetched, last ${past.length} lookup${past.length === 1 ? "" : "s"}`, sum("h"), { size: 38, alert: look.h?.length }),
        meter("ma", AX, 58, `lines fetched, last ${past.length} lookup${past.length === 1 ? "" : "s"}`, sum("a"), { size: 38, alert: look.a?.length }),
        label("lh", 14, 142, "page numbers, scattered"), label("la", AX, 142, "entries 0 to 47, in order"),
        Array.from({ length: SLOTS / 4 }, (_, l) => [
          lineBox("hl" + l, HX(l), HY(l), 110, 26, "h", l),
          [0, 1, 2, 3].map(c => cell(`h${l}.${c}`, HX(l) + 4 + c * 26, HY(l) + 4, 24, 18, table[l * 4 + c], look.slots?.includes(l * 4 + c), near.h.includes(l))),
        ]),
        Array.from({ length: PAGES / 8 }, (_, l) => [
          lineBox("al" + l, AX, AY(l), 306, 32, "a", l),
          Array.from({ length: 8 }, (_, c) => cell(`a${l}.${c}`, AX + 5 + c * 37.2, AY(l) + 5, 35, 22, l * 8 + c, look.page === l * 8 + c, near.a.includes(l))),
        ]),
        look.page !== undefined && chip("q" + look.n, 381, 60, look.page, { w: 44, h: 30, size: 16, from: { y: 10 }, to: { y: 60, dur: 150 } }),
      ], dur);
    }

    let n = 0;
    async function step() {
      const page = order ? next++ % PAGES : Math.floor(Math.random() * PAGES);
      const slots = probes[page], got = { h: [], a: [] };
      for (const l of new Set(slots.map(i => i >> 2))) if (touch("h", l)) got.h.push(l);
      if (touch("a", page >> 3)) got.a.push(page >> 3);
      past.push({ h: got.h.length, a: got.a.length });
      if (past.length > SEEN) past.shift();
      look = { n: n++, page, slots, ...got };
      if (m.stage.now - spoke > 4200) {
        spoke = m.stage.now;
        m.say(order
          ? "In the array, the next entry is beside the last one, and usually in a line that is already here. The hash table starts over somewhere else."
          : "Any page may be next. The array is only 6 lines long and the hash table 24, so the right line is more often already in the cache.");
      }
      draw(260); await m.wait(order ? 620 : 950);
    }

    m.choose(m.group("pages wanted"), [[false, "at random"], [true, "one after another"]], order, v => {
      order = v; past = []; next = 0; spoke = -1e9;
    });
    m.instant(m.group("machine"), "start again", () => m.restart(reset));
    m.speed();
    reset();
    return step;
  },
});

// The first half of a page id picks the array, and a thread remembers it.
story("spaces", {
  title: "One array for each tablespace",
  alt: "A list of three tablespaces, each with an array of its own length. A thread keeps a note of the array it used last.",
  h: 404,
  steps: [
    { say: "Every tablespace counts its pages from 0, so there are three pages with the number 4. A page's full name is a tablespace and a number, and each tablespace has an array of its own.", st: {} },
    { say: "A thread wants page 4 of space 5. It looks for space 5 in the list first.", st: { ask: 4, n: 1, row: 1, list: true } },
    { say: "The list leads to the array. Entry 4 says frame 12.", st: { list: false, entry: 4 } },
    { say: "Before it moves on, the thread notes down where this array is. The note belongs to this thread alone, so nobody has to wait for it.", st: { memo: "space 5", fresh: true } },
    { say: "Next it wants page 9 of the same space. The note is still good, so it can skip the list and go straight to entry 9. Most lookups are like this one, because a query stays in the same table for a while.", st: { ask: 9, n: 2, entry: 9, fresh: false, quick: true } },
    { say: "Now somebody drops the table in space 5. Its array goes away all at once, and the other two don't change.", st: { ask: null, n: null, row: null, entry: null, quick: false, gone: true } },
    { say: "But the note still points to where the array was. Dropping a table has to make sure that every thread throws away such a note before the memory is used for something else.", st: { stale: true } },
  ],
  draw(s) {
    const spaces = [["space 0", 8, { 1: 3, 4: 7, 5: 1 }], ["space 5", 13, { 0: 9, 4: 12, 8: 2, 9: 6 }], ["space 9", 5, { 3: 5, 4: 10 }]];
    const Y = i => 188 + i * 78, EX = p => 217 + p * 38;
    return [
      label("lt", 14, 34, "a thread"),
      rect("thread", 14, 46, 704, 72, C.slot, { r: 8 }),
      s.ask && chip("ask" + s.n, 140, 82, `space 5, page ${s.ask}`, { w: 208, h: 38, size: 16, from: { x: -60 }, to: { x: 140 } }),
      label("lm", 430, 74, "note"),
      rect("memo", 474, 60, 216, 44, s.memo ? (s.stale ? C.old : C.sheet) : C.well, { r: 4, stroke: s.fresh || s.quick || s.stale ? C.yellow : C.faint, sw: s.fresh || s.quick || s.stale ? 3 : 1 }),
      text("memo.t", 582, 88, s.memo ? `last used: ${s.memo}` : "empty", { size: 15, anchor: "middle", fill: s.memo ? C.ink : C.faint }),
      label("ls", 14, 152, "list of tablespaces"), label("la", 200, 152, "their arrays"),
      spaces.map(([name, len, used], i) => {
        const gone = s.gone && i === 1, on = s.row === i && (s.list || s.entry && !s.quick);
        return gone ? null : [
          chip("sp" + i, 76, Y(i), name, { w: 124, h: 42, size: 16, fill: C.board, ink: C.light, stroke: on ? C.yellow : C.edge }),
          line("sl" + i, 140, Y(i), 194, Y(i), { stroke: on ? C.yellow : C.faint, sw: on ? 3 : 2, head: true }),
          Array.from({ length: len }, (_, p) => {
            const hit = s.row === i && s.entry === p;
            return [
              rect(`a${i}.${p}`, EX(p) - 18, Y(i) - 20, 36, 40, hit ? C.yellow : C.board, { r: 4, stroke: C.edge, sw: 1 }),
              text(`a${i}.${p}.t`, EX(p), Y(i) + 6, used[p] || 0, { size: 15, anchor: "middle", fill: hit ? C.ink : used[p] ? C.lilac : C.faint }),
              i === 1 && label(`a${i}.${p}.n`, EX(p), Y(i) + 36, p, { anchor: "middle" }),
            ];
          }),
        ];
      }),
      s.gone && [rect("hole", 194, Y(1) - 22, 502, 44, null, { r: 6, stroke: C.faint, sw: 2, dash: "4 8" }), text("hole.t", 445, Y(1) + 6, "given back", { size: 15, anchor: "middle", fill: C.faint })],
      (s.quick || s.stale) && arrow("jump", 582, 108, s.quick ? EX(9) : 582, Y(1) - 28, { stroke: C.yellow, sw: 3, dash: s.stale ? "3 8" : null, from: { x2: 582, y2: 108, o: 1 } }),
    ];
  },
});

// Array memory comes in pieces, and each has a count of entries in use. A
// real piece is 4 KiB with 512 entries of 8 bytes; here it is 8 entries.
machine("pieces", {
  title: "Keeping only the parts in use",
  alt: "An array of 96 entries in twelve pieces. Pieces with entries in use are solid and show a count. A piece whose count falls to zero becomes an empty outline. Below are the twelve frames of the pool.",
  h: 470,
  setup(m) {
    const PIECES = 12, PER = 8, FRAMES = 12, N = PIECES * PER;
    const PX = i => 14 + (i % 4) * 178, PY = i => 122 + Math.floor(i / 4) * 78, FX = f => 47 + f * 58;
    let spread = false, frames, count, head, back, look, spoke, tick;

    const tell = s => { m.say(s); spoke = m.stage.now; };
    function reset() {
      frames = Array.from({ length: FRAMES }, (_, i) => ({ page: i + 1, used: i }));
      count = Array(PIECES).fill(0);
      for (const f of frames) count[f.page >> 3]++;
      head = FRAMES; tick = FRAMES; back = 0; look = {};
      draw(0);
      tell("The file has 96 pages, and twelve of them are in memory. Only two pieces of the array have anything in them.");
    }
    function draw(dur) {
      const live = count.filter(Boolean).length;
      m.draw([
        meter("mp", 14, 26, "pieces that take up memory", `${live} of ${PIECES}`, { size: 38, alert: live > 8 }),
        meter("mu", 300, 26, "entries in use", frames.filter(f => f.page).length, { size: 38 }),
        meter("mb", 500, 26, "pieces given back", back, { size: 38 }),
        label("la", 14, 112, "the array, 8 entries to a piece"),
        count.map((c, i) => {
          const lit = look.piece === i, x = PX(i), y = PY(i);
          return [
            rect("o" + i, x, y, 170, 62, null, { r: 6, stroke: C.faint, sw: 1.5, dash: "4 7" }),
            label("on" + i, x + 85, y + 36, `${i * PER} to ${i * PER + PER - 1}`, { anchor: "middle", o: c ? 0 : .8 }),
            c > 0 && group("p" + i, x + 85, y + 31, [
              rect(`p${i}.b`, -85, -31, 170, 62, C.board, { r: 6, stroke: lit ? C.yellow : C.edge, sw: lit ? 3 : 1.5 }),
              label(`p${i}.n`, -77, -14, `${i * PER} to ${i * PER + PER - 1}`),
              text(`p${i}.c`, 77, -13, c, { size: 16, anchor: "end", fill: C.light }),
              Array.from({ length: PER }, (_, j) => {
                const f = frames.findIndex(f => f.page === i * PER + j), hot = f >= 0 && look.page === i * PER + j;
                return [
                  rect(`p${i}.${j}`, -78 + j * 19.7, -4, 18, 26, hot ? C.yellow : f >= 0 ? C.lilac : C.slot, { r: 3 }),
                  f >= 0 && text(`p${i}.${j}.t`, -69 + j * 19.7, 13, f + 1, { size: 11, anchor: "middle", fill: C.ink }),
                ];
              }),
            ], { from: { k: .6 }, to: { k: .6, dur: 500 } }),
          ];
        }),
        label("lf", 14, 372, "the pages in memory"),
        memory("ram", 14, 382, 704, 72),
        frames.map((f, i) => f.page !== null && sheet("f" + f.page, FX(i), 414, { w: 44, h: 48, main: f.page, size: 17, lit: look.page === f.page, from: { y: 500 }, to: { y: 500 } })),
      ], dur);
    }
    function pick() {
      // One busy page in each piece, and now and then any other.
      const i = Math.floor(Math.random() * PIECES);
      if (spread) return Math.random() < .9 ? i * PER + i * 5 % PER : Math.floor(Math.random() * N);
      // Mostly the newest pages: a table that is filled at its end.
      if (Math.random() < .6) head = (head + 1) % N;
      return (head - (Math.random() < .5 ? 0 : Math.floor(Math.random() * 8)) + N) % N;
    }
    async function step() {
      const page = pick(), had = frames.find(f => f.page === page);
      tick++;
      if (had) { had.used = tick; look = { page, piece: page >> 3 }; draw(250); await m.wait(330); return; }
      const f = frames.reduce((a, b) => b.used < a.used ? b : a), out = f.page >> 3, old = f.page;
      f.page = null; count[out]--;
      const freed = !count[out];
      look = { piece: out };
      if (freed) { back++; tell(`Page ${old} was the last one of its piece. The count is 0, so the memory of that piece goes back to the system.`); }
      draw(350); await m.wait(freed ? 1100 : 380);
      const into = page >> 3, first = !count[into];
      f.page = page; f.used = tick; count[into]++;
      look = { page, piece: into };
      if (first) tell(`Page ${page} comes in. Its piece had no memory, and gets some now that an entry is written.`);
      else if (m.stage.now - spoke > 5000) tell(spread ? "Hot pages all over the file: most pieces hold only one or two entries, and that is enough to keep them."
        : "The busy pages are neighbours, so their entries share a few pieces.");
      draw(400); await m.wait(first ? 1000 : 520);
    }
    m.choose(m.group("pages in use"), [[false, "the newest ones"], [true, "all over the file"]], spread, v => {
      spread = v;
      tell(v ? "Now the queries want pages from everywhere. Watch the number of pieces." : "The queries now mostly want the newest pages, as in a table that is filled at its end.");
    });
    m.instant(m.group("machine"), "start again", () => m.restart(reset));
    m.speed();
    reset();
    return step;
  },
});

// Eviction with the processor's page table (vmcache), then with an array.
story("evict", {
  title: "Page 7 has to go",
  alt: "Four processors, each with a few remembered addresses, above a table and a frame. With virtual memory, evicting a page interrupts the processors. With an array, one entry is cleared.",
  h: 420, middle: true,
  steps: [
    { say: "First, vmcache. Every page of the file has an address of its own, and the processors' page table says which frame is behind it. To save time, each processor remembers the addresses it used lately.", st: { way: "vm", entry: "frame 4", page: 7, know: [1, 0, 1, 1] } },
    { say: "Page 7 is evicted, and its entry in the page table is cleared. Three processors haven't noticed. They would still read frame 4 as if it were page 7.", st: { entry: "none", hot: true } },
    { say: "So the system interrupts them. Each one stops its work, forgets the address and answers. This is called a TLB shootdown.", st: { hot: false, call: true, know: [0, 0, 0, 0] } },
    { say: "Only when all have answered can the frame be used for page 9. The more processors there are, the longer that takes.", st: { call: false, page: 9 } },
    { say: "Now the array. Here an address belongs to a frame, not to a page. The processors remember where frame 4 is, and frame 4 never moves.", st: { way: "array", entry: "4", page: 7, know: [1, 0, 1, 1] } },
    { say: "Page 7 is evicted. That clears one entry in our own array, and nobody is interrupted.", st: { entry: "0", hot: true } },
    { say: "Page 9 moves into frame 4. What the processors remember is still right.", st: { page: 9, hot: false } },
  ],
  draw(s) {
    const X = i => 104 + i * 175, vm = s.way === "vm";
    return [
      [0, 1, 2, 3].map(i => {
        const busy = s.call && i !== 1;
        return [
          s.call && i !== 1 && line("call" + i, 366, 224, X(i), 146, { stroke: C.yellow, sw: 3, dash: "3 8", from: { x2: 366, y2: 224, o: 1 } }),
          rect("cpu" + i, X(i) - 78, 40, 156, 104, C.board, { r: 8, stroke: busy ? C.yellow : C.edge, sw: busy ? 4 : 2 }),
          text("cn" + i, X(i) - 66, 64, `processor ${i + 1}`, { size: 13 }),
          rect("cw" + i, X(i) - 66, 76, 132, 30, C.slot, { r: 4 }),
          s.know[i] ? chip("k" + i + s.way, X(i), 91, vm ? "7: frame 4" : "frame 4", { w: 124, h: 24, size: 13, fill: vm && s.entry === "none" ? C.old : C.sheet, to: { y: 60 } }) : null,
          label("cs" + i, X(i), 130, busy ? "interrupted" : "working", { anchor: "middle", fill: busy ? C.yellow : C.dim }),
        ];
      }),
      label("lc", 26, 26, "addresses they remember"),
      text("lt", 26, 214, vm ? "page table" : "the array", { size: 18 }),
      label("lt2", 26, 236, vm ? "kept by the system" : "kept by the engine"),
      rect("tab", 226, 224, 280, 54, C.slot, { r: 8, stroke: s.hot ? C.yellow : C.edge, sw: s.hot ? 4 : 2 }),
      text("te", 250, 257, "page 7", { size: 18, fill: C.dim }),
      text("tv", 482, 258, s.entry, { size: 22, anchor: "end", fill: s.hot ? C.yellow : C.light }),
      memory("ram", 226, 306, 280, 96),
      label("lf", 244, 330, "frame 4", { fill: C.lilac, size: 14 }),
      sheet("pg" + s.way + s.page, 366, 352, { w: 72, h: 72, main: s.page, size: 28, state: s.page === 9 ? "new" : "clean", o: s.entry === "none" || s.entry === "0" ? (s.page === 9 ? 1 : .45) : 1, from: { x: 600 }, to: { x: 130 } }),
      meter("int", 560, 330, "interruptions", vm && (s.call || s.page === 9) ? 3 : 0, { size: 38, alert: vm && s.call }),
    ];
  },
});

// Why the version must not start again. A reader without a latch checks
// afterwards that nothing has changed.
story("version", {
  title: "A reader that takes no latch",
  alt: "A frame whose page is replaced and then comes back while a slow reader is halfway through. A version kept in the entry starts again at 0; a version kept with the frame goes on counting.",
  h: 424, middle: true,
  steps: [
    { say: "A thread reads page 7 without a latch. It notes the frame and the version first. When it is done, it will check that both are still the same. We keep the version in two places, to compare.", st: { page: 7, entry: 0, frame: 6, note: true, read: [] } },
    { say: "It has read the first half, and now the system lets another thread run for a while.", st: { read: [7] } },
    { say: "Page 7 is evicted, and page 9 moves into the frame. The entry of page 7 is cleared, so everything in it is 0.", st: { page: 9, entry: "0, no frame", frame: 7 } },
    { say: "The reader wakes up and reads the second half. It comes from page 9.", st: { read: [7, 9] } },
    { say: "Then page 9 goes, and page 7 returns to the very same frame. Its entry starts with version 0 again.", st: { page: 7, entry: 0, frame: 8 } },
    { say: "The reader checks. By the entry, the frame and the version are the same as before, so it would keep half of page 7 and half of page 9.", st: { check: "entry" } },
    { say: "The frame's own version has only ever gone up. It was 6 and now it is 8. So the reader knows, throws away what it has, and starts again.", st: { check: "frame", read: [] } },
  ],
  draw(s) {
    const half = (id, x, y, p, lit) => chip(id, x, y, p, { w: 74, h: 40, size: 20, fill: p === 9 ? C.yellow : C.sheet, from: { x: 366 }, ...(lit && { stroke: C.light }) });
    const row = (k, y, name, now, was) => {
      const on = s.check === k, same = now === was;
      return [
        rect("r" + k, 508, y, 210, 92, C.slot, { r: 8, stroke: on ? C.yellow : C.edge, sw: on ? 4 : 1.5 }),
        label("rl" + k, 524, y + 24, name),
        text("rv" + k, 524, y + 58, now, { size: typeof now === "string" ? 17 : 28, fill: C.light }),
        label("rs" + k, 524, y + 80, on ? (same ? `noted ${was}: looks unchanged` : `noted ${was}: changed`) : "", { fill: C.yellow }),
      ];
    };
    return [
      label("lr", 14, 34, "the reader"),
      rect("rd", 14, 46, 190, 330, C.slot, { r: 8 }),
      label("ln", 30, 74, "its note"),
      rect("nt", 30, 86, 158, 92, C.sheet, { r: 4 }),
      text("n1", 42, 110, "page 7: frame 4", { size: 14, fill: C.ink }),
      text("n2", 42, 134, "entry says 0", { size: 14, fill: C.ink }),
      text("n3", 42, 158, "frame says 6", { size: 14, fill: C.ink }),
      label("lg", 30, 210, "what it has read"),
      [0, 1].map(i => rect("sl" + i, 30, 222 + i * 48, 158, 42, C.well, { r: 4, stroke: C.faint, sw: 1, dash: "4 5" })),
      s.read.map((p, i) => half(`h${i}`, 109, 243 + i * 48, p)),
      label("lv", 30, 346, s.check === "entry" ? "keeps it: wrong" : s.check === "frame" ? "starts again" : "", { size: 14, fill: C.yellow }),
      label("lf", 246, 34, "frame 4"),
      memory("ram", 246, 46, 220, 330),
      sheet("pg" + s.page + s.frame, 356, 198, { w: 148, h: 210, main: s.page, size: 56, state: s.page === 9 ? "new" : "clean", from: { y: 470, o: 1 }, to: { y: -140, dur: 700 } }),
      s.read.length === 1 && s.page === 7 && arrow("rd1", 286, 140, 210, 236, { stroke: C.yellow, sw: 3 }),
      s.read.length === 2 && s.page === 9 && arrow("rd2", 286, 260, 210, 290, { stroke: C.yellow, sw: 3 }),
      label("lx", 508, 34, "versions right now"),
      row("entry", 46, "in the array entry", s.entry, 0),
      row("frame", 162, "with the frame", s.frame, 6),
    ];
  },
});
