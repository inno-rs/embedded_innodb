// Chapter 5.6: growing and shrinking the buffer pool. The first figure follows
// MySQL (buf_pool_resize), the others the contract in src/buf/pool/api.rs and
// the virtual memory pool in src/buf/pool/resize.rs.
"use strict";

// -------------------------------------------------------------- 1. chunks

story("chunks", {
  title: "MySQL gives back a chunk",
  alt: "Three chunks of memory with four frames each. The last chunk has to be emptied. Its pages are evicted or moved to the other chunks, and one page that is in use delays everything.",
  h: 286,
  steps: [
    { say: "A pool of three chunks. In the figure a chunk has room for four pages, in MySQL usually for about 8,000. The system gave each chunk as one piece, and takes it back only as one piece.",
      st: { at: { 3: 0, 12: 1, 7: 2, 20: 3, 5: 4, 31: 5, 18: 6, 9: 7, 14: 8, 2: 9, 26: 11 }, user: true } },
    { say: "The pool shall become smaller by one chunk. It is always the last one that goes. Nothing new is put in there from now on.", st: { going: true } },
    { say: "Pages that nobody has needed lately are evicted, wherever they are. That empties some frames in the chunks that stay.",
      st: { at: { 3: 0, 7: 2, 5: 4, 18: 6, 9: 7, 14: 8, 2: 9 } } },
    { say: "Page 14 is still wanted, but it is in the wrong chunk. So it is copied to a free frame, and everything that remembers its old place has to be corrected.",
      st: { at: { 3: 0, 14: 1, 7: 2, 5: 4, 18: 6, 9: 7, 2: 9 }, moved: 14 } },
    { say: "Page 2 is in use. Its reader works directly with the bytes in this frame, so the page must not move. The chunk is nearly empty and still can't go.", st: { moved: null, waits: true } },
    { say: "The reader has finished. Now page 2 can move too.",
      st: { at: { 3: 0, 14: 1, 7: 2, 2: 3, 5: 4, 18: 6, 9: 7 }, moved: 2, user: false, waits: false } },
    { say: "The last step needs the pool for itself. All others wait while the chunk is given back and the tables of the pool are adjusted.", st: { moved: null, gone: true, all: true } },
    { say: "The pool has two chunks, and everybody goes on.", st: { all: false } },
  ],
  draw(s) {
    const W = 226, CX = c => 14 + c * 239, X = f => CX(f >> 2) + 31 + (f % 4) * 54.7, Y = 118;
    return [
      [0, 1, 2].map(c => {
        const last = c === 2;
        return [
          last && s.gone ? rect("hole", CX(c), 60, W, 112, C.well, { r: 6, stroke: C.faint, sw: 1.5, dash: "4 6" }) : memory("m" + c, CX(c), 60, W, 112),
          label("ml" + c, CX(c), 48, last && s.gone ? "given back" : last && s.going ? "chunk 3 has to go" : `chunk ${c + 1}`, { size: 14, fill: last && s.going && !s.gone ? C.yellow : C.dim }),
        ];
      }),
      Array.from({ length: s.gone ? 8 : 12 }, (_, f) => sheet("g" + f, X(f), Y - 4, { w: 46, h: 66, state: "ghost" })),
      Object.entries(s.at).map(([p, f]) => sheet("p" + p, X(f), Y - 4, { w: 46, h: 66, main: p, size: 20, lit: s.moved === +p, via: s.moved === +p ? [(X(f) + X(9)) / 2, 10] : null, to: { y: Y + 90 } })),
      s.user && [
        line("ul", X(9), 214, X(9), Y + 36, { stroke: s.waits ? C.yellow : C.lilac, sw: 3 }),
        chip("u", X(9), 226, "reader", { w: 78, h: 30, size: 14, fill: s.waits ? C.yellow : C.sheet, to: { y: 300 } }),
      ],
      s.all && [
        rect("stop", 8, 32, 716, 150, C.well, { r: 12, o: .55 }),
        padlock("lock", 253, 114, { k: 2.4, from: { y: 70 } }),
      ],
      meter("n", 14, 210, "room for", `${s.gone ? 8 : 12} pages`, { size: 24 }),
      meter("o", 200, 210, "the others", s.all ? "wait" : "work", { size: 24, alert: s.all }),
    ];
  },
});

// -------------------------------------------------------------- 2. resize

