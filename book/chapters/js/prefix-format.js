// The prefix format (docs/design/page-format.md, and
// PageTail in src/page/page0page.rs). The slots are those of the real page in
// page-bytes.js, whose keys are of type INT.
"use strict";

const INTS = pageOf("INT"), PLACES = pageOf("city and id"), TAIL = 16336, HIGH = 10, NEXT_PAGE = 400;
const show = b => b.map(x => x > 32 && x < 127 ? String.fromCharCode(x) : hex2(x));

// ---------------------------------------------------------------- 1. end

story("end", {
  title: "The end of a page",
  alt: "The last bytes of a page. In the plain format the slots of 2 bytes end at the trailer. In the prefix format each slot has 6 bytes, and the high key and a tail of 40 bytes lie between the slots and the trailer.",
  h: 300,
  steps: [
    { say: "The end of the accounts page, in the plain format. The directory grows down from the trailer, so slot 0 is the last one. Each slot is a pointer of 2 bytes.", st: { cut: 0 } },
    { say: "In the prefix format, a slot has 6 bytes. First come 4 bytes of the key, and then the same pointer as before. Slot 0 is infimum, which has no key, so it gets zeros.", st: { slots: true } },
    { say: "All keys of this page begin with 80 00. The page stores that once, in a fixed area of 40 bytes in front of the trailer. This area is called the tail.", st: { tail: true } },
    { say: "The accounts fit on one page, so there is no page to the right and no limit. Suppose there were one, and it began with row 400. Then the limit would go here, between the directory and the tail.", st: { high: true } },
    { say: "The high key can be short or long, so the directory begins further down or further up. The tail is always at the same place, and it has the length of the high key. That is how a search finds the first slot.", st: { mark: true } },
  ],
  draw(s) {
    const top = 84, h = 62, R = 718, w = { slot: s.slots ? 128 : 60, high: s.high ? 104 : 0, tail: s.tail ? 124 : 0, trailer: 62 };
    const tailAt = R - w.trailer - w.tail, highAt = tailAt - w.high, slotAtX = n => highAt - (n + 1) * w.slot;
    const end = 16376 - (s.tail ? 40 : 0) - (s.high ? HIGH : 0), size = s.slots ? 6 : 2, n = s.high ? 3 : s.slots ? 4 : 6;
    const mark = (id, x, v, on) => [line("k" + id, x, top + h, x, top + h + 12, { stroke: C.edge, sw: 1.5 }), text("o" + id, x, top + h + 27, v, { size: 12, anchor: "middle", fill: on ? C.yellow : C.dim })];
    return [
      rect("page", 14, top, 704, h, C.board, { r: 6 }),
      label("grow", 14, top + h + 27, "<- free space, then the rows", { size: 13 }),
      Array.from({ length: n }, (_, i) => {
        const x = slotAtX(i), row = ROWS[SLOT_POS[i]], key = INTS.keys[SLOT_POS[i]];
        return [
          rect("s" + i, x + 2, top + 4, w.slot - 4, h - 8, C.slot, { r: 4 }),
          text("sn" + i, x + w.slot / 2, top - 14, s.slots ? `slot ${i}` : i, { size: 13, anchor: "middle", fill: C.lilac }),
          s.slots && chip("sp" + i, x + 41, top + h / 2, key ? next4(key, INTS.shared).map(hex2).join(" ") : "00 00 00 00", { w: 76, h: 40, size: 10.5, fill: s.tail ? C.sheet : C.yellow }),
          chip("sr" + i, x + w.slot - (s.slots ? 26 : 30), top + h / 2, hex2(row.at >> 8) + " " + hex2(row.at & 255), { w: 44, h: 40, size: 12, fill: C.lilac }),
        ];
      }),
      s.high && [rect("hk", highAt + 2, top + 4, w.high - 4, h - 8, s.mark ? C.sheet : C.yellow, { r: 4 }), text("ht", highAt + w.high / 2, top + 36, "high key", { size: 14, anchor: "middle", fill: C.ink }), label("hn", highAt + w.high / 2, top - 14, `${HIGH} bytes`, { size: 13, anchor: "middle", fill: C.lilac })],
      s.tail && [rect("tl", tailAt + 2, top + 4, w.tail - 4, h - 8, s.high ? C.sheet : C.yellow, { r: 4 }), text("tt", tailAt + w.tail / 2, top + 36, "tail", { size: 14, anchor: "middle", fill: C.ink }), label("tn", tailAt + w.tail / 2, top - 14, "40 bytes", { size: 13, anchor: "middle", fill: C.lilac })],
      rect("tr", R - w.trailer + 2, top + 4, w.trailer - 4, h - 8, C.lilac, { r: 4 }), text("trt", R - w.trailer / 2, top + 36, "trailer", { size: 12, anchor: "middle", fill: C.ink }),
      label("trn", R - w.trailer / 2, top - 14, "8 bytes", { size: 13, anchor: "middle", fill: C.lilac }),
      mark("a", slotAtX(0), end - size, s.mark), s.high && mark("b", highAt, end), s.tail && mark("c", tailAt, TAIL), mark("d", R - w.trailer, 16376),
      s.tail && [
        label("in", 14, 214, "in the tail", { size: 13 }),
        [["shared prefix", "80 00", 128], ["its length", "2", 100], ["flags", "none", 92], ["length of the high key", s.high ? HIGH : "0", 178], ["where its key begins", s.high ? HIGH - 4 : "0", 166]].map(([name, v, cw], i, all) => {
          const x = 14 + all.slice(0, i).reduce((a, c) => a + c[2] + 10, 0), on = s.mark && i === 3;
          return [rect("f" + i, x, 224, cw, 56, C.slot, { r: 6, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1 }), label("fn" + i, x + 10, 242, name), text("fv" + i, x + 10, 267, v, { size: 16, fill: on ? C.yellow : C.light })];
        }),
      ],
    ];
  },
});

