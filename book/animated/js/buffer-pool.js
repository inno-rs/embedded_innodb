"use strict";

// One page, three readers and writers.
story("access", {
  title: "Three transactions want page 7",
  alt: "A page table and six frames. Page 7 is read into a free frame, used by three transactions at once, changed and released.",
  h: 330,
  steps: [
    { say: "The pool is a row of frames, each big enough for one page. The page table says which frame has which page. Two frames are free.", st: { fix: 0 } },
    { say: "Transaction A asks for page 7. The page table has no entry for it, so it has to be read.", st: { a: "looks for 7", miss: 1 } },
    { say: "A free frame is taken, and it goes into the page table before the read starts. Anyone else who wants page 7 now waits for this read instead of starting another.", st: { miss: 0, seven: "loading", a: "reading" } },
    { say: "The page has arrived. A holds a fix, which keeps the page in this frame, and a shared latch, which keeps its contents from changing.", st: { seven: "in", fix: 1, latch: "shared", a: "reads" } },
    { say: "B wants page 7 too. The page table finds it at once, and shared latches don't exclude each other.", st: { fix: 2, b: "reads" } },
    { say: "C wants to change it. C gets its fix right away, but the exclusive latch has to wait until A and B are done reading.", st: { fix: 3, c: "waits to change it" } },
    { say: "A and B let go, C gets the latch and changes the page. The page is now dirty: memory is ahead of the disk.", st: { fix: 1, latch: "exclusive", a: "", b: "", c: "changes it", dirty: 1 } },
    { say: "C lets go as well. Nobody holds page 7, so its frame may be reused, but only after the page has been written to disk.", st: { fix: 0, latch: "", c: "" } },
  ],
  draw(s) {
    const X = i => 300 + i * 108, held = [3, 12, 31, 40];
    const frame = [0, 1, 3, 5], F7 = 2;
    const who = [["a", "A"], ["b", "B"], ["c", "C"]];
    return [
      text("ht", 24, 40, "Page table", { size: 19 }),
      text("ft", X(0), 40, "Frames", { size: 19 }),
      held.map((p, i) => text("h" + p, 24, 76 + i * 28, `page ${p} is in frame ${frame[i] + 1}`, { size: 17, fill: C.quiet })),
      s.miss && text("h7m", 24, 76 + 4 * 28, "page 7 is not here", { size: 17, fill: C.dirty }),
      s.seven && text("h7", 24, 76 + 4 * 28, "page 7 is in frame 3", { size: 17, weight: 750 }),
      Array.from({ length: 6 }, (_, i) => [
        rect("fr" + i, X(i), 56, 98, 84, C.deep, { stroke: C.faint, sw: 2, dash: frame.includes(i) || (i === F7 && s.seven) ? "" : "5 5" }),
        text("fn" + i, X(i) + 49, 160, i + 1, { size: 15, anchor: "middle", fill: C.quiet }),
      ]),
      held.map((p, i) => box("p" + p, X(frame[i]) + 6, 62, 86, 72, C.clean, p, { size: 24 })),
      s.seven && box("p7", X(F7) + 6, 62, 86, 72, s.dirty ? C.dirty : C.paper, "7",
        { size: 28, o: s.seven === "loading" ? .35 : 1, stroke: s.latch ? C.lock : C.stage, sw: s.latch ? 5 : 0, from: { y: 250 } }),
      !s.seven && text("free1", X(F7) + 49, 104, "free", { size: 16, anchor: "middle", fill: C.quiet }),
      text("free2", X(4) + 49, 104, "free", { size: 16, anchor: "middle", fill: C.quiet }),
      s.seven === "in" && text("st", X(F7), 192, s.fix ? `Fixed ${s.fix === 1 ? "once" : s.fix + " times"}, ${s.latch} latch` : "Not fixed, no latch", { size: 18 }),
      who.map(([k, name], i) => s[k] && [
        box("w" + k, X(i * 2), 262, 34, 34, C.paper, name, { size: 19 }),
        text("wt" + k, X(i * 2) + 44, 285, s[k], { size: 18 }),
        s.seven === "in" && arrow("wa" + k, X(i * 2) + 17, 256, X(F7) + 30 + i * 18, 204,
          { stroke: C.quiet, dash: s[k].startsWith("waits") ? "5 6" : "" }),
      ]),
    ];
  },
});

