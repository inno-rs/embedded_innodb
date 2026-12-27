// "The two rings": operations that go round through the rings of io_uring, the
// life of one read in the engine (src/os/os0uring.rs), and who begins the reads.
"use strict";

machine("rings", {
  title: "Reads go round through the two rings",
  alt: "At the top the engine, in the middle two rings in shared memory, at the bottom the kernel. The ring's thread writes reads into the submission ring, one call hands them to the kernel, and their results come back through the completion ring.",
  h: 690,
  setup(m) {
    // The engine has 512 and 1024 places, and one slot fewer than entries.
    const SQ = 8, CQ = 16, SLOTS = SQ - 1, HAND_OVER_AT = 4;
    // One layout for a wide page, and one for a phone. `ask` and `there` are
    // the first of the 2 x 6 places for the reads of the tasks.
    const WIDE = {
      w: 732, h: 690, r: 11, ask: [44, 72], there: [518, 72], gap: 34, engine: [14, 144], home: 86, titles: 44,
      band: [164, 258], ring: [204, 528], cy: 293, R: 78, sw: 38, names: [[30, 188, "start"], [702, 188, "end"]], shared: [30, 410],
      kernel: [444, 174], down: 470, head: [30, 702, 472], col: [92, 91], box: [506, 42, 34], disk: [546, 62], meters: [[30, "start"], [286, "start"], [522, "start"]], my: 640, size: 12,
    };
    const SLIM = {
      w: 380, h: 744, r: 10, ask: [26, 66], there: [218, 66], gap: 27, engine: [6, 164], home: 140, titles: 40,
      band: [188, 226], ring: [98, 282], cy: 306, R: 58, sw: 28, names: [[98, 214, "middle"], [282, 214, "middle"]], shared: [18, 404],
      kernel: [434, 236], down: 478, head: [18, 362, 456], col: [40, 50], box: [540, 36, 32], disk: [592, 66], meters: [[16, "start"], [150, "start"], [262, "start"]], my: 694, size: 11.5,
    };
    let L = WIDE, n = 7, ops, next, id, calls, done, round, sq, cq, thread;

    function reset() {
      ops = []; next = "fill"; id = 0; calls = done = round = 0;
      sq = { head: 0, tail: 0 }; cq = { head: 0, tail: 0 };
      thread = "home";
      for (let cell = 0; cell < n; cell++) ops.push({ id: ++id, at: "ask", cell });
    }

    const spin = (r, cx, i, places) => {
      const a = ((i % places) + .5) / places * 2 * Math.PI - Math.PI / 2;
      return [cx + r * Math.cos(a), L.cy + r * Math.sin(a)];
    };
    const place = op => {
      const cell = ([x, y]) => [x + op.cell % 6 * L.gap, y + Math.floor(op.cell / 6) * L.gap];
      switch (op.at) {
        case "ask": return cell(L.ask);
        case "there": return cell(L.there);
        case "sq": return spin(L.R, L.ring[0], op.pos, SQ);
        case "cq": return spin(L.R, L.ring[1], op.pos, CQ);
        default: return [L.col[0] + op.col * L.col[1], op.handed ? L.box[0] : L.disk[0] + 23];
      }
    };
    const ring = (key, cx, places, { head, tail }) => {
      const used = i => { for (let p = head; p < tail; p++) if (p % places === i) return true; return false; };
      const turn = p => (p + .5) / places * 360, out = L.R + L.sw / 2;
      return [
        Array.from({ length: places }, (_, i) =>
          arc(`${key}${i}`, cx, L.cy, L.R, (i + .06) / places, (i + .94) / places, used(i) ? C.held : C.board, L.sw)),
        // The tail points in from outside, the head out from inside.
        group(key + "t", cx, L.cy, [shape(key + "tt", 0, -out - 4, "M0 0L-7 -11H7Z", C.lilac)], { rot: turn(tail) }),
        group(key + "h", cx, L.cy, [shape(key + "hh", 0, 3 - L.R + L.sw / 2, "M0 0L-5 7H5Z", C.sheet)], { rot: turn(head) }),
        text(key + "a", cx, L.cy - 3, `tail ${tail}`, { size: L.size, fill: C.lilac, anchor: "middle" }),
        text(key + "b", cx, L.cy + 13, `head ${head}`, { size: L.size, fill: C.sheet, anchor: "middle" }),
      ];
    };

    let moved = new Set();
    function draw(dur = 900) {
      const inKernel = ops.filter(o => o.at === "kernel"), helpers = inKernel.filter(o => o.handed);
      const label = (key, x, y, s, o) => text(key, x, y, s, { size: L.size, fill: C.dim, ...o });
      const down = thread === "down", mid = L.w / 2, edge = L.engine[0], wide = L.w - 2 * edge, bottom = L.band[0] + L.band[1];
      const order = [...moved];
      m.draw([
        rect("engine", edge, 14, wide, L.engine[1] - 14, C.board, { r: 8, stroke: C.edge, sw: 1.5 }),
        label("l1", L.ask[0] - L.r, L.titles, L === WIDE ? "reads that the tasks want" : "wanted"),
        label("l2", L.there[0] - L.r, L.titles, L === WIDE ? "pages that have arrived" : "arrived"),
        // A place for each task on both sides.
        Array.from({ length: n }, (_, cell) => ["ask", "there"].map(at => {
          const [x, y] = place({ at, cell });
          return circle(at + cell, x, y, L.r - 1, null, { stroke: C.edge, sw: 1, dash: "2 4" });
        })),
        rect("band", edge, L.band[0], wide, L.band[1], C.slot, { r: 8 }),
        label("n1", L.names[0][0], L.names[0][1], L === WIDE ? "submission ring" : "submission", { anchor: L.names[0][2] }),
        label("n2", L.names[1][0], L.names[1][1], L === WIDE ? "completion ring" : "completion", { anchor: L.names[1][2] }),
        label("l3", ...L.shared, "shared memory"),
        ring("s", L.ring[0], SQ, sq), ring("c", L.ring[1], CQ, cq),
        [[L.ring[0], false], [L.ring[1], true]].map(([x, up], i) => [[L.engine[1] + 3, L.band[0] - 3], [bottom + 3, L.kernel[0] - 3]].map(([a, b], j) =>
          arrow(`w${i}${j}`, x, up ? b : a, x, up ? a : b, { stroke: C.edge, sw: 2 }))),
        rect("kernel", edge, L.kernel[0], wide, L.kernel[1], C.slot, { r: 8, stroke: down ? C.lilac : C.board, sw: 1.5 }),
        label("l4", L.head[0], L.head[2], "the kernel"),
        label("l5", L.head[1], L.head[2], helpers.length ? `its threads at work: ${helpers.length}` : "", { anchor: "end" }),
        shelf("disk", edge + 8, L.disk[0], wide - 16, L.disk[1], { at: inKernel.length ? L.col[0] + inKernel[0].col * L.col[1] : L.w - 46, on: inKernel.length > 0 }),
        helpers.map(o => {
          const x = L.col[0] + o.col * L.col[1], [, w, h] = L.box;
          return [
            line("hl" + o.id, x, L.box[0] + h / 2 + 2, x, L.disk[0] + 14, { stroke: C.dim, dash: "2 5", sw: 1.5 }),
            rect("hb" + o.id, x - w / 2, L.box[0] - h / 2, w, h, C.well, { r: 6, stroke: C.dim, dash: "4 4", sw: 1.5 }),
          ];
        }),
        line("call", mid, L.home + 18, mid, down ? L.down - 18 : L.home + 19, { stroke: C.dim, sw: 1.5, dash: "2 6" }),
        chip("thread", mid, down ? L.down : L.home, thread === "down" ? "waits" : "the thread", {
          w: 104, h: 32, size: 13, fill: down ? C.well : thread === "work" ? C.yellow : C.lilac, ink: down ? C.sheet : C.ink, stroke: down ? C.dim : null, dash: down ? "4 4" : null }),
        ops.map(o => {
          const [x, y] = place(o), at = order.indexOf(o.id);
          const fill = { ask: o.waits ? C.dim : C.lilac, sq: C.lilac, kernel: C.yellow, cq: C.sheet, there: C.sheet }[o.at];
          return group("o" + o.id, x, y, [
            circle(`o${o.id}c`, 0, 0, L.r, fill, { stroke: C.well, sw: 1.5 }),
            text(`o${o.id}t`, 0, 3.8, o.id % 100, { size: 10.5, anchor: "middle", fill: C.ink }),
          ], { delay: at > 0 && dur ? at * 80 : 0 });
        }),
        [["calls", calls], ["pages read", done], [L === WIDE ? "calls for each page" : "calls per page", done ? (calls / done).toFixed(2) : "-"]].map(([name, v], i) =>
          [label("mn" + i, L.meters[i][0], L.my, name), text("mv" + i, L.meters[i][0], L.my + 29, v, { size: 24 })]),
      ], dur);
      moved = new Set();
    }

    const few = (k, one, many) => k === 1 ? one : many.replace("#", k);
    const move = (op, change) => { Object.assign(op, change); moved.add(op.id); };
    // What the ring's thread, the kernel and the tasks do, one after the other.
    const PHASES = {
      fill() {
        let used = ops.filter(o => o.at === "kernel").length;
        const before = sq.tail;
        for (const op of ops.filter(o => o.at === "ask").sort((a, b) => a.id - b.id)) {
          if (used === SLOTS) { op.waits = true; continue; }
          move(op, { at: "sq", pos: sq.tail++, handed: used++ >= HAND_OVER_AT, waits: false });
        }
        thread = "work"; next = "enter";
        const k = sq.tail - before, left = ops.filter(o => o.waits).length;
        return `The thread writes ${few(k, "one entry", "# entries")} into the submission ring and moves its tail to ${sq.tail}. That is only memory, so the kernel isn't called.`
          + (left ? ` ${few(left, "One read has", "# reads have")} to wait, because all places are taken.` : "");
      },
      enter() {
        const taken = ops.filter(o => o.at === "sq"), cols = new Set(ops.filter(o => o.at === "kernel").map(o => o.col));
        for (const op of taken) {
          let col = 0;
          while (cols.has(col)) col++;
          cols.add(col);
          move(op, { at: "kernel", col });
        }
        sq.head = sq.tail; calls++;
        thread = "down"; next = "disk";
        const helped = taken.filter(o => o.handed).length;
        return `${few(taken.length, "One call hands it over", "One call hands over # reads")}, and the thread waits in there. The kernel moves the head to ${sq.head}. `
          + (!helped ? "It begins to read at once." : helped === taken.length ? `${few(helped, "This read goes", "These reads go")} to its own threads, because at least four others are under way.`
            : `The last ${few(helped, "one goes", "# go")} to threads of its own, because at least four others are under way.`);
      },
      disk() {
        const busy = ops.filter(o => o.at === "kernel"), k = Math.min(busy.length, [2, 1, 3, 2, 1][round++ % 5]);
        for (let i = 0; i < k; i++) {
          const [op] = busy.splice((round * 5 + i * 3) % busy.length, 1);
          move(op, { at: "cq", pos: cq.tail++ });
        }
        next = "collect";
        const names = ops.filter(o => o.at === "cq").sort((a, b) => a.pos - b.pos).map(o => o.id % 100);
        return `${k === 1 ? `Read ${names[0]} has` : `Reads ${names.slice(0, -1).join(", ")} and ${names.at(-1)} have`} ended. The ${k === 1 ? "page is" : "pages are"} in memory, and the kernel writes ${few(k, "a result", "# results")} into the completion ring.`;
      },
      collect() {
        const ended = ops.filter(o => o.at === "cq");
        for (const op of ended) move(op, { at: "there" });
        done += ended.length;
        cq.head = cq.tail;
        thread = "work"; next = "again";
        return `The call returns. The thread takes ${few(ended.length, "the result", "the # results")} out, moves the head to ${cq.head}, and wakes ${few(ended.length, "the task", "the # tasks")}.`;
      },
      again() {
        const ended = ops.filter(o => o.at === "there");
        ops = ops.filter(o => o.at !== "there");
        for (const { cell } of ended) ops.push({ id: ++id, at: "ask", cell });
        thread = "home"; next = "fill";
        return few(ended.length, "The task has its page, and wants another one.", "The # tasks have their pages, and want others.");
      },
    };
    const phase = () => { m.say(PHASES[next]()); draw(); };

    // Moves on at once, also out of a pause.
    const skip = () => { const ws = [...m.waits]; m.waits.clear(); ws.forEach(w => w.ok()); };
    let pause;
    const row = m.group("step by step");
    m.instant(row, "next step", () => {
      m.display.setAttribute("aria-live", "polite");
      m.jobs.length = 0;
      m.jobs.push(async () => {
        phase();
        await m.wait(1700);
        if (m.jobs.length) return;   // clicked again meanwhile
        pause.click();
        await m.wait(1);
      });
      skip();
    }, "go");
    m.choose(m.group("tasks that read"), [1, 3, 7, 12].map(v => [v, String(v)]), n, v => m.restart(() => {
      n = v; reset();
      if (m.paused) pause.click();
      m.say(few(n, "One task wants a page.", "# tasks want a page each."));
      draw(300);
      m.jobs.push(() => m.wait(1200));
    }));
    pause = m.speed();

    const slim = matchMedia("(max-width: 700px)");
    const fit = () => {
      L = slim.matches ? SLIM : WIDE;
      m.stage.svg.setAttribute("viewBox", `0 0 ${L.w} ${L.h}`);
      draw(0);
    };
    m.fig.classList.add("fits");
    slim.addEventListener("change", fit);
    reset();
    m.say("Seven tasks want a page each.");
    fit();
    return async () => { phase(); await m.wait(3800); };
  },
});

