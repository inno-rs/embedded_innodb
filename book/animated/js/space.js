// Chapter 3: how a table gets its pages, and the lists its extents are on.
"use strict";

// A table that grows in key order. Its leaf pages drop into the data file, and
// then a point of light reads them all in that order.
machine("extents", {
  title: "A table that grows",
  alt: "A data file drawn as four extents of 64 pages. The first 32 leaf pages go into a shared extent one by one, the rest into whole extents. A point of light then reads all the pages in key order: it glides along the rows when they are in extents, and leaps about when they are scattered. Two bars compare the times.",
  h: 396,
  setup(m) {
    const EXT = 4, P = 20, X = e => 14 + e * 178.6, Y = 46, SIDE = 8 * P + 8;
    const HEADER = 4, SINGLE = 32, MAX = SINGLE + (EXT - 1) * 64, STOP_AT = SINGLE + 128;
    const JUMP = 8, PAGE = .1;      // milliseconds on a hard disk
    const BAR = 104, LONG = 400, SCALE = LONG / (MAX * JUMP);
    const WELLS = Array.from({ length: 64 }, (_, i) =>
      `M${4 + i % 8 * P + 2} ${4 + (i >> 3) * P + 2}h16v16h-16Z`).join("");
    const LEAF = "M-7 -8H3L8 -3V7Q8 8 7 8H-7Q-8 8 -8 7V-7Q-8 -8 -7 -8Z";

    let own = true;                 // extents, or a page anywhere
    let n = 0, fresh = 0;           // leaf pages, and how many just dropped in
    let anywhere, time = {};        // the last scan with each allocator
    let claimed = -1, scan = null;
    let glow = 0, on = false;       // the page the light is at
    let leaps = [];                 // its last jumps, newest first

    // The page number of the i-th leaf page.
    const pageNo = i => !own ? anywhere[i] : i < SINGLE ? HEADER + i : 64 + i - SINGLE;
    const at = no => [X(no >> 6) + 4 + no % 8 * P + P / 2, Y + 4 + (no % 64 >> 3) * P + P / 2];
    function shuffle() {
      anywhere = Array.from({ length: EXT * 64 - HEADER }, (_, i) => HEADER + i);
      for (let i = anywhere.length - 1; i > 0; i--) {
        const j = Math.floor(Math.random() * (i + 1));
        [anywhere[i], anywhere[j]] = [anywhere[j], anywhere[i]];
      }
    }

    function draw(dur, gap = 0) {
      const extents = own ? Math.max(claimed, Math.ceil((n - SINGLE) / 64)) : 0;
      const late = i => i >= n - fresh ? (i - n + fresh) * gap : 0;
      const bar = (id, y, name, mine) => {
        const t = time[id], ink = { size: 14, fill: scan && mine ? C.yellow : C.light };
        return [
          label(id + "n", 14, y + 14, name, { fill: mine ? C.light : C.dim }),
          rect(id + "b", BAR, y, LONG, 20, C.slot),
          rect(id + "v", BAR, y, t ? Math.max(3, t.ms * SCALE) : 0, 20, scan && mine ? C.yellow : C.lilac),
          t && text(id + "t", 592, y + 15, `${Math.round(t.ms)} ms`, { ...ink, anchor: "end" }),
          t && text(id + "j", 716, y + 15, `${t.jumps} ${t.jumps === 1 ? "jump" : "jumps"}`, { ...ink, anchor: "end" }),
        ];
      };
      const [lx, ly] = at(glow);
      m.draw([
        Array.from({ length: EXT }, (_, e) => {
          const lit = e === claimed, mine = e > 0 && e <= extents;
          return [
            rect("x" + e, X(e), Y, SIDE, SIDE, C.board, { r: 6, stroke: lit ? C.yellow : mine ? C.lilac : C.edge, sw: lit ? 4 : 2 }),
            shape("w" + e, X(e), Y, WELLS, C.slot),
            label("e" + e, X(e) + 2, Y - 14, `extent ${e}`, { fill: C.light }),
            own && text("s" + e, X(e) + SIDE - 2, Y - 14, e === 0 ? "shared" : mine ? "claimed" : "free", { size: 12, fill: lit ? C.yellow : C.dim, anchor: "end" }),
          ];
        }),
        Array.from({ length: HEADER }, (_, i) => shape("h" + i, ...at(i), LEAF, C.held, { stroke: C.lilac, sw: 1.5 })),
        Array.from({ length: n }, (_, i) => {
          const no = pageNo(i), [x, y] = at(no), reading = scan && i >= scan[0] && i < scan[1];
          return shape("p" + i, x, y, LEAF, reading || i >= n - fresh ? C.yellow : C.sheet, {
            o: scan && i >= scan[1] ? .4 : 1, k: reading ? 1.2 : 1, delay: late(i),
            from: { y: y - 44, o: 0, k: 1.5 }, to: { y: y + 24, dur: 500 }, ease: i >= n - fresh ? "drop" : "io",
          });
        }),
        // The light. In a row it glides, with a new light for every row, so
        // that it doesn't fly back over the pages. Elsewhere it leaps.
        leaps.map(([id, a, b], i) => {
          const [x1, y1] = at(a), [x2, y2] = at(b);
          return line("j" + id, x1, y1, x2, y2, { stroke: C.yellow, sw: 3 - i * .6, o: [.9, .5, .28, .12][i], ease: "out", from: { x2: x1, y2: y1, o: .9 } });
        }),
        light("l" + (own ? glow >> 3 : ""), lx, ly, on, {
          k: .75, ease: own ? "linear" : "out", dur: fresh > 1 ? fresh * gap + 200 : undefined,
          from: { x: at(glow - Math.max(0, fresh - 1))[0] }, to: { dur: 160 },
        }),

        // What the segment records about its pages.
        label("i1", 14, 246, own ? "32 slots for single pages" : "single pages: no limit"),
        Array.from({ length: SINGLE }, (_, i) => rect("i" + i + "s", 14 + i * 13, 256, 10, 16, own && i < n ? (i >= n - fresh ? C.yellow : C.sheet) : C.slot, { r: 2, o: own ? 1 : .5, delay: own ? late(i) : 0 })),
        label("i2", 450, 246, own ? "whole extents" : "whole extents: none"),
        [1, 2, 3].map(e => {
          const has = own && e <= extents;
          return chip("c" + e, 470 + (e - 1) * 46, 264, has ? e : "", { w: 40, h: 20, fill: e === claimed ? C.yellow : has ? C.sheet : C.slot, o: own ? 1 : .5 });
        }),

        label("tn", 14, 312, "time to read every page in key order"),
        bar("own", 326, "in extents", own),
        bar("any", 358, "anywhere", !own),
      ], dur);
    }

    // Moves the light to a page; `jump` leaves a trail.
    let leap = 0;
    function shine(no, jump) {
      if (jump) leaps = [[++leap, glow, no], ...leaps].slice(0, 4);
      glow = no; on = true;
    }
    function rest() { on = false; leaps = []; scan = null; fresh = 0; claimed = -1; }

    async function drop(k) {
      n += k; fresh = k; time = {}; scan = null;
      shine(pageNo(n - 1), !own);
      const gap = n > SINGLE ? 50 : 110;
      draw(own ? 380 : 130, gap);
      await m.wait(own ? k * gap + 260 : 140);
      fresh = 0; claimed = -1;
    }
    // The next pages, up to the end of a row.
    async function grow() {
      if (own && n >= SINGLE && (n - SINGLE) % 64 === 0) {
        claimed = (n - SINGLE) / 64 + 1;
        m.say(claimed === 1 ? "The 32 slots are used up. From here on the table takes whole extents, 64 pages in a row that nobody else can use."
          : `Extent ${claimed - 1} is full, so the table claims extent ${claimed}, the next one that is free.`);
        draw(400); await m.wait(1900);
        return drop(8);
      }
      if (!own) m.say("Every new page goes to any free place in the file. InnoDB doesn't do this. It is here to compare.");
      else if (n < SINGLE) m.say("The table is small, so it takes one page at a time from an extent that all tables share. The four purple pages have fixed jobs.");
      else if ((n - SINGLE) % 64 === 8) m.say(`Extent ${(n - SINGLE >> 6) + 1} fills up in a row. The next key is always on the next page.`);
      if (own) return drop(Math.min(8 - pageNo(n) % 8, n < SINGLE ? SINGLE - n : 8));
      for (let i = 0; i < 8; i++) await drop(1);
    }

    async function read() {
      const key = own ? "own" : "any", now = time[key] = { ms: 0, jumps: 0 };
      m.say(own ? "Now read the whole table in key order. The next page is nearly always the next one on the disk, so the light just glides along the rows."
        : "The same pages in the same key order, but the next one is always somewhere else, and nearly every page costs a jump.");
      let last = -1;
      rest(); scan = [0, 0]; if (own) glow = pageNo(0);
      draw(300); await m.wait(700);
      const k = own ? 2 : 1;
      for (let i = 0; i < n; i += k) {
        for (let j = i; j < Math.min(n, i + k); j++) {
          const jump = pageNo(j) !== last + 1;
          if (jump) { now.jumps++; now.ms += JUMP; }
          now.ms += PAGE;
          last = pageNo(j);
          shine(last, jump && !own);
        }
        scan = [i, i + k];
        draw(own ? 62 : 75); await m.wait(own ? 60 : 90);
      }
      rest(); draw(300);
      const other = time[own ? "any" : "own"], ms = Math.round(now.ms);
      m.say(`${n} pages in ${ms} ms, with ${now.jumps} ${now.jumps === 1 ? "jump" : "jumps"}.` + (other
        ? ` ${own ? "Scattered" : "In extents"}, the same pages took ${Math.round(other.ms)} ms.`
        : own ? " Switch to \"anywhere\" to see what the extents are good for." : ""));
      await m.wait(4200);
    }

    async function empty() {
      rest(); n = 0; time = {}; glow = 0; shuffle();
      m.say("A new table. Its file starts with four pages, and each of them has a fixed job.");
      draw(500); await m.wait(1500);
    }

    m.choose(m.group("a new page goes"), [[true, "in extents"], [false, "anywhere"]], true, v => {
      if (v === own) return;
      m.restart(() => {
        own = v; rest(); glow = 0;
        m.say(own ? "The way InnoDB does it: single pages first, then whole extents."
          : "For comparison only: an allocator that takes any free page. InnoDB doesn't work like this.");
        draw(1100);
        m.jobs.push(async () => { await m.wait(2300); if (n >= SINGLE) await read(); });
      });
    });
    const row = m.group("the table");
    m.button(row, "grow", async () => {
      if (n >= MAX) await empty();
      do await grow(); while (n < SINGLE || (n - SINGLE) % 64);
      draw(300);
    });
    m.button(row, "read it all in order", async () => { while (n < SINGLE) await grow(); await read(); }, "go");
    m.speed();
    shuffle();
    if (calm.matches) n = STOP_AT;
    m.say(n ? `A table with ${n} leaf pages: 32 single ones in a shared extent, and two whole extents.`
      : "A new table. Its file starts with four pages, and each of them has a fixed job.");
    draw(0);
    return async () => {
      if (n < STOP_AT) return grow();
      await read();
      await empty();
    };
  },
});

