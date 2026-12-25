// "The insert buffer": inserts with and without it, and the merge of a page
// (merge_or_delete_for_page in src/ibuf/ibuf0merge.rs).
"use strict";

// ----------------------------------------------------------------- 1. try

machine("try", {
  title: "Inserts into an index",
  alt: "Ten leaves of an index on the disk, and four frames in memory. New keys for pages that are not in memory are parked in the insert buffer, and go to their page when it is read. Without the insert buffer each of them needs a read.",
  h: 470,
  setup(m) {
    const PAGES = 10, FRAMES = 4, LIMIT = 15, EMPTY = 7;
    const FX = f => 62 + f * 84, FY = 172, DX = p => 52 + p * 69.8, DY = 346;
    const EX = i => 408 + (i % 5) * 65, EY = i => 146 + Math.floor(i / 5) * 32;
    const PROMISE = [0, 1, 2, 4];                  // entries, in place of bytes
    let on = true, room, frames, parked, count, tick = 0, id = 0, busy = null, flying = null;
    const bits = p => room[p] > 3 ? 3 : room[p] > 1 ? 2 : room[p];
    const where = p => frames.findIndex(f => f?.p === p);
    const waiting = p => parked.filter(e => e.p === p);

    function draw(dur = 420) {
      const show = k => `${count[k][0]} rows, ${count[k][1]} read${count[k][1] === 1 ? "" : "s"}`;
      // The tree is sorted by page, then by arrival.
      const sorted = [...parked].sort((a, b) => a.p - b.p || a.id - b.id);
      m.draw([
        meter("m1", 14, 20, "with the insert buffer", show(true), { size: 21, alert: on }),
        meter("m2", 300, 20, "without it", show(false), { size: 21, alert: !on }),
        meter("m3", 580, 20, "parked", `${parked.length} keys`, { size: 21 }),
        memory("mem", 14, 84, 704, 164),
        label("l1", 30, 112, "leaves in memory"),
        text("l2", 376, 112, on ? "the insert buffer, sorted by page" : "the insert buffer is off", { size: 12, fill: C.dim }),
        rect("tree", 370, 122, 334, 104, C.well, { r: 6, stroke: on ? C.violet : C.edge, sw: 1.4, dash: on ? null : "4 6" }),
        Array.from({ length: FRAMES }, (_, f) => rect("f" + f, FX(f) - 37, FY - 38, 74, 78, C.slot, { r: 6, stroke: C.edge, sw: 1.5 })),
        shelf("file", 14, 292, 704, 118, { at: busy !== null ? DX(busy) : 692, on: busy !== null }),
        label("l3", 28, 280, "leaves of the index, on the disk"),
        Array.from({ length: PAGES }, (_, p) => [
          sheet("d" + p, DX(p), DY, { w: 54, h: 58, main: p, size: 20, lit: busy === p }),
          waiting(p).length > 0 && circle("w" + p, DX(p) + 14, DY - 16, 6, C.yellow, { stroke: C.ink, sw: 1.5 }),
          text("b" + p, DX(p), 432, bits(p), { size: 16, anchor: "middle", fill: bits(p) ? C.light : C.yellow }),
        ]),
        label("l4", 14, 458, "the free bits of each page. A yellow dot means that something is parked for it"),
        frames.map((x, f) => [
          sheet("p" + x.p, FX(f), FY, { w: 58, h: 60, main: x.p, size: 24, state: x.new ? "new" : "clean", from: { x: DX(x.p), y: DY, o: 1 }, to: { y: FY + 60 } }),
          x.lock && padlock("k" + x.p, FX(f) + 24, FY + 26),
        ]),
        sorted.map((e, i) => chip("e" + e.id, EX(i), EY(i), e.key, { w: 50, h: 26, size: 15, from: { x: 540, y: 70, o: 1 }, to: { x: where(e.p) < 0 ? EX(i) : FX(where(e.p)), y: FY, dur: 350 } })),
        flying && chip("e" + flying.id, FX(flying.f), FY - 62, flying.key, { w: 50, h: 26, size: 15, from: { y: 60 }, to: { y: FY, dur: 300 } }),
      ], dur);
    }
    /** One more entry on page p. A full page would be split. The figure makes
     *  room instead. */
    const fill = p => { if (--room[p] < 0) room[p] = EMPTY; };
    /** Reads page p, with what is parked for it. Returns its frame. */
    async function read(p) {
      const f = frames.reduce((a, x, i) => x.used < frames[a].used ? i : a, 0);
      busy = p; count[on][1]++;
      const x = frames[f] = { p, used: ++tick, lock: true };
      draw(); await m.wait(650);
      busy = null;
      const list = waiting(p);
      if (list.length) {
        m.say(`Page ${p} is read. ${list.length === 1 ? "One key was" : `${list.length} keys were`} parked for it, and nobody gets the page before they are in.`);
        for (const e of list) {
          parked = parked.filter(o => o !== e);
          fill(p); x.new = true;
          draw(350); await m.wait(330);
        }
        await m.wait(500);
      }
      x.lock = false; draw(); await m.wait(200);
      return f;
    }
    async function insert() {
      const p = Math.floor(Math.random() * PAGES), key = `${p}${Math.floor(Math.random() * 10)}`;
      const e = { id: ++id, key, p }, n = waiting(p).length;
      count[on][0]++;
      let f = where(p);
      if (f < 0 && on && n < PROMISE[bits(p)]) {
        parked.push(e);
        m.say(`Key ${key} belongs to page ${p}, which is not in memory. The bits promise room, so the key is parked. No read.`);
        draw(); await m.wait(1000);
        if (parked.length >= LIMIT) {
          m.say("The insert buffer is as large as it may get. So some pages are read, to make it smaller.");
          await m.wait(900); await merge(3);
        }
        return;
      }
      if (f < 0) {
        m.say(on ? `Key ${key} belongs to page ${p}. The bits don't promise room for one more, so the page has to be read.`
          : `Key ${key} belongs to page ${p}, which is not in memory. Without the insert buffer the page has to be read, only to add this key.`);
        f = await read(p);
      } else m.say(`Key ${key} belongs to page ${p}, which is in memory. It goes in at once.`);
      Object.assign(frames[f], { used: ++tick, new: true });
      flying = { ...e, f };
      draw(300); await m.wait(420);
      flying = null; fill(p); draw(300); await m.wait(550);
    }
    /** Reads the pages for which most is waiting. */
    async function merge(n) {
      const pages = [...new Set(parked.map(e => e.p))].sort((a, b) => waiting(b).length - waiting(a).length).slice(0, n);
      for (const p of pages) await read(p);
    }
    async function look() {
      const out = Array.from({ length: PAGES }, (_, p) => p).filter(p => where(p) < 0);
      const p = out.sort((a, b) => waiting(b).length - waiting(a).length)[0];
      m.say(`Somebody wants to see the keys on page ${p}.`);
      await m.wait(700); await read(p); await m.wait(900);
    }
    const row = m.group("rows");
    m.button(row, "insert one", insert);
    m.button(row, "insert ten", async () => { for (let i = 0; i < 10; i++) await insert(); }, "go");
    m.choose(m.group("insert buffer"), [[true, "on"], [false, "off"]], on, v => m.restart(() => {
      if (!v) {
        count.true[1] += new Set(parked.map(e => e.p)).size;
        parked.forEach(e => fill(e.p)); parked = [];
      }
      on = v; busy = flying = null;
      frames.forEach(x => { x.lock = false; });
      m.say(v ? "From now on, keys may be parked again." : "Everything that was parked is merged. That took one read for each page. From now on nothing is parked, so compare the reads.");
      draw(); m.jobs.push(() => m.wait(1500));
    }));
    m.button(m.group("a query"), "read a page", look);
    m.speed();
    room = [6, 5, 1, 7, 6, 4, 2, 6, 3, 5];
    frames = [2, 5, 8, 0].map(p => ({ p, used: ++tick }));
    parked = []; count = { true: [0, 0], false: [0, 0] };
    m.say("Rows are inserted. Watch how many pages have to be read for them.");
    draw(0);
    return async () => { await insert(); await m.wait(300); };
  },
});

