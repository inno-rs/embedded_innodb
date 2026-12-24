// Chapter 2.1.2: why a split needs only one page latch at a time
// (docs/design/blink-split.md, src/btr/btr0blink.rs).
"use strict";

const AMBER = { fill: C.amber }, GREY = { fill: C.metal };

// -------------------------------------------------------------- 1. compare

{
  // Each step of time: where everybody is, and what the split holds. A place is
  // a page, "door" (outside), "in" (has the index latch, waits for the root) or
  // null (done). "!" after a place: waits there.
  const all = { ix: "X", 3: "X", 5: "X", 7: "X", 8: "X", 11: "X" };
  const OLD = [
    { w: 8, g: ["door", "door", "door"], has: { 8: "X" } },
    { w: "door", g: ["door!", "door!", "door!"], has: { ix: "X" } },
    { w: 8, g: ["door!", "door!", "door!"], has: all },
    { w: 8, g: ["door!", "door!", "door!"], has: { ...all, 9: "X" }, linked: true },
    { w: 8, g: ["in!", "in!", "in!"], has: { ...all, 9: "X", ix: null }, linked: true, cut: true },
    { w: null, g: [3, 3, 3], has: {}, linked: true, cut: true },
    { w: null, g: [5, 5, 5, "door"], has: {}, linked: true, cut: true },
    { w: null, g: [7, 11, 9, 3], has: {}, linked: true, cut: true },
    { w: null, g: [null, null, null, 5], has: {}, linked: true, cut: true },
  ];
  const NEW = [
    { w: 8, g: ["door", "door", "door"], has: { 8: "X" } },
    { w: 3, g: [3, "door", "door"], has: { ix: "S", 3: "S" } },
    { w: 5, g: [5, 3, "door"], has: { ix: "S", 5: "S" } },
    { w: 8, g: [7, 5, 3], has: { ix: "S", 8: "X" } },
    { w: 8, g: [null, 11, "5!"], has: { ix: "S", 8: "X", 9: "X" }, cut: true, flag: true },
    { w: 3, g: [null, null, 8], has: { ix: "S", 3: "S" }, cut: true, flag: true },
    { w: 5, g: [null, null, 9, "door"], has: { ix: "S", 5: "X" }, cut: true, flag: true },
    { w: 5, g: [null, null, null, "3!"], has: { ix: "S", 5: "X", 8: "X" }, cut: true, linked: true },
    { w: null, g: [null, null, null, 5], has: {}, cut: true, linked: true },
  ];
  const AT = { 3: [215, 82, 84, 26], 5: [215, 140, 150, 26], 7: [56, 206, 84, 32], 8: [160, 206, 84, 32], 9: [264, 206, 84, 32], 11: [368, 206, 84, 32] };
  const ROW = ["ix", 3, 5, 7, 8, 9, 11], NAME = { ix: "index", 3: "root" };

  const half = (k, y, title, plan, i) => {
    const s = plan[i], id = x => k + x, place = g => String(g).replace("!", "");
    const has = p => s.has[p] || (s.g.some(g => g !== null && place(g) === String(p)) ? "S" : null);
    const index = s.has.ix || (s.g.some(g => g !== null && place(g) !== "door") ? "S" : null);
    const crowd = {};
    const seat = (g, me) => {
      const p = place(g), n = crowd[p] = (crowd[p] ?? -1) + 1;
      if (p === "door") return [150 + n * 46, y + 14];
      if (p === "in") return [304 + n * 40, y + 66];
      const [x, py, , h] = AT[p];
      return [x + (me ? -34 : 4 + n * 34), y + py - h / 2 - 9];
    };
    const X = n => 512 + n * 23;
    return [
      rect(id("ix"), 4, y + 36, 418, 208, C.slot, { r: 12, stroke: HOLD[index] || C.faint, sw: index ? 4 : 1.5, dash: index ? null : "4 6" }),
      text(id("t"), 8, y + 18, title, { size: 16 }), label(id("in"), 14, y + 54, "index latch", { fill: HOLD[index] || C.dim }),
      [[3, 5], [5, 7], [5, 8], s.linked && [5, 9], [5, 11]].map(l => l && line(id(`l${l}`), AT[l[0]][0], y + AT[l[0]][1] + 13, AT[l[1]][0], y + AT[l[1]][1] - 17, { stroke: C.faint, sw: 1.6 })),
      s.cut && line(id("n"), 202, y + 206, 220, y + 206, { stroke: C.lilac, sw: 2, head: true }),
      Object.entries(AT).map(([p, [x, py, w, h]]) => (p !== "9" || s.cut || s.has[9]) && [
        rect(id("p" + p), x - w / 2, y + py - h / 2, w, h, HOLD[has(p)] || C.sheet, { r: 5 }),
        text(id("pt" + p), x, y + py + 5, p === "3" ? "root" : `page ${p}`, { size: 12, anchor: "middle", fill: C.ink }),
      ]),
      s.flag && chip(id("fl"), 160, y + 233, "unfinished", { w: 78, h: 15, size: 11, fill: C.held, ink: C.light }),
      s.g.map((g, n) => g !== null && crab(id("g" + n), ...seat(g), { k: .66, fill: String(g).endsWith("!") ? C.metal : C.violet })),
      s.w !== null && crab(id("w"), ...(s.w === "door" ? [118, y + 14] : seat(s.w, true)), { k: .72, ...AMBER }),
      label(id("wt"), 718, y + 18, `waiting: ${s.g.filter(g => String(g).endsWith("!")).length}`, { size: 13, anchor: "end", fill: s.g.some(g => String(g).endsWith("!")) ? C.yellow : C.dim }),
      label(id("ht"), 440, y + 18, "what the split holds", { size: 13 }),
      ROW.map((p, r) => [
        label(id("h" + p), 502, y + 52 + r * 28, NAME[p] || `page ${p}`, { anchor: "end", fill: s.has[p] ? HOLD[s.has[p]] : C.dim }),
        plan.map((q, n) => rect(id(`c${p}.${n}`), X(n), y + 36 + r * 28, 20, 22, n > i ? C.slot : HOLD[q.has[p]] || C.board, { r: 3, ...(n === i && { stroke: C.violet, sw: 1.5 }) })),
      ]),
    ];
  };
  const says = [
    "Two trees, and the same thing has just happened in both. An insert, the amber crab, has found page 8 full. Three searches arrive. One wants page 7, one page 11, and one a row that is about to move from page 8 to page 9.",
    "Today, the insert starts again with the index latch, exclusively. Everybody else waits outside. In the new way, it takes the index latch shared and goes down the tree like a search.",
    "Today, it now latches everything that it could need: the root, the father, page 8, and both neighbours. In the new way, it holds one page at a time on its way, and so do the others.",
    "Today, it adds page 9, and the father gets the pointer. The searches are still outside. In the new way it has reached page 8, and that is the only page it holds.",
    "Today, the rows move. The index latch is free again, but the root isn't. In the new way the rows move as well. One search wants page 8 and waits, and it keeps the father for that long.",
    "Today, everything is done, and the searches can go in. In the new way, half is done. The split has let go of page 8 and is on its way down again. The search that waited is on page 8 now.",
    "In the new way, that search has gone right and found its row on page 9. The split latches the father exclusively. One more search arrives in both trees.",
    "The split has latched page 8 as well. It adds the pointer and clears the flag. For this moment, the new search has to wait at the root.",
    "Both trees look the same now. The new split needed more steps for itself. But nobody had to wait for more than a page. All steps are drawn with the same length here, so this figure says nothing about time.",
  ];
  story("compare", {
    title: "Two splits side by side", h: 524, hold: 6000,
    alt: "Above, today's split holds the index latch, the root, the father and all leaves around it, and three searches wait. Below, the new split holds one page or two, and the searches pass.",
    steps: says.map(say => ({ say })),
    draw: (_, i) => [half("a", 8, "today", OLD, i), line("mid", 10, 262, 722, 262, { stroke: C.edge, sw: 1 }), half("b", 270, "the new way", NEW, i)],
  });
}

