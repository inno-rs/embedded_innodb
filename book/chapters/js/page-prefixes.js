// Chapter 1.2: key prefixes in the page directory, a plan (issue #304). The
// figures use the slots and groups of the real page in page-bytes.js. For other
// types of key, its 300 rows get other keys, encoded as in src/rem/rem0key.rs.
"use strict";

const bytesOf = s => [...new TextEncoder().encode(s)], four = n => [24, 16, 8, 0].map(s => n >>> s & 255);
const flipped = n => [128, ...four(n).slice(1)];           // INT UNSIGNED, up to 2 ** 24
const IDS = ROWS.slice(1, -1).map(r => r.id);
const CITIES = ["Berlin", "Madrid", "Oslo"], city = id => CITIES[id * 7 % 3];
const user = id => "user" + String(id).padStart(6, "0");
// name: the key of a row, and what to call it. All columns are NOT NULL.
const TYPES_OF_KEY = {
  "INT": { key: flipped, name: String },
  "BIGINT": { key: id => [128, 0, 0, 0, ...four(id)], name: String },
  "text": { key: id => [...bytesOf(user(id)), 0x20, 1], name: user },
  "city and id": { key: id => [...bytesOf(city(id)), 0x20, 1, ...flipped(id)], name: id => `${city(id)} ${id}`, ids: [...IDS].sort((a, b) => CITIES.indexOf(city(a)) - CITIES.indexOf(city(b)) || a - b) },
};
/** Puts the keys of a type on the page, and finds what they all begin with. */
function pageOf(type) {
  const { key, name, ids = IDS } = TYPES_OF_KEY[type], keys = [null, ...ids.map(key), null];
  let shared = 0;
  while (keys.slice(1, -1).every(k => k[shared] === keys[1][shared])) shared++;
  return { type, keys, ids, shared, name: pos => pos === 0 ? "infimum" : pos === keys.length - 1 ? "supremum" : name(ids[pos - 1]) };
}
const next4 = (key, from) => [0, 1, 2, 3].map(i => key[from + i] ?? 0);

/** The search of the plan, for a key that begins with the shared prefix. Slots
 *  before `lt` have a smaller prefix, slots from `le` on a larger one. */
function prefixSearch(page, key, from = page.shared) {
  const want = next4(key, from), order = SLOT_POS.map((pos, n) => n === 0 ? -1 : n === SLOTS - 1 ? 1 : Math.sign(byteOrder(next4(page.keys[pos], from), want)));
  const lt = order.filter(o => o < 0).length, le = lt + order.filter(o => o === 0).length;
  return { want, order, lt, le, ...halveAndWalk(page.keys, key, lt - 1, le) };
}
const NUMBER = ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
const records = n => `${NUMBER[n] ?? n} record${n === 1 ? "" : "s"}`;
const upper = s => s[0].toUpperCase() + s.slice(1);

// ------------------------------------- The directory, today and then: `beside`

