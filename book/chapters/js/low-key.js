// The low key, and the common beginning of a page (#799).
"use strict";

// ------------------------------------------------------------- 1. limits

{
  const LOW = "smith, anna", HIGH = "smith, paul", KEYS = [LOW, "smith, carl", "smith, emma", "smith, john", "smith, maria"];
  const n = common(LOW, HIGH), short = KEYS.map(k => k.slice(n));
  story("limits", {
    title: "Two limits, and what is between them",
    alt: "A page with five names. When it knows both its lowest and its highest limit, the letters that the two have in common move out of the records and are stored once.",
    h: 344, hold: 4200,
    steps: [
      { say: `A leaf of an index on names. Its five keys take ${total(KEYS)} bytes, and all of them begin with the same ${n}. But the page can't leave these out yet, because the next insert may begin differently.`, st: {} },
      { say: "Here is the high key. Everything on this page is below smith, paul. That doesn't say much about how the keys begin: adams is below it, too.", st: { high: true } },
      { say: "The high key of the page on the left is smith, anna. It is the lower limit of this page, so the page gets a copy of it, the low key.", st: { low: true } },
      { say: `Now compare the two limits. They have ${n} bytes in common. A key between them can't begin with anything else, or it would be before the one or after the other.`, st: { same: true } },
      { say: `The high key has these ${n} bytes, so they needn't be stored anywhere else. The low key and all records leave them out. The keys in the records take ${total(short)} bytes instead of ${total(KEYS)}.`, st: { cut: true } },
      { say: "When somebody needs a whole key, it is put together again: first the common beginning from the high key, then the rest from the record.", st: { whole: 3 } },
    ],
    draw(s) {
      const X = 176, Y = i => 96 + i * 38;
      const limit = (id, y, k, name, from) => [
        text(id + ".n", 14, y + 5, name, { size: 14, fill: C.lilac }),
        letters(id, X, y, k, { look: i => s.cut && i < n && id === "low" ? LEFT_OUT : { fill: s.same && i < n ? C.yellow : C.lilac, from: { y: from, o: 0 } } }),
      ];
      return [
        rect("page", 4, 68, 520, 212, C.board, { r: 8 }),
        s.low && limit("low", 34, LOW, "low key", 4),
        s.high && limit("high", 314, HIGH, "high key", 344),
        KEYS.map((k, r) => {
          const on = s.whole === r;
          return [
            text("rn" + r, 14, Y(r) + 5, `record ${r + 1}`, { size: 14, fill: on ? C.yellow : C.light }),
            letters("r" + r, X, Y(r), k, { look: i => s.cut && i < n ? on ? { fill: C.yellow } : LEFT_OUT : { fill: C.sheet } }),
          ];
        }),
        meter("m", 556, 120, "bytes of the keys", total(s.cut ? short : KEYS), { alert: s.cut }),
        s.cut && meter("mb", 556, 196, "before", total(KEYS)),
      ];
    },
  });
}

// -------------------------------------------------------------- 2. burst