sim("lru", {
  title: "Run a scan through a busy buffer pool",
  alt: "A list of 24 frames in two parts, young and old. New pages enter at the head of the old part and leave at the tail.",
  h: 282,
  setup(s) {
    const LEN = 24, OLD = 9, YOUNG = LEN - OLD, W = 38, X = i => 25 + i * W, Y = 124, HOT = 8;
    const SCAN = "#8f9bff";
    // As in buf_page_peek_if_too_old: a page used near the head stays
    // where it is. The window is a quarter of the young share of the pool.
    const WINDOW = Math.floor(YOUNG / 4);
    const START = "Pages 1 to 8 are the working set, in constant use. The rest of the pool holds pages nobody has asked for lately.";
    let list, clock, recency = false, scanNo = 0;
    const reset = () => {
      clock = 100;
      list = Array.from({ length: LEN }, (_, i) => i < HOT
        ? { id: "H" + (i + 1), hot: i + 1, clock, at: 1 }
        : { id: "x" + i, clock: 0, at: 1 });
    };
    const hotIn = () => list.filter(p => p.hot).length;

    function nodes() {
      const n = hotIn();
      const key = (id, x, fill, label) => [rect("k" + id, x, 27, 16, 16, fill, { r: 2 }), text("kt" + id, x + 24, 41, label, { size: 16, fill: C.quiet })];
      return [
        rect("zy", X(0) - 5, Y - 14, YOUNG * W - 1, 76, C.deep, { r: 5 }),
        rect("zo", X(YOUNG) - 2, Y - 14, OLD * W + 1, 76, C.deep, { r: 5, o: .55 }),
        text("ty", X(0) - 5, Y - 26, "Young: about 5/8 of the list", { size: 18 }),
        text("to", X(YOUNG), Y - 26, "Old: about 3/8", { size: 18 }),
        text("tail", X(LEN) - 4, Y + 114, "evicted from this end", { size: 15, anchor: "end", fill: C.quiet }),
        arrow("out", X(LEN) - 22, Y + 70, X(LEN) - 22, Y + 96),
        arrow("mid", X(YOUNG) + 16, Y + 116, X(YOUNG) + 16, Y + 70),
        text("midt", X(YOUNG) + 28, Y + 114, "new pages enter here", { size: 15, fill: C.quiet }),
        text("k1", 20, 42, "Working set in memory", { size: 18, fill: C.quiet }),
        text("k2", 190, 43, `${n} of ${HOT} pages`, { size: 26, weight: 800, fill: n < HOT ? C.dirty : C.paper }),
        key("h", 560, C.paper, "working set"), key("s", 680, SCAN, "read by the scan"), key("x", 830, C.faint, "other pages"),
        list.map((p, i) => box("p" + p.id, X(i), Y, W - 6, 48, p.hot ? C.paper : p.scan ? SCAN : C.faint, p.hot || "",
          { size: 19, from: { y: Y + 100, x: X(YOUNG) }, to: { y: Y + 80 }, lift: p.up ? 56 : 0 })),
      ];
    }
    /** One page access, with the rules of the hash pool (and of 1.0.6). */
    function access(page) {
      list.forEach(p => { p.up = false; });
      let i = list.findIndex(p => p.id === page.id);
      const hit = i >= 0;
      if (!hit) {
        list.pop(); clock++;
        i = YOUNG;
        list.splice(i, 0, { ...page, clock: 0, at: 0 });
      }
      const p = list[i], now = Date.now();
      const move = recency && i >= YOUNG
        ? p.at > 0 && now - p.at >= 1000
        : clock > p.clock + WINDOW;
      if (move) { list.splice(i, 1); p.clock = clock; p.up = true; list.unshift(p); }
      else p.at ||= now;
      return hit;
    }

    s.button("Scan a big table", async () => {
      const n = 32, before = hotIn();
      s.say(`A query reads ${n} pages, each of them once.`);
      for (let k = 0; k < n; k++) {
        access({ id: "s" + scanNo++, scan: true });
        s.draw(nodes(), 210);
        await s.wait(180);
      }
      const lost = before - hotIn();
      s.say(before === 0 ? "None of the working set was in memory to begin with. Use it a few times first, then scan again."
        : lost === 0 ? "The scan used only the old part. Its pages came in at the midpoint and left at the tail, and the working set wasn't touched."
        : recency ? `The scan pushed out ${lost} working-set page${lost > 1 ? "s" : ""}. They were still in the old part, because they hadn't been used again a second after they were read.`
        : `The scan pushed out ${lost} of the ${before} working-set pages. Every page it read counted as used and went straight to the head of the list.`);
    }, { cls: "hot" });
    s.button("Use the working set", async () => {
      let hits = 0;
      for (let k = 1; k <= HOT; k++) {
        if (access({ id: "H" + k, hot: k })) hits++;
        s.draw(nodes(), 210);
        await s.wait(180);
      }
      const young = list.slice(0, YOUNG).filter(p => p.hot).length;
      s.say((hits === HOT ? `All ${HOT} pages were already in memory.` : `${HOT - hits} of ${HOT} pages had to be read from disk again.`)
        + (young < HOT ? " Some are still in the old part. Use them once more to move them up." : ""));
    });
    s.toggle("Set lru_block_access_recency to 1000 ms", recency, on => {
      recency = on;
      s.say(on ? "Now a page in the old part moves up only if it is used again at least a second after its first use."
        : "This is the default, 0. A page in the old part can move up on its very first use.");
    });
    s.button("Start again", async () => { reset(); s.draw(nodes()); s.say(START); }, { cls: "plain" });
    reset();
    s.draw(nodes(), 0);
    s.say(START);
  },
});
