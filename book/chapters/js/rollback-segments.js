// Chapter 7.2: rollback segments, as in src/trx/trx0rseg.rs and trx0purge.rs.
// A yellow padlock is a mutex that somebody holds.
"use strict";

const mutex = (id, x, y, on, o = {}) => padlock(id, x, y, { open: !on, fill: on ? C.yellow : C.metal, ...o });

// ------------------------------------------------------------- 1. inside

story("inside", {
  title: "What a rollback segment consists of",
  alt: "A page with a table of slots and the start of a list. Slots point to undo pages. After a commit, the log joins the history list.",
  h: 372,
  steps: [
    { say: "A new segment is only this one page. Its slots are empty, and so is its history list.", st: { a: 0, b: 0 } },
    { say: "Transaction 24 wants to change a row. It locks the segment, finds a free slot, and gets undo page 40. The slot remembers the page.", st: { a: 1, lock: "24" } },
    { say: "Then it writes its undo record and lets go of the mutex. For the next record it will need the mutex again.", st: { a: 2, lock: null } },
    { say: "Transaction 27 got the same segment. It takes the second slot and page 44. While it holds the mutex, 24 can't write any undo.", st: { b: 2, lock: "27" } },
    { say: "Later, 24 commits. Its log goes to the front of the history list. The page has room left, so the slot keeps it for the next transaction.", st: { a: 3, b: 6, lock: "24" } },
    { say: "Then 27 commits. It has filled more than three quarters of its page, so nobody will reuse it. The slot is free again, and only the history list still leads to the log.", st: { b: 7, lock: "27" } },
    { say: "Everything passed through this one page, and for each step somebody held the mutex. That is safe. It also means that only one can work here at a time.", st: { lock: null } },
  ],
  draw(s) {
    const SX = 40, SW = 58, SY = 74, P = [[233, "40", "24"], [479, "44", "27"]], n = [s.a, s.b];
    const used = [s.a > 0, s.b > 0 && s.b < 7], hist = [s.a > 2 && "24", s.b > 6 && "27"].filter(Boolean).reverse();
    return [
      rect("pg", 14, 16, 704, 114, C.sheet, { r: 8, stroke: s.lock ? C.yellow : C.sheet, sw: s.lock ? 4 : 1 }),
      label("pgn", 28, 38, "the page of the segment", { fill: C.ink, size: 13 }),
      mutex("m", 696, 45, s.lock, { fill: s.lock ? C.amber : C.metal }),
      label("mn", 678, 50, s.lock ? `held by ${s.lock}` : "free", { fill: C.ink, anchor: "end", size: 13 }),
      label("sl", 28, 62, "slots", { fill: C.ink }),
      Array.from({ length: 6 }, (_, i) => [
        rect("s" + i, SX - 12 + i * SW, SY, SW - 5, 38, used[i] ? C.old : "#ffffff", { r: 4, stroke: C.lilac, sw: 1 }),
        used[i] && text("st" + i, SX - 12 + i * SW + 26, SY + 25, P[i][1], { fill: C.ink, size: 16, anchor: "middle" }),
      ]),
      label("sd", 384, SY + 24, "... 1024", { fill: C.ink, size: 13 }),
      label("hl", 490, 62, "history list", { fill: C.ink }),
      rect("h", 490, SY, 212, 38, "#ffffff", { r: 4, stroke: C.lilac, sw: 1 }),
      hist.length ? hist.map((t, i) => chip("hc" + t, 530 + i * 72, SY + 19, t, { w: 60, h: 26, size: 15, fill: C.held, ink: C.light, from: { y: 250 } }))
        : label("he", 596, SY + 24, "empty", { fill: C.ink, anchor: "middle" }),
      P.map(([x, no, t], i) => {
        const k = n[i], kept = i === 0 && s.a > 2;
        if (!k) return [rect("u" + i, x - 100, 210, 220, 118, C.slot, { r: 8, stroke: C.faint, sw: 1.5, dash: "4 5" }), label("un" + i, x + 10, 274, "no undo page yet", { anchor: "middle" })];
        const recs = Math.min(k - 1, i ? 5 : 1), done = i ? k > 6 : k > 2;
        return [
          rect("u" + i, x - 100, 210, 220, 118, C.board, { r: 8, stroke: s.lock === t ? C.yellow : C.violet, sw: s.lock === t ? 3 : 1.5, dash: null }),
          label("un" + i, x - 88, 230, `undo page ${no}`, { fill: C.light, size: 13 }),
          rect(`lh${i}`, x - 88, 242, 40, 46, done ? C.held : C.violet, { r: 4 }), text(`lt${i}`, x - 68, 271, t, { size: 15, fill: "#ffffff", anchor: "middle" }),
          Array.from({ length: recs }, (_, j) => rect(`r${i}.${j}`, x - 43 + j * 31, 242, 27, 46, s.lock === t && !done ? C.yellow : C.old, { r: 4, delay: j * 70 })),
          label("uw" + i, x - 88, 314, !done ? `used by ${t}` : kept ? "ready for the next one" : "waits for purge", { fill: C.lilac }),
          used[i] && arrow("w" + i, SX - 12 + i * SW + 26, SY + 40, x + 10, 206, { stroke: s.lock === t ? C.yellow : C.lilac, sw: s.lock === t ? 3 : 2, bend: 14 }),
        ];
      }),
      hist.length > 0 && label("ho", 490, 152, "newest first", {}),
    ];
  },
});