story("beside", {
  title: "The directory today, and the one of the plan",
  alt: "Today's directory is a row of 56 slots of 2 bytes, 112 bytes in all. The planned one has a second row beside it with 4 bytes of a key for each slot, 224 bytes.",
  h: 452,
  steps: [
    { say: "The directory of the page from the last chapter. It has 56 slots, and each is a pointer of 2 bytes. Four of them are enlarged. To find out which key is behind a pointer, one has to go there.", st: {} },
    { say: "In the new directory, each slot would get 4 bytes of its record's key as well. The search could look at those first.", st: { add: true } },
    { say: "Slot 12 is number 12 in both rows, so nothing has to say which prefix belongs to which pointer.", st: { pair: true } },
    { say: "The prefixes would lie in a row of their own and not between the pointers. That way a processor can fetch many of them in one piece, with nothing in between that it doesn't need.", st: { pair: false, pack: true } },
    { say: "The row of prefixes would take 224 bytes on this page. That is 1.4 percent of the page, or three quarters of a byte for each of its 300 rows.", st: { pack: false, size: true } },
  ],
  draw(s) {
    const X = 14, B = 2, W = 2 * SLOTS * B, SX = i => 104 + i * 175, P = X + W + 12;
    return [
      text("t0", 14, 34, "today", { size: 18 }),
      rect("d0", X, 48, W, 34, C.board, { r: 4 }), Array.from({ length: SLOTS }, (_, i) => rect("p0." + i, X + i * 2 * B + .5, 51, 2 * B - 1, 28, C.lilac, { r: .5 })),
      text("m0", X + W + 14, 71, "56 pointers, 112 bytes", { size: 14, fill: C.lilac }),
      label("lv", 14, 224, "four slots, enlarged"),
      s.add && [
        text("t1", 14, 130, "planned: with prefixes", { size: 18 }),
        rect("d1", X, 144, W, 34, C.board, { r: 4 }), Array.from({ length: SLOTS }, (_, i) => rect("p1." + i, X + i * 2 * B + .5, 147, 2 * B - 1, 28, s.pair && i === 12 ? C.yellow : C.lilac, { r: .5 })),
        rect("d2", P, 144, 2 * W, 34, C.board, { r: 4, stroke: s.pack || s.size ? C.yellow : C.board, sw: 3 }), Array.from({ length: SLOTS }, (_, i) => rect("p2." + i, P + i * 4 * B + .5, 147, 4 * B - 1, 28, s.pair && i === 12 ? C.yellow : C.sheet, { r: .5 })),
        text("m1", X, 200, "112 bytes", { size: 14, fill: C.lilac }), text("m2", P, 200, "56 prefixes, 224 bytes", { size: 14, fill: s.size ? C.yellow : C.light }),
      ],
      [10, 11, 12, 13].map((n, i) => {
        const row = ROWS[SLOT_POS[n]], hot = s.pair && n === 12;
        return [
          label("n" + n, SX(i), 246, `slot ${n}`, { anchor: "middle", size: 13, fill: hot ? C.yellow : C.dim }),
          chip("v" + n, SX(i), 276, hexes(PAGE.subarray(slotAt(n), slotAt(n) + 2)), { w: 76, h: 36, size: 17, fill: hot ? C.yellow : C.lilac }),
          s.add && chip("k" + n, SX(i), 320, hexes(flipped(row.id)), { w: 146, h: 36, size: 17, fill: hot ? C.yellow : C.sheet, from: { y: 392, o: 0 } }),
          line("w" + n, SX(i), s.add ? 340 : 296, SX(i), 392, { stroke: C.faint, sw: 1.5, head: true }),
          chip("r" + n, SX(i), 412, `row ${row.id}`, { w: 146, h: 32, size: 15, fill: C.board, ink: C.light }),
        ];
      }),
    ];
  },
});

// ------------------------------------------ What keys begin with: `starts`

