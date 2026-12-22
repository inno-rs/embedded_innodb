"use strict";

(() => {
  const page = (id, x, y, no, val, o = {}) => [
    rect(id, x, y, 104, 74, o.dirty ? C.dirty : C.paper, { stroke: o.latch ? C.lock : C.stage, sw: o.latch ? 6 : 0, ...(o.from && { from: o.from }) }),
    text(id + "n", x + 10, y + 24, `Page ${no}`, { fill: C.ink, size: 17, ...(o.from && { from: { x: o.from.x + 10, y: o.from.y + 24 } }) }),
    text(id + "v", x + 10, y + 56, val, { fill: C.ink, size: 21, weight: 800, ...(o.from && { from: { x: o.from.x + 10, y: o.from.y + 56 } }) }),
  ];
  const REC = [["page 7", 0], ["page 12", 1], ["end", 2]];
  story("mtr", {
    title: "One change, from memory to disk",
    alt: "A mini-transaction changes two pages, appends its records to the log buffer, and the log and then the pages are written to disk.",
    h: 440,
    steps: [
      { say: "A row moves from page 7 to page 12. Both pages must change or neither, so the engine starts a mini-transaction.", st: { v: 0 } },
      { say: "It takes an exclusive latch on each page. Nobody else can read or change them for now.", st: { latch: 1 } },
      { say: "It changes the pages in memory, and describes each change in a log of its own that no one else sees yet.", st: { v: 1, dirty: 1, log: "own" } },
      { say: "The mini-transaction commits. Its records are copied to the shared log buffer in one piece, ending with a marker. They take up positions 8400 to 8520.", st: { log: "buf" } },
      { say: "The pages join the flush list, sorted by the oldest change that isn't on disk yet. The latches are still held, which keeps that list in order.", st: { flush: 1 } },
      { say: "Now the latches go. The whole thing took no disk access at all.", st: { latch: 0 } },
      { say: "The user's transaction commits, and this is the one thing that waits for the disk: the log is written up to 8520. The commit is now safe, although both pages on disk are out of date.", st: { log: "file" } },
      { say: "Later, page 7 is written. The rule is checked first: the log must be on disk up to the page's newest change. It is. A copy goes to the doublewrite area, in case the power fails halfway.", st: { dw: 1 } },
      { say: "Then the page goes to its own place in the data file.", st: { dw: 0, d7: 1 } },
      { say: "Page 12 follows. No dirty page needs the log before 8520 any more, so the checkpoint moves there and the space can be used again.", st: { d12: 1, ck: 1 } },
    ],
    draw(s) {
      const rx = i => s.log === "own" ? 42 + i * 72 : s.log === "buf" ? 330 + i * 84 : 42 + i * 84;
      const ry = s.log === "own" ? 122 : s.log === "buf" ? 196 : 326;
      return [
        rect("mem", 20, 14, 920, 236, C.deep, { r: 5 }),
        rect("dsk", 20, 264, 920, 164, "#ffffff", { o: .13, r: 5 }),
        text("mt", 40, 42, "Memory", { size: 19, weight: 750 }), text("dt", 40, 414, "Disk", { size: 19, weight: 750 }),
        !["buf", "file"].includes(s.log) && [rect("mtr", 34, 60, 250, 118, C.stage, { r: 5, stroke: C.quiet, sw: 2 }),
          text("mtrt", 46, 86, "Mini-transaction", { size: 17 }), text("mtr2", 46, 110, s.log === "own" ? "its own log" : "no changes yet", { size: 15, fill: C.quiet })],
        page("p7", 330, 40, 7, s.v ? "1 row" : "2 rows", { dirty: s.dirty && !s.d7, latch: s.latch }),
        page("p12", 456, 40, 12, s.v ? "2 rows" : "1 row", { dirty: s.dirty && !s.d12, latch: s.latch }),
        text("bt", 330, 184, "Log buffer", { size: 16, fill: C.quiet }),
        rect("b", 326, 192, 590, 42, C.stage, { r: 4 }),
        text("ft", 610, 42, "Flush list", { size: 16, fill: C.quiet }),
        !s.d7 && s.flush && box("f7", 610, 52, 150, 28, C.dirty, "7, since 8400", { size: 15, from: { x: 330, y: 60 } }),
        !s.d12 && s.flush && box("f12", 610, s.d7 ? 52 : 84, 150, 28, C.dirty, "12, since 8400", { size: 15, from: { x: 456, y: 60 } }),
        text("lt", 40, 292, "Log file", { size: 16, fill: C.quiet }),
        rect("lf", 36, 320, 330, 44, C.stage, { r: 4 }),
        text("ck", 362, 292, `checkpoint at ${s.ck ? 8520 : 8400}`, { size: 15, anchor: "end", fill: s.ck ? C.paper : C.quiet }),
        text("dwt", 410, 292, "Doublewrite", { size: 16, fill: C.quiet }),
        rect("dwa", 406, 306, 120, 90, C.stage, { r: 4 }),
        s.dw && page("dw7", 414, 314, 7, "1 row", { dirty: 1, from: { x: 330, y: 40 } }),
        text("dft", 600, 292, "Data file", { size: 16, fill: C.quiet }),
        page("q7", 600, 314, 7, s.d7 ? "1 row" : "2 rows"),
        page("q12", 730, 314, 12, s.d12 ? "2 rows" : "1 row"),
        s.log && REC.map(([label, i]) => box("rec" + i, rx(i), ry, s.log === "own" ? 66 : 78, 32, C.redo, label,
          { size: 15, o: s.log === "own" && i === 2 ? 0 : s.ck ? .35 : 1, delay: i * 90 })),
        ["buf", "file"].includes(s.log) && text("lsn", s.log === "buf" ? 596 : 296, ry + 21, "to 8520", { size: 14, mono: 1, weight: 500 }),
      ];
    },
  });
})();

