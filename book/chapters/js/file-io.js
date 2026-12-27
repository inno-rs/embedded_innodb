// "To the disk and back": the layers below the buffer pool, a thread pool
// beside io_uring (src/os/os0io.rs, os0uring.rs), a read that nobody waits for
// any more, and a batch of pages (src/buf/pool/flush.rs).
"use strict";

machine("way", {
  title: "The way of a page",
  alt: "The buffer pool, below it Fil, then the traits with one of three backends plugged in, and at the bottom the file. A request goes down as a page number, becomes a file and a byte, and a page comes back.",
  h: 470,
  setup(m) {
    const KINDS = [["std", "the thread pool"], ["ring", "io_uring"], ["sim", "a simulated disk"]];
    const Y = [66, 176, 268, 408], X = 366;
    let kind = "std", next = 0, s = { at: -1 };

    function draw(dur = 700) {
      const on = i => s.at === i, sim = kind === "sim";
      const layer = (id, y, h, i, name) => [
        rect(id, 150, y - h / 2, 432, h, C.board, { r: 7, stroke: on(i) ? C.yellow : C.edge, sw: on(i) ? 3 : 1.5 }),
        text(id + "t", 166, y + 5, name, { size: 14 }),
      ];
      m.draw([
        memory("pool", 14, 16, 704, 96),
        label("lp", 30, 38, "the buffer pool"),
        Array.from({ length: 7 }, (_, i) => i !== 3 && sheet("f" + i, 96 + i * 90, Y[0] + 8, { w: 62, h: 44, state: "clean", main: ["12", "8", "40", "", "5", "21", "9"][i], size: 15 })),
        !s.frame && sheet("gap", X, Y[0] + 8, { w: 62, h: 44, state: "ghost" }),
        layer("fil", Y[1], 48, 1, "Fil"),
        layer("io", Y[2], 48, 2, "IoFile"),
        KINDS.map(([k, name], i) => {
          const mine = k === kind;
          return chip("k" + k, 150 + 70 + i * 146, Y[2] + (mine ? 47 : 62), name, {
            w: 138, h: 30, size: 12.5, fill: mine ? (on(3) ? C.yellow : C.lilac) : C.well, ink: mine ? C.ink : C.dim, stroke: mine ? null : C.edge, dash: mine ? null : "4 5" });
        }),
        shelf("disk", 14, 356, 704, 96, { at: X, on: on(3) }),
        label("ld", 30, 378, sim ? "a file that only the test has" : "the file t.ibd"),
        Array.from({ length: 7 }, (_, i) => (i !== 3 || s.home) && sheet("d" + i, 96 + i * 90, Y[3], { w: 62, h: 44, state: i === 3 ? s.home : "clean", main: String(i), size: 15 })),
        s.frame && sheet("page", X, Y[0] + 8, { w: 62, h: 44, state: s.frame, main: "3", size: 15 }),
        s.ask && chip("ask", 430, s.y, s.ask, { w: 214, h: 28, size: 13.5, from: { y: s.y - 30 } }),
        s.move && sheet("move", X, s.move, { w: 62, h: 44, state: "new", main: "3", size: 15, from: { y: s.from, o: 1 } }),
      ], dur);
    }

    async function trip(write) {
      const say = (t, change, ms) => { m.say(t); Object.assign(s, change); draw(); return m.wait(ms); };
      const backend = { std: "A thread of the pool", ring: "The thread of the ring", sim: "The simulated disk" }[kind];
      s = { at: -1, home: write ? "old" : "clean", frame: write ? "new" : null };
      await say(write ? "Page 3 of tablespace 7 was changed in memory. Now it has to be written." : "Somebody needs page 3 of tablespace 7, and it isn't in memory. A frame is free for it.", {}, 2200);
      await say("The buffer pool asks for the page by its numbers.", { at: 1, ask: "tablespace 7, page 3", y: Y[1] }, 2200);
      await say("Fil knows the file of this tablespace. Page 3 begins at byte 3 x 16,384.", { at: 2, ask: "t.ibd, byte 49,152", y: Y[2] }, 2400);
      if (write) {
        await say(`${backend} writes the 16 KiB. They come straight from memory, whoever does the work.`, { at: 3, ask: null, move: Y[3], from: Y[0] + 8 }, 1500);
        await say("The write has returned. The page is safe only after a sync.", { at: -1, move: null, home: "clean", frame: "clean" }, 2600);
      } else {
        await say(`${backend} reads 16 KiB at that place.`, { at: 3, ask: null }, 1700);
        await say("They go straight into the free frame, without a copy in between.", { at: -1, move: Y[0] + 8, from: Y[3] }, 1700);
        await say("The page is in memory. Nobody up there knows who has fetched it.", { move: null, frame: "clean" }, 2600);
      }
    }

    const row = m.group("page 3");
    m.button(row, "read it", () => trip(false), "go");
    m.button(row, "write it", () => trip(true));
    m.choose(m.group("behind the traits"), KINDS, kind, v => m.restart(() => {
      kind = v; s = { at: -1, home: "clean" };
      m.say(v === "sim" ? "A simulated disk is plugged in. The layers above it stay as they are." : "Another way to the real disk. The layers above it stay as they are.");
      draw(400); m.jobs.push(() => m.wait(1600));
    }));
    m.speed();
    s = { at: -1, home: "clean" };
    m.say("The buffer pool at the top, the file at the bottom, and two layers in between.");
    draw(0);
    return () => trip(next++ % 2 === 1);
  },
});

