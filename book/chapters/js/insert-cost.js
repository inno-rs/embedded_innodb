// "What one insert costs": the way of a row through the engine, with parts as
// wide as their cost, the changes one after the other, and the speed.
"use strict";

(() => {
  const { parts, inside } = RESULTS.insert;
  const STRIPS = ["before", "now", "the original"];
  // [name, short name, what happens there]
  const TEXT = {
    call: ["the C call", "call", "The C interface checks the cursor and enters the async runtime. We expected this to be a large part. It is a small one, and nothing has changed here."],
    statement: ["the statement", "statement", "The call takes its turn in the transaction. It is packed up, so that it is finished even if nobody waits for it any more. And it gets the fields of the row."],
    locks: ["locks", "", "The transaction needs a lock on the table, so that nobody drops it. It has got one since its first row, and only looks that up. Later it checks that nobody has locked the gap where the row goes."],
    entry: ["the index entry", "", "The row becomes an entry of the index, with its fields in the order of the key. The numbers of the transaction and of the undo record are added."],
    search: ["the search", "the search", "From the root down to the leaf, with a latch on each page, and in each page a binary search for the key. The original mostly gets to the leaf without this. It remembers the way in a hash table."],
    undo: ["the undo record", "undo", "Before the row is there, the engine writes down how to take it back. That is a change of another page, with a latch and a redo record of its own."],
    change: ["the change of the page", "the page", "At last the row itself: fewer than 30 bytes, copied into the page and linked to its neighbours. The same again for the redo log, so that the change survives a crash."],
    hash: ["the hash index", "", "Only in the original. It enters the new row into its hash table, so that a search finds the leaf at once."],
    split: ["splits", "", "Only one insert in about a hundred finds a full page and has to split it. That is much work, and here every insert carries its share."],
    commit: ["the end of the step", "", "The redo records go into the log buffer, the pages are marked as changed, and the latches are given back. The transaction itself goes on."],
    stats: ["statistics", "statistics", "Only in the original. From time to time an insert counts the different keys in some pages, for a planner of queries. This engine doesn't do that when it inserts."],
    rest: ["everything between", "between", "What we didn't split any further: the functions that call each other, their futures, small checks, and memory that is freed."],
  };
  const KEYS = Object.keys(parts), total = i => KEYS.reduce((n, k) => n + (parts[k][i] ?? 0), 0);
  const ALL = STRIPS.map((_, i) => total(i)), RACE = 12000;   // ms for the longest strip

  const f = frame("way", {
    title: "The way of one row", h: 520,
    alt: "Three strips, one below the other: an insert before the changes, now, and in InnoDB 1.0.6. Each is divided into parts, and each part is as wide as the number of its instructions.",
  });
  f.fig.classList.add("fits");
  f.display.setAttribute("aria-live", "polite");
  const svg = f.stage.svg;
  svg.style.cursor = "pointer";
  let at = "search", racing = false, width = 0;

  const row = f.group("choose a part");
  const step = d => choose(KEYS[(KEYS.indexOf(at) + d + KEYS.length) % KEYS.length]);
  f.button(row, "<-", () => step(-1)).setAttribute("aria-label", "Previous part");
  f.button(row, "->", () => step(1)).setAttribute("aria-label", "Next part");
  f.button(f.group("three rows, equally fast"), "send them through", race, "go");

  const TOP = 38, EACH = 88, H = 44;
  const geometry = () => {
    const L = width < 560 ? 12 : 24, k = (width - 2 * L) / ALL[0];
    return { L, k, narrow: width < 560 };
  };
  /** The parts of a strip that exist there: [key, x, width]. */
  const pieces = i => {
    const { L, k } = geometry();
    let x = L;
    return KEYS.filter(p => parts[p][i]).map(p => {
      const w = parts[p][i] * k;
      x += w;
      return [p, x - w, w];
    });
  };

  function draw(dur = 350) {
    if (!width) return;
    const { L, k, narrow } = geometry(), rows = inside[at] ?? [];
    const y0 = TOP + 3 * EACH + 14, each = narrow ? 40 : 28, from = narrow ? L : 330;
    const wide = (width - from - 50) / 3300;
    const h = y0 + 26 + 4 * each;
    svg.setAttribute("viewBox", `0 0 ${width} ${h}`);
    f.draw([
      STRIPS.map((name, i) => {
        const y = TOP + i * EACH, own = parts[at][i];
        return [
          text("name" + i, L, y - 11, name, { size: 14 }),
          text("sum" + i, width - L, y - 11, own == null ? `not a part of its own, of ${show(ALL[i])}` : `${show(own)} of ${show(ALL[i])}`,
            { size: narrow ? 12 : 13, anchor: "end", fill: own == null ? C.dim : C.yellow }),
          pieces(i).map(([p, x, w]) => {
            const on = p === at, short = TEXT[p][1];
            return [
              rect(`p${i}${p}`, x, y, Math.max(1, w - 1.5), H, on ? C.yellow : C.lilac, { r: Math.min(4, w / 4) }),
              short && w > short.length * 7.4 + 8 && text(`t${i}${p}`, x + w / 2, y + H / 2 + 4, short, { size: 12, fill: C.ink, anchor: "middle" }),
            ];
          }),
          racing && [
            rect("trail" + i, L, y + H + 5, ALL[i] * k, 4, C.yellow, { r: 2, from: { w: 0, o: 1 }, dur: RACE * ALL[i] / ALL[0], ease: "linear" }),
            circle("row" + i, L + ALL[i] * k, y + H + 7, 7, C.yellow, { from: { x: L, o: 1 }, dur: RACE * ALL[i] / ALL[0], ease: "linear", stroke: C.well, sw: 2 }),
          ],
        ];
      }),
      rows.length > 0 && [
        text("in", L, y0, `inside ${TEXT[at][0]}`, { size: 14 }),
        !narrow && label("inkey", width - L, y0, "full: now, dashed: before", { anchor: "end" }),
        rows.map(([name, before, now], n) => {
          const y = y0 + 14 + n * each, bar = narrow ? y + 18 : y + 4;
          return [
            label(`in${at}${n}`, L, narrow ? y + 13 : y + 17, name, { fill: C.light }),
            before > now && rect(`ib${at}${n}`, from, bar, before * wide, 16, C.slot, { r: 3, stroke: C.dim, sw: 1.5, dash: "4 4" }),
            rect(`iw${at}${n}`, from, bar, Math.max(2, now * wide), 16, C.sheet, { r: 3 }),
            text(`iv${at}${n}`, from + Math.max(before, now) * wide + 8, bar + 12, show(now), { size: 12 }),
          ];
        }),
      ],
      !rows.length && label("none", L, y0, "no smaller parts were counted here"),
    ], dur);
    if (!racing) f.say(TEXT[at][2]);
  }

  function choose(p) {
    f.cancel();
    racing = false;
    at = p;
    draw();
  }

  async function race() {
    f.cancel();
    racing = false;
    draw(0);
    racing = true;
    draw(200);
    f.say("Here, every instruction takes the same time. In reality it doesn't. More about that is further down.");
    try {
      await f.wait(calm.matches ? 0 : RACE * ALL[2] / ALL[0]);
      f.say("The row in the original is there.");
      await f.wait(calm.matches ? 0 : RACE * (ALL[1] - ALL[2]) / ALL[0]);
      f.say("Now ours is there, too. The one from before still has a part of its way ahead.");
      await f.wait(calm.matches ? 0 : RACE * (ALL[0] - ALL[1]) / ALL[0]);
      f.say(`All three rows are in their tables, after ${ALL.map(n => show(n)).join(", ").replace(/, ([^ ]+)$/, " and $1")} instructions.`);
    } catch (e) { if (e !== STOP) throw e; }
  }

  // The nearest part of the strip that the pointer is on.
  svg.addEventListener("click", e => {
    const box = svg.getBoundingClientRect(), k = width / box.width, x = (e.clientX - box.x) * k, y = (e.clientY - box.y) * k;
    const i = Math.floor((y - TOP + 26) / EACH);
    if (i < 0 || i > 2) return;
    const far = ([, a, w]) => Math.max(a - x, x - a - w, 0);
    choose(pieces(i).reduce((a, b) => far(b) < far(a) ? b : a)[0]);
  });
  new ResizeObserver(() => {
    const w = Math.round(svg.parentNode.clientWidth);
    if (w && w !== width) { width = w; choose(at); }
  }).observe(svg.parentNode);
})();