// ------------------------------------------------------------------ 2. try

{
  const TOP = { split: 196, 0: 330, 1: 450 }, OFF = { split: -50, 0: 0, 1: 48 };
  const WANTS = g => g.kind === "scan" ? "scan ->" : g.kind === "back" ? "<- scan" : `${g.kind} ${g.key}`;
  machine("try", {
    title: "You decide who runs", middle: true, h: 402,
    alt: "A tree with a father and its leaves. Buttons move a split forward step by step, and let searches, inserts and scans run in between.",
    setup(m) {
      let t = newSplit("link"), seats = {};
      const place = (who, page) => page && page !== 5 ? [SPOT[page][0] + OFF[who], 172] : [TOP[who], 52];
      function draw(dur = 550) {
        for (const g of t.guests) if (!(g.id in seats)) seats[g.id] = Object.values(seats).includes(0) ? 1 : 0;
        for (const id in seats) if (!t.guests.some(g => g.id === id)) delete seats[id];
        const mine = heldBy(t, "split"), hold = {};
        for (const p in t.hold) hold[p] = t.hold[p].some(h => h.mode === "X") ? "X" : "S";
        const waiting = t.guests.filter(g => g.waits).length;
        const guests = t.guests.map(g => {
          const [x, y] = place(seats[g.id], g.at);
          return { x, y, g, node: [g.id, x, y, heldBy(t, g.id), { fill: g.waits ? C.metal : C.violet, sad: g.sad, from: { x, y: 10, o: 0 } }] };
        });
        const at = mine.length ? Math.max(...mine.filter(p => p !== 9)) : 0;
        m.draw([
          level({ ...BASE, hold, ptrs: t.ptrs, leaves: t.leaves, flag: t.flag, fresh: 35, crabs: [
            t.pc < PLANS[t.order].length && ["split", ...place("split", at), mine, t.wants ? GREY : AMBER], ...guests.map(g => g.node)].filter(Boolean) }),
          guests.map(({ x, y, g }) => text(g.id + ".w", x, y - 29, g.sad ? "wrong!" : WANTS(g), { size: 12, anchor: "middle", fill: g.sad ? C.yellow : C.light })),
          meter("m1", 14, 354, "latches held by the split", mine.length, { size: 22, alert: mine.length > 0 }),
          meter("m2", 262, 354, "others that wait", waiting, { size: 22, alert: waiting > 0 }),
          meter("m3", 448, 354, "right answers", t.right, { size: 22 }),
          meter("m4", 602, 354, "wrong answers", t.wrong, { size: 22, alert: t.wrong > 0 }),
        ], dur);
        m.say(t.said);
        next.disabled = t.busy || t.pc >= PLANS[t.order].length;
        for (const b of comers) b.disabled = t.guests.length > 1;
      }
      const run = async () => { while (tick(t)) { draw(); await m.wait(250); } };
      // With reduced motion the machine stands still, unless it has a job.
      const act = () => { m.display.setAttribute("aria-live", "polite"); draw(); if (calm.matches) m.jobs.push(run); };
      const reset = order => { t = newSplit(order); act(); };
      m.choose(m.group("the order"), [["link", "link first"], ["pointer", "pointer first"]], "link", reset);
      const split = m.group("the split");
      const next = m.instant(split, "next step", () => { t.busy = true; act(); }, "go");
      m.instant(split, "start again", () => reset(t.order));
      const others = m.group("meanwhile");
      const comers = [["search 34", "search", 34], ["search 37", "search", 37], ["insert 40", "insert", 40], ["scan ->", "scan"], ["<- scan", "back"]].map(([s, kind, key]) =>
        m.instant(others, s, () => { if (t.guests.length < 2) arrive(t, kind, key); act(); }));
      m.speed();
      draw(0);
      return async () => { if (tick(t)) { draw(); await m.wait(1000); } else await m.wait(80); };
    },
  });
}