// ------------------------------------------------------------- 2. spread

machine("spread", {
  title: "Eight writers and their segments",
  middle: true,
  alt: "Eight writers change rows at the top. For each undo record they come down to their segment, where only one at a time gets in. With one segment nearly all of them wait in one queue. With four they spread out.",
  h: 424,
  setup(m) {
    const TICK = 520, LAST = 40, RECS = 3, N = 8;
    let segs = 1, all, trx, turn, held, bars, tick, done, still, uid, told;
    const X = i => 58 + i * 88;
    const tell = s => { if (s !== told) m.say(told = s); };
    // A writer: `work` moves at its row, then the segment's mutex for one
    // move. After the last undo record comes the commit.
    const begin = w => { w.t = trx++; w.seg = turn++ % segs; w.left = RECS + 1; w.work = 1 + (w.t * 5 + w.i) % 3; w.state = "row"; };

    function reset() {
      trx = 31; turn = 0; tick = 0; uid = 0; done = []; still = []; told = "";
      held = Array(segs).fill(null); bars = Array.from({ length: segs }, () => []);
      all = Array.from({ length: N }, (_, i) => ({ i }));
      all.forEach(begin);
      if (calm.matches) {
        // Nothing moves by itself then, so show how it looks after a while.
        while (tick < LAST) round();
        draw(0);
        return tell(`This is the picture after ${LAST} moves. ${segs === 1 ? "Most writers stand in the queue. Now try more segments." : "Compare the two numbers at the top with those for one segment."}`);
      }
      draw(0);
      tell(segs === 1 ? "One segment. Whoever has an undo record to write has to come to the same place."
        : `${segs === 2 ? "Two" : "Four"} segments. Each new transaction gets the next one in turn.`);
    }

    function draw(dur = TICK) {
      const W = (704 - (segs - 1) * 12) / segs, L = s => 14 + s * (W + 12);
      const queue = Array.from({ length: segs }, (_, s) => all.filter(w => w.state === "wait" && w.seg === s).sort((a, b) => a.since - b.since));
      const row = Math.min(N, Math.floor(W / 44));
      const place = w => {
        if (w.state === "row") return [X(w.i), 88];
        const mid = L(w.seg) + W / 2;
        if (w.state === "in") return [mid, 300];
        const i = queue[w.seg].indexOf(w), n = queue[w.seg].length, r = Math.floor(i / row), here = Math.min(row, n - r * row);
        return [mid + (i % row - (here - 1) / 2) * 44, 226 - r * 32];
      };
      m.draw([
        meter("mw", 14, 18, "waiting, on average", tick < LAST ? "..." : (still.reduce((a, n) => a + n, 0) / LAST).toFixed(1), { size: 22, alert: segs === 1 && tick >= LAST }),
        meter("md", 718, 18, `commits in ${LAST} moves`, tick < LAST ? "..." : done.length, { size: 22, anchor: "end" }),
        label("lr", 366, 30, "at work on their rows", { anchor: "middle", size: 13 }),
        all.map(w => rect("d" + w.i, X(w.i) - 32, 66, 64, 44, C.sheet, { r: 5 })),
        label("lq", 366, 140, "waiting for the mutex", { anchor: "middle", size: 13 }),
        held.map((w, s) => [
          rect(`g${segs}.${s}`, L(s), 256, W, 154, C.board, { r: 8, stroke: w ? C.yellow : C.edge, sw: w ? 3 : 1.5 }),
          mutex(`l${segs}.${s}`, L(s) + 26, 284, w),
          label(`n${segs}.${s}`, L(s) + 14, 398, segs > 2 ? `segment ${s + 1}` : segs === 1 ? "the only segment" : `rollback segment ${s + 1}`, { fill: C.light, size: 13 }),
          rect(`u${segs}.${s}`, L(s) + 12, 330, W - 24, 46, C.slot, { r: 5 }),
          bars[s].slice(-Math.floor((W - 34) / 15)).map((b, i) => rect(`b${segs}.${b.id}`, L(s) + 18 + i * 15, 337, 11, 32, b.end ? C.violet : b.id === uid - 1 || b.at === tick ? C.yellow : C.old, { r: 2 })),
        ]),
        all.map(w => { const [x, y] = place(w); return chip("w" + w.i, x, y, w.t, { w: 40, h: 26, size: 14, fill: w.state === "in" ? C.yellow : w.state === "wait" ? C.metal : C.violet, ink: w.state === "row" ? "#ffffff" : C.ink }); }),
      ], dur);
    }

    function round() {
      tick++;
      done = done.filter(t => t > tick - LAST);
      // Who has held a mutex for a move lets go of it.
      held.forEach((w, s) => {
        if (!w) return;
        held[s] = null;
        if (--w.left === 0) { done.push(tick); begin(w); } else { w.state = "row"; w.work = (w.t + w.left) % 3; }
      });
      for (const w of all) if (w.state === "row" && --w.work < 0) { w.state = "wait"; w.since = tick + w.i / N; }
      held.forEach((_, s) => {
        const w = all.filter(w => w.state === "wait" && w.seg === s).sort((a, b) => a.since - b.since)[0];
        if (!w) return;
        held[s] = w; w.state = "in";
        bars[s] = [...bars[s], { id: uid++, end: w.left === 1, at: tick }].slice(-50);
      });
      const n = all.filter(w => w.state === "wait").length;
      still = [...still, n].slice(-LAST);
    }

    async function step() {
      round();
      if (tick === 6) tell(segs === 1 ? "The writers are at different rows, but they all need the same mutex. The queue doesn't go away, because everybody comes back for the next record."
        : segs === 2 ? "Two segments, two queues. They are shorter, but writers still wait." : "Now several can write their undo at the same time. A writer only waits if another one is in the same segment.");
      if (tick === 24) tell(`A light bar is an undo record, and a violet one is a commit. After its commit, a writer starts a new transaction${segs === 1 ? "" : " and gets the next segment in turn"}.`);
      if (tick === LAST) tell(segs === 1 ? "On the left you see how many stand in the queue. Now try more segments." : "Compare the two numbers at the top with those for one segment.");
      draw();
      await m.wait(TICK);
    }
    m.choose(m.group("segments in use"), [[1, "1"], [2, "2"], [4, "4"]], segs, v => { segs = v; m.restart(reset); });
    if (calm.matches) m.button(m.group("time"), "one move", step);
    m.speed();
    reset();
    return step;
  },
});