story("life", {
  title: "One read, from the task and back to it",
  alt: "A task puts a read into the inbox. The ring's thread gives it a slot and writes an entry. The kernel reads the page into the frame and writes a result. The thread finds the slot by its number and wakes the task.",
  h: 548, hold: 4200,
  steps: [
    { say: "A task needs page 3, and it isn't in memory. The buffer pool reserves an empty frame, and starts a small task that has nothing to do but read this page.", st: { task: "work", frame: "ghost", op: null, thread: "sleep" } },
    { say: "The reading task describes its operation: the file, the place in it, and the address of the frame. It puts that into the inbox. A lock guards the inbox, but only for this moment.", st: { op: "inbox" } },
    { say: "The thread of the ring sleeps in the kernel, so the task wakes it with a write to an eventfd. Then the task is put aside. Its own thread can do something else.", st: { bell: true, task: "wait", thread: "work" } },
    { say: "The thread takes the operation out of the inbox and puts it into a free slot. It will stay there until the kernel is done with it.", st: { bell: false, op: "slot" } },
    { say: "It writes an entry into the submission ring. The number in user_data is that of the slot.", st: { sqe: true } },
    { say: "It calls io_uring_enter, and sleeps in there until any operation has ended. The kernel takes the entry, and its place in the ring is free again.", st: { sqe: false, thread: "sleep", kernel: "work" } },
    { say: "The disk delivers the page. It goes to the address in the entry, which is the frame itself. No one has to copy it again inside the engine.", st: { frame: "new", move: true } },
    { say: "The kernel writes the result: operation 1 has ended, and 16,384 bytes were read. The call returns, and the thread is awake.", st: { move: false, cqe: true, kernel: "rest", thread: "work" } },
    { say: "The thread looks into slot 1. The read wanted 16,384 bytes, so it is complete. The slot is free again, and the thread wakes the task.", st: { cqe: false, op: null, bellBack: true, task: "work" } },
    { say: "The task goes on where it stopped. It checks the page and lets everybody use it. Whoever needed the page never saw a ring.", st: { bellBack: false, frame: "clean", thread: "sleep", task: "work" } },
  ],
  draw(s) {
    const asleep = s.thread === "sleep";
    const card = (id, x, title, rows, on) => [
      rect(id, x, 246, 326, 110, on ? C.sheet : C.slot, { r: 7, stroke: on ? C.sheet : C.edge, sw: 1.5, dash: on ? null : "4 5" }),
      text(id + "t", x + 14, 268, title, { size: 12, fill: on ? C.held : C.dim }),
      on && rows.map(([k, v], i) => {
        const cx = x + 14 + (i % 2) * 152, cy = 296 + Math.floor(i / 2) * 22;
        return [text(id + "k" + i, cx, cy, k, { size: 12, fill: C.held }), text(id + "v" + i, cx + (i % 2 ? 80 : 58), cy, v, { size: 12, fill: C.ink })];
      }),
    ];
    return [
      rect("eng", 14, 14, 704, 200, C.board, { r: 8, stroke: C.edge, sw: 1.5 }),
      label("le", 30, 36, "the engine"),
      chip("task", 104, 74, s.task === "wait" ? "put aside" : "the task", { w: 132, h: 36, size: 14, fill: s.task === "work" ? C.yellow : C.dim, stroke: s.task === "wait" ? C.board : null, dash: s.task === "wait" ? "4 4" : null }),
      label("lf", 104, 201, "the frame", { anchor: "middle" }),
      sheet("frame", 104, 152, { w: 84, h: 62, state: s.frame, main: s.frame === "ghost" ? "" : "3" }),
      rect("inbox", 248, 52, 176, 48, C.slot, { r: 6, stroke: C.edge, sw: 1.5 }),
      label("li", 336, 118, "the inbox", { anchor: "middle" }),
      chip("thread", 614, 74, asleep ? "waits in the kernel" : "the ring's thread", { w: 172, h: 36, size: 13, fill: asleep ? C.well : C.yellow, ink: asleep ? C.sheet : C.ink, stroke: asleep ? C.dim : null, dash: asleep ? "4 4" : null }),
      Array.from({ length: 6 }, (_, i) => rect("sl" + i, 248 + i * 76, 140, 70, 42, C.slot, { r: 5, stroke: C.edge, sw: 1.5 })),
      Array.from({ length: 6 }, (_, i) => label("sn" + i, 283 + i * 76, 201, i === 5 ? "... 510" : i, { anchor: "middle" })),
      label("ls", 700, 132, "slots", { anchor: "end" }),
      s.op && chip("op", s.op === "inbox" ? 336 : 359, s.op === "inbox" ? 76 : 161, "read", { w: 60, h: 30, size: 13, fill: C.lilac, from: { x: 170, y: 90 } }),
      s.bell && [arrow("bell", 430, 74, 522, 74, { stroke: C.yellow, sw: 2.5 }), text("bt", 476, 62, "wake up", { size: 11.5, fill: C.yellow, anchor: "middle" })],
      s.bellBack && [arrow("back", 524, 42, 176, 42, { stroke: C.yellow, sw: 2.5, bend: 0 }), text("bbt", 350, 34, "your page is there", { size: 11.5, fill: C.yellow, anchor: "middle" })],
      label("lm", 366, 236, "shared memory: a place in each ring", { anchor: "middle" }),
      card("sqe", 30, "submission entry", [["opcode", "READ"], ["fd", "the file"], ["off", "49152"], ["len", "16384"], ["addr", "the frame"], ["user_data", "1"]], s.sqe),
      card("cqe", 376, "completion entry", [["res", "16384"], ["user_data", "1"]], s.cqe),
      rect("ker", 14, 376, 704, 156, C.slot, { r: 8, stroke: s.kernel === "work" ? C.lilac : C.board, sw: 1.5 }),
      label("lk", 30, 398, "the kernel"),
      text("ks", 702, 398, s.kernel === "work" ? "works on operation 1" : "", { size: 12, fill: C.yellow, anchor: "end" }),
      shelf("disk", 30, 410, 672, 106, { at: 366, on: s.kernel === "work" }),
      Array.from({ length: 7 }, (_, i) => sheet("d" + i, 108 + i * 86, 454, { w: 62, h: 48, state: "clean", main: String(i), size: 15, lit: i === 3 && s.kernel === "work" })),
      s.move && arrow("mv", 340, 426, 152, 172, { stroke: C.yellow, sw: 3 }),
    ];
  },
});

