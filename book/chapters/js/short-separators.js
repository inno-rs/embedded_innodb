// Chapter 2.3: short separators (suffix truncation, #799).
"use strict";

// ---------------------------------------------------------------- 1. cut

{
  const KEYS = ["reed, ann", "scott, eve", "smith, anna", "smith, carl", "smith, emma", "smith, hugo", "smith, john", "smythe, anna", "smythe, bert", "snow, jon", "stone, amy", "taylor, kim"];
  const MID = KEYS.length / 2, NEAR = 1, seps = KEYS.map((k, i) => i ? separator(KEYS[i - 1], k) : "");
  const X = 58, B = 20, Y = i => 52 + i * 27, BX = 392;
  machine("cut", {
    title: "Where to cut a leaf",
    alt: "Twelve names of a full leaf. For the chosen split point, the last key on the left and the first on the right are compared letter by letter. The separator ends at the first letter that differs.",
    h: 432,
    setup(m) {
      let cut = MID, at = -1, done = false, own = false;
      const row = m.group("split after key"), out = make("output", { textContent: cut });
      const slider = m.slider(row, 1, KEYS.length - 1, cut, "Split point", v => { cut = v; own = true; m.restart(() => { at = -1; done = false; }); });
      row.append(out);
      m.button(m.group("within one key of the middle"), "find the shortest", async () => {
        own = true;
        // The nearest to the middle come first, so they win if two are equally short.
        const places = Array.from({ length: 2 * NEAR + 1 }, (_, i) => MID - NEAR + i).sort((a, b) => Math.abs(a - MID) - Math.abs(b - MID));
        for (const p of places) { move(p); await compare(400); await m.wait(900); }
        const best = places.reduce((a, b) => seps[b].length < seps[a].length ? b : a);
        move(best); await compare(120);
        m.say(`The shortest is ${seps[best]}, after key ${best}. The middle would have given ${seps[MID]}, with ${seps[MID].length} bytes instead of ${seps[best].length}.`);
        await m.wait(6000);
      });
      m.speed();
      const move = v => { cut = v; at = -1; done = false; slider.value = v; };
      const draw = (ms = 300) => {
        const n = at, y = Y(cut) - 13.5;
        out.textContent = cut;
        m.draw([
          label("hk", X, 24, "the keys of a full leaf", { size: 13 }), label("hs", BX, 24, "bytes of the separator", { size: 13 }),
          rect("near", 14, Y(MID - NEAR) - 24, 704, 27 * 2 * NEAR + 21, C.board, { r: 6 }),
          KEYS.map((k, r) => {
            const pair = r === cut - 1 || r === cut;
            return [
              label("n" + r, 44, Y(r) + 5, r + 1, { size: 12, anchor: "end" }),
              letters("k" + r, X, Y(r), k, { step: B, h: 23, size: 13, look: i => ({ fill: pair && i <= n ? i === n && done ? C.yellow : C.lilac : r < cut ? C.sheet : C.mist }) }),
            ];
          }),
          line("cut", 14, y, BX - 22, y, { stroke: C.yellow, sw: 3 }),
          KEYS.slice(1).map((_, i) => {
            const p = i + 1, on = p === cut, len = seps[p].length, by = Y(p) - 13.5;
            return [
              rect("b" + p, BX, by - 7, len * 22, 14, on ? C.yellow : C.lilac, { r: 3 }),
              text("bt" + p, BX + len * 22 + 9, by + 5, on ? `${len}  ${seps[p]}` : len, { size: 13, fill: on ? C.yellow : C.lilac }),
            ];
          }),
          text("sn", 14, 411, "separator", { size: 14, fill: C.lilac }),
          letters("sep", 110, 406, KEYS[cut].slice(0, Math.max(0, n + 1)), { look: i => ({ fill: done && i === n ? C.yellow : C.lilac }) }),
        ], ms);
      };
      async function compare(ms) {
        const a = KEYS[cut - 1], b = KEYS[cut], n = common(a, b);
        draw(); m.say(`The left page would end with ${a}, and the right one would begin with ${b}.`);
        await m.wait(ms * 3);
        for (at = 0; at < n; at++) { draw(150); await m.wait(ms); }
        done = true; draw(150);
        m.say(`Byte ${n + 1} is the first that differs. So ${seps[cut]} is enough to tell the two pages apart: ${seps[cut].length} of ${b.length} bytes.`);
      }
      draw(0);
      return async () => {
        await compare(520);
        await m.wait(5200);
        if (!own) move(cut === MID + NEAR ? MID : cut + 1);
      };
    },
  });
}