// ---------------------------------------------------------- 3 and 4. purge

/** Segments as rows: a mutex, the history list with the oldest log at the
 *  right, and the note. s.lists: logs, oldest first. s.look: purge reads the
 *  notes. s.at: the segment that purge has locked. s.commit: [segment, who]
 *  for a commit that holds a mutex. */
function lanes(s, { top = 34, gap = 58 } = {}) {
  const end = 500;
  return [
    label("hh", 100, 20, "history lists, the oldest log on the right", { size: 13 }),
    label("hn", 582, 20, "note", { size: 13, anchor: "middle" }),
    s.lists.map((logs, i) => {
      const y = top + i * gap, on = s.at === i, other = s.commit?.[0] === i, first = logs[0];
      const best = s.look && first !== undefined && first === Math.min(...s.lists.flatMap(l => l.slice(0, 1)));
      return [
        rect("r" + i, 14, y, 516, 46, C.board, { r: 8, stroke: on || other ? C.yellow : C.edge, sw: on || other ? 3 : 1.5 }),
        mutex("m" + i, 40, y + 28, on || other, { k: .85 }),
        label("n" + i, 62, y + 28, i + 1, { size: 15, fill: C.light }),
        rect("l" + i, 88, y + 7, 434, 32, C.slot, { r: 5 }),
        !logs.length && !other && label("e" + i, 304, y + 28, "empty", { anchor: "middle" }),
        logs.map((t, j) => chip("t" + t, end - 14 - j * 66, y + 23, t, { w: 54, h: 26, size: 15, fill: s.lost === t ? C.held : C.old, ink: s.lost === t ? C.light : C.ink, from: { x: 120 }, to: s.lost === t ? {} : { x: 662, y: 150, o: 0, dur: 500 } })),
        other && s.commit[1] && chip("cm", 340, y + 23, s.commit[1], { w: 98, h: 26, size: 13, fill: C.yellow }),
        rect("o" + i, 552, y + 7, 60, 32, best ? C.yellow : C.sheet, { r: 4, stroke: s.look ? C.yellow : C.sheet, sw: s.look ? 3 : 1 }),
        text("ot" + i, 582, y + 28, first ?? "none", { size: first ? 16 : 13, anchor: "middle", fill: C.ink }),
      ];
    }),
  ];
}
/** Purge, and the logs it has read. */
const purger = (s, h, y) => [
  rect("pb", 634, 34, 84, h, C.slot, { r: 8, stroke: s.look || s.at !== null ? C.yellow : C.faint, sw: s.look || s.at !== null ? 3 : 1.5 }),
  text("pt", 676, 34 + h / 2 - 16, "purge", { size: 15, anchor: "middle" }),
  s.look ? lens("pl", 676, 34 + h / 2 + 16, "", { fill: C.yellow }) : label("pw", 676, 34 + h / 2 + 12, s.at !== null ? `in ${s.at + 1}` : "", { size: 13, anchor: "middle", fill: C.yellow }),
  label("dl", 14, y, "read by purge, in this order", { size: 13 }),
  rect("db", 14, y + 10, 704, 44, C.slot, { r: 8 }),
  s.done.map((t, i) => chip("d" + t, 54 + i * 66, y + 32, t, { w: 54, h: 26, size: 15, fill: C.violet, ink: "#ffffff", from: { y: y - 40 } })),
  !s.done.length && label("de", 366, y + 37, "nothing yet", { anchor: "middle" }),
];