{
  const pages = Object.fromEntries(Object.keys(TYPES_OF_KEY).map(t => [t, pageOf(t)])), at = [5, 60, 122, 178, 236, 291];
  const S = pages.text.shared;
  story("starts", {
    title: "The first bytes of six keys",
    alt: "Six keys of one page as bytes, for four types of key. A frame marks the four bytes that the directory would hold. For BIGINT and text the first four are always the same, and the four after the shared prefix are not.",
    h: 420,
    steps: [
      { say: "Six of the 300 keys, with INT as the type. The four bytes in the frame are the whole key. It couldn't be better.", st: { t: "INT", from: 0 } },
      { say: "The same numbers as BIGINT, with 8 bytes each. Now the first four bytes are the same in every key. A directory full of them would tell the search nothing.", st: { t: "BIGINT" } },
      { say: "So the page would store what all its keys begin with, but only once. The slots get the 4 bytes after that. Here only two are left, so zeros fill the rest. That doesn't change the order.", st: { from: pages.BIGINT.shared } },
      { say: "Text has the same trouble. If every name begins with user, then so does every prefix.", st: { t: "text", from: 0 } },
      { say: `And the same cure. All keys on this page begin with ${ascii(pages.text.keys[1].slice(0, S))}. The next four bytes have the digits that are different.`, st: { from: S } },
      { say: "A key with two columns, a city and a number. The three cities have no beginning in common. The four bytes tell one city from another, but not two rows of the same city. Those still need their whole keys.", st: { t: "city and id", from: 0 } },
    ],
    draw(s) {
      const p = pages[s.t], W = 38, X = i => 186 + i * W, Y = i => 144 + i * 44, once = s.from > 0;
      const box = (id, x, y, b, fill, ink, o) => group(id, x, y, [rect(id + ".r", -17, -16, 34, 32, fill ?? "#1f1138", { r: 4, stroke: fill ?? C.faint, sw: 1, dash: fill ? null : "3 4" }), text(id + ".t", 0, 5.5, hex2(b), { size: 15, anchor: "middle", fill: ink })], o);
      return [
        text("ty", 14, 38, s.t, { size: 20 }),
        label("ls", 14, 90, "stored once"),
        once ? p.keys[1].slice(0, s.from).map((b, i) => box(`sh${s.t}${i}`, X(i), 85, b, C.lilac, C.ink, { from: { y: Y(0), o: 0 } })) : text("none", X(0) - 17, 90, s.t === "INT" ? "nothing yet" : s.t === "city and id" ? "there is nothing to store" : "nothing yet", { size: 13, fill: C.faint }),
        at.map((pos, r) => {
          const key = p.keys[pos], cells = Array.from({ length: Math.max(key.length, s.from + 4) }, (_, i) => key[i]);
          return [
            text("n" + r, 14, Y(r) + 5, p.name(pos), { size: 15 }),
            cells.map((b, i) => {
              const on = i >= s.from && i < s.from + 4;
              return box(`c${s.t}${r}.${i}`, X(i), Y(r), b ?? 0, b === undefined ? null : on ? C.sheet : i < s.from ? C.board : C.board, b === undefined ? C.dim : on ? C.ink : i < s.from ? C.faint : C.dim);
            }),
          ];
        }),
        rect("frame", X(s.from) - 20, Y(0) - 21, 4 * W + 2, 5 * 44 + 42, null, { r: 7, stroke: C.yellow, sw: 3 }),
        text("fl", X(s.from) - 20, Y(5) + 44, "in the directory", { size: 13, fill: C.yellow }),
      ];
    },
  });
}

// ----------------------------------------- The search of the plan, in steps

/** `steps(found)` gives the captions. State: known, how much of the key has been
 *  used (0, "shared", "four"); round, the rows of prefixes compared; seen, the
 *  records visited; count, whether the counts are shown. */
