// "Room in the log": writers that reserve their part of the ring, or only look.
"use strict";

// The ring is a log of two files of 1 MB, in pieces of 64 KB. The limits are
// those of the engine: a tenth and 128 KB stay free, and 1.0.6 keeps room for
// ten writers on top of that.
machine("room", {
  title: "Many writers, one ring",
  alt: "The log as a ring. The part that recovery needs is violet, and the part that is reserved is outlined in yellow. On the right, writers wait outside or hold latches, and changed pages go to the data file.",
  h: 440,
  setup(m) {
    const CX = 190, CY = 206, R = 128, SIZE = 32, FREE = 28.8, END = FREE - 2, LOOK = (FREE - 12) * .9;
    const COLS = 10, SX = k => 424 + (k % COLS) * 30, SY = k => (k / COLS | 0) * 25, OUT = 46, IN = 184;
    let reserve = true, slow = false, n = 8;
    let lsn, pages, ws, queue, wrote, landed, beat, turn, broken;

    const make = i => ({ id: i, at: "out", needs: 1 });
    const reset = () => {
      lsn = 40; pages = [36, 37, 38, 39]; queue = []; wrote = false; landed = null; beat = 0; turn = 0; broken = false;
      ws = Array.from({ length: n }, (_, i) => make(i));
    };
    const ck = () => pages[0] ?? lsn;
    const age = () => lsn - ck();
    const inside = () => ws.filter(w => w.at === "in");
    const reserved = () => reserve ? inside().reduce((sum, w) => sum + w.needs, 0) : 0;
    const passes = w => reserve ? age() + reserved() + w.needs <= END : age() < LOOK;
    const mb = pieces => (pieces / 16).toFixed(1) + " MB";

    // Lets in whoever has room, in the order in which they came.
    function admit() {
      while (queue.length && passes(queue[0])) queue.shift().at = "in";
    }
    // The page with the oldest change goes to the data file.
    function flush(count) {
      landed = null;
      for (let i = 0; i < count && pages.length > 1; i++) landed = pages.shift();
    }

    const angle = a => a / SIZE;
    function draw(dur = 450) {
      const over = Math.max(0, lsn - ck() - SIZE), res = reserved(), limit = ck() + (reserve ? END : LOOK);
      const spot = (a, r = R) => { const q = (angle(a) - .25) * 2 * Math.PI; return [CX + r * Math.cos(q), CY + r * Math.sin(q)]; };
      const [tx, ty] = spot(lsn), [fx, fy] = spot(ck());
      m.draw([
        circle("track", CX, CY, R, null, { stroke: C.slot, sw: 42 }),
        arc("need", CX, CY, R, angle(ck()), angle(lsn), C.violet, 38),
        arc("res", CX, CY, R, angle(lsn), angle(lsn + res), C.yellow, 38, { o: .4 }),
        // Old log that recovery still needs, and that is written over.
        arc("lost", CX, CY, R, angle(ck()), angle(ck() + over), C.yellow, 38),
        Array.from({ length: 16 }, (_, i) => group("tick" + i, CX, CY, [line("tick.l" + i, 0, -R - 19, 0, -R + 19, { stroke: C.well, sw: 1 })], { rot: i * 22.5 })),
        group("end", CX, CY, [line("end.l", 0, -R - 27, 0, -R + 27, { stroke: C.yellow, sw: 3, dash: "5 6" })], { rot: angle(limit) * 360 }),
        group("ck", CX, CY, [
          line("ck.l", 0, -R - 25, 0, -R + 25, { stroke: C.light, sw: 3 }),
          shape("ck.f", 0, -R + 27, "M0 0L8 13H-8Z", C.light),
        ], { rot: angle(ck()) * 360 }),
        light("tip", tx, ty, wrote),
        text("pc", CX, CY - 4, mb(age()), { size: 30, anchor: "middle", fill: over ? C.yellow : C.light }),
        label("pct", CX, CY + 18, over ? "needed, of 2.0 MB" : "needed by recovery", { anchor: "middle" }),
        text("rv", CX, CY + 44, reserve ? mb(res) : over ? "overrun" : "", { size: 18, anchor: "middle", fill: C.yellow }),
        label("rl", CX, CY + 61, reserve ? "reserved" : "", { anchor: "middle" }),

        shape("k1", 26, 397, "M0 0L6 10H-6Z", C.light), label("k1t", 40, 407, "last checkpoint"),
        circle("k2", 176, 402, 5, C.sheet), label("k2t", 188, 407, "end of the log"),
        line("k3", 26, 416, 26, 432, { stroke: C.yellow, sw: 3, dash: "4 5" }),
        label("k3t", 40, 429, reserve ? "no reservation beyond this" : "who looks before this may pass"),

        label("ol", 410, 22, queue.length ? `${queue.length} waiting for room, without latches` : "nobody is waiting for room", { fill: C.dim }),
        rect("ob", 404, 30, 314, 108, C.slot, { r: 8 }),
        label("il", 410, 160, reserve ? "with room of their own, and with latches" : "have looked, and wait for their latches"),
        rect("ib", 404, 168, 314, 108, C.board, { r: 8, stroke: C.edge, sw: 2 }),
        ws.map((w, i) => circle("w" + w.id, SX(i), (w.at === "in" ? IN : OUT) + SY(i), w.needs > 1 ? 12 : 8,
          w.at === "in" ? C.yellow : queue.includes(w) ? C.dim : C.edge, { from: { x: 700 } })),
        label("dl", 410, 304, slow ? "data file, on a slow disk" : "data file"),
        shelf("file", 404, 314, 314, 100, { at: 440 + beat % 7 * 40, on: landed !== null }),
        Array.from({ length: 7 }, (_, i) => rect("pg" + i, 425 + i * 40, 336, 30, 42, landed !== null && beat % 7 === i ? C.sheet : C.edge, { r: 3 })),
        landed !== null && sheet("fall" + beat, 440 + beat % 7 * 40, 357, { w: 34, h: 44, state: "new", o: 0, from: { x: fx, y: fy, k: .5, o: 1 }, dur: 420 }),
      ], dur);
    }
    async function tick(dur) {
      beat++;
      flush(slow ? beat % 2 : 2);
      admit();
      draw(dur); await m.wait(dur);
    }

    async function write(w) {
      const size = w.needs > 1 ? w.needs - 1 : .6 + Math.random() * .4;
      pages.push(lsn); lsn += size;
      w.at = "out"; w.needs = 1;
    }
    async function overrun() {
      broken = true; draw(500);
      m.say(`All of them had seen enough room. Now recovery needs ${(age() / 16).toFixed(2)} MB of log, and the ring has only 2. The yellow part is written over. If the power fails now, recovery can't begin at the checkpoint.`);
      await m.wait(6500);
      reset(); draw(500); await m.wait(900);
    }
    // One round: the writers come, get their latches one after the other,
    // and write.
    async function step() {
      for (const w of ws) if (w.at === "out" && !queue.includes(w)) queue.push(w);
      admit();
      wrote = false; draw(500);
      const waiting = queue.length, some = inside().length;
      m.say(reserve
        ? waiting ? `${some} have reserved room. ${waiting} found none, so they wait outside, and help to write the oldest pages.`
          : `${some} writers reserve 64 KB each, before they take their first latch.`
        : some ? `${some} writers look: is there enough room? There is. Each of them goes on, and nobody knows of the others.`
          : "The log is rather full, so everybody waits for the flusher.");
      await m.wait(1300);
      await tick(450);
      const go = inside(), at_once = Math.max(1, Math.ceil(go.length / 5));
      while (go.length) {
        go.splice(0, at_once).forEach(write);
        wrote = true;
        if (lsn - ck() > SIZE) return overrun();
        if (go.length + at_once >= some) m.say(reserve ? "They write what they need, and give the rest of their room back."
          : "Now the latches are free, and all of them write.");
        await tick(450);
      }
      wrote = false;
      for (let i = 0; i < 3; i++) if (reserve ? queue.length : age() > LOOK) await tick(400);
      landed = null;
    }

    // One writer stores a large value: its room is needed in one piece.
    async function large(pieces, name) {
      wrote = false;
      if (reserve && pieces + 1 > END) {
        m.say(`${name} and its row need more room than the ring has even when it is empty. Before the steps, the statement got DB_TOO_BIG_RECORD at once, and not a byte was written.`);
        draw(); return m.wait(5200);
      }
      const w = ws[0];
      queue = queue.filter(q => q !== w);
      w.at = "out"; w.needs = pieces + 1; queue.unshift(w);
      m.say(reserve ? `One writer wants to store ${name}. It needs room for all of it before it begins, and those behind it wait too.`
        : `One writer wants to store ${name}. It looks once, and begins.`);
      draw(); await m.wait(2200);
      while (w.at === "out") await tick(500);
      m.say(reserve ? "Now there is room for the whole value. Its row stays latched until the end, so the checkpoint can't pass it."
        : "Its row stays latched until the end, so the checkpoint can't pass it.");
      draw(); await m.wait(2200);
      // The others that are inside write first. Then only this value does.
      for (const o of inside()) if (o !== w) write(o);
      if (lsn - ck() > SIZE) return overrun();
      const first = lsn;
      pages.push(first);
      for (let i = 0; i < pieces; i++) {
        lsn += 1; w.needs -= 1; wrote = true;
        // Pages with older changes can be written, but not this row's page.
        pages = pages.filter(p => p <= first);
        beat++; flush(1); draw(260);
        if (lsn - ck() > SIZE) return overrun();
        await m.wait(260);
      }
      w.at = "out"; w.needs = 1; wrote = false;
      m.say(`${name} is stored. The row gives its latch back, and the checkpoint can move on.`);
      draw(); await m.wait(2200);
    }

    const count = m.group("writers"), shown = document.createElement("output");
    shown.textContent = n;
    m.slider(count, 1, 40, n, "Number of writers", v => {
      shown.textContent = n = v;
      while (ws.length < n) ws.push(make(ws.length));
      const gone = ws.splice(n);
      queue = queue.filter(w => !gone.includes(w));
      draw(200);
    });
    count.append(shown);
    m.choose(m.group("before they write, they"), [[true, "reserve"], [false, "only look"]], reserve, v => {
      m.restart(() => {
        reserve = v; reset(); draw(400);
        m.say(v ? "Every writer reserves its room, as in this engine." : "Every writer only looks whether there is room, as in 1.0.6.");
        m.jobs.push(() => m.wait(1600));
      });
    });
    m.choose(m.group("flusher"), [[false, "fast"], [true, "slow"]], slow, v => { slow = v; draw(200); });
    const big = m.group("store a value of");
    m.button(big, "1 MB", () => large(17, "1 MB"));
    m.button(big, "3 MB", () => large(50, "3 MB"));
    m.button(m.group("one round"), "write", step, "go");
    m.speed();
    reset(); draw(0);
    m.say("Eight writers share a small log of two files with 1 MB each.");
    return step;
  },
});