machine("ways", {
  title: "The same operations, both ways",
  alt: "On the left, each operation has a thread that waits in the kernel. On the right, one thread puts all operations into a ring and takes the results from another one. Counters show the waiting threads and the calls into the kernel.",
  h: 548,
  setup(m) {
    const SIDE = [14, 373], W = 345, R = 9.5;
    let n = 8, together = true, run = 0;
    // Where each operation is: "task", "thread", "in", "disk", "out", "done".
    let at, calls, waits, awake;
    const reset = () => {
      at = [0, 1].map(() => Array(n).fill("task"));
      calls = [0, 0]; waits = [0, 0]; awake = false;
    };
    const cell = (x0, i, y) => [x0 + 28 + i % 8 * 41.3, y + Math.floor(i / 8) * 28];
    const onRing = (cx, i) => {
      const a = i / 16 * 2 * Math.PI - Math.PI / 2;
      return [cx + 52 * Math.cos(a), 310 + 52 * Math.sin(a)];
    };
    const place = (side, i, where) => {
      const x0 = SIDE[side];
      if (where === "task" || where === "done") return cell(x0, i, 72);
      if (where === "thread") return [x0 + 28 + i % 8 * 41.3, 158 + Math.floor(i / 8) * 38];
      if (where === "in") return onRing(x0 + 92, i);
      if (where === "out") return onRing(x0 + 253, i);
      return [x0 + 23 + i * 19.9, 432];
    };

    function draw(dur = 600) {
      m.draw([
        SIDE.map((x0, side) => [
          text("h" + side, x0 + W / 2, 24, ["std: a thread for each", "io_uring: one for all"][side], { size: 15, anchor: "middle" }),
          rect("t" + side, x0, 38, W, 78, C.board, { r: 7, stroke: C.edge, sw: 1.5 }),
          label("tl" + side, x0 + 12, 54, "operations of the engine", { size: 11.5 }),
          label("th" + side, x0 + 12, 134, ["threads of the pool", "the thread of the ring"][side]),
          line("ke" + side, x0, 228, x0 + W, 228, { stroke: C.edge, sw: 1.5, dash: "2 6" }),
          side && label("kl", x0 + W, 221, "the kernel begins here", { size: 11, anchor: "end" }),
          shelf("s" + side, x0, 392, W, 74, { at: x0 + W - 24, on: at[side].includes("disk") }),
          label("sl" + side, x0 + 12, 408, "the disk", { size: 11.5 }),
          meter("w" + side, x0 + 8, 488, "our threads waiting", waits[side], { size: 22 }),
          meter("c" + side, x0 + 158, 488, "calls", calls[side], { size: 22 }),
          meter("d" + side, x0 + 236, 488, "done", `${at[side].filter(a => a === "done").length} of ${n}`, { size: 22 }),
        ]),
        Array.from({ length: n }, (_, i) => {
          const [x, y] = place(0, i, "thread"), a = at[0][i], busy = a === "disk";
          return [
            rect("p" + i, x - 17, y - 15, 34, 30, busy ? C.well : C.slot, { r: 5, stroke: busy ? C.dim : a === "thread" ? C.yellow : C.edge, sw: busy ? 2 : 1.5, dash: busy ? "4 4" : null }),
            busy && line("pc" + i, x + (i < 8 ? -4 : 4), y + 16, x + (i < 8 ? -4 : 4), 390, { stroke: C.dim, sw: 1, dash: "2 5" }),
          ];
        }),
        rect("one", SIDE[1] + W / 2 - 62, 150, 124, 42, waits[1] ? C.well : C.slot, { r: 6, stroke: waits[1] ? C.dim : awake ? C.yellow : C.edge, sw: awake || waits[1] ? 2.5 : 1.5, dash: waits[1] ? "4 4" : null }),
        text("onet", SIDE[1] + W / 2, 176, waits[1] ? "waits" : awake ? "at work" : "sleeps", { size: 13, anchor: "middle", fill: awake ? C.yellow : C.dim }),
        [[92, "to do"], [253, "results"]].map(([x, name], q) => [
          circle("r" + q, SIDE[1] + x, 310, 52, null, { stroke: C.board, sw: 25 }),
          text("rn" + q, SIDE[1] + x, 315, name, { size: 12.5, anchor: "middle", fill: C.dim }),
        ]),
        at.map((ops, side) => ops.map((a, i) => {
          const [x, y] = place(side, i, a);
          return group(`o${side}.${i}`, x, y, [
            circle(`o${side}.${i}c`, 0, 0, R, a === "done" ? C.sheet : a === "task" ? C.lilac : C.yellow),
            text(`o${side}.${i}t`, 0, 3.8, i + 1, { size: 10.5, anchor: "middle", fill: C.ink }),
          ]);
        })),
      ], dur);
    }

    async function round() {
      run++;
      reset();
      m.say(n === 1 ? "The engine has one operation for each side." : `The engine has ${n} operations for each side, all at once.`);
      draw(); await m.wait(1800);

      at[0].fill("thread"); at[1].fill("in"); awake = true;
      m.say(n === 1 ? "Left: the operation gets a thread. Right: the thread of the ring puts it into the queue. The kernel can read that queue, so this is no call."
        : "Left: every operation gets a thread of its own. Right: one thread puts them all into the queue. The kernel can read that queue, so this is no call yet.");
      draw(800); await m.wait(3400);

      at[0].fill("disk"); at[1].fill("disk"); awake = false;
      calls = [n, 1]; waits = [n, 1];
      m.say(n === 1 ? "One call on each side, and one thread that waits. With a single operation, there is nothing to save."
        : `Left: ${n} calls, and ${n} threads that wait in the kernel. Right: one call hands over everything, and one thread waits.`);
      draw(800); await m.wait(3400);

      // The disk ends the operations in its own order.
      const order = Array.from({ length: n }, (_, i) => (i * 5 + run) % n);
      const seen = [...new Set(order)], rest = [...Array(n).keys()].filter(i => !seen.includes(i));
      const todo = [...seen, ...rest], size = together ? 4 : 1;
      const quick = n / size > 6 ? .45 : 1;
      for (let g = 0; g < n; g += size) {
        const now = todo.slice(g, g + size), more = g + size < n;
        now.forEach(i => { at[0][i] = "done"; at[1][i] = "out"; });
        waits = [n - g - now.length, 0]; awake = true;
        if (g < 2 * size) m.say(now.length > 1 ? "Four operations end. Left: four threads come back. Right: the one thread wakes up and finds all four results."
          : "An operation ends. Left: its thread comes back. Right: the one thread wakes up and finds the result.");
        draw(600 * quick); await m.wait(1100 * quick + (g < 2 * size ? 1200 : 0));
        now.forEach(i => { at[1][i] = "done"; });
        awake = false;
        if (more) { calls[1]++; waits[1] = 1; }
        draw(500 * quick); await m.wait(800 * quick);
      }
      m.say(n === 1 ? "Both have needed one thread and one call."
        : calls[1] < n ? `All ${n} are done. The pool has needed ${n} calls and ${n} threads, and the ring ${calls[1]} ${calls[1] > 1 ? "calls" : "call"} and one thread of ours.`
          : `All ${n} are done. The results came one at a time, so the ring has needed ${n} calls, too. But only one of our threads had to wait.`);
      draw(); await m.wait(5200);
    }

    const again = act => v => m.restart(() => { act(v); reset(); draw(300); });
    m.choose(m.group("operations"), [1, 4, 8, 16].map(v => [v, String(v)]), n, again(v => { n = v; }));
    m.choose(m.group("the results arrive"), [[true, "four at a time"], [false, "one at a time"]], together, again(v => { together = v; }));
    m.speed();
    reset();
    m.say("The same operations on both sides.");
    draw(0);
    return round;
  },
});