// -------------------------------------------------------------- 2. inner

{
  const LEAVES = [["adams", "jones"], ["mason", "sam", "smith"], ["smythe", "stone"], ["taylor", "young"]], BEGIN = ["min", "ma", "smy", "t"];
  const bad = separator(BEGIN[1], BEGIN[2]), KEY = "sam";
  story("inner", {
    title: "Shortening a separator twice",
    alt: "An inner page has been split. If the separator for the root is taken over unchanged, a search for sam finds its leaf. If it is shortened again, the same search goes to the wrong side.",
    h: 372, hold: 4800,
    steps: [
      { say: "Four leaves. The page above them was full and has been split: ma went to the left page, smy to the right one. Which key has to go up to the root?", st: {} },
      { say: "The right page begins with smy, so smy goes up as it is. It stays as short as the split of the leaf has made it.", st: { sep: BEGIN[2] } },
      { say: "A search for sam. It is below smy, so it goes to the left page, and from there to the leaf that begins at ma. There it is.", st: { path: [0, 1], ok: true } },
      { say: `Now shorten once more. ma and smy differ in the first byte already, so ${bad} seems to be enough.`, st: { path: null, ok: false, sep: bad, again: true } },
      { say: `The same search. sam isn't below ${bad}, so the search goes to the right page. But everything there begins at smy. The row is in the tree, and the search can't find it.`, st: { path: [1, 2], lost: true } },
      { say: "ma and smy are neighbours in the inner pages, but not in the leaves. sam and smith lie between them. A separator has to separate the rows below, too, and only the split of a leaf sees these.", st: { path: null, mark: true } },
    ],
    draw(s) {
      const LX = i => 98 + i * 179, IX = i => 187 + i * 358, on = (i, k) => s.path && s.path[k] === i;
      return [
        s.path && [text("want", 14, 40, `search: ${KEY}`, { size: 15, fill: C.yellow })],
        [0, 1].map(i => line("w" + i, 366, 58, IX(i), 128, { stroke: on(i, 0) ? C.yellow : C.edge, sw: on(i, 0) ? 4 : 2 })),
        [0, 1, 2, 3].map(i => line("v" + i, IX(i >> 1) + (i % 2 ? 48 : -48), 168, LX(i), 238, { stroke: on(i, 1) ? C.yellow : C.edge, sw: on(i, 1) ? 4 : 2 })),
        rect("root", 266, 18, 200, 44, C.board, { r: 6, stroke: C.edge, sw: 1.5 }),
        chip("rm", 316, 40, "min", { w: 84, h: 30, size: 14, fill: C.lilac }),
        chip("rs", 416, 40, s.sep ?? "?", { w: 84, h: 30, size: 15, fill: s.sep ? C.yellow : C.slot, ink: s.sep ? C.ink : C.light }),
        [0, 1].map(i => [
          rect("i" + i, IX(i) - 100, 128, 200, 44, C.board, { r: 6, stroke: on(i, 0) ? C.yellow : C.edge, sw: on(i, 0) ? 3 : 1.5 }),
          [0, 1].map(j => { const k = BEGIN[i * 2 + j]; return chip("c" + k, IX(i) + (j ? 50 : -50), 150, k, { w: 84, h: 30, size: 15, fill: s.mark && (k === "ma" || k === "smy") ? C.yellow : C.lilac }); }),
        ]),
        LEAVES.map((l, i) => [
          rect("l" + i, LX(i) - 80, 238, 160, 112, C.board, { r: 6, stroke: on(i, 1) ? C.yellow : C.edge, sw: on(i, 1) ? 3 : 1.5 }),
          l.map((k, j) => chip("k" + k, LX(i), 260 + j * 33, k, { w: 140, h: 27, size: 14, fill: s.mark && i === 1 && j > 0 || s.ok && k === KEY ? C.yellow : C.sheet })),
        ]),
        s.lost && s.path && cross("x", LX(2) + 74, 244),
      ];
    },
  });
}

// ------------------------------------------------------------- 3. height