story("order", {
  title: "The oldest log of all",
  middle: true,
  alt: "Four segments with a history list each. Beside each is a note with the number of its oldest log. Purge reads the four notes, and locks only the segment with the lowest number.",
  h: 348,
  steps: [
    { say: "Eight transactions have committed in four segments. The numbers say in which order. Within each list they are sorted, but the next one may be in any segment.", st: { lists: [[43, 47], [41, 42], [44, 48], [45, 46]], done: [], at: null, look: false } },
    { say: "Purge begins. It reads the four notes and takes no mutex for that. The lowest number is 41, in segment 2.", st: { look: true } },
    { say: "Now it locks segment 2, and only that one. It reads the log of 41, and the note changes to 42.", st: { look: false, at: 1, lists: [[43, 47], [42], [44, 48], [45, 46]], done: [41] } },
    { say: "It looks at the notes again. 42 is the lowest, so it stays in segment 2. Then this list is empty, and the note says so.", st: { lists: [[43, 47], [], [44, 48], [45, 46]], done: [41, 42] } },
    { say: "43 is next, in segment 1. Meanwhile a transaction commits in segment 2. Purge isn't there any more, so neither has to wait for the other.", st: { at: 0, lists: [[47], [], [44, 48], [45, 46]], done: [41, 42, 43], commit: [1, "commit 49"] } },
    { say: "The log of 49 is in its list, and the note of segment 2 says 49. Purge is already in segment 3, for number 44.", st: { at: 2, commit: null, lists: [[47], [49], [48], [45, 46]], done: [41, 42, 43, 44] } },
    { say: "45 and 46 follow, both from segment 4, and then 47 from segment 1.", st: { at: 0, lists: [[], [49], [48], []], done: [41, 42, 43, 44, 45, 46, 47] } },
    { say: "After 48, this batch is over. 49 came after it had begun, so the next batch takes it. The order is the same as with a single list, and at each step purge locked only the segment it needed.", st: { at: null, lists: [[], [49], [], []], done: [41, 42, 43, 44, 45, 46, 47, 48] } },
  ],
  draw: s => [lanes(s), purger(s, 220, 284)],
});