machine("drop", {
  title: "A read that nobody waits for any more",
  alt: "The kernel fills a piece of memory in four parts. After two of them the caller gives up. If the memory is given to somebody else at once, the kernel overwrites their data. If the operation keeps it, or if the caller waits, nothing happens.",
  h: 366,
  setup(m) {
    const X = [130, 420], Y = 168, B = 60;
    let kind = "free", s;
    const reset = () => { s = { caller: "waits", n: 0, own: "the read", other: null, hurt: false, kernel: false }; };

    function draw(dur = 500) {
      const wrong = kind === "free", b = s.other && s.other.at;
      const block = (id, x, i, fill, name) => [
        rect(id, x + i * B, Y - 26, B - 4, 52, fill, { r: 4, stroke: fill === C.slot ? C.edge : null, sw: 1, dash: fill === C.slot ? "3 4" : null }),
        name && text(id + "t", x + i * B + B / 2 - 2, Y + 6, name, { size: 13, anchor: "middle", fill: C.ink }),
      ];
      m.draw([
        chip("you", 104, 36, "the caller", { w: 140, h: 34, size: 14, fill: s.caller === "gone" ? C.edge : s.caller === "blocks" ? C.dim : C.sheet, ink: s.caller === "gone" ? C.light : C.ink }),
        text("ys", 188, 41, { waits: "waits for its page", gone: "has given up", blocks: "has given up, but can't leave yet" }[s.caller], { size: 13, fill: C.dim }),
        s.other && chip("oth", 600, 36, "somebody else", { w: 160, h: 34, size: 14, fill: C.sheet, from: { y: 10 } }),
        memory("mem", 14, 84, 704, 142),
        label("l0", X[0], 116, s.own ? `memory of ${s.own}` : b === 0 ? "memory of somebody else" : "free memory"),
        label("l1", X[1], 116, b === 1 ? "memory of somebody else" : "free memory"),
        Array.from({ length: 4 }, (_, i) => {
          const mine = i < s.n, theirs = b === 0 && (!mine || !wrong || i < 2);
          return block("a" + i, X[0], i, theirs ? C.lilac : mine && (s.own || wrong) && !(b === 0 && i < 2) ? C.yellow : C.slot, theirs ? "theirs" : mine && (s.own || wrong) ? "read" : null);
        }),
        Array.from({ length: 4 }, (_, i) => block("b" + i, X[1], i, b === 1 ? C.lilac : C.slot, b === 1 ? "theirs" : null)),
        s.hurt && cross("x", X[0] + 4 * B + 10, Y - 26),
        rect("ker", 14, 286, 704, 56, C.slot, { r: 8 }),
        text("kt", 30, 319, s.kernel ? "the kernel reads the page into memory" : "the kernel has nothing to do", { size: 13.5, fill: s.kernel ? C.light : C.dim }),
        s.kernel && arrow("ka", X[0] + Math.min(3, s.n) * B + 28, 284, X[0] + Math.min(3, s.n) * B + 28, 206, { sw: 3, stroke: C.yellow }),
      ], dur);
    }

    async function round() {
      const say = (t, change, ms) => { m.say(t); Object.assign(s, change); draw(); return m.wait(ms); };
      reset();
      await say("The caller wants a page. The kernel gets the address of a piece of memory, and begins to fill it.", { kernel: true }, 2200);
      await say("The first part is there.", { n: 1 }, 1000);
      await say("Half of the page is there.", { n: 2 }, 1300);
      if (kind === "free") {
        await say("The caller gives up, and its memory is free. The kernel knows nothing of that.", { caller: "gone", own: null }, 2600);
        await say("Somebody else gets the memory and puts their own data there.", { other: { at: 0 } }, 2400);
        await say("The kernel goes on, as it was told to.", { n: 3 }, 1300);
        await say("It has written over the data of somebody else. No one gets an error, and the damage shows up much later, somewhere else.", { n: 4, kernel: false, hurt: true }, 5600);
      } else if (kind === "own") {
        await say("The caller gives up and leaves. The memory belongs to the operation, so it stays.", { caller: "gone" }, 2600);
        await say("Somebody else needs memory, and gets another piece.", { other: { at: 1 } }, 2000);
        await say("The kernel goes on, as it was told to.", { n: 3 }, 1300);
        await say("The read has ended.", { n: 4, kernel: false }, 1500);
        await say("Only now is the memory free. Nobody was hurt, and nobody had to wait.", { own: null, n: 0 }, 4600);
      } else {
        await say("The caller gives up. This memory is a frame of the buffer pool, so the operation can't keep it. The caller has to stay until the kernel is done.", { caller: "blocks" }, 3400);
        await say("The kernel goes on.", { n: 3 }, 1300);
        await say("The read has ended.", { n: 4, kernel: false }, 1300);
        await say("Now the caller may leave, and the frame is free.", { caller: "gone", own: null, n: 0 }, 1800);
        await say("Somebody else can have it. Nothing was hurt, but a thread had to wait for one read.", { other: { at: 0 } }, 4600);
      }
    }

    m.choose(m.group("if the caller gives up"), [["free", "its memory is free"], ["own", "the operation keeps it"], ["wait", "the caller waits"]], kind,
      v => m.restart(() => { kind = v; reset(); draw(300); }));
    m.speed();
    reset();
    m.say("A page is read into memory. What if nobody wants it any more?");
    draw(0);
    return round;
  },
});