(() => {
  const S = RESULTS.insert.steps, saved = i => show(S[i - 1] - S[i]);
  const NAMES = ["as it was", "smaller futures", "room for the redo record", "sizes only once", "no needless pointers", "a page that is there", "a cheap hash"];
  story("changes", {
    title: "Six changes, one after the other",
    alt: "Seven bars. The first is an insert before the changes. Each of the others is a little shorter than the one above it.",
    h: 366,
    steps: [
      { say: `This is where we began: ${show(S[0])} instructions for one insert.`, st: { n: 0 } },
      { say: `The state of a waiting insert was almost 5 KB large and was copied twice. Rare cases took most of the space. They now get their memory only when they come up. That saves ${saved(1)}.`, st: { n: 1 } },
      { say: `The buffer for the redo record began empty and had to grow four times for each row. Now it has 256 bytes at once. That saves ${saved(2)}.`, st: { n: 2 } },
      { say: `The size of the new record and the places of its fields were worked out again and again, by one function after the other. Now they are handed on. That saves ${saved(3)}.`, st: { n: 3 } },
      { say: `Before a split, the engine built a pointer record for every row in the page, only to see how long the longest one is. Now it takes an upper limit. That saves ${saved(4)} per insert, although only one in a hundred splits a page.`, st: { n: 4 } },
      { say: `Asking for a page can mean waiting for the disk, so it makes a future. Mostly the step has latched that page already. Then there is nothing to wait for, and no future is made. That saves ${saved(5)}.`, st: { n: 5 } },
      { say: `Pages, tables and transactions are found by their number in hash tables. The hash function protected them against an attacker who chooses the numbers. Nobody can choose these. A simpler one saves ${saved(6)}.`, st: { n: 6 } },
    ],
    draw(s) {
      const L = 250, k = 400 / S[0], Y = 24, EACH = 48;
      return S.slice(0, s.n + 1).map((n, i) => {
        const y = Y + i * EACH, now = i === s.n;
        return [
          text("n" + i, 24, y + 20, NAMES[i], { size: 13, fill: now ? C.yellow : C.light }),
          rect("b" + i, L, y, n * k, 28, i ? C.lilac : C.sheet, { r: 4, from: { w: (S[i - 1] ?? n) * k, o: 1 } }),
          i > 0 && rect("s" + i, L + n * k + 2, y + 1, Math.max(3, (S[i - 1] - n) * k - 3), 26, now ? C.yellow : C.slot, { r: 3, stroke: now ? C.yellow : C.edge, sw: 1.5, dash: now ? null : "4 4", delay: 300 }),
          text("v" + i, L + 412, y + 20, show(n), { size: 14 }),
        ];
      });
    },
  });
})();