story("late", {
  title: "Overtaken on the way to the list",
  middle: true,
  alt: "Two segments. Transaction 51 has its number, but its log isn't in the list yet when purge looks. Without a limit, purge takes 52 first and 51 is lost. With a limit, purge waits for 51.",
  h: 300,
  steps: [
    { say: "Transaction 51 is in the middle of its commit in segment 1. It has its number, but its log isn't in the list yet. Transaction 52 got its number later and is already done.", st: { lists: [[], [52]], done: [], at: null, look: false, commit: [0, "commit 51"], limit: "none" } },
    { say: "First, purge without a limit. It reads the notes. The one of segment 1 says “none”, so 52 seems to be the oldest.", st: { look: true } },
    { say: "It reads the log of 52. From now on it assumes that everything below 52 is done.", st: { look: false, at: 1, lists: [[], []], done: [52] } },
    { say: "Only now does the log of 51 arrive.", st: { at: null, commit: null, lists: [[51], []] } },
    { say: "If purge cleans up now, it throws away all logs below 52, and 51 is one of them. Nobody has read it. The rows that 51 deleted would stay in the table for ever.", st: { at: 0, lists: [[51], []], lost: 51 } },
    { say: "The same moment again, but this time purge opens its view first. The view knows that 51 is still committing. So the limit is 51, and only lower numbers may be taken.", st: { at: null, lost: null, lists: [[], [52]], done: [], commit: [0, "commit 51"], limit: "51" } },
    { say: "Purge reads the notes. The lowest number is 52, and that isn't below 51. So there is nothing to do yet.", st: { look: true } },
    { say: "The commit of 51 is finished. The next batch opens a new view. Nobody is committing now, and the next number will be 53. That is the limit.", st: { look: false, commit: null, lists: [[51], [52]], limit: "53" } },
    { say: "Now the notes tell everything there is to know. Purge takes 51 first, and then 52.", st: { at: 1, lists: [[], []], done: [51, 52] } },
  ],
  draw: s => [
    lanes(s), purger(s, 104, 232),
    label("ll", 14, 180, "limit for purge", { size: 13 }),
    chip("lv", 190, 176, s.limit === "none" ? "none" : `below ${s.limit}`, { w: 92, h: 28, size: 15, fill: s.limit === "none" ? C.board : C.yellow, ink: s.limit === "none" ? C.light : C.ink }),
    s.lost && label("lx", 718, 180, "51 is thrown away unread", { size: 13, anchor: "end", fill: C.yellow }),
  ],
});