{
  const NAMES = "anna bert carl dora emma finn gina hugo ivan john lena mark nina".split(" ").map(v => "smith, " + v);
  const LOW = "smith, alan", HIGH = "smith, oleg", ODD = "smyth, bo", KIM = "smith, kim", COLS = 26, ROOM = 3 * COLS;
  const own = commonOf(NAMES), less = commonOf([...NAMES, ODD]);
  // A record is one cell for its header, and then the rest of its key.
  const cells = (keys, cut) => keys.reduce((n, k) => n + 1 + k.length - cut, 0);
  const all = [...NAMES, ODD].sort(), kim = [...NAMES, KIM].sort();
  story("burst", {
    title: "One insert, and everything grows",
    alt: `A page with room for ${ROOM} bytes and thirteen names without their common beginning. A name that begins differently makes all records longer, and they no longer fit. With two limits such a name can't arrive.`,
    h: 378, hold: 4800,
    steps: [
      { say: `Suppose a page took the common beginning from its records, without any limits. These thirteen begin with ${own} equal bytes. Without them, and with one byte for each header, they take ${cells(NAMES, own)} of ${ROOM} bytes.`, st: { keys: NAMES, cut: own } },
      { say: `Now somebody inserts smyth, bo. It belongs here, because nothing says that it doesn't. But it has only ${less} bytes in common with the others.`, st: { want: ODD } },
      { say: `So the common beginning shrinks to ${less} bytes, and every record needs the other ${own - less} back. A short insert has turned ${cells(NAMES, own)} bytes into ${cells(all, less)}, and the page has room for ${ROOM}.`, st: { keys: all, cut: less, burst: true } },
      { say: "The same page with two limits. The common beginning comes from the limits now, and no longer from the records.", st: { keys: NAMES, cut: own, want: null, burst: false, limits: true } },
      { say: "smyth, bo isn't below the high key, so it goes to another page. Nothing changes here.", st: { want: ODD, away: true } },
      { say: `smith, kim is between the limits, so it has to begin like the others. It needs ${1 + KIM.length - own} bytes, and no other record grows. This is true for every key that belongs here.`, st: { want: KIM, away: false, keys: kim, fresh: KIM } },
    ],
    draw(s) {
      const W = 27, X = i => 14 + i % COLS * W, Y = i => 146 + Math.floor(i / COLS) * 34 + (i >= ROOM ? 12 : 0), out = [];
      let at = 0;
      for (const k of s.keys) {
        const name = k.replace(/\W/g, ""), fresh = k === ODD || k === s.fresh;
        const put = (id, c, o) => { const i = at++; out.push(chip(id, X(i) + W / 2, Y(i), c, { w: W - 3, h: 28, size: 13, ...o })); };
        put(name + ".h", "", { fill: C.violet });
        // Letters are counted from the end, so each stays the same chip.
        [...k].slice(s.cut).forEach((c, i, r) => put(`${name}.${r.length - i}`, c, { fill: fresh || i < own - s.cut ? C.yellow : C.sheet }));
      }
      const used = at;
      return [
        text("bn", 14, 33, "stored once", { size: 14, fill: C.lilac }),
        letters("b", 130, 28, NAMES[0].slice(0, s.cut), { look: () => ({ fill: s.burst ? C.yellow : C.lilac }) }),
        s.limits && [
          text("ln", 330, 24, `low key   ${LOW}`, { size: 14, fill: C.lilac }),
          text("hn", 330, 46, `high key  ${HIGH}`, { size: 14, fill: s.away ? C.yellow : C.lilac }),
        ],
        s.want && [
          text("wn", 14, 85, "insert", { size: 14, fill: C.yellow }),
          chip("w" + s.want, s.away ? 640 : 190, 80, s.want, { w: 120, h: 30, size: 14, fill: C.yellow, from: { x: 190 } }),
          s.away && arrow("wa", 330, 80, 560, 80, { stroke: C.yellow }),
        ],
        rect("room", 10, 124, COLS * W + 8, 3 * 34 + 10, C.board, { r: 6, stroke: s.burst ? C.yellow : C.board, sw: 3 }),
        out,
        s.burst && label("over", 14, 366, "outside of the page", { fill: C.yellow, size: 14 }),
        text("used", 718, 366, `${used} of ${ROOM} bytes`, { size: 14, anchor: "end", fill: used > ROOM ? C.yellow : C.lilac }),
      ];
    },
  });
}

// -------------------------------------------------------------- 3. level