{
  const MAX = 12, FILE = 16;
  const range = (a, b) => Array.from({ length: b - a }, (_, i) => a + i);
  story("resize", {
    title: "Any page may go",
    alt: "A row of twelve descriptors, some of them out of use, above a row of sixteen addresses. When the pool grows, descriptors become free. When it shrinks, pages from anywhere leave, and their descriptors go out of use.",
    h: 474, hold: 4600,
    steps: [
      { say: "This engine was started with room for 6 pages, and a maximum of 12. There are twelve descriptors from the beginning. Six of them are out of use, shown as dashes.",
        st: { size: 6, at: { 1: 0, 6: 1, 11: 2, 4: 3, 9: 4 }, out: range(6, 12), changed: [4] } },
      { say: "The pool shall grow to 10 pages. Four descriptors come into use, and that is all. No page moves. The new room costs no page memory yet, because nobody has put anything there.",
        st: { size: 10, out: [10, 11], see: [6, 7, 8, 9] } },
      { say: "Pages are read from the file as usual. Each takes a free descriptor. The system gives memory when something is written to the address of the page.",
        st: { see: [], at: { 1: 0, 6: 1, 11: 2, 4: 3, 9: 4, 2: 5, 13: 6, 14: 7, 7: 8 }, changed: [4, 14], fresh: [2, 13, 14, 7] } },
      { say: "Now the pool shall shrink to 6 again. Four descriptors have to go. One of them is free, so the shrink takes it. Nobody else can use it from now on.",
        st: { fresh: [], target: 6, taken: [9], see: [9], using: [1, 2, 4, 7, 9, 11] } },
      { say: "Next, pages that nobody needed lately. Pages 6 and 13 leave like in any eviction. Their memory goes back to the system, and the shrink takes their descriptors. It doesn't matter where they were.",
        st: { at: { 1: 0, 11: 2, 4: 3, 9: 4, 2: 5, 14: 7, 7: 8 }, taken: [1, 6, 9], see: [1, 6] } },
      { say: "One more. All pages with a lock are in use. They are left alone, and the pool looks for another one.", st: { see: [], skip: true } },
      { say: "Page 14 is not in use, but it has changes that are not in the file yet. It is written first.", st: { skip: false, see: [7], write: 14 } },
      { say: "Now page 14 can leave as well. The four descriptors go out of use together, and only now does the pool say that its size is 6. The pages that stayed are where they always were, and their readers have noticed nothing.",
        st: { write: null, taken: [], see: [], target: null, size: 6, changed: [4], at: { 1: 0, 11: 2, 4: 3, 9: 4, 2: 5, 7: 8 }, out: [1, 6, 7, 9, 10, 11] } },
    ],
    draw(s) {
      const X = d => 45 + d * 58.4, A = p => 36 + p * 44, DY = 128, AY = 262;
      const tint = p => s.changed.includes(+p) ? "new" : "clean";
      const page = Object.fromEntries(Object.entries(s.at).map(([p, d]) => [d, p]));
      return [
        meter("m1", 14, 20, "size of the pool", s.size, { size: 30, alert: s.target != null }),
        meter("m2", 178, 20, "wanted", s.target ?? s.size, { size: 30 }),
        meter("m3", 290, 20, "pages in memory", Object.keys(s.at).length, { size: 30 }),
        meter("m4", 446, 20, "memory of the pages", `${Object.keys(s.at).length * 16} KiB`, { size: 30 }),
        label("ld", 14, DY - 28, `descriptors: ${MAX - s.out.length} in the pool${s.taken?.length ? `, ${s.taken.length} of them taken by the shrink` : ""}, and ${s.out.length} out of use`),
        range(0, MAX).map(d => {
          const out = s.out.includes(d), taken = s.taken?.includes(d), p = page[d], on = s.see?.includes(d);
          return [
            rect("d" + d, X(d) - 26, DY - 18, 52, 40, out ? C.well : p ? C.board : C.slot, { r: 5, stroke: on ? C.yellow : out ? C.faint : p ? C.lilac : C.violet, sw: on ? 3 : 1.4, dash: out ? "4 5" : null }),
            text("dt" + d, X(d), DY + 8, out ? "-" : p ?? (taken ? "taken" : "free"), { size: p ? 18 : 13, anchor: "middle", fill: out ? C.faint : taken ? C.yellow : C.light }),
          ];
        }),
        Object.entries(s.at).map(([p, d]) => line("l" + p, X(d), DY + 26, A(p), AY - 34, { stroke: s.fresh?.includes(+p) ? C.yellow : C.faint, sw: s.fresh?.includes(+p) ? 3 : 1.8 })),
        label("la", 14, AY + 52, "addresses, one for each page of the file"),
        range(0, FILE).map(p => rect("a" + p, A(p) - 19, AY - 28, 38, 56, C.well, { r: 4, stroke: C.faint, sw: 1.2, dash: "4 5" })),
        range(0, FILE).map(p => text("an" + p, A(p), AY + 6, p, { size: 15, anchor: "middle", fill: C.faint })),
        shelf("file", 14, 364, 704, 96, { at: s.write ? A(s.write) : 692, on: !!s.write }),
        label("lf", 14, 354, "data file"),
        range(0, FILE).map(p => sheet("f" + p, A(p), 404, { w: 34, h: 46, main: p, size: 14, state: tint(p) === "new" && s.write !== p ? "old" : "clean", lit: s.write === p })),
        Object.keys(s.at).map(p => sheet("p" + p, A(p), AY, { w: 38, h: 56, main: p, size: 17, state: tint(p), lit: (s.skip && s.using.includes(+p)) || s.write === +p || s.fresh?.includes(+p), from: { y: 404, o: 1 }, to: { k: .5 } })),
        s.write && sheet("copy", A(s.write), 404, { w: 34, h: 46, main: s.write, size: 14, state: "new", o: 0, from: { y: AY, o: 1 } }),
        s.using?.map(p => padlock("lock" + p, A(p) + 13, AY + 26, { k: .9, fill: C.violet, from: { y: AY - 10 } })),
      ];
    },
  });
}