function prefixStory(id, page, wantId, { steps, letters, ...opts }) {
  const key = TYPES_OF_KEY[page.type].key(wantId), found = prefixSearch(page, key), today = halveAndWalk(page.keys, key).seen.length;
  const want = page.name(page.ids.indexOf(wantId) + 1), show = b => letters ? ascii(b) : b.map(hex2).join("");
  story(id, {
    h: page.shared ? 500 : 440, hold: 4600, ...opts,
    steps: steps({ ...found, today, want }),
    draw(s) {
      const sh = page.shared, up = sh ? 0 : 60, CW = 88, X = c => 57 + c * CW, Y = r => 184 - up + r * 27;
      const seen = found.seen.slice(0, s.seen ?? 0), range = seen.findLast(c => c.slot !== null);
      return [
        label("lk", 14, 24, "looking for"), text("kn", 14, 50, want, { size: 18 }),
        label("ls", 188, 24, "the key"),
        key.map((b, i) => {
          const inShared = i < sh, inFour = i >= sh && i < sh + 4;
          return chip("k" + i, 206 + i * 40, 48, hex2(b), { w: 36, h: 32, size: 15, fill: inShared && s.known === "shared" ? C.yellow : inFour && s.known === "four" ? C.yellow : inShared && s.known ? C.lilac : C.sheet });
        }),
        s.known === "four" && Array.from({ length: Math.max(0, sh + 4 - key.length) }, (_, j) => chip("z" + j, 206 + (key.length + j) * 40, 48, "00", { w: 36, h: 32, size: 15, fill: "#1f1138", ink: C.dim, stroke: C.faint })),
        sh > 0 && [label("lp", 188, 92, "shared prefix of the page"), text("lp.v", 380, 92, page.keys[1].slice(0, sh).map(hex2).join(" "), { size: 13, fill: s.known === "shared" ? C.yellow : C.lilac })],
        label("lg", 14, Y(0) - 26, "the prefixes in the directory, slots 0 to 55"),
        s.round > 0 && s.round < 7 && Array.from({ length: 8 }, (_, c) => chip("copy" + c, X(c), 128, show(found.want), { w: 82, h: 26, size: 14, delay: c * 60, from: { x: 206 + sh * 40 + 60, y: 48, o: 0 } })),
        SLOT_POS.map((pos, n) => {
          const r = n >> 3, c = n % 8, o = found.order[n], done = r < (s.round ?? 0), ends = n === 0 || n === SLOTS - 1;
          const now = s.round === 1 && r === 0 || !s.end && seen.at(-1)?.slot === n;
          // Slots that the halving has ruled out.
          const out = range && o === 0 && (n < range.low || n > range.up);
          const [fill, ink] = !done ? [C.board, C.light] : out ? [C.slot, C.dim] : o < 0 ? [C.lilac, C.ink] : o === 0 ? [C.yellow, C.ink] : [C.slot, C.faint];
          return chip("s" + n, X(c), Y(r), ends ? (n ? "highest" : "lowest") : show(next4(page.keys[pos], sh)), { w: 82, h: 23, size: ends ? 12 : 13, fill, ink, delay: s.round === 7 ? r * 110 : 0, ...(now && { stroke: s.round === 1 ? C.yellow : C.sheet }) });
        }),
        s.count && [
          meter("m1", 14, 380 - up, "smaller", found.lt, { size: 26 }), meter("m2", 120, 380 - up, "equal", found.le - found.lt, { size: 26, alert: found.le > found.lt }),
        ],
        meter("m3", 562, 380 - up, "records visited", seen.length, { size: 26, alert: s.end }), s.end && text("m4", 610, 409 - up, `today ${today}`, { size: 14, fill: C.lilac }),
        s.group && label("lw", 14, 432 - up, "the records the search visits"),
        seen.map((c, i) => {
          const last = i === seen.length - 1 && !s.end;
          return [chip("v" + i, X(i) - 1, 456 - up, page.name(c.pos), { w: 80, h: 28, size: 12, fill: page.name(c.pos) === want ? C.yellow : C.sheet, stroke: last ? C.yellow : undefined, from: { y: 490 - up, o: 0 } }),
            label("vl" + i, X(i) - 1, 488 - up, c.slot === null ? "group" : `slot ${c.slot}`, { anchor: "middle" })];
        }),
      ];
    },
  });
}

/** What a visit to a record says, for a caption. */
const verdict = (c, page, want) => c.order === 0 ? `${page.name(c.pos)} is the one` : `${want} is ${c.order > 0 ? "larger" : "smaller"} than ${page.name(c.pos)}`;