machine("begin", {
  title: "Who begins eight reads",
  alt: "Eight bars, one for each read. If the ring's thread begins them all, each starts after the one before it. If the last four are handed over, threads of the kernel begin them at the same time, and the ring's thread is free much sooner.",
  h: 404,
  setup(m) {
    const N = 8, X = 146, UNIT = 48, Y = i => 98 + i * 32, H = 22;
    let own = false;

    // When each read begins, who begins it, and how long that takes.
    function plan() {
      let t = 0;
      const reads = Array.from({ length: N }, (_, i) => {
        const handed = own && i >= 4, mine = handed ? .22 : 1, from = t;
        t += mine;
        return { handed, from, mine, begin: handed ? t : from, disk: handed ? t + 1 : t };
      });
      return { reads, free: t };
    }

    function draw(go) {
      const { reads, free } = plan(), DISK = 3, MS = 520;
      const bar = (id, y, from, len, fill, o = {}) => {
        const to = { x: X + from * UNIT, w: len * UNIT - 2 };
        return go ? rect(id, to.x, y - H / 2, to.w, H, fill, { r: 3, from: { w: 0, o: 1 }, delay: from * MS, dur: len * MS, ease: "linear", ...o }) : null;
      };
      m.draw([
        label("l0", 14, 54, "the ring's thread", { size: 12 }),
        rect("lane", X - 4, 36, 732 - X - 10, 30, C.slot, { r: 5 }),
        reads.map((r, i) => bar(`t${i}`, 51, r.from, r.mine, C.yellow)),
        go && [
          line("free", X + free * UNIT, 34, X + free * UNIT, Y(N - 1) + 18, { stroke: C.lilac, dash: "3 5", sw: 1.5, delay: free * MS, dur: 200 }),
          text("ft", X + free * UNIT + 8, 55, "free again", { size: 12, fill: C.lilac, delay: free * MS, dur: 200 }),
        ],
        reads.map((r, i) => [
          label("n" + i, 14, Y(i) + 4, `read ${i + 1}${r.handed ? ", ASYNC" : ""}`),
          rect("r" + i, X - 4, Y(i) - 14, 732 - X - 10, 28, C.slot, { r: 5, o: .55 }),
          !r.handed && bar("b" + i, Y(i), r.from, 1, C.yellow),
          r.handed && bar("k" + i, Y(i), r.begin, 1, C.violet),
          bar("d" + i, Y(i), r.disk, DISK, C.edge),
        ]),
        [["the ring's thread begins it", C.yellow, 14, 208], ["a thread of the kernel begins it", C.violet, 258, 240], ["the disk reads", C.edge, 540, 120]].map(([s, c, x], i) =>
          [rect("q" + i, x, 372, 14, 14, c, { r: 3 }), label("qt" + i, x + 21, 384, s)]),
      ], 250);
      return Math.max(...reads.map(r => r.disk)) * MS + DISK * MS;
    }

    async function round() {
      draw(false);
      m.say(own ? "Eight reads at once, as the engine does it. The first four begin inside of the call, as before." : "Eight reads at once. The kernel begins them inside of the call, one after the other.");
      await m.wait(1300);
      const ms = draw(true);
      await m.wait(ms * .5);
      m.say(own ? "The last four have joined at least four others, so they get the flag. The thread only hands them over, and threads of the kernel begin them side by side."
        : "The thread can't come back before it has begun the last one. Until then it takes no results and no new reads.");
      await m.wait(ms * .5 + 4600);
    }
    m.choose(m.group("who begins the reads"), [[false, "always the call"], [true, "as in the engine"]], own, v => {
      own = v;
      // With reduced motion nothing goes on by itself, so show the end.
      m.restart(() => { if (calm.matches) m.jobs.push(round); });
    });
    m.speed();
    m.say("Eight reads at once. The kernel begins them inside of the call, one after the other.");
    draw(calm.matches);
    return round;
  },
});