// ------------------------------------------------------------- 2. limit

story("limit", {
  title: "From a pointer to a high key",
  alt: "The pointer to the next page consists of a header, a key and a page number. The high key is the same without the page number.",
  h: 262,
  steps: [
    { say: "This is the pointer that the father has for the page on the right. It is a small record: a header, the key where that page begins, and the number of the page. Row 400 is the first one there.", st: {} },
    { say: "The high key is the same thing without the page number. The number would be there twice, because the page has a link to its right neighbour anyway.", st: { copy: true } },
    { say: "It keeps the header of a record, although it isn't one. That way a search compares it with the same code as a row. The key is after the header.", st: { head: true } },
    { say: "If the father has no pointer to that page yet, it can be put together from the high key and the link.", st: { head: false, back: true } },
  ],
  draw(s) {
    const header = ["00", "00", "00", "19", "FF", "E4"], key = flipped(NEXT_PAGE).map(hex2), page = ["00", "00", "00", "09"], B = 38, X = i => 180 + i * B;
    const row = (id, y, bs, col, o) => bs.map((b, i) => chip(id + i, X(i) + 16, y, b, { w: 34, h: 36, size: 14, ...col(i), ...o?.(i) }));
    const paint = i => i < 6 ? { fill: C.violet, ink: C.sheet } : i < 10 ? { fill: s.head ? C.yellow : C.sheet } : { fill: s.back ? C.yellow : C.lilac };
    const zeros = ["00", "00", "00", "01", "00", "00"];
    return [
      label("h0", X(3) - 2, 40, "header", { size: 13, anchor: "middle" }), label("h1", X(8) - 2, 40, "key", { size: 13, anchor: "middle" }), label("h2", X(12) - 2, 40, "page number", { size: 13, anchor: "middle" }),
      text("n0", 14, 82, "in the father", { size: 15 }), row("a", 77, [...header, ...key, ...page], paint),
      s.copy && [
        text("n1", 14, 162, "high key", { size: 15 }), row("b", 157, [...zeros, ...key], paint, () => ({ from: { y: 77, o: 0 } })),
        !s.back && label("no", X(10) + 4, 162, "not stored", { size: 13 }),
        s.back && [row("l", 157, Array(10).fill("").concat(page), i => ({ fill: C.yellow, o: i < 10 ? 0 : 1 })), label("ln", X(14) - 5, 200, "from the link to the right", { size: 13, anchor: "end", fill: C.yellow })],
        label("z", 14, 236, "The high key has no place in the heap and no next record, so its header has 0 for both.", { size: 12 }),
      ],
    ];
  },
});

// ------------------------------------------------------------- 3. shared