{
  const page = pageOf("BIGINT");
  prefixStory("simd", page, 179, {
    title: "A search with prefixes",
    alt: "A search key is compared with the shared prefix of the page. Its next four bytes are compared with 56 prefixes, eight at once. The number of smaller ones gives the slot, and only the records of one group are visited.",
    steps: ({ lt, seen, up, today, want }) => [
      { say: `This is how a search for ${want} would go, on a page with BIGINT keys. The directory has 56 slots, and each would have 4 bytes of a key.`, st: { known: 0, round: 0 } },
      { say: "First the shared prefix. The search key begins with the same six bytes, so the rest has to decide. If it didn't, all keys of the page would be on the same side, and the search would be over.", st: { known: "shared" } },
      { say: "Then the next four bytes. The key has only two left, so zeros fill them up, as they do in the directory.", st: { known: "four" } },
      { say: "The four bytes are copied eight times, one copy above each of the first eight prefixes. Then a single instruction compares all eight pairs. It takes about as long as comparing one.", st: { round: 1 } },
      { say: "The same for the other six rows. That makes seven comparisons for the whole directory, and always seven, wherever the key is. The first and the last slot belong to infimum and supremum, which have no key.", st: { round: 7 } },
      { say: `Now count the prefixes that are smaller, the light ones. There are ${lt}, so these are slots 0 to ${lt - 1}. The key must be in the group of slot ${up}. No record has been visited so far.`, st: { count: true } },
      ...seen.map((c, i) => ({ say: `${i ? "" : "The rest is as today: walk through the group and compare whole keys. "}${upper(verdict(c, page, want))}${c.order < 0 ? ", so the search is over" : ""}.`, st: { seen: i + 1, group: true } })),
      { say: `${upper(records(seen.length))} instead of ${NUMBER[today]}. The jumps that halve the directory would be gone, and what replaces them would lie in one place.`, st: { end: true } },
    ],
  });
}
{
  const page = pageOf("city and id"), id = page.ids.find((x, i) => city(x) === "Madrid" && i > 170 && !SLOT_POS.includes(i + 1));
  prefixStory("equal", page, id, {
    title: "When many prefixes are equal",
    letters: true,
    alt: "A key of a city and a number. About a third of the prefixes are equal to that of the search key, so the search halves that range with whole keys, as today.",
    steps: ({ lt, le, seen, today, want }) => {
      const halves = seen.filter(c => c.slot !== null).length;
      return [
        { say: `The key with a city and a number, and a search for ${want}. The keys have no shared prefix. The bytes in the directory are written as letters here.`, st: { known: 0, round: 0 } },
        { say: "Take the first four bytes, Madr, and compare them with all 56 prefixes. Again seven comparisons.", st: { known: "four", round: 7, count: true } },
        { say: `${lt} are smaller, and ${le - lt} are equal. An equal prefix decides nothing. It only means that the difference comes later in the key, so a short prefix can't lead the search to a wrong place.`, st: {} },
        ...seen.map((c, i) => ({
          say: `${i === 0 ? "So the search halves the equal slots with whole keys, the way it does it today. " : i === halves ? "One group is left. " : ""}${upper(verdict(c, page, want))}${i === seen.length - 1 && c.order < 0 ? ", so the search is over" : ""}.`, st: { seen: i + 1, group: true },
        })),
        { say: `${upper(records(seen.length))} instead of ${NUMBER[today]}. With keys like this, there is little to gain.`, st: { end: true } },
      ];
    },
  });
}

// --------------------------------------------- The reader's own: `try`