{
  const KEYS = ["adams, eve", "clark, joe", "jones, amy", "miller, bob", "miller, hal", "miller, sue", "miller, tom", "nolan, pat", "reed, ann",
    "smith, dan", "smith, gus", "smith, jo", "smith, kay", "smith, lee", "smith, meg", "smith, rob", "taylor, kim", "young, ida"];
  // A page is named after its two limits. null: there is none.
  const page = (low, high) => {
    const keys = KEYS.filter(k => (low === null || k >= low) && (high === null || k < high));
    const cut = low === null || high === null ? 0 : common(low, high);
    return { id: low ?? "first", low, high, keys, cut, size: total(keys) - keys.length * cut };
  };
  const level = limits => [null, ...limits].map((l, i) => page(l, limits[i] ?? null));
  const A = "miller, bob", B = "smith, dan", D = "smith, rob", M = "miller, tom", K = "smith, kay";
  const start = level([A, B, D]), one = level([A, M, B, D]), two = level([A, M, B, K, D]), end = level([A, M, K, D]);
  story("level", {
    title: "Splits and merges move the limits",
    alt: "The pages of one level with their limits. A split brings the limits of a page closer together, so records can only get shorter. A merge moves them apart, and records can get longer.",
    h: 356, hold: 4800,
    steps: [
      { say: "All leaves of a small tree. The first has no low key and the last has no high key, so these two can't leave out anything. The two in the middle have both limits.", st: { pages: start, lit: [null, D] } },
      { say: `The third page is between smith, dan and smith, rob, and leaves out ${start[2].cut} bytes of each key. The second reaches from miller to smith. These have nothing in common, so nothing is left out.`, st: { lit: [A, B] } },
      { say: `The second page is split at miller, tom. That key is the high key of the left half and the low key of the right half. The left half is all millers now, and leaves out ${one[1].cut} bytes.`, st: { pages: one, lit: [A, M] } },
      { say: "The third page is split as well. A new limit is always between the old ones, so it begins with what they have in common. That is why a split never makes a record longer.", st: { pages: two, lit: [B, K] } },
      { say: `Two neighbours are merged, as it happens when many rows have been deleted. The limits of the new page are miller, tom and smith, kay, with nothing in common. Three records get back the ${two[3].cut} bytes that they had left out.`, st: { pages: end, lit: [M] } },
    ],
    draw(s) {
      const W = 704 / s.pages.length, U = Math.min(10, (W - 36) / 12);
      return s.pages.map((p, i) => {
        const x = 14 + i * W, on = s.lit.includes(p.low), id = p.id;
        return [
          rect(id, x + 3, 74, W - 6, 178, C.board, { r: 8, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1 }),
          text(id + ".l", x + 14, 34, p.low ?? "no low key", { size: 12, fill: p.low === null ? C.dim : on ? C.yellow : C.lilac }),
          p.low !== null && line(id + ".t", x, 28, x, 262, { stroke: C.lilac, dash: "3 6", sw: 1.5 }),
          i === s.pages.length - 1 && text("last", x + 14, 54, "no high key", { size: 12, fill: C.dim }),
          label(id + ".ln", x + 14, 96, `leaves out ${p.cut}`, { fill: p.cut ? C.yellow : C.dim }),
          p.keys.map((k, r) => {
            const y = 112 + r * 22;
            return [
              rect(k + ".c", x + 14, y, p.cut * U, 14, C.well, { r: 2, stroke: C.edge, sw: p.cut ? 1 : 0, dash: "3 4" }),
              rect(k + ".r", x + 14 + p.cut * U, y, (k.length - p.cut) * U, 14, C.sheet, { r: 2 }),
            ];
          }),
          text(id + ".s", x + W / 2, 280, `${p.size} bytes`, { size: 14, anchor: "middle", fill: on ? C.yellow : C.light }),
        ];
      }).concat([
        text("sum", 14, 336, `all keys: ${s.pages.reduce((n, p) => n + p.size, 0)} bytes`, { size: 14, fill: C.lilac }),
        label("whole", 718, 336, `with whole keys: ${total(KEYS)}`, { size: 14, anchor: "end" }),
      ]);
    },
  });
}

// ------------------------------------------------------------- the speed

chart("measured", {
  title: "The truncated format against the plain one",
  alt: "The change in reads, scanned rows and inserts per second with the truncated format, for different keys, with the range of the rounds.",
  source: RESULTS.truncated,
  who: { gain: { name: "difference", fill: C.sheet, mark: "circle" } },
  pick: [
    { name: "the pages", options: [["disk", "larger than the pool"], ["memory", "all in memory"]] },
    { name: "the work", options: [["reads", "reads"], ["scans", "scans"], ["inserts", "inserts"]] },
  ],
  view: (where, work) => ({
    table: `${work}, ${where}`, kind: "range",
    // So that zero can be seen, too.
    max: work === "inserts" && where === "memory" ? 1 : undefined,
    title: `Change with the truncated format, ${work}, ${where === "disk" ? "with a pool smaller than the data" : "all in memory"}`,
    say: where === "disk" ? "Right of zero, the truncated format is faster. The mark is the middle of the rounds, and the bar goes from the lowest to the highest. Point at a row to read it."
      : work === "inserts" ? "The scale is smaller now. Every bar is left of zero, so inserts were slower with each kind of key."
        : work === "reads" ? "The scale is smaller now. Only the web addresses are clearly to the right of zero."
          : "The scale is smaller now. Nearly all scans are a little slower, by 2 percent at most.",
  }),
});
