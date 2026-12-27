// Chapter 1.5: which four bytes of a key the directory keeps (#799).
"use strict";

const BASE = "https://example.org/shop/";
/** The 4 bytes in a slot. A key that ends earlier is filled up with zeros. */
const slot4 = (key, from) => key.slice(from, from + 4).padEnd(4, "\0");
const seen4 = s => [...s].map(c => c === "\0" ? "00" : c);
const order = (a, b) => a < b ? -1 : a > b ? 1 : 0;

// --------------------------------------------------------------- 1. jump

{
  const KEYS = ["bag", "bed", "belt", "boots", "bowl", "cable", "cap", "chair", "clock", "cup", "desk", "dress", "drill", "duvet", "fan"].map(k => BASE + k);
  const WANT = ["candle", "book", "doll", "boots", "curtain", "bench", "dish", "cap", "eggs"].map(k => BASE + k);
  machine("jump", {
    title: "A search jumps through the directory",
    alt: "Fifteen slots with four bytes of a web address each. If the bytes are the first ones, all slots say http, and the search has to visit a record at every step. If they begin after the common beginning, most steps need no record.",
    h: 384,
    setup(m) {
      let from = 0, turn = 0, low = -1, up = KEYS.length, mid = null, visit = false, visits = 0, order4 = 0, went = null;
      const seen = { 0: [0, 0], [BASE.length]: [0, 0] };   // searches, visits
      const clear = () => { low = -1; up = KEYS.length; mid = null; visit = false; visits = 0; went = null; };
      m.choose(m.group("the 4 bytes begin"), [[0, "at the start"], [BASE.length, "after the common beginning"]], 0, v => { from = v; m.restart(clear); draw(); });
      m.speed();
      const W = 704 / KEYS.length, X = i => 14 + (i + .5) * W;
      const draw = (ms = 450) => {
        const want = WANT[turn % WANT.length];
        const average = f => seen[f][0] ? (seen[f][1] / seen[f][0]).toFixed(1) : "-";
        m.draw([
          text("wn", 14, 30, "looking for", { size: 13, fill: C.dim }), text("wk", 118, 30, want, { size: 15, fill: C.yellow }),
          seen4(slot4(want, from)).map((c, i) => chip("w" + i, X(mid ?? 7) - 27 + i * 18, 66, c, { w: 17, h: 26, size: c === "00" ? 9 : 13, fill: C.yellow })),
          KEYS.map((k, i) => {
            const on = i === mid, out = i <= low || i >= up;
            return [
              rect("s" + i, X(i) - W / 2 + 1, 92, W - 2, 62, on ? C.yellow : out ? C.slot : C.sheet, { r: 4 }),
              text("s4" + i, X(i), 128, seen4(slot4(k, from)).join("").replace(/00/g, "\u00b7"), { size: 14, anchor: "middle", fill: on || !out ? C.ink : C.dim }),
              label("sn" + i, X(i), 174, i, { anchor: "middle" }),
            ];
          }),
          rect("page", 14, 212, 704, 72, C.board, { r: 8 }),
          visit && [
            arrow("va", X(mid), 182, 366, 226, { stroke: C.yellow, sw: 3 }),
            chip("vr", 366, 248, KEYS[mid], { w: 330, h: 34, size: 15, fill: C.yellow }),
          ],
          !visit && text("rec", 366, 253, went ?? "the records of the page", { size: 14, anchor: "middle", fill: went ? C.light : C.dim }),
          meter("v", 14, 316, "records visited now", visits, { alert: visit }),
          meter("a", 262, 316, "on average, at the start", average(0)),
          meter("b", 504, 316, "after the common beginning", average(BASE.length)),
        ], ms);
      };
      draw(0);
      return async () => {
        clear();
        const want = WANT[turn % WANT.length], mine = slot4(want, from);
        draw(); m.say(`The search wants ${want.slice(BASE.length)}. It halves the directory, and first it only compares the 4 bytes.`);
        await m.wait(2200);
        while (up - low > 1) {
          mid = (low + up) >> 1; visit = false; went = null; draw();
          await m.wait(700);
          order4 = order(mine, slot4(KEYS[mid], from));
          if (!order4) {
            visit = true; visits++; draw();
            m.say(`Slot ${mid} has the same 4 bytes. They don't decide anything, so the search has to visit the record.`);
            await m.wait(1800);
            order4 = order(want, KEYS[mid]);
          } else {
            m.say(`The 4 bytes of slot ${mid} are ${order4 < 0 ? "larger" : "smaller"}. That is enough, and no record is needed.`);
            await m.wait(1500);
          }
          if (order4 < 0) up = mid; else low = mid;
          visit = false; draw(); await m.wait(600);
        }
        seen[from][0]++; seen[from][1] += visits;
        mid = null; went = low < 0 ? "before the first record" : `the place is behind ${KEYS[low].slice(BASE.length)}`;
        draw();
        m.say(`Found the place for ${want.slice(BASE.length)}, with ${visits === 1 ? "one visit" : visits + " visits"} to a record.`);
        await m.wait(2800);
        turn++;
      };
    },
  });
}