// Why somebody who waits for room must not hold a latch.
story("wait", {
  title: "A writer that waits with a latch",
  alt: "A writer holds the latch of page 5 and waits for room in the log. The flusher needs page 5 to make room. In the second half the writer waits before it takes a latch, and both go on.",
  h: 330,
  steps: [
    { say: "The log is full. Page 5 has the oldest change, so nothing in front of it can be written over until page 5 is in the data file.", st: { who: 0, latch: 0, flush: 0, home: 0, full: 1, bad: 0 } },
    { say: "Suppose a writer latched page 5 first, and only then asked for room. There is none, so it waits, with the latch in its hand.", st: { who: 1, latch: 1 } },
    { say: "The flusher wants to make room. It has to read page 5 for that, and page 5 is latched. So it waits too.", st: { flush: 1 } },
    { say: "The writer waits for the flusher, and the flusher for the writer. This never ends, and soon everybody else waits as well.", st: { bad: 1 } },
    { say: "Now the other way round. The writer asks for room before it has any latch. It waits, but nothing waits for it.", st: { latch: 0, flush: 0, bad: 0 } },
    { say: "Page 5 is free, so it can be written. The checkpoint moves on, and there is room again.", st: { flush: 1, home: 1, full: 0 } },
    { say: "Only with its room reserved does the writer latch page 5. From here on it never waits for the log, so it always comes to its end.", st: { who: 2, latch: 1, flush: 0 } },
  ],
  draw(s) {
    const X0 = 40, W = 652, used = s.full ? 540 : 250, from = s.full ? 0 : 290;
    return [
      memory("ram", 250, 16, 232, 128),
      sheet("p5", 366, 74, { w: 92, h: 72, top: "page 5", main: "row", size: 18, state: s.home && s.who !== 2 ? "clean" : "new", lit: s.latch }),
      s.latch && padlock("lock", 412, 48, { from: { y: 20 } }),
      circle("w", s.latch ? 184 : 74, 74, 15, [C.edge, C.dim, C.yellow][s.who || 0]),
      text("wt", s.latch ? 184 : 74, 112, "writer", { anchor: "middle", size: 13 }),
      label("ws", s.latch ? 184 : 74, 130, ["", "waits for room", "has room"][s.who], { anchor: "middle", fill: s.who === 2 ? C.yellow : C.dim }),
      s.latch && line("hold", 202, 74, 316, 74, { stroke: C.yellow }),
      circle("f", 612, 74, 15, s.flush ? s.home ? C.yellow : C.dim : C.edge),
      text("ft", 612, 112, "flusher", { anchor: "middle", size: 13 }),
      label("fs", 612, 130, s.flush ? s.home ? "writes page 5" : "waits for page 5" : "", { anchor: "middle", fill: s.home ? C.yellow : C.dim }),
      s.flush && arrow("want", 592, 74, 418, 74, { stroke: s.home ? C.yellow : C.dim, dash: s.home ? null : "5 7" }),
      label("ll", X0, 178, "log"),
      rect("log", X0, 188, W, 44, C.slot, { r: 8 }),
      rect("need", X0 + from, 192, used, 36, C.violet, { r: 6 }),
      rect("keep", X0 + 580, 192, 68, 36, C.edge, { r: 6, o: .5 }), label("keept", X0 + 614, 215, "stays free", { anchor: "middle", fill: C.light, size: 11 }),
      s.who === 2 && rect("res", X0 + 542, 192, 36, 36, C.yellow, { r: 6, o: .7, from: { w: 0 } }),
      shape("ck", X0 + from, 236, "M0 0L7 11H-7Z", C.light), label("ckt", X0 + from + 12, 247, "checkpoint"),
      s.full && chip("old", X0 + 34, 210, "page 5", { w: 58 }),
      s.bad && text("w1", 366, 170, "each waits for the other", { anchor: "middle", fill: C.yellow }),
      label("dl", X0, 278, "data file"),
      shelf("file", X0, 286, W, 34, { at: s.home ? 366 : 640, on: !!(s.home && s.flush) }),
      s.home && s.flush && sheet("copy", 366, 296, { w: 60, h: 34, main: "5", size: 14, o: 0, state: "new", from: { x: 366, y: 74, o: 1 }, ease: "drop" }),
    ];
  },
});

// ------------------------------------------------------------- the speed

chart("batches", {
  title: "Inserts while the log is nearly full",
  alt: "Inserts per second, and the times of slow inserts, before and after the old pages were written in batches in the background.",
  source: RESULTS.writes,
  who: {
    before: { name: "page by page, before", fill: C.old, mark: "square" },
    after: { name: "in batches, now", fill: C.sheet, mark: "circle" },
  },
  pick: [{ name: "what is measured", options: [["inserts", "inserts"], ["slow", "99 of 100"], ["slowest", "the slowest"]] }],
  view: what => ({
    table: what, kind: "bars",
    title: { inserts: "Inserts per second", slow: "99 of 100 inserts take less than this, in ms", slowest: "The slowest insert of a run, in ms" }[what],
    say: {
      inserts: "Rising keys gain most, because each page is full when it is written and isn't needed again. The names say how large the log files are.",
      slow: "Shorter bars are better here. With one thread, the bars of today are almost too short to be seen. With eight, little has changed.",
      slowest: "Shorter bars are better here, and this time they are the old ones. The thin lines go from the best round to the worst, and they are long.",
    }[what],
  }),
});