machine("batch-fig", {
  title: "A batch of six pages",
  alt: "Six changed pages in memory, their copies in the doublewrite area, and their places in the data file. The pages are written one by one or all at once. If the disk is full, some are half written, and their copies repair them.",
  h: 500,
  setup(m) {
    const N = 6, X = i => 96 + i * 108, POOL = 74, COPY = 208, HOME = 352, BAD = [2, 4];
    let par = true, fate = "ok", s;
    const reset = () => {
      s = { pool: "new", copy: Array(N).fill(null), home: Array(N).fill("old"), busy: [], block: "free", most: 0, off: false };
    };

    function draw(dur = 600) {
      const size = { w: 74, h: 50, size: 15 };
      m.draw([
        memory("pool", 14, 16, 704, 98, { dead: s.off }),
        label("l1", 28, 38, "memory"),
        !s.off && Array.from({ length: N }, (_, i) => sheet("p" + i, X(i), POOL, { ...size, state: s.pool, main: "new" })),
        s.off && text("off", 366, 72, "no power", { size: 20, anchor: "middle", fill: C.dim }),
        rect("dw", 14, 146, 704, 108, C.slot, { r: 10 }),
        label("l2", 28, 166, `the doublewrite area: ${s.block}`),
        s.copy.map((c, i) => c === "other" ? sheet("k" + i, X(i), COPY, { ...size, state: "clean", main: "other" })
          : c ? sheet("c" + i, X(i), COPY, { ...size, state: "clean", main: "copy", from: { y: POOL } })
            : sheet("e" + i, X(i), COPY, { ...size, state: "ghost" })),
        shelf("disk", 14, 286, 704, 126, { at: s.busy.length === 1 ? X(s.busy[0]) : 690, on: s.busy.length > 0 || s.sync }),
        label("l3", 28, 306, "the data file"),
        s.home.map((h, i) => [
          h === "torn" ? torn("t" + i, X(i) - 5, HOME - 4, { ...size, top: "", main: "half", size: 15 })
            : sheet("h" + i, X(i), HOME, { ...size, state: h === "old" ? "old" : "clean", main: h === "old" ? "old" : "new", lit: s.busy.includes(i) }),
          s.busy.includes(i) && arrow("w" + i, X(i), COPY + 34, X(i), HOME - 32, { stroke: C.yellow, sw: 2.5 }),
          s.lost && h === "torn" && cross("x" + i, X(i) + 36, HOME - 28),
        ]),
        meter("m1", 28, 434, "the disk has at once", s.most ? `${s.most} of ${N}` : "-", { size: 21 }),
        meter("m2", 270, 434, "half written", s.home.filter(h => h === "torn").length, { size: 21, alert: s.home.includes("torn") }),
        meter("m3", 460, 434, "copies that are needed", s.need ?? "-", { size: 21 }),
      ], dur);
    }

    async function round() {
      const say = (t, change, ms, dur) => { m.say(t); Object.assign(s, change); draw(dur); return m.wait(ms); };
      const full = fate !== "ok";
      reset();
      await say("Six pages were changed in memory. Their places in the file still have the old version.", {}, 2400);
      await say("First, all six go into the doublewrite area, in one write. Then they are synced there.", { copy: Array(N).fill("copy"), block: "written and synced", need: N }, 3000);
      if (par) {
        await say("Now all six are written to their places at the same time.", { busy: [...Array(N).keys()], most: N }, 2200);
        s.home = s.home.map((_, i) => full && BAD.includes(i) ? "torn" : "new");
        await say(full ? "The disk was full. Two pages have only found room for one half. The batch still waits until all six writes have ended." : "All six have ended.", { busy: [] }, full ? 3800 : 1800);
      } else {
        for (let i = 0; i < N; i++) {
          await say(`Page ${i + 1} is written to its place. The others have to wait.`, { busy: [i], most: 1 }, 800, 350);
          const bad = full && i === BAD[0];
          s.home[i] = bad ? "torn" : "new"; s.busy = [];
          draw(300); await m.wait(300);
          if (bad) { await say("The disk is full. Page 3 has only found room for one half, and the batch ends here. The other pages weren't touched.", {}, 3600); break; }
        }
      }
      if (!full) {
        await say("The file is synced.", { sync: true }, 1700);
        await say("Only now are the copies no longer needed. The area is free for the next batch.", { sync: false, copy: Array(N).fill(null), block: "free", pool: "clean", need: 0 }, 5000);
        return;
      }
      const hurt = s.home.flatMap((h, i) => h === "torn" ? [i] : []);
      const keep = fate === "one" ? hurt.slice(0, 1) : hurt;
      await say("The pages that were written are synced, so they don't need their copies any more.", { sync: true }, 2600);
      await say(keep.length === hurt.length ? `${hurt.length > 1 ? "The two half pages keep" : "The half page keeps"} ${hurt.length > 1 ? "their copies" : "its copy"}. All six pages stay marked as changed in memory.`
        : "Here is a mistake that we have put in: only the first of the two copies is kept.",
      { sync: false, copy: s.copy.map((_, i) => keep.includes(i) ? "copy" : null), block: "not free", need: hurt.length }, 4000);
      await say(`There is space again, and another batch begins. Before anything else, it writes the ${keep.length > 1 ? "kept pages" : "kept page"} again.`, { busy: keep, block: "not free" }, 2200);
      for (const i of keep) s.home[i] = "new";
      await say(`${keep.length > 1 ? "They are" : "It is"} synced as well.`, { busy: [], sync: true, need: hurt.length - keep.length }, 1900);
      await say("Then the new batch puts its own pages into the area. The old copies are gone.", { sync: false, copy: Array(N).fill("other"), block: "other pages" }, 2800);
      await say("At this moment, the power fails.", { off: true }, 2200);
      const bad = s.home.includes("torn");
      await say(bad ? "Page 5 is only half there, and nobody has a copy of it. The log can't repair a page like this, so the engine doesn't start any more."
        : "Every page in the file is whole, old or new. The next start brings the old ones up to date from the log.", { lost: bad }, 6500);
    }

    const again = act => v => m.restart(() => { act(v); reset(); draw(300); });
    m.choose(m.group("the pages are written"), [[false, "one by one"], [true, "at the same time"]], par, again(v => { par = v; }));
    m.choose(m.group("what goes wrong"), [["ok", "nothing"], ["full", "the disk is full"], ["one", "it keeps only one copy, too"]], fate, again(v => { fate = v; }));
    m.speed();
    reset();
    m.say("Six changed pages are waiting to be written.");
    draw(0);
    return round;
  },
});