machine("try", {
  title: "How many records does a search visit?",
  alt: "The 300 rows of the page as dots, in the order in which they lie on the page, once for today's search and once for the search with prefixes. The rows that a search visits light up.",
  h: 476,
  setup(m) {
    const pages = Object.fromEntries(Object.keys(TYPES_OF_KEY).map(t => [t, pageOf(t)]));
    const place = [...ROWS.slice(1, -1)].sort((a, b) => a.at - b.at).map(r => ROWS.indexOf(r));
    let type = "BIGINT", cut = true, pos = 1 + IDS.indexOf(179);
    const both = p => { const page = pages[type], key = page.keys[p]; return [halveAndWalk(page.keys, key), prefixSearch(page, key, cut ? page.shared : 0)]; };
    function show(dur = 500) {
      const page = pages[type], key = page.keys[pos], from = cut ? page.shared : 0, [now, then] = both(pos), want = page.name(pos);
      let sum = [0, 0];
      for (let p = 1; p <= IDS.length; p++) both(p).forEach((f, i) => { sum[i] += f.seen.length; });
      const side = (id, X, name, f, bar) => {
        const visited = new Map(f.seen.map(c => [c.pos, c]));
        return [
          text(id + "t", X, 122, name, { size: 18 }),
          meter(id + "m", X, 146, "records visited", f.seen.length, { size: 40, alert: true }),
          meter(id + "a", X + 342, 146, "average of all 300 keys", (sum[id === "a" ? 0 : 1] / 300).toFixed(1), { size: 20, anchor: "end" }),
          label(id + "l", X, 218, "slots"),
          SLOT_POS.map((_, n) => rect(id + "s" + n, X + 42 + n * 5.36, 206, 4.2, 16, bar(n), { r: 1 })),
          place.map((p, i) => {
            const v = visited.get(p);
            return circle(id + "d" + i, X + 7 + i % 20 * 17.2, 244 + Math.floor(i / 20) * 14.4, v ? 6.5 : 3, v ? (v.slot === null ? C.lilac : C.yellow) : C.edge);
          }),
        ];
      };
      m.draw([
        label("lk", 14, 24, "looking for"), text("lk.v", 14, 52, want, { size: 18 }),
        Array.from({ length: Math.max(key.length, from + 4) }, (_, i) => chip("k" + i, 196 + i * 38.5, 46, hex2(key[i] ?? 0), { w: 35, h: 32, size: 15,
          fill: key[i] === undefined ? "#1f1138" : i < from ? C.board : i < from + 4 ? C.yellow : C.sheet, ink: key[i] === undefined ? C.dim : i < from ? C.dim : C.ink, stroke: key[i] === undefined ? C.faint : undefined })),
        label("kl", 178, 84, `${from ? `${from} bytes shared by all keys, then ` : ""}the 4 bytes for the directory, in yellow`),
        line("mid", 366, 106, 366, 452, { stroke: C.board, sw: 1.5 }),
        side("a", 14, "today", now, n => now.seen.some(c => c.slot === n) ? C.yellow : C.board),
        side("b", 376, "with prefixes", then, n => then.order[n] < 0 ? C.lilac : then.order[n] === 0 ? C.yellow : C.board),
        circle("g1", 20, 466, 5, C.yellow), label("g1.t", 32, 470, "visited to halve the directory"), circle("g2", 276, 466, 5, C.lilac), label("g2.t", 288, 470, "visited in the walk through the group"),
      ], dur);
      const equal = then.le - then.lt;
      m.say(`Today a search for ${want} visits ${records(now.seen.length)}. With prefixes it would visit ${NUMBER[then.seen.length] ?? then.seen.length}. ${equal === 0 ? "No slot has the same prefix as the key, so only the walk is left."
        : equal === 1 ? "One slot has the same prefix as the key, so its record has to be compared too." : equal === SLOTS - 2 ? "All prefixes are the same, so they don't help at all." : `${equal} slots have the same prefix as the key, and the search has to halve those with whole keys.`}`);
    }
    m.choose(m.group("type of the key"), Object.keys(pages).map(t => [t, t]), type, t => { const id = pages[type].ids[pos - 1]; type = t; pos = 1 + pages[t].ids.indexOf(id); slide.value = pos; show(); });
    m.choose(m.group("take the 4 bytes"), [[true, "after the shared prefix"], [false, "from the start"]], cut, v => { cut = v; show(); });
    const slide = m.slider(m.group("key to look for"), 1, 300, pos, "Key to look for", v => { pos = v; show(250); });
    m.display.setAttribute("aria-live", "polite");
    show(0);
    return () => m.wait(1000);
  },
});