// ------------------------------------------------------ 2. and 3. a merge

{
  const X = 180, MEM = 158, DISK = 334;
  const KEYS = ["71", "74", "78"];
  const keys = n => ["70", "72", ...KEYS.slice(0, n)].sort().join(" ");
  /** `in`: how many keys are on the page in memory. `disk`: on the disk. */
  const draw = s => [
    memory("mem", 14, 58, 704, 184),
    label("l1", 30, 84, "page 7 in memory"),
    label("l2", 386, 84, "the insert buffer"),
    rect("slot", X - 78, 94, 156, 124, C.slot, { r: 7, stroke: C.edge, sw: 1.5 }),
    rect("tree", 386, 94, 316, 124, C.well, { r: 7, stroke: s.bad ? C.yellow : C.violet, sw: s.bad ? 3 : 1.5 }),
    shelf("file", 14, 278, 704, 132, { at: s.io ? X : s.bad ? 300 : 692, on: !!(s.io || s.bad) }),
    label("l3", 28, 268, "on the disk"),
    sheet("disk", X, DISK, { w: 150, h: 84, top: "page 7", main: keys(s.disk || 0), size: 14 }),
    s.page && sheet("page", X, MEM - 4, { w: 140, h: 104, top: "page 7", main: keys(s.in), size: 13.5, state: s.in > (s.disk || 0) ? "new" : "clean", lit: s.open, from: { y: DISK, o: 1 }, to: { y: MEM + 40 } }),
    s.page && padlock("lock", X + 82, MEM - 42, { open: s.open, k: 1.5, fill: s.open ? C.dim : C.yellow }),
    KEYS.map((k, i) => i >= s.in && chip("k" + i, 446 + i * 98, MEM - 4, `7: ${k}`, { w: 82, h: 36, size: 16, to: { x: X, y: MEM + 26, dur: 700 } })),
    s.in === 3 && text("none", 544, MEM, "nothing for page 7", { size: 14, anchor: "middle", fill: C.dim }),
    s.bad && text("bad", 544, MEM + 42, "the next page can't be read", { size: 14, anchor: "middle", fill: C.yellow }),
    s.bad && cross("cross", 700, 96),
    meter("b1", 320, 306, "free bits of page 7", s.bits, { size: 28, alert: s.bits === 0 }),
    meter("b2", 510, 306, "something is parked", s.mark, { size: 28 }),
    s.reader && [
      chip("reader", X, 24, s.reader, { w: 210, h: 32, size: 14, fill: s.open || s.error ? C.sheet : C.dim }),
      arrow("ra", X, 44, X, 88, { stroke: s.open ? C.yellow : C.dim, sw: s.open ? 3 : 2, dash: s.open ? null : "4 6" }),
    ],
  ];

  story("merge", {
    title: "A merge",
    alt: "Page 7 is read from the disk and stays latched. Its free bits go to zero, three parked keys move from the insert buffer to the page, the bits are set again, and then the reader gets the page.",
    h: 424, draw,
    steps: [
      { say: "Three keys are parked for page 7, and somebody wants to read that page. The bitmap says that something is parked, and that the page has a lot of room.",
        st: { in: 0, page: false, bits: 3, mark: "yes", reader: "wants page 7" } },
      { say: "The page is read into memory. It looks usable, but three keys are missing. The task that has read it keeps the latch, and the reader waits.",
        st: { page: true, io: true, reader: "waits for page 7" } },
      { say: "First the free bits go to 0. If the merge breaks off later, the bitmap must not promise room that is used by then.",
        st: { io: false, bits: 0 } },
      { say: "Key 71 goes from the insert buffer to the page. Both changes are in the log together, so a crash can neither lose the key nor leave half of this.",
        st: { in: 1 } },
      { say: "The other two follow. Keys that are on the same page of the insert buffer go together, as one step in the log. The figure shows the first one alone.",
        st: { in: 3 } },
      { say: "Nothing is parked for the page any more. The bits say how much room there really is, and that is less than before.",
        st: { bits: 2, mark: "no" } },
      { say: "Only now is the latch released. The reader sees all five keys, and doesn't know that three of them were somewhere else a moment ago. The page has changed, so it will be written to the disk some time later.",
        st: { open: true, reader: "reads page 7" } },
    ],
  });

  story("fail", {
    title: "A merge that breaks off",
    alt: "One of three keys is on page 7 when a page of the insert buffer can't be read. The reader gets an error, page 7 is written and leaves the memory, and a later read merges the other two keys.",
    h: 424, draw,
    steps: [
      { say: "The merge is at work. Key 71 is on page 7, and the other two are still parked.",
        st: { in: 1, page: true, bits: 0, mark: "yes", reader: "waits for page 7" } },
      { say: "Keys 74 and 78 are on the next page of the insert buffer, and that one can't be read. The merge has to stop here.",
        st: { bad: true } },
      { say: "Page 7 must not be shown to anybody, since two keys are missing. The reader gets an error, and not a page that looks complete.",
        st: { reader: "gets an error", error: true } },
      { say: "Key 71 has left the insert buffer. So page 7 is written to the disk with what it has. If that failed too, the page would stay in memory, but nobody would get it.",
        st: { bad: false, io: true, disk: 1 } },
      { say: "Now the page leaves the memory. Nothing is lost: one key is on the disk, two are parked, and the bitmap still says so. The free bits are 0, so nothing new is parked for this page.",
        st: { io: false, page: false, reader: null } },
      { say: "Somebody reads the page again, and this time the disk works. The merge will go on where it had stopped.",
        st: { page: true, io: true, error: false, reader: "waits for page 7" } },
      { say: "Everything is there. A crash at any of these points ends well too: recovery repeats what the log has, and the next read of the page does the rest.",
        st: { io: false, in: 3, bits: 2, mark: "no", open: true, reader: "reads page 7" } },
    ],
  });
}