// The list that an extent's descriptor is on.
(() => {
  const LANE = 126, W = 114, H = 86, TOP = 76;
  const LISTS = { free: [22, "free"], frag: [156, "shared"], fragfull: [290, "shared, full"], room: [450, "has room"], full: [584, "full"] };
  const GRID = Array.from({ length: 7 }, (_, i) => `M${(i + 1) * 7} 0V56M0 ${(i + 1) * 7}H56`).join("");
  story("lists", {
    title: "Follow four extents from list to list",
    alt: "Four extents drawn as cards. They move between three lists of the file and two lists of one segment as their pages are used and freed.",
    h: 378,
    steps: [
      { say: "Every extent is on one list. Extent 0 is shared from the start, because the file's own four pages are in it. The others are free.", st: { on: ["frag", "free", "free", "free"], used: [36, 0, 0, 0], lit: [] } },
      { say: "The leaves have used their 32 single pages, so their segment claims extent 1. The card leaves the file's lists and joins the segment's.", st: { on: ["frag", "room", "free", "free"], used: [36, 1, 0, 0], lit: [1] } },
      { say: "Extent 1 fills up and moves to the full list. The segment claims extent 2.", st: { on: ["frag", "full", "room", "free"], used: [36, 64, 20, 0], lit: [1, 2] } },
      { say: "Other indexes in the file have used the last single pages of extent 0. The next single page comes from extent 3, so now that one is shared.", st: { on: ["fragfull", "full", "room", "frag"], used: [64, 64, 20, 1], lit: [0, 3] } },
      { say: "Rows are deleted, and one page of extent 1 is given back. The extent has room again, but only for this segment.", st: { on: ["fragfull", "room", "room", "frag"], used: [64, 63, 20, 1], lit: [1] } },
      { say: "The last page of extent 1 is given back, and the whole extent is free. Any segment can claim it now. The file doesn't get smaller.", st: { on: ["fragfull", "free", "room", "frag"], used: [64, 0, 20, 1], lit: [1] } },
    ],
    draw(s) {
      const card = e => {
        // Cards on one list lie in the order of their numbers.
        const x = LISTS[s.on[e]][0] + 6, y = TOP + (H + 8) * s.on.slice(0, e).filter(l => l === s.on[e]).length;
        const lit = s.lit.includes(e);
        return group("c" + e, x, y, [
          rect(`c${e}.r`, 0, 0, W, H, C.sheet, { r: 6, stroke: lit ? C.yellow : C.sheet, sw: lit ? 5 : 1 }),
          rect(`c${e}.g`, 10, 15, 56, 56, C.lilac, { r: 2 }),
          Array.from({ length: 8 }, (_, i) => rect(`c${e}.u${i}`, 10, 15 + i * 7, 7 * Math.max(0, Math.min(8, s.used[e] - i * 8)), 7, C.held, { r: 0 })),
          shape(`c${e}.l`, 10, 15, GRID, null, { stroke: C.sheet, sw: 1.5 }),
          text(`c${e}.n`, 90, 42, e, { size: 28, fill: C.ink, anchor: "middle" }),
          text(`c${e}.c`, 90, 68, `${s.used[e]}/64`, { size: 12, fill: C.ink, anchor: "middle" }),
        ], { delay: lit ? 0 : 250 });
      };
      return [
        [["file", 14, 410, "lists of the file"], ["seg", 442, 276, "lists of the leaf segment"]].map(([id, x, w, name]) => [
          rect(id, x, 38, w, 326, C.board, { r: 8, stroke: C.edge, sw: 2 }),
          text(id + "t", x + 8, 26, name, { size: 14 }),
        ]),
        Object.entries(LISTS).map(([k, [x, name]]) => [
          rect("l" + k, x, TOP - 6, LANE, 286, C.slot, { r: 6 }),
          label("n" + k, x + 4, 60, name, { fill: C.lilac }),
        ]),
        [0, 1, 2, 3].filter(e => !s.lit.includes(e)).map(card), s.lit.map(card),
      ];
    },
  });
})();
