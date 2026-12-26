// Chapter 2.1.3: what the high key is for (docs/design/blink-split.md,
// btr_search_goes_right in src/btr/btr0blink.rs, src/btr/btr0pcur.rs).
"use strict";

// One small tree: page 5 is the father, and pages 8, 9 and 11 are leaves.
const WIDE = 356, AMBER = { fill: C.amber }, GREY = { fill: C.dim };
const PLACE = { 5: [178, 84, 236, 34], 8: [55, 196, 100, 76], 9: [178, 196, 100, 76], 11: [301, 196, 100, 76] };
const OLD_PTRS = [[30, 8], [50, 11]], NEW_PTRS = [[30, 8], [37, 9], [50, 11]];
const LAST = { rows: [50, 58, 66], end: null };
const FULL = { 8: { rows: [30, 34, 37, 41], end: 50, next: 11 }, 11: LAST };
const SPLIT = { 8: { rows: [30, 34, 35], end: 37, next: 9 }, 9: { rows: [37, 41], end: 50, next: 11 }, 11: LAST };

/** Draws a tree with its top left corner at (x, y). k: what its ids begin with.
 *  s.limits: whether pages have a high key. s.hold: latches by page. s.see: the
 *  pointer that is read. s.look: the page whose limit is read. s.lit: rows that
 *  are read. s.back: the link from page 11 to the left, "old" or "used".
 *  s.crabs: [id, page, options]; `up` is above the father, `wants` a word.
 *  s.says: [answer, whether it is wrong]. s.seen: rows that a scan has read. */
function tree(k, x, y, name, s) {
  const id = n => k + n, ink = p => s.hold[p] ? HOLD[s.hold[p]] : C.dim;
  const [fx, fy, fw, fh] = PLACE[5], cw = (fw - 8) / s.ptrs.length, cx = i => fx - fw / 2 + 4 + cw * (i + .5);
  const seat = p => [PLACE[p][0], p === 5 ? 46 : 137];
  return group(id("tree"), x, y, [
    text(id("name"), 5, 18, name, { size: 15 }),
    s.says && text(id("says" + s.says[0]), WIDE - 5, 18, s.says[0], { size: 15, anchor: "end", fill: s.says[1] ? C.yellow : C.light }),
    s.ptrs.map(([, p], i) => line(id("w" + p), cx(i), fy + fh / 2, PLACE[p][0], 154, { stroke: s.see === p ? C.yellow : C.edge, sw: s.see === p ? 3.5 : 2, head: true })),
    rect(id("p5"), fx - fw / 2, fy - fh / 2, fw, fh, HOLD[s.hold[5]] || C.sheet, { r: 6 }),
    label(id("n5"), fx + fw / 2 + 7, fy + 4, "page 5", { fill: ink(5) }),
    s.ptrs.map(([key, p], i) => [
      rect(id("c" + p), cx(i) - cw / 2 + 2, fy - 12, cw - 4, 24, s.see === p ? C.amber : C.sheet, { r: 4, stroke: C.old, sw: 1 }),
      text(id("ct" + p), cx(i), fy + 5, `from ${key}`, { size: 13, anchor: "middle", fill: C.ink }),
    ]),
    Object.entries(s.leaves).map(([p, { rows, end, next }]) => {
      const [px, py, w, h] = PLACE[p], left = px - w / 2, ly = s.limits ? py - 17 : py;
      return [
        next && arrow(id("x" + p), px + w / 2 + 2, py + 21, PLACE[next][0] - PLACE[next][2] / 2 - 3, py + 21, { stroke: C.lilac, sw: 2.5 }),
        rect(id("p" + p), left, py - h / 2, w, h, HOLD[s.hold[p]] || C.sheet, { r: 6, ...(p === "9" && { from: { y: py - h / 2 + 18, o: 0 } }) }),
        rows.map((r, i) => chip(id("r" + r), left + 4 + 23 * (i + .5), ly, r, { w: 21, h: 28, size: 13, fill: s.lit?.includes(r) ? C.amber : C.sheet, ...(r === 35 && { from: { o: 0 } }) })),
        s.limits && [
          rect(id("e" + p), left + 5, py + 9, w - 10, 23, s.look === +p ? C.amber : C.sheet, { r: 4, stroke: C.old, sw: 1 }),
          text(id("et" + p), px, py + 25, end ? `below ${end}` : "no limit", { size: 12, anchor: "middle", fill: C.ink }),
        ],
        label(id("n" + p), left + 2, py + h / 2 + 15, `page ${p}`, { fill: ink(p) }),
      ];
    }),
    s.back && line(id("back"), 314, 251, 60, 254, { bend: 30, head: true, stroke: s.back === "used" ? C.yellow : C.old, sw: s.back === "used" ? 3.5 : 2, dash: "5 6" }),
    s.seen && text(id("seen"), 5, 290, `read: ${s.seen}`, { size: 14, fill: C.light }),
    s.crabs.map(([n, p, { wants, up, ...o }]) => {
      const [sx, sy] = up ? [seat(5)[0], 46] : seat(p);
      return [
        !up && line(id(n + ".h"), sx, sy, sx, p === 5 ? fy - fh / 2 : 158, { stroke: o.fill || C.violet, sw: 4, from: { x2: sx, y2: sy, o: 1 } }),
        crab(id(n), sx, sy, { k: .85, ...o }),
        // The pointer from the father passes behind the word.
        wants && rect(id(n + ".word"), sx + 20, sy - 9, wants.length * 7.9 + 5, 17, C.well, { r: 3, from: { x: sx + 20, y: sy - 9, o: 0 } }),
        wants && text(id(n + ".w"), sx + 22, sy + 3, wants, { size: 13, fill: o.sad ? C.yellow : C.light, from: { x: sx + 22, y: sy + 3, o: 0 } }),
        o.sad && cross(id(n + ".x"), sx - 32, sy - 2, { k: .7 }),
      ];
    }),
  ]);
}