// --------------------------------------------------------------- 2. trap

{
  const LOW = BASE + "c", HIGH = BASE + "d", KEYS = ["cat/bed", "cat/bowl", "cat/food", "cat/toy"].map(k => BASE + k), CUP = BASE + "cup";
  const n = common(LOW, HIGH), own = commonOf(KEYS), less = commonOf([...KEYS, CUP]);
  story("trap-figure", {
    title: "The limits and the records",
    alt: "Four web addresses that all begin with cat. Their limits only have the part before that in common. Four bytes taken right after the common beginning of the limits are the same in every slot.",
    h: 366, hold: 4800,
    steps: [
      { say: `A page with web addresses. Its limits are the short separators c and d, behind ${BASE}. So they have ${n} bytes in common, and the records leave these out.`, st: { keys: KEYS, from: null } },
      { say: "The slots could take the next 4 bytes. But all records here are about cats. The page can't rely on that, because the limits would let cup in as well. So every slot says cat/, which helps nobody.", st: { from: n } },
      { say: `The records have ${own} bytes in common at the moment. If the 4 bytes begin after these, all four slots are different.`, st: { from: own } },
      { say: `Now cup arrives. The records have only ${less} bytes in common, so all slots are written anew. The records themselves don't change, and none of them grows.`, st: { keys: [...KEYS, CUP], from: less, cup: true } },
    ],
    draw(s) {
      const X = 190, Y = i => 150 + i * 42, look = () => ({ fill: C.lilac });
      return [
        text("ln", 14, 41, "low key", { size: 14, fill: C.lilac }), chip("lb", X - 24, 36, "...", { w: 44, h: 28, ...LEFT_OUT }), letters("low", X, 36, LOW.slice(n), { look }),
        text("hn", 14, 77, "high key", { size: 14, fill: C.lilac }), chip("hb", X - 24, 72, "...", { w: 44, h: 28, ...LEFT_OUT }), letters("high", X, 72, HIGH.slice(n), { look }),
        text("on", 262, 41, "stored once", { size: 14, fill: C.lilac }), chip("once", 542, 36, BASE, { w: 344, h: 28, size: 14, fill: C.lilac }),
        label("lr", X, 118, "the rest in the records", { size: 13 }), s.from !== null && label("ls", 560, 118, "in the slots", { size: 13 }),
        s.keys.map((k, r) => [
          text("n" + r, 14, Y(r) + 5, `record ${r + 1}`, { size: 14, fill: k === CUP ? C.yellow : C.light }),
          chip("c" + r, X - 24, Y(r), "...", { w: 44, h: 28, ...LEFT_OUT }),
          letters("r" + r, X, Y(r), k.slice(n), { look: i => { const on = s.from !== null && i >= s.from - n && i < s.from - n + 4; return { fill: on ? C.yellow : C.sheet }; } }),
          s.from !== null && seen4(slot4(k, s.from)).map((c, i) => chip(`f${r}.${i}`, 572 + i * 30, Y(r), c, { w: 27, h: 30, size: c === "00" ? 11 : 14, fill: C.yellow })),
        ]),
      ];
    },
  });
}