// The log files as a ring.
sim("ring", {
  title: "The log goes round",
  alt: "The redo log as a ring. The write position moves forward; the checkpoint follows as pages are flushed.",
  h: 372,
  setup(s) {
    const CX = 200, CY = 186, R = 130, SIZE = 1000, STEP = 90, LIMIT = 860;
    let lsn, dirty;  // dirty: page -> oldest change, in flush order
    const reset = () => { lsn = 120; dirty = new Map([[4, 40]]); };
    const ck = () => Math.min(lsn, ...dirty.values());
    const sorted = () => [...dirty].sort((a, b) => a[1] - b[1]);
    function nodes(hit) {
      const a = ck() / SIZE, b = lsn / SIZE, age = lsn - ck();
      const pt = (q, r) => [CX + r * Math.sin(q * 2 * Math.PI), CY - r * Math.cos(q * 2 * Math.PI)];
      const [wx, wy] = pt(b, R + 44), [cx, cy] = pt(a, R - 40);
      return [
        arc("bg", CX, CY, R, 0, .9999, C.deep, 38), arc("live", CX, CY, R, a, b, C.redo, 38),
        text("w", wx, wy + 6, "write", { size: 17, anchor: "middle" }), text("c", cx, cy + 6, "checkpoint", { size: 15, anchor: "middle", fill: C.quiet }),
        text("age", CX, CY + 2, `${Math.round(age / SIZE * 100)}%`, { size: 36, weight: 800, anchor: "middle", fill: age > 700 ? C.dirty : C.paper }),
        text("aget", CX, CY + 26, "still needed", { size: 16, anchor: "middle", fill: C.quiet }),
        text("h", 480, 44, "Dirty pages, oldest change first", { size: 18 }),
        sorted().map(([p, o], i) => {
          const x = 480 + (i % 2) * 220, y = 62 + (i >> 1) * 60;
          return [rect("p" + p, x, y, 200, 48, C.dirty, { stroke: hit === p ? C.paper : C.stage, sw: hit === p ? 5 : 0, from: { x: 480, y: 340, o: 0 } }),
            text("pt" + p, x + 12, y + 31, `Page ${p}`, { fill: C.ink, size: 19 }),
            text("po" + p, x + 188, y + 31, `since ${o}`, { fill: C.ink, size: 15, anchor: "end", mono: 1, weight: 500 })];
        }),
        !dirty.size && text("none", 480, 92, "None. All of the log can be reused.", { size: 18, fill: C.quiet }),
      ];
    }
    function flush() {
      const [p] = sorted()[0]; dirty.delete(p); return p;
    }
    s.button("Change a page", async () => {
      const start = lsn;
      while (dirty.size && lsn + STEP - ck() > LIMIT) {
        s.say("The log is nearly full, so the writer has to wait while the oldest dirty page is written.");
        s.draw(nodes(sorted()[0][0]), 400); await s.wait(1300);
        flush(); s.draw(nodes()); await s.wait(700);
      }
      const p = 1 + Math.floor(Math.random() * 8), again = dirty.has(p);
      lsn += STEP;
      if (!again) dirty.set(p, start);
      s.draw(nodes(p));
      s.say(again ? `Page ${p} changed again. It was dirty already, so it keeps its place in the list: its oldest unwritten change is still at ${dirty.get(p)}.`
        : `Page ${p} changed at ${start}. The page can wait in memory, but this part of the log has to stay until the page is written.`);
      await s.wait(350);
    }, { cls: "hot" });
    s.button("Write the oldest dirty page", async () => {
      const before = ck(), p = flush();
      s.draw(nodes());
      s.say(ck() > before ? `Page ${p} is on disk, and the checkpoint moves from ${before} to ${ck()}.` : `Page ${p} is on disk, but another page needs the log from the same position.`);
      await s.wait(300);
    }, { when: () => dirty.size > 0 });
    s.button("Start again", async () => { reset(); s.draw(nodes()); s.say("The pink part describes changes that aren't in the data file yet."); }, { cls: "plain" });
    reset(); s.draw(nodes(), 0);
    s.say("The pink part describes changes that aren't in the data file yet.");
  },
});