// ----------------------------------------------------------------- 3. copy

const COPIED = { ...BASE.leaves, 9: { rows: ["37 ", "41 "], end: 50, next: 11 } };
tell("copy", "Filling the page first doesn't help",
  "The upper rows are copied to page 9 before the father gets a pointer to it. In between, somebody deletes row 41 on page 8. A search through the new pointer still finds it on page 9.", [
    { say: "Another try with the pointer first. This time, page 9 is filled before anything leads there. So rows 37 and 41 exist twice for a while.", st: { hold: { 8: "X", 9: "X" }, leaves: COPIED, crabs: [["a", 262, 172, [8], AMBER]] } },
    { say: "The split lets go of page 8 and goes for the father. Somebody else is faster, gets to page 8, and deletes row 41 there. This is still the right page, as far as anyone can tell.", st: { hold: { 8: "X" }, leaves: { ...COPIED, 8: { rows: [30, 34, 37], end: 50, next: 11 } }, crabs: [["a", 330, 40, [], AMBER], ["b", 262, 172, [8], { carry: "no 41" }]] } },
    { say: "Now the father gets its pointer to page 9. The copy there is older than the delete.", st: { hold: { 5: "X" }, ptrs: POINTED, see: 9, crabs: [["a", 330, 40, [5], AMBER]] } },
    { say: "A search for row 41 follows the new pointer and finds a row that has been deleted. In the same way, an update on page 8 would be lost.", st: { hold: { 9: "S" }, see: null, lit: "41 ", crabs: [["s", 448, 172, [9], { carry: "41?", sad: true }]] } },
  ]);

// ---------------------------------------------------------------- 4. twice