chart("search", {
  title: "The search for the leaf",
  alt: "Instructions for the search in an insert. This engine and InnoDB 1.0.6 without its hash index spend equally many on comparing keys, but this engine spends about four times as many on the way from page to page.",
  source: RESULTS.insert,
  who: {
    compare: { name: "comparing keys", fill: C.sheet, mark: "circle" },
    way: { name: "everything else: pages, latches, the hash index", fill: C.violet, mark: "square" },
  },
  view: () => ({
    table: "search", kind: "stack",
    title: "Instructions for the search in one insert",
    say: "Look at the light parts of the first two rows. To compare the keys costs the same in both engines. The difference is the way from page to page.",
  }),
});

chart("speed", {
  title: "The time for one row",
  alt: "Nanoseconds for each row with one thread, for inserting, copying and joining: before the changes, now, now with link-time optimisation, and in InnoDB 1.0.6.",
  source: RESULTS.insert,
  who: {
    before: { name: "before", fill: C.sheet, mark: "circle", hollow: true },
    now: { name: "now", fill: C.sheet, mark: "circle" },
    lto: { name: "now, built with release-lto", fill: C.violet, mark: "triangle" },
    c106: { name: "InnoDB 1.0.6", fill: C.old, mark: "square" },
  },
  view: () => ({
    table: "1 thread", kind: "bars",
    title: "Nanoseconds for each row, one thread. Shorter is better",
    say: "Inserting and copying take about a tenth less time than before. The join only reads, and none of the changes was meant for it. The original is still far ahead. Point at a row for its numbers.",
  }),
});