{
  // The last row of each leaf, and the first of the next one.
  const PAIRS = [["baker, tim", "clark, joe"], ["davis, amy", "evans, lou"], ["hill, ray", "jones, amy"], ["king, ola", "lopez, ana"], ["miller, bob", "miller, sue"], ["nolan, pat", "perez, leo"], ["reed, ann", "smith, anna"], ["smith, john", "smythe, anna"]];
  const ROOM = 64, POINTER = 4, N = PAIRS.length + 1;
  /** The levels above the leaves: pages as lists of { k, at }. */
  const build = keys => {
    let below = keys.map((k, i) => ({ k, at: i })), levels = [];
    do {
      const pages = [[]];
      let used = 0;
      for (const e of below) {
        const size = e.k.length + POINTER;
        if (used + size > ROOM) { pages.push([]); used = 0; }
        pages.at(-1).push(e); used += size;
      }
      levels.unshift(pages.map(es => ({ es, used: es.reduce((n, e) => n + e.k.length + POINTER, 0) })));
      below = pages.map((es, i) => ({ k: i ? es[0].k : "", at: i }));
    } while (levels[0].length > 1);
    return levels;
  };
  const whole = build(["", ...PAIRS.map(p => p[1])]), short = build(["", ...PAIRS.map(p => separator(...p))]);
  const all = l => l.at(-1).reduce((n, p) => n + p.used, 0);
  story("height", {
    title: "The same leaves, one level less",
    alt: "Nine leaves with a small tree above them. With whole keys they need two inner pages and a root. With short separators all pointers fit into the root.",
    h: 348, hold: 5200,
    steps: [
      { say: `Nine leaves, and above them pages with room for ${ROOM} bytes. A pointer takes ${POINTER} bytes, and its key comes on top. With whole keys, the nine pointers need ${all(whole)} bytes, so they don't fit into one page.`, st: { tree: whole } },
      { say: `So there are ${whole[1].length} inner pages, and a root above them. Every search visits ${whole.length + 1} pages.`, st: { lit: true } },
      { say: `The same nine leaves with short separators. Most need a single letter, because the names on both sides begin differently. All nine pointers take ${all(short)} bytes.`, st: { tree: short, lit: false } },
      { say: `They fit into the root, and a search visits ${short.length + 1} pages. A real page has room for far more keys, so a level doesn't disappear as easily as here. But every inner page leads to more children.`, st: { lit: true } },
    ],
    draw(s) {
      const LX = i => 54 + i * 78, depth = s.tree.length, nodes = [];
      let kids = Array.from({ length: N }, (_, i) => LX(i)), kidTop = 276;
      for (let d = depth - 1; d >= 0; d--) {
        const y = 40 + (d + 2 - depth) * 112, xs = [];
        s.tree[d].forEach((p, i) => {
          const W = depth === 1 ? 624 : 344, x = depth === 1 ? 366 : d === 0 ? 366 : 187 + i * 358, id = `d${depth - d}.${i}`;
          xs.push(x);
          let w = x - W / 2 + 6;
          nodes.push(rect(id, x - W / 2, y, W, 46, C.board, { r: 6, stroke: s.lit ? C.yellow : C.edge, sw: s.lit ? 3 : 1.5 }));
          const U = (W - 12) / ROOM;
          p.es.forEach((e, j) => {
            const size = e.k.length * U, px = w + size;
            if (e.k) nodes.push(rect(`${id}.k${j}`, w + 1, y + 7, size - 2, 32, C.sheet, { r: 3 }), 
              // A whole name takes two lines, so that it can be read.
              (depth > 1 ? e.k.split(" ") : [e.k]).map((v, q, all) => text(`${id}.t${j}.${q}`, w + size / 2, y + (all.length > 1 ? 20 + q * 13 : 27), v, { size: 12, anchor: "middle", fill: C.ink })));
            nodes.push(rect(`${id}.p${j}`, px + 1, y + 7, POINTER * U - 2, 32, C.lilac, { r: 3 }));
            nodes.push(line(`${id}.l${j}`, px + POINTER * U / 2, y + 41, kids[e.at], kidTop, { stroke: C.edge, sw: 1.5 }));
            w = px + POINTER * U;
          });
          nodes.push(text(id + ".u", x + W / 2, y - 8, `${p.used} of ${ROOM} bytes`, { size: 12, anchor: "end", fill: C.dim }));
        });
        kids = xs; kidTop = y;
      }
      return [
        nodes,
        Array.from({ length: N }, (_, i) => sheet("leaf" + i, LX(i), 304, { w: 62, h: 56, main: i + 1, size: 18 })),
      ];
    },
  });
}