const FIVE = { 5: SPOT[5], 7: [74, 256, 132], 8: [220, 256, 132], 10: [366, 256, 132], 9: [512, 256, 132], 11: [658, 256, 132] };
const TWICE = { 7: BASE.leaves[7], 8: { rows: [30, 32, 34, 35], end: 37, next: 9 }, 9: CUT[9], 11: BASE.leaves[11] };
const THRICE = { ...TWICE, 8: { rows: [30, 32, 33], end: 34, next: 10 }, 10: { rows: [34, 35], end: 37, next: 9 } };
tell("twice", "Two splits of the same page",
  "Page 8 is split again before the father knows page 9. The new page 10 takes over the flag for page 9, and page 8 gets one for page 10. Two threads finish the two splits, each by its key.", [
    { say: "The first split has cut page 8 at 37 and let go. The father doesn't know page 9 yet. Meanwhile, others have filled page 8 again.", st: { spots: FIVE, leaves: TWICE, flag: 8, crabs: [["a", 250, 40, [], { ...AMBER, carry: "37" }]] } },
    { say: "Somebody inserts row 33 and has to split page 8 a second time. The upper rows go to a new page 10. What was right of page 8 is now right of page 10, so page 10 takes over the link to page 9, and the flag with it.", st: { hold: { 8: "X", 10: "X" }, leaves: { ...THRICE, 8: { rows: [30, 32], end: 37, next: 9 } }, flag: [8, 10], crabs: [["a", 250, 40, [], { ...AMBER, carry: "37" }], ["b", 220, 172, [8], { ...AMBER, carry: "33" }]] } },
    { say: "Page 8 gets the limit 34, the link to page 10, and a flag of its own. Both flags are right: neither page 10 nor page 9 has a pointer from the father.", st: { leaves: THRICE, fresh: 33 } },
    { say: "The first thread comes back for its key, 37. It latches the father and goes down to page 8. The limit there is 34, so this isn't the page that ends at 37.", st: { hold: { 5: "X", 8: "X" }, fresh: null, see: 8, look: 8, crabs: [["a", 220, 162, [5, 8], { ...AMBER, carry: "37" }]] } },
    { say: "It goes right. Page 10 ends at 37 and has the flag. Had the thread remembered page 8 instead of the key, it would have cleared the wrong flag.", st: { hold: { 5: "X", 10: "X" }, see: null, look: 10, crabs: [["a", 366, 162, [5, 10], { ...AMBER, carry: "37" }]] } },
    { say: "The father gets the pointer to page 9, and the flag of page 10 is cleared. The one on page 8 stays, because page 10 still has no pointer.", st: { ptrs: POINTED, see: 9, look: null, flag: 8, crabs: [["a", 366, 162, [5, 10], AMBER]] } },
    { say: "The second thread does the same for its key, 34. It finds page 8, and the father gets the pointer to page 10. The two could have come in the other order as well.", st: { hold: { 5: "X", 8: "X" }, ptrs: [[1, 7], [30, 8], [34, 10], [37, 9], [50, 11]], see: 10, flag: null, crabs: [["b", 220, 162, [5, 8], AMBER]] } },
    { say: "Every page has its pointer, and no flag is left.", st: { hold: {}, see: null, crabs: [] } },
  ]);

// --------------------------------------------------------------- 5. circle

tell("circle", "Upwards, and they wait forever",
  "A split that keeps page 8 and reaches for the father meets a search that keeps the father and wants page 8. Neither can go on. The new split lets go of page 8 first.", [
    { say: "Suppose the split kept page 8 and went straight up to the father. Meanwhile, a search has latched the father and read the pointer to page 8.", st: { hold: { 5: "S", 8: "X" }, leaves: CUT, flag: 8, see: 8, crabs: [["a", 230, 172, [8], AMBER], ["s", 330, 40, [5], { carry: "37?" }]] } },
    { say: "The search needs page 8 before it may let go of the father. The split needs the father before it lets go of page 8. Both wait, and neither will ever stop.", st: { crabs: [["a", 230, 172, [8], { ...GREY, sad: true, carry: "page 5?" }], ["s", 330, 40, [5], { ...GREY, sad: true, carry: "page 8?" }]] } },
    { say: "Now the real split. After step one it lets go of page 8, and only then does it go for the father, from the top. So the search gets page 8.", st: { hold: { 8: "S" }, see: null, crabs: [["a", 230, 40, [], AMBER], ["s", 290, 172, [8], { carry: "37?" }]] } },
    { say: "The split latches the father. If it wants page 8 too soon, it waits for the search, and the search goes on to the right. Nobody who stands further down or further right ever waits for the father.", st: { hold: { 5: "X", 9: "S" }, crabs: [["a", 230, 40, [5], AMBER], ["s", 448, 172, [9], { carry: "37!" }]] } },
  ]);