// ------------------------------------------------------------- the speed

chart("speed", {
  title: "Two backends, with and without O_DIRECT",
  alt: "Reads, processor time, commits and the speed of YCSB and TPC-C with the thread pool and with io_uring, each with and without O_DIRECT.",
  source: RESULTS.io,
  who: {
    pool: { name: "std", fill: C.old, mark: "square" },
    direct: { name: "std, O_DIRECT", fill: C.old, mark: "square", hollow: true },
    ring: { name: "io_uring", fill: C.sheet, mark: "circle" },
    ringdirect: { name: "io_uring, O_DIRECT", fill: C.sheet, mark: "circle", hollow: true },
  },
  pick: [{ name: "what is measured", options: [["reads", "reads"], ["slow", "slow reads"], ["cpu", "processor time"], ["commits", "commits"], ["ycsb", "YCSB A"], ["tpcc", "TPC-C"]] }],
  view: what => ({
    table: what, kind: "bars",
    title: { reads: "Single rows read per second, more data than memory", slow: "99 of 100 reads take less than this, in microseconds", cpu: "Processor time for one read, in microseconds",
      commits: "Commits per second, each with a sync", ycsb: "Operations per second, YCSB A, 8 threads", tpcc: "New orders per minute, TPC-C, 8 threads" }[what],
    say: {
      reads: "With one task the ring makes no difference. With 8 it is slower without O_DIRECT, and with 64 it is ahead. Point at a row for its numbers.",
      slow: "Shorter bars are better here. With 64 tasks, O_DIRECT nearly halves the time of the slow reads.",
      cpu: "Shorter bars are better here. With 64 tasks, O_DIRECT saves more than half of the processor time, and the ring a little more.",
      commits: "The four are nearly the same. With 64 threads there are many more commits, because one sync is enough for several of them.",
      ycsb: "Half reads, half updates. The small pool has 128 MB, less than the data. In the large one there is room for everything.",
      tpcc: "The small pool has 128 MB, less than the data. In the large one there is room for everything.",
    }[what],
  }),
});