// ----------------------------------------------------------------- 3. try

// The pool in small. A shrink only takes what may go, and undoes everything if
// it gets nowhere.
machine("try", {
  title: "You choose the size",
  alt: "Sixteen places for pages. Requests come in all the time, and buttons change the size of the pool. If too many pages are held, a shrink gives up and the pool keeps its size.",
  h: 352,
  setup(m) {
    const MAX = 16, PATIENCE = 2600;
    const X = d => 52 + (d % 8) * 89.7, Y = d => 122 + (d >> 3) * 84;
    let slots, size, target, hits, tick, hot, writing, seen;
    const live = () => slots.filter(s => s.out === false).length;
    const pages = () => slots.filter(s => s.page);
    const blank = out => ({ page: null, out, used: 0, dirty: false, held: false });
    function reset() {
      slots = Array.from({ length: MAX }, (_, i) => blank(i >= 12));
      size = 12; target = null; hits = []; tick = 0; seen = {}; writing = null;
      hot = [3, 8, 12, 17, 21, 26, 34, 40];
      hot.forEach((p, i) => Object.assign(slots[i], { page: p, used: ++tick }));
      m.say("The pool has room for 12 pages, and at most for 16. Choose another size.");
      draw(0);
    }
    function draw(dur = 350) {
      const rate = hits.length ? Math.round(100 * hits.filter(Boolean).length / hits.length) : 100;
      m.draw([
        meter("m1", 14, 20, "size of the pool", size, { size: 30 }),
        meter("m2", 190, 20, "wanted", target ?? size, { size: 30, alert: target !== null }),
        meter("m3", 320, 20, "memory of the pages", `${pages().length * 16} KiB`, { size: 30 }),
        meter("m4", 560, 20, "found in memory", `${rate}%`, { size: 30, alert: rate < 60 }),
        slots.map((s, d) => [
          rect("d" + d, X(d) - 38, Y(d) - 36, 76, 72, s.out ? C.well : C.slot, { r: 7, stroke: s.out ? C.faint : C.edge, sw: 1.6, dash: s.out ? "4 6" : null }),
          text("dt" + d, X(d), Y(d) + 5, s.taken ? "taken" : s.out ? "-" : "free", { size: 13, anchor: "middle", fill: s.taken ? C.yellow : C.faint, o: s.page ? 0 : 1 }),
        ]),
        slots.map((s, d) => s.page && sheet(`p${s.page}.${s.no ?? 0}`, X(d), Y(d), { w: 54, h: 56, main: s.page, size: 20, state: s.dirty ? "new" : "clean", lit: seen.d === d || writing === d, from: { y: 324, o: 0 }, to: { y: Y(d) + 40 } })),
        slots.map((s, d) => s.held && padlock("h" + d, X(d) + 24, Y(d) + 22, { k: 1.05, fill: C.violet })),
        shelf("file", 14, 276, 704, 62, { at: writing !== null ? X(writing) : seen.read ? X(seen.d) : 692, on: writing !== null || !!seen.read }),
        label("lf", 28, 300, "data file"),
      ], dur);
    }
    // As evict_round in backend.rs: pages without changes first.
    const oldest = ok => slots.map((s, d) => [s, d]).filter(([s]) => s.page && !s.held && ok(s)).sort((a, b) => a[0].dirty - b[0].dirty || a[0].used - b[0].used)[0]?.[1];
    /** Takes a page out of its place, and writes it first if it has changed. */
    async function leave(d) {
      const s = slots[d];
      if (s.dirty) { writing = d; draw(); await m.wait(420); s.dirty = false; writing = null; }
      s.page = null;
    }
    async function request() {
      const p = Math.random() < .85 ? hot[Math.floor(Math.random() * hot.length)] : 50 + Math.floor(Math.random() * 40);
      let d = slots.findIndex(s => s.page === p), hit = d >= 0;
      if (!hit) {
        d = slots.findIndex(s => !s.out && !s.page);
        if (d < 0) { d = oldest(() => true); if (d === undefined) return; await leave(d); }
        Object.assign(slots[d], { page: p, no: ++tick, dirty: false });
      }
      Object.assign(slots[d], { used: ++tick, dirty: slots[d].dirty || Math.random() < .2 });
      hits.push(hit); if (hits.length > 20) hits.shift();
      seen = { d, read: !hit };
      draw(); await m.wait(hit ? 260 : 420);
      seen = {};
    }
    async function resize(n) {
      if (n === size) { m.say(`The pool has room for ${n} pages already. Nothing to do.`); draw(); return; }
      if (n > size) {
        const more = slots.filter(s => s.out).slice(0, n - size);
        more.forEach(s => { s.out = false; });
        size = n; draw();
        m.say(`Done at once. ${more.length} places came into use, and nothing had to move. They fill up when somebody needs a page.`);
        await m.wait(1200); return;
      }
      target = n;
      m.say(`The pool shrinks to ${n} pages. Free places go first, then pages that nobody needed lately. The yellow ones have changes. They come last, because they have to be written.`);
      const taken = [];
      let since = m.stage.now;
      draw(); await m.wait(700);
      while (live() > n) {
        let d = slots.findIndex(s => !s.out && !s.page);
        if (d < 0) { d = oldest(() => true); if (d !== undefined) await leave(d); }
        if (d === undefined) {
          const missing = live() - n;
          m.say(`Every page that is left is in use. ${missing} more would have to go, so the pool waits.`);
          draw(); await m.wait(300); await request();
          if (m.stage.now - since > PATIENCE) {
            taken.forEach(t => { slots[t].out = slots[t].taken = false; });
            target = null; draw();
            m.say(`Busy, missing ${missing}. The pool gives up and has its old size again, ${size} pages. The pages that had left are read again when somebody needs them.`);
            await m.wait(2600); return;
          }
          continue;
        }
        slots[d].out = slots[d].taken = true; taken.push(d); since = m.stage.now;
        draw(); await m.wait(330);
        await request();   // nobody else has to stop
      }
      taken.forEach(t => { slots[t].taken = false; });
      size = n; target = null; draw();
      m.say(`The pool has room for ${n} pages now. ${n < hot.length ? "That is less than the busy pages need, so many of them have to be read again and again." : "The busy pages still fit."}`);
      await m.wait(1200);
    }
    const sizes = m.group("room for");
    for (const n of [4, 8, 12, 16]) m.button(sizes, `${n} pages`, () => resize(n));
    m.choose(m.group("in use for a long time"), [[0, "no page"], [6, "6 pages"]], 0, n => {
      slots.forEach(s => { s.held = false; });
      slots.filter(s => s.page && !s.out).sort((a, b) => b.used - a.used).slice(0, n).forEach(s => { s.held = true; });
      draw();
    });
    m.speed();
    reset();
    return async () => { await request(); await m.wait(240); };
  },
});