/** Two trees in one figure: side by side, or one above the other where the
 *  screen is narrow. Each step is { say, a, b }; a and b change the state of
 *  the first and the second tree. `plans`: the steps for each choice. */
function pair(id, { h, names, start, plans, choice, ...o }) {
  const keys = Object.keys(plans), fig = document.getElementById(id);
  const states = {};
  for (const key of keys) {
    let last = start;
    states[key] = plans[key].map(({ a, b }) => last = { a: { ...last.a, ...a }, b: { ...last.b, ...b } });
  }
  let key = keys.at(-1), narrow = false;
  const steps = plans[key].map(s => ({ say: s.say }));
  const f = story(id, { ...o, w: 2 * WIDE + 20, h, steps, hold: 4200, draw: (_, i) => {
    const { a, b } = states[key][i];
    return [
      tree("a", 0, 0, names[0], a), tree("b", narrow ? 0 : WIDE + 20, narrow ? h + 8 : 0, names[1], b),
      line("mid", ...(narrow ? [8, h, WIDE - 8, h] : [WIDE + 10, 10, WIDE + 10, h - 10]), { stroke: C.edge, sw: 1 }),
    ];
  } });
  fig.classList.add("fits");
  const fit = () => {
    const now = fig.clientWidth < 600;
    if (now === narrow) return;
    narrow = now;
    f.stage.svg.setAttribute("viewBox", narrow ? `0 0 ${WIDE} ${2 * h + 8}` : `0 0 ${2 * WIDE + 20} ${h}`);
    f.redraw(0);
  };
  new ResizeObserver(fit).observe(fig);
  fit();
  if (keys.length < 2) return;
  const row = f.group(choice);
  const mark = () => bs.forEach((b, i) => b.setAttribute("aria-pressed", keys[i] === key));
  const bs = keys.map(k => f.button(row, k, () => {
    key = k;
    plans[key].forEach((s, i) => { steps[i].say = s.say; });
    mark();
    f.redraw();
  }));
  mark();
}

// --------------------------------------------------------------- 1. versus