{
  const key = id => [...bytesOf(user(id)), 0x20, 1], all = [417, 452, 431, 498, 502];
  const common = ids => { const ks = ids.map(key); let n = 0; while (n < ks[0].length && ks.every(k => k[n] === ks[0][n])) n++; return n; };
  story("shared", {
    title: "The shared prefix gets shorter",
    alt: "Rows are inserted into an empty page. The first one gives its whole key as the shared prefix. Others cut it. When it is cut, the four bytes in every slot change.",
    h: 372, hold: 4400,
    steps: [
      { say: "The first row on an empty page. All keys of the page begin with this whole key, because there is no other one. Nothing is left for the slot, so it gets zeros.", st: { ids: [417], n: common([417]) } },
      { say: "The second row. What the two have in common is shorter, so the shared prefix is cut. All slots get their 4 bytes again, because these now begin at an earlier place.", st: { ids: [417, 452], n: common([417, 452]), cut: true } },
      { say: "Two more rows. They begin with the shared prefix as well. Now only the new slots have to be written.", st: { ids: [417, 431, 452, 498], cut: false } },
      { say: "A row that begins differently. The prefix is cut by one more byte, and all slots are written again.", st: { ids: [417, 431, 452, 498, 502], n: common(all), cut: true } },
      { say: "That row is deleted. The prefix stays short. It is still right, only not as long as it could be.", st: { ids: [417, 431, 452, 498], cut: false } },
      { say: "Some day the page is tidied up. That builds it anew, and then the prefix is as long as possible again.", st: { n: common([417, 431, 452, 498]), cut: true } },
    ],
    draw(s) {
      const B = 34, X = i => 148 + i * B, Y = i => 128 + i * 46;
      return [
        label("ls", 14, 44, "shared prefix", { size: 13 }),
        show(key(s.ids[0]).slice(0, s.n)).map((c, i) => chip("p" + i, X(i) + 15, 39, c, { w: 30, h: 32, size: 15, fill: s.cut ? C.yellow : C.lilac })),
        label("lk", X(0), 94, "the keys", { size: 13 }), label("lf", 606, 94, "in the slots", { size: 13 }),
        s.ids.map((id, r) => {
          const k = key(id), four = next4(k, s.n);
          return [
            label("n" + id, 14, Y(r) + 5, `row ${id}`, { size: 14, fill: C.light }),
            show(k).map((c, i) => chip(`k${id}.${i}`, X(i) + 15, Y(r), c, { w: 30, h: 32, size: 14, fill: i < s.n ? C.board : i < s.n + 4 ? C.sheet : C.slot, ink: i < s.n ? C.dim : i < s.n + 4 ? C.ink : C.light })),
            show(four).map((c, i) => chip(`f${id}.${i}`, 606 + i * 30, Y(r), c, { w: 27, h: 32, size: 13, fill: s.cut ? C.yellow : C.sheet })),
          ];
        }),
      ];
    },
  });
}

// ------------------------------------------------------------- 4. halve