// --------------------------------------------------------------- 3. ends

{
  // The separators of an inner page whose limits both begin with an s.
  const SEPS = ["sc", "sm", "smyth", "smythe, b", "sn", "st"], CUT = 1;
  const result = (want, k, mark) => {
    const o = order(slot4(want, CUT), slot4(k, CUT));
    if (o) return { o, by: "bytes" };
    // The separator ends inside the slot, so it is the beginning of the key.
    if (mark && k.length <= CUT + 4) return { o: 1, by: "mark" };
    return { o: order(want, k) || 1, by: "record" };
  };
  const step = (want, mark) => { const rs = SEPS.map(k => result(want, k, mark)); return { want, mark, rs, child: rs.filter(r => r.o > 0).length - 1, visits: rs.filter(r => r.by === "record").length }; };
  const snow = step("snow, jon", false), anna = step("smythe, anna", false), marked = step("smythe, anna", true);
  story("ends-figure", {
    title: "When the whole key is in the slot",
    alt: "Six short separators of an inner page. After the common first letter, five of them fit into the four bytes of a slot. A mark says that the key ends there.",
    h: 372, hold: 4800,
    steps: [
      { say: "An inner page with short separators. All begin with s, which is stored once. What is left of most of them fits into the 4 bytes, and the rest of a slot is filled with zeros. In this figure, every pointer has a slot.", st: { want: null, mark: false, rs: [], child: null } },
      { say: `A search for snow, jon. The 4 bytes tell all six apart from it, so the search knows its child without having read a record.`, st: snow },
      { say: `A search for smythe, anna. Two slots have the same 4 bytes, myth. Neither says whether its key goes on behind them, so the search has to look at ${anna.visits} records.`, st: anna },
      { say: "Suppose a slot could say that its key ends here. smyth has such a mark. The search key begins with smyth, so it can't be before it, and the record isn't needed.", st: marked },
      { say: "The other separator goes on after myth, so it has no mark, and its record has to be read. It is smythe, b, and that is above the search key. The search takes the child of smyth.", st: { last: true } },
    ],
    draw(s) {
      const Y = i => 104 + i * 44;
      return [
        s.want && [text("wn", 14, 35, "looking for", { size: 14, fill: C.dim }), letters("w", 126, 30, s.want, { look: i => ({ fill: i < CUT ? C.lilac : i < CUT + 4 ? C.yellow : C.sheet }) })],
        label("l0", 14, 72, "separator", { size: 13 }), label("l1", 300, 72, "in the slot", { size: 13 }), s.want && label("l2", 492, 72, "the search key is", { size: 13 }),
        SEPS.map((k, i) => {
          const r = s.rs[i], ends = k.length <= CUT + 4, read = r?.by === "record", child = s.last && s.child === i;
          return [
            child && rect("child", 6, Y(i) - 20, 716, 40, C.board, { r: 6 }),
            letters("k" + i, 14, Y(i), k, { look: j => j < CUT ? LEFT_OUT : { fill: read ? C.yellow : C.sheet } }),
            seen4(slot4(k, CUT)).map((c, j) => chip(`f${i}.${j}`, 314 + j * 30, Y(i), c, { w: 27, h: 30, size: c === "00" ? 11 : 14, fill: c === "00" ? C.held : C.lilac, ink: c === "00" ? C.sheet : C.ink })),
            s.mark && ends && chip("m" + i, 442, Y(i), "end", { w: 40, h: 24, size: 12, fill: r?.by === "mark" ? C.yellow : C.violet, ink: r?.by === "mark" ? C.ink : C.sheet }),
            r && text("r" + i, 492, Y(i) + 5, (r.o > 0 ? "not below it" : "below it") + (read ? ", says the record" : ""), { size: 13, fill: r.by === "bytes" ? C.dim : C.yellow }),
          ];
        }),
      ];
    },
  });
}