{
  const plan = key => {
    const moved = key === 37, here = key === 34, ask = { wants: `${key}?` };
    const both = s => ({ a: s, b: s });
    const at8 = (o = ask) => ({ hold: { 8: "S" }, crabs: [["s", 8, o]] });
    const found = { ...at8({ wants: "34!" }), lit: [34], says: ["found 34"] };
    const no36 = { ...at8({ wants: "no 36" }), look: null, says: ["no 36"] };
    const say = moved ? [
      "The search looks through page 8 in both trees. Row 37 isn't there. So far, the two have seen exactly the same.",
      "Without a high key, nothing looks wrong, so the search says that there is no row 37. With it, the search sees that all keys here are below 37. So 37 belongs further right.",
      "It latches page 9, lets go of page 8, and finds the row. It didn't start again from the root. The other tree has the same link, but nothing told the search to follow it.",
      "Later, the father gets its pointer to page 9. New searches for 37 now find the row in both trees. The wrong answer can't be repeated, and that makes such a mistake very hard to find.",
    ] : here ? [
      "The search looks through page 8. Row 34 hasn't moved, so both trees find it.",
      "The search doesn't even look at the high key. Row 35 is on the same page and above 34. So 34 must be below the limit as well.",
      "Both answers are right. The split has disturbed nobody whose row stayed where it was.",
      "Later, the father gets its pointer to page 9. For row 34, nothing changes.",
    ] : [
      "The search looks through page 8. Row 36 isn't there. Is there no such row, or has it moved to page 9?",
      "Without a high key, the search can't know. It can only say no. With it, the search sees that 36 is below 37. So the row would have to be on this page.",
      "Both say that there is no row 36, and both are right. But the tree without high keys says the same about 37, and there it is wrong. It can't tell the two apart.",
      "Later, the father gets its pointer to page 9. For row 36, nothing changes. It would still belong on page 8.",
    ];
    const decide = moved
      ? { a: { ...at8({ wants: "no 37", sad: true }), says: ["wrong: no 37", true] }, b: { look: 8 } }
      : here ? {} : { a: no36, b: { look: 8 } };
    const end = moved ? { b: { look: null, hold: { 9: "S" }, crabs: [["s", 9, { wants: "37!" }]], lit: [37], says: ["found 37"] } }
      : here ? {} : { b: no36 };
    return [
      { say: `The same tree twice, and in both a search for row ${key}. It has latched the father and reads that rows from 30 on are on page 8. One tree also stores at the bottom of each leaf where it ends.`,
        ...both({ see: 8, hold: { 5: "S" }, crabs: [["s", 5, ask]] }) },
      { say: "An insert of row 35 was faster and has latched page 8 exclusively. The page is full, so it has to be split. The search waits, and it already knows where it wants to go.",
        ...both({ hold: { 5: "S", 8: "X" }, crabs: [["s", 5, { ...ask, ...GREY }], ["i", 8, { ...AMBER, wants: "35" }]] }) },
      { say: "The insert moves rows 37 and 41 to a new page 9 and links it to page 8. With high keys, page 9 takes over the limit 50, and page 8 now ends at 37. The father isn't told yet.",
        ...both({ leaves: SPLIT, hold: { 5: "S", 8: "X", 9: "X" }, crabs: [["s", 5, { ...ask, ...GREY }], ["i", 8, AMBER]] }) },
      { say: "The insert lets go. The search gets page 8 at last, and lets go of the father. What it read there is out of date, and it can't know that.",
        ...both({ see: null, ...at8() }) },
      { say: say[0], ...both(here ? found : {}) },
      { say: say[1], ...decide },
      { say: say[2], ...end },
      { say: say[3], ...both({ ptrs: NEW_PTRS, see: 9, hold: {}, crabs: [], lit: here ? [34] : moved ? [37] : null }) },
    ];
  };
  const tree0 = { ptrs: OLD_PTRS, leaves: FULL, hold: {}, crabs: [] };
  pair("versus", {
    title: "The same search, without and with a high key", h: 256,
    alt: "Two trees with the same rows. Page 8 is split while a search waits for it. Without a high key, the search for row 37 finds nothing on page 8 and gives a wrong answer. With a high key, it goes right to page 9 and finds the row.",
    names: ["without a high key", "with a high key"], choice: "the search wants row",
    start: { a: { ...tree0, limits: false }, b: { ...tree0, limits: true } },
    plans: { 34: plan(34), 36: plan(36), 37: plan(37) },
  });
}

// ----------------------------------------------------------------- 2. back

{
  const on = (p, o = {}) => ({ hold: { [p]: "S" }, crabs: [["s", p, o]] });
  const top = wants => ({ hold: { 5: "S" }, crabs: [["s", 5, { wants }]] });
  const tree0 = { ptrs: OLD_PTRS, leaves: SPLIT, limits: true, back: "old", ...on(11), lit: [50, 58, 66], seen: "66 58 50" };
  pair("back", {
    title: "A scan that goes backwards", h: 304,
    alt: "Two scans have read page 11 and want the page before it. One follows the old link to page 8 and skips rows 41 and 37 on page 9. The other searches from the top for the last row below 50, goes right from page 8 to page 9, and misses nothing.",
    names: ["by the link", "by a search"],
    start: { a: tree0, b: tree0 },
    plans: { all: [
      { say: "Page 8 has just been split. Two scans go from high keys to low ones, and both have read page 11. The dashed arrow is that page's link to the left. It still leads to page 8." },
      { say: "One scan follows the link. The other lets go of its page. It only remembers that page 11 begins at 50, and searches from the top for the last row below 50.",
        a: { back: "used", ...on(8), lit: null }, b: { ...top("below 50"), see: 8, lit: null } },
      { say: "The first scan reads page 8 and doesn't notice anything. The other gets to page 8 as well, because the father doesn't know page 9. But the limit there is 37, and rows below 50 can be further right.",
        a: { lit: [30, 34, 35], seen: "66 58 50 35 34 30" }, b: { ...on(8, { wants: "below 50" }), see: null, look: 8 } },
      { say: "It goes right. Page 9 ends at 50, and the scan wants what is below 50. So this is the page. It reads 41 and 37.",
        b: { ...on(9), look: null, lit: [41, 37], seen: "66 58 50 41 37" } },
      { say: "Page 9 begins at 37. The scan knows that from the high key that sent it here. So next it searches from the top for the last row below 37.",
        b: { ...top("below 37"), see: 8, lit: null } },
      { say: "Page 8 ends at 37. This time the scan stays, because it wants something below 37. It reads the last three rows.",
        b: { ...on(8), see: null, look: 8, lit: [30, 34, 35], seen: "66 58 50 41 37 35 34 30" } },
      { say: "The scan by search has read every row once. The scan by the link has jumped over page 9, and rows 41 and 37 are missing.",
        a: { ...on(8, { sad: true }), says: ["wrong: 2 missing", true] }, b: { look: null, says: ["all 8 rows"] } },
    ] },
  });
}
