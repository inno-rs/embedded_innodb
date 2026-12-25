// Chapter 5.4: pointer swizzling, by the rules of LeanStore.
"use strict";

story("swizzle", {
  title: "A parent that knows where its children are",
  alt: "A parent page with four references. A reference is a page number, or a pointer drawn as a line to a frame. Children are read in and evicted, and the references change with them.",
  h: 440,
  steps: [
    { say: "A page of the tree has four children. Pages 3 and 8 are in memory, 5 and 6 are only on the disk. In an ordinary pool the parent holds four page numbers.", st: { mem: { 3: 1, 8: 3 }, ptr: [] } },
    { say: "With swizzling, the two children in memory are no longer named by their numbers. The parent holds pointers to their frames.", st: { ptr: [3, 8] } },
    { say: "Someone is looking for a row in page 8. One look says that the reference is a pointer, and the processor follows it. There is no table and no search.", st: { go: 8 } },
    { say: "Now a row in page 5. This reference is still a number, so the page is read from the disk.", st: { go: 5, mem: { 3: 1, 8: 3, 5: 2 } } },
    { say: "The number in the parent becomes a pointer. The next visitor gets there directly.", st: { ptr: [3, 8, 5] } },
    { say: "Then page 8 has to be evicted. Its frame can't be reused while the parent still points to it. So the parent is latched, and the number is put back first.", st: { go: null, ptr: [3, 5], latch: true, undo: 8 } },
    { say: "Only now may page 8 leave. And the parent itself has to stay as long as it holds a pointer, because a pointer on the disk would mean nothing after a restart.", st: { mem: { 3: 1, 5: 2 }, latch: false, undo: null } },
    { say: "InnoDB's leaves also point to their neighbours. Now two places refer to page 5. An eviction would have to find both and change them at the same moment. That is why such designs avoid a second reference.", st: { link: true } },
  ],
  draw(s) {
    const kids = [3, 5, 8, 6], RX = i => 166 + i * 134, FX = f => 142 + (f - 1) * 150, PY = 104, FY = 300;
    return [
      label("lp", 86, 34, "the parent page"),
      rect("parent", 86, 46, 560, 100, C.sheet, { r: 6, stroke: s.latch ? C.yellow : C.sheet, sw: s.latch ? 5 : 1 }),
      s.latch && padlock("latch", 664, 96, { k: 1.4 }),
      kids.map((p, i) => {
        const ptr = s.ptr.includes(p), on = s.go === p || s.undo === p;
        return [
          rect("r" + p, RX(i) - 56, PY - 36, 112, 56, on ? C.yellow : ptr ? C.lilac : C.sheet, { r: 5, stroke: C.old, sw: 1.5 }),
          text("rt" + p, RX(i), PY - 2, ptr ? "pointer" : `page ${p}`, { size: 16, anchor: "middle", fill: C.ink }),
          ptr && line("l" + p, RX(i), PY + 22, FX(s.mem[p]), FY - 46, { stroke: s.go === p ? C.yellow : C.violet, sw: s.go === p ? 4 : 3, head: true, from: { x2: RX(i), y2: PY + 22, o: 1 } }),
        ];
      }),
      memory("ram", 60, 228, 612, 136),
      [1, 2, 3, 4].map(f => sheet("g" + f, FX(f), FY - 4, { w: 84, h: 82, state: "ghost" })),
      Object.entries(s.mem).map(([p, f]) => sheet("p" + p, FX(f), FY - 4, { w: 84, h: 82, main: p, size: 30, lit: s.go === +p, from: { y: 490, o: 1 }, to: { y: 490 } })),
      s.link && [
        line("nb", FX(1) + 44, FY - 14, FX(2) - 46, FY - 14, { stroke: C.yellow, sw: 3.5, head: true, from: { x2: FX(1) + 44 } }),
        text("nq", FX(1) + 75, FY - 26, "5", { size: 16, anchor: "middle", fill: C.yellow }),
      ],
      label("ld", 60, 412, "only on the disk:"),
      kids.filter(p => !(p in s.mem)).map((p, i) => chip("d" + p, 232 + i * 74, 408, `page ${p}`, { w: 66, h: 30, size: 13, fill: C.lilac })),
    ];
  },
});