{
  // search_prefixes in src/page/page0cur.rs: halve the 4 bytes to find the slots
  // with smaller and with larger ones, then halve the rest with whole keys.
  // Infimum and supremum aren't looked at.
  const WANT = 172, key = TYPES_OF_KEY["city and id"].key(WANT), name = PLACES.name(PLACES.ids.indexOf(WANT) + 1), want = next4(key, PLACES.shared);
  const chars = b => show(b).join(""), order4 = i => i === 0 ? -1 : i === SLOTS - 1 ? 1 : Math.sign(byteOrder(next4(PLACES.keys[SLOT_POS[i]], PLACES.shared), want));
  const counted = SLOTS - 2, all = Array.from({ length: counted }, (_, i) => order4(i + 1)), below = all.filter(o => o < 0).length, above = all.filter(o => o > 0).length;
  // How many slots `partition_point` looks at among n: first for the larger
  // ones, then among the others for the equal ones.
  const halving = n => { let k = n ? 1 : 0; for (; n > 1; n -= n >> 1) k++; return k; }, looks = halving(counted) + halving(counted - above);
  let low = below, up = SLOTS - 1 - above, visits = 0;
  const steps = [
    { say: `A search for ${name}, on a page whose keys are a city and a number. The city comes first, and the page has no shared prefix. The directory has ${SLOTS} slots.`, st: { low: 0, up: SLOTS - 1, visits, looks: 0, mid: null } },
    { say: `The 4 bytes are in order. The search halves them and finds that ${below} slots have smaller bytes than ${chars(want)}, and ${above} have larger ones. Their rows are before the key or after it. That took ${looks} looks at slots, and no record.`, st: { low, up, looks, count: true } },
  ];
  while (up - low > 1) {
    const mid = (low + up) >> 1, pos = SLOT_POS[mid], order = Math.sign(byteOrder(PLACES.keys[pos], key));
    visits++;
    if (order > 0) up = mid; else low = mid;
    const where = order > 0 ? "before" : "after";
    steps.push({
      say: visits === 1 ? `The other ${counted - below - above} have ${chars(want)} as well. Equal bytes don't decide anything. So the search takes the slot in the middle, follows the pointer, and compares the whole key with ${PLACES.name(pos)}. It goes on ${where} it.`
        : `Slot ${mid} is in the middle of the rest. Its record is ${PLACES.name(pos)}, so the search goes on ${where} it.`,
      st: { low, up, visits, mid },
    });
  }
  let pos = SLOT_POS[low], walk = 0;
  while (pos + 1 < SLOT_POS[up] && (walk++, byteOrder(key, PLACES.keys[pos + 1]) >= 0)) pos++;
  steps.push({ say: `One group is left. The search walks through it record by record, as in the plain format, and finds ${name}. The better the 4 bytes tell the rows apart, the fewer slots are left for the records.`, st: { mid: null, visits: visits + walk, walk: true } });
  story("halve", {
    title: "Halving with 4 bytes at hand",
    alt: "A search finds the slots whose four bytes are smaller or larger than those of the key. Then it halves the slots with equal bytes, and follows their pointers to the records.",
    h: 316, hold: 4200, steps,
    draw(s) {
      const W = 704 / SLOTS, X = i => 14 + i * W, m = s.mid, four = m !== null && next4(PLACES.keys[SLOT_POS[m]], PLACES.shared);
      const row = m !== null && ROWS[SLOT_POS[m]];
      return [
        label("ld", 14, 26, "the 56 slots", { size: 13 }),
        Array.from({ length: SLOTS }, (_, i) => rect("s" + i, X(i) + 1, 38, W - 2, 44, i === m ? C.yellow : i >= s.low && i <= s.up ? C.sheet : C.board, { r: 2 })),
        s.count && [[below, 1, below + 1, "smaller"], [counted - below - above, below + 1, SLOTS - 1 - above, "equal"], [above, SLOTS - 1 - above, SLOTS - 1, "larger"]].map(([n, a, b, t]) =>
          text("c" + t, (X(a) + X(b)) / 2, 100, `${n} ${t}`, { size: 14, anchor: "middle", fill: t === "equal" ? C.yellow : C.lilac })),
        label("lw", 14, 128, "looking for", { size: 13 }), text("wn", 14, 156, name, { size: 18 }),
        show(want).map((c, i) => chip("w" + i, 246 + i * 40, 150, c, { w: 36, h: 36, size: 17, fill: C.lilac })),
        label("lb", 230, 122, "first 4 bytes of the key", { size: 13 }),
        m !== null && [
          label("lm", 14, 210, "in the middle", { size: 13 }), text("mn", 14, 238, `slot ${m}`, { size: 18 }),
          show(four).map((c, i) => chip("m" + i, 246 + i * 40, 232, c, { w: 36, h: 36, size: 17, fill: C.sheet })),
          chip("mp", 438, 232, hex2(row.at >> 8) + " " + hex2(row.at & 255), { w: 72, h: 36, size: 15, fill: C.lilac }),
          arrow("ma", 476, 232, 540, 232, { stroke: C.yellow, sw: 3 }), chip("mr", 628, 232, PLACES.name(SLOT_POS[m]), { w: 168, h: 36, size: 15, fill: C.yellow, from: { x: 520 } }),
        ],
        s.walk && Array.from({ length: SLOT_POS[s.up] - SLOT_POS[s.low] }, (_, i) => SLOT_POS[s.low] + 1 + i).map((p, i) => {
          const met = p <= pos + 1;
          return chip("g" + p, 60 + i * 88, 232, PLACES.name(p), { w: 82, h: 36, size: 12, fill: p === pos ? C.yellow : met ? C.sheet : C.board, ink: met ? C.ink : C.dim });
        }),
        text("cl", 14, 300, `slots looked at: ${s.looks}`, { size: 14, fill: C.lilac }), text("cv", 246, 300, `records visited: ${s.visits}`, { size: 14, fill: s.visits ? C.yellow : C.lilac }),
      ];
    },
  });
}
