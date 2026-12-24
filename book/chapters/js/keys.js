// Chapter 2.2: normalised keys. The bytes in all figures come from `encode`
// below, which does the same as KeyCol::encode in src/rem/rem0key.rs.
"use strict";

// ---------------------------------------------------------- The encodings

const utf8 = s => [...new TextEncoder().encode(s)];
const byte = (b, role = "value") => ({ b, role });

/** Encodes a value (its stored bytes, or null for SQL NULL). A byte's role
 *  is "value" (part of the value), "mark" (added) or "end". */
function encode(kind, nullable, v) {
  if (v === null) return { key: [byte(0, "mark")], restore: [] };
  const key = nullable ? [byte(1, "mark")] : [], restore = [];
  const varint = n => { for (; n >= 128; n >>>= 7) restore.push(n & 127 | 128); restore.push(n); };
  if (kind === "Raw") key.push(...v.map(b => byte(b)));
  else if (kind === "Binary") {
    for (const b of v) { key.push(byte(b)); if (b === 0) key.push(byte(1, "mark")); }
    key.push(byte(0, "end"), byte(0, "end"));
  } else if (kind === "PadText") {
    let n = v.length;
    while (n && v[n - 1] === 32) n--;
    for (let i = 0; i < n; i++) {
      key.push(byte(v[i]));
      if (v[i] === 32) key.push(byte(v.slice(i, n).find(b => b !== 32) < 32 ? 0 : 2, "mark"));
    }
    key.push(byte(32, "end"), byte(1, "end"));
    varint(v.length - n);
  } else if (kind === "Float" || kind === "Double") {
    const b = [...v].reverse(), minusZero = b[0] === 128 && b.slice(1).every(x => x === 0);
    if (minusZero) b[0] = 0;
    const negative = b[0] >= 128;
    key.push(...b.map((x, i) => byte(negative ? x ^ 255 : i ? x : x ^ 128)));
    restore.push(minusZero ? 1 : 0);
  } else {                                       // Decimal
    let i = 0;
    while (v[i] === 32) i++;
    const negative = v[i] === 45;
    if (negative) i++;
    while (v[i] === 43 || v[i] === 48) i++;      // "+" and leading zeros
    const digits = v.slice(i), inv = negative ? 255 : 0;
    key.push(byte(negative ? 0 : 1, "mark"), byte(digits.length >> 8 ^ inv, "mark"), byte(digits.length & 255 ^ inv, "mark"),
      ...digits.map(b => byte(b ^ inv)));
    varint(i); restore.push(...v.slice(0, i));
  }
  return { key, restore };
}
/** Zeros at the end of a restore field aren't stored. */
const trim = r => { r = [...r]; while (r.at(-1) === 0) r.pop(); return r; };
/** Below 0, 0 or above 0, as the first byte that differs says. */
const memcmp = (a, b) => {
  const n = Math.min(a.length, b.length);
  for (let i = 0; i < n; i++) if (a[i] !== b[i]) return a[i] - b[i];
  return a.length - b.length;
};
// ------------------------------------------------------- End of the encodings

const hex = b => b.toString(16).toUpperCase().padStart(2, "0");
const be32 = n => [24, 16, 8, 0].map(s => n >>> s & 255);
/** INT UNSIGNED as the API stores it: big-endian, the first bit flipped. */
const uint = n => { const b = be32(n); b[0] ^= 128; return b; };
const ROLE = { value: [C.sheet, C.ink], second: [C.lilac, C.ink], mark: [C.violet, C.sheet], end: [C.held, C.light], pad: [C.slot, C.dim] };

/** Two hexadecimal digits in a box. (x, y) is its middle. */
const cell = (id, x, y, b, { role = "value", hot, w = 36, h = 32, size = 15, ...o } = {}) => {
  const [fill, ink] = hot ? [C.yellow, C.ink] : ROLE[role];
  return group(id, x, y, [
    rect(id + ".r", -w / 2, -h / 2, w, h, fill, { r: 4, stroke: role === "pad" ? C.faint : fill, sw: 1, dash: role === "pad" ? "3 4" : null }),
    text(id + ".t", 0, size * .36, hex(b), { size, anchor: "middle", fill: ink }),
  ], o);
};

/** A story in which rows of bytes sort themselves, in each step by another
 *  encoding. `rows` are listed in the order they should have: { v: its name,
 *  tie: same place as the row before, since, until }. A step's `bytes(row)`
 *  gives [{ b, role, k }], where k names a byte that moves about. */
function ranking(id, { rows, steps, ...opts }) {
  const GAP = 54, TOP = 74, most = Math.max(...steps.map((_, i) => rows.filter(r => shown(r, i)).length));
  function shown(r, i) { return i >= (r.since ?? 0) && i <= (r.until ?? 1e9); }
  // A byte keeps its name when others are put in front of it, so that it moves.
  const named = cells => {
    const n = { value: 0, mark: 0, end: 0, pad: 0 };
    return cells.map(({ role = "value", ...c }) => {
      const what = role === "second" ? "value" : role, k = what === "mark" ? `mark${n.value}.${n.mark++}` : what + n[what]++;
      return { k, role, ...c };
    });
  };
  const NTH = ["", "1st", "2nd", "3rd", "4th", "5th", "6th"];
  const states = steps.map((s, i) => {
    const here = rows.map((r, n) => ({ ...r, n, id: "r" + n })).filter(r => shown(r, i));
    here.forEach((r, j) => { r.want = r.tie ? here[j - 1].want : j + 1; r.cells = named(s.bytes(r.x)); });
    const cmp = (a, b) => memcmp(a.cells.map(c => c.b), b.cells.map(c => c.b));
    for (const r of here) r.got = 1 + here.filter(o => cmp(o, r) < 0).length;
    // Rows that compare equal keep the order in which they are listed.
    const order = [...here].sort((a, b) => a.got - b.got || a.n - b.n);
    order.forEach((r, j) => { r.at = j; });
    return here;
  });
  return story(id, {
    h: TOP + most * GAP, hold: 4200, ...opts,
    steps: steps.map((s, i) => ({ say: s.say, st: { i } })),
    draw({ i }) {
      const before = i ? states[i - 1] : null;
      return [
        label("hv", 14, 26, "value"), label("hb", 204, 26, "the bytes, sorted by memcmp"), label("hp", 718, 26, "its place", { anchor: "end" }),
        line("rule", 14, 40, 718, 40, { stroke: C.edge, sw: 1.5 }),
        states[i].map(r => {
          const was = before?.find(b => b.n === r.n), y = TOP + r.at * GAP, right = r.got === r.want;
          const ties = states[i].filter(o => o.got === r.got).length > 1;
          return group(r.id, 0, y, [
            rect(r.id + ".b", 8, -23, 716, 46, C.slot, { r: 8 }),
            text(r.id + ".v", 20, 6, r.v.replaceAll(" ", "\u00a0"), { size: 17, fill: C.light }),
            r.cells.map((c, j) => {
              const old = was?.cells.find(o => o.k === c.k), oldAt = was?.cells.indexOf(old);
              return cell(`${r.id}.c${c.k}`, 222 + j * 41, 0, c.b, { role: c.role, hot: was && (!old || old.b !== c.b),
                ...(old && oldAt !== j && { via: [222 + (j + oldAt) / 2 * 41, (j < oldAt ? -1 : 1) * 24] }) });
            }),
            r.cells.length > 0 && text(r.id + ".p", 710, 5, right ? NTH[r.got] + (ties ? ", equal" : "") : `${NTH[r.got]}, should be ${NTH[r.want]}`, { size: 13, anchor: "end", fill: right ? C.dim : C.yellow }),
          ], { from: { y: y + 50, o: 0 } });
        }),
      ];
    },
  });
}

// ------------------------------------------ One comparison by type: `typed`

// The index is on (owner, balance). owner is VARCHAR and may be NULL, balance
// is INT UNSIGNED NOT NULL. The record is COMPACT.
story("typed", {
  title: "One record, one comparison",
  alt: "A search key and a record, each with an owner and a balance. The offsets are worked out from the record's header, then each field is checked for NULL, its type is looked up, and its bytes are compared one after another.",
  h: 332,
  steps: [
    { say: "A search for Mira with a balance of 85 arrives at a record in the middle of a page. Which of the two is smaller?", st: { hdr: 0, f: 0, n: 0 } },
    { say: "The record is just bytes. Where does each field begin? The header in front of it says how long the owner is, and whether it is NULL. A balance always has 4 bytes. So the owner is bytes 0 to 3, and the balance is bytes 4 to 7.", st: { hdr: 1 } },
    { say: "Now the owner. Is one of them NULL? NULL would be smaller than anything else. Neither is.", st: { f: 1, ask: "NULL?" } },
    { say: "What type is it? The index says VARCHAR. Text is compared byte by byte, and the shorter one is filled up with spaces.", st: { ask: "type?" } },
    { say: "M, i, r and a are the same, one after another. That settles the first field, and nothing else.", st: { ask: "bytes", n: 4 } },
    { say: "Everything again for the balance. Is it NULL? What type is it?", st: { f: 2, n: 0, ask: "type?" } },
    { say: "The first three bytes are the same. The last one isn't: 55 is more than 3C. The search key is larger, so the search goes on with a record further to the right.", st: { ask: "bytes", n: 4, done: true } },
  ],
  draw(s) {
    const key = [utf8("Mira"), uint(85)], rec = [utf8("Mira"), uint(60)];
    const X = (f, i) => (f ? 484 : 268) + i * 43, KY = 72, RY = 182;
    const names = ["owner", "balance"];
    const row = (id, y, fields, known) => fields.map((bytes, f) => bytes.map((b, i) => {
      const on = s.f === f + 1 && s.ask === "bytes" && i < s.n, diff = s.done && f && i === 3;
      return cell(`${id}${f}.${i}`, X(f, i), y, b, { w: 40, h: 38, size: 17, role: known || s.f > f + 1 || on ? "second" : "value", hot: diff, delay: on ? i * 260 : 0 });
    }));
    const asked = s.f - 1;
    return [
      label("lk", 14, KY - 32, "the search key"), text("nk", 14, KY + 6, "Mira, 85", { size: 17 }),
      label("lr", 14, RY - 32, "a record on the page"),
      rect("rec", 8, RY - 26, 716, 52, C.slot, { r: 8 }),
      [["04", 36], ["00", 86]].map(([h, x], i) => group("h" + i, x, RY, [
        rect(`h${i}.r`, -20, -19, 40, 38, s.hdr && !s.f ? C.yellow : C.board, { r: 4 }), text(`h${i}.t`, 0, 6, h, { size: 17, anchor: "middle", fill: s.hdr && !s.f ? C.ink : C.light })])),
      label("hl0", 36, RY + 44, "length", { anchor: "middle" }), label("hl1", 86, RY + 44, "NULLs", { anchor: "middle" }),
      group("h2", 172, RY, [rect("h2.r", -56, -19, 112, 38, C.board, { r: 4 }), text("h2.t", 0, 5, "5 bytes more", { size: 13, anchor: "middle", fill: C.dim })]),
      row("k", KY, key), row("r", RY, rec),
      names.map((n, f) => [
        label("fn" + f, X(f, 0) - 20, KY - 32, n, { fill: asked === f ? C.yellow : C.dim }),
        s.hdr && [
          line("fb" + f, X(f, 0) - 18, RY + 32, X(f, 3) + 18, RY + 32, { stroke: s.f ? C.faint : C.yellow, sw: 3 }),
          label("fo" + f, X(f, 0) - 18, RY + 52, f ? "bytes 4 to 7" : "bytes 0 to 3", { fill: s.f ? C.dim : C.yellow }),
        ],
      ]),
      s.f && line("eye" + s.f, X(asked, 1.5), KY + 26, X(asked, 1.5), RY - 32, { stroke: C.yellow, sw: 2.5, dash: "2 7" }),
      // What has been asked, for each field.
      ["offsets", "NULL?", "type?", "bytes"].map((q, i) => {
        const on = q === s.ask || (q === "offsets" && s.hdr && !s.f);
        const n = i === 0 ? s.hdr * 2 : i === 3 ? (s.f > 1 ? 4 : 0) + (s.ask === "bytes" ? s.n : 0) : i === 1 ? s.f : s.f === 1 && s.ask === "NULL?" ? 0 : s.f;
        return group("q" + i, 99 + i * 178, 296, [
          rect(`q${i}.r`, -84, -21, 168, 42, on ? C.yellow : C.board, { r: 6 }),
          text(`q${i}.s`, -70, 5, ["fields found", "NULL checks", "types looked up", "bytes compared"][i], { size: 13, fill: on ? C.ink : C.light }),
          text(`q${i}.n`, 72, 6, n, { size: 17, anchor: "end", fill: on ? C.ink : C.light }),
        ]);
      }),
      s.done && text("res", X(1, 3) + 32, (KY + RY) / 2 + 5, "larger", { size: 15, fill: C.yellow, delay: 1000 }),
    ];
  },
});

// ------------------------------------------- The same search twice: `race`

machine("race", {
  title: "The same search, twice",
  middle: true,
  alt: "Fifteen records in key order. A binary search looks at some of them. The upper half compares each one field by field, the lower half compares encoded bytes, eight at a time. Both count their steps.",
  h: 512,
  setup(m) {
    const ROWS = [[null, 40], ["Ada", 80], ["Eli", 90], ["Hugo", 100], ["Ines", 110], ["Lena", 75], ["Mira", 60], ["Mira", 85], ["Mira", 240],
      ["Noor", 95], ["Omar", 100], ["Ravi", 140], ["Sara", 130], ["Theo", 125], ["Yuki", 55]];
    const plain = ([o, b]) => [o === null ? null : utf8(o), uint(b)];
    const coded = r => { const [o, b] = plain(r); return [...encode("PadText", true, o).key, ...encode("Raw", false, b).key]; };
    const X = i => 37 + i * 47, name = r => `${r[0] ?? "NULL"} ${r[1]}`;
    const AY = 124, BY = 340, WORK = ["fields found", "NULL checks", "types looked up", "bytes compared"];
    let want, lo, hi, at, t, w, found, n = 0;

    function reset(i = 8) {
      n++; want = i; lo = -1; hi = ROWS.length; at = null; found = false;
      t = { work: [0, 0, 0, 0], on: null, seen: {}, diff: null }; w = { steps: 0, from: null, to: null, diff: null };
    }
    function draw(dur) {
      const key = ROWS[want], rec = at === null ? null : ROWS[at];
      const FX = (f, i) => (f ? 428 : 204) + i * 37;
      const fields = (id, y, r) => plain(r).map((bytes, f) => bytes === null
        ? text(`${id}${f}.null`, FX(f, 0) - 16, y + 5, "NULL", { size: 15, fill: C.lilac })
        : bytes.map((b, i) => cell(`${id}${f}.${i}`, FX(f, i), y, b, { w: 34, h: 28, size: 14,
          role: t.seen[f] > i ? "second" : "value", hot: t.diff?.[0] === f && t.diff[1] === i })));
      const CX = i => 130 + i * 37;
      const codes = (id, y, r) => coded(r).map((c, i) => cell(`${id}.${i}`, CX(i), y, c.b, { w: 34, h: 28, size: 14,
        role: w.to !== null && i < w.to && w.diff === null || w.diff !== null && i < w.diff ? "second" : c.role, hot: w.diff === i }));
      m.draw([
        ROWS.map((r, i) => {
          const out = i <= lo || i >= hi, on = i === at, hit = found && i === want;
          return group("s" + i, X(i), 40, [
            rect(`s${i}.r`, -22, -26, 44, 52, hit || on ? C.yellow : out ? C.slot : C.sheet, { r: 5 }),
            text(`s${i}.o`, 0, -4, r[0] ?? "NULL", { size: 13, anchor: "middle", fill: out && !on && !hit ? C.faint : C.ink }),
            text(`s${i}.b`, 0, 15, r[1], { size: 13, anchor: "middle", fill: out && !on && !hit ? C.faint : C.ink }),
          ]);
        }),
        rect("pa", 8, AY - 34, 716, 202, C.slot, { r: 10 }), rect("pb", 8, BY - 24, 716, 184, C.slot, { r: 10 }),
        text("ta", 22, AY - 8, "typed", { size: 18 }), text("tb", 22, BY + 6, "normalised", { size: 18 }),
        meter("ma", 710, AY - 14, "steps", t.work.reduce((a, b) => a + b, 0), { size: 34, anchor: "end" }),
        meter("mb", 710, BY - 2, "steps", w.steps, { size: 34, anchor: "end" }),
        label("lka", 22, AY + 38, "looking for"), fields("ka", AY + 33, key),
        label("fna0", FX(0, 0) - 17, AY + 10, "owner"), label("fna1", FX(1, 0) - 17, AY + 10, "balance"),
        rec && [label("lra", 22, AY + 78, name(rec)), fields(`ra${n}.${at}.`, AY + 73, rec)],
        WORK.map((s, i) => group("wk" + i, 103 + i * 175.5, AY + 132, [
          rect(`wk${i}.r`, -82, -18, 164, 36, t.on === i ? C.yellow : C.board, { r: 6 }),
          text(`wk${i}.s`, -72, 5, s, { size: 13, fill: t.on === i ? C.ink : C.light }), text(`wk${i}.n`, 72, 6, t.work[i], { size: 16, anchor: "end", fill: t.on === i ? C.ink : C.light }),
        ])),
        label("lkb", 22, BY + 50, "looking for"), codes("kb", BY + 45, key),
        rec && [label("lrb", 22, BY + 90, name(rec)), codes(`rb${n}.${at}`, BY + 85, rec)],
        w.from !== null && rect("word", CX(w.from) - 21, BY + 25, (w.to - w.from) * 37 + 5, 80, null, { r: 7, stroke: C.yellow, sw: 3 }),
        label("enc", 22, BY + 140, `The key was encoded once, before the search began: ${coded(key).length} bytes.`, { size: 13 }),
      ], dur);
    }
    async function look(mid, low, up) {
      at = mid;
      const key = ROWS[want], rec = ROWS[mid], a = plain(key), b = plain(rec), ca = coded(key).map(c => c.b), cb = coded(rec).map(c => c.b);
      // Fields and bytes that are known to be equal on both sides are skipped.
      let [f, i] = low[0] < up[0] || (low[0] === up[0] && low[1] < up[1]) ? low : up;
      t = { ...t, on: null, diff: null, seen: Object.fromEntries([0, 1].map(g => [g, g < f ? 9 : g === f ? i : 0])) };
      w = { ...w, from: null, to: null, diff: null };
      draw(300); await m.wait(550);

      const typed = [], raw = [];
      typed.push([0], [0]);
      let sign = 0;
      for (; f < 2 && !sign; f++, i = 0) {
        if (!i) { typed.push([1]); if (a[f] === null || b[f] === null) { if (a[f] === b[f]) continue; sign = a[f] === null ? -1 : 1; break; } }
        typed.push([2]);
        for (; i < Math.max(a[f].length, b[f].length); i++) {
          const d = (a[f][i] ?? 32) - (b[f][i] ?? 32);
          typed.push([3, f, i, d !== 0]);
          if (d) { sign = Math.sign(d); break; }
        }
        if (sign) break;
      }
      const len = Math.min(ca.length, cb.length), first = ca.findIndex((x, j) => x !== cb[j]);
      for (let j = 0, d = false; j < len && !d;) {
        const to = j + 8 <= len ? j + 8 : j + 1;
        d = first >= 0 && first < to; raw.push([j, to, d ? first : null]); j = to;
      }
      if (Math.sign(memcmp(ca, cb)) !== sign) throw new Error("the two comparisons disagree");
      for (let k = 0; k < typed.length; k++) {
        const [what, g, j, d] = typed[k];
        t.work[what]++; t.on = what;
        if (what === 3) { if (d) t.diff = [g, j]; else t.seen[g] = j + 1; }
        if (k < raw.length) { w.steps++; [w.from, w.to, w.diff] = raw[k]; }
        draw(170); await m.wait(k < 2 ? 420 : 250);
      }
      t.on = null; draw(200);
      return [sign, [f, i]];
    }
    async function search(i) {
      reset(i); draw(400);
      m.say(`Looking for ${name(ROWS[i])}. The search starts in the middle.`);
      await m.wait(1500);
      let low = [0, 0], up = [0, 0], looks = 0;
      for (;;) {
        const mid = (lo + hi) >> 1; looks++;
        const [sign, match] = await look(mid, low, up);
        if (!sign) { found = true; break; }
        m.say(`${name(ROWS[i])} is ${sign > 0 ? "larger than" : "smaller than"} ${name(ROWS[mid])}, so the search goes on to the ${sign > 0 ? "right" : "left"}. Both ways agree.`);
        if (sign > 0) { lo = mid; low = match; } else { hi = mid; up = match; }
        await m.wait(1500);
      }
      draw(300);
      m.say(`Found. Both ways looked at the same ${looks === 1 ? "record" : looks + " records"}. By type it took ${t.work.reduce((a, b) => a + b, 0)} steps, with encoded keys ${w.steps}.`);
      await m.wait(5200);
    }
    const g = m.group("look for");
    for (const [i, s] of [[8, "Mira 240"], [6, "Mira 60"], [0, "NULL 40"], [13, "Theo 125"]])
      m.instant(g, s, () => m.restart(() => { reset(i); draw(300); m.jobs.push(() => search(i)); }), i === 8 ? "go" : "");
    m.speed();
    reset(); draw(0);
    m.say("Fifteen records of an index on owner and balance. Each step below is one small thing to do.");
    const round = [8, 5, 13, 6, 10, 2]; let r = 0;
    return async () => { if (!r) await m.wait(1500); await search(round[r++ % round.length]); };
  },
});

// ---------------------------------------------------- Numbers: `ints`, `floats`

// k follows a byte from one end of the number to the other.
ranking("ints", {
  title: "Four whole numbers",
  alt: "The numbers -2, -1, 1 and 256 as four bytes each. The bytes are reversed, then the first bit is flipped, and after that they sort correctly.",
  rows: [{ v: "-2", x: -2 }, { v: "-1", x: -1 }, { v: "1", x: 1 }, { v: "256", x: 256 }],
  steps: [
    { say: "This is how the processor keeps them in memory, with the smallest part first. To memcmp the first byte counts most, so 256 comes before 1.", bytes: n => be32(n).map((b, k) => ({ b, k })).reverse() },
    { say: "Turn the bytes round, so that the largest part comes first. This is called big-endian. Now 1 and 256 are right. But a negative number has its first bit set, so it looks very large.", bytes: n => be32(n).map((b, k) => ({ b, k })) },
    { say: "Flip that one bit. Negative numbers now start with 7F or less, all others with 80 or more. That is all an integer needs, and it is still 4 bytes long.", bytes: n => uint(n).map((b, k) => ({ b, k })) },
  ],
});

const f32 = x => { const v = new DataView(new ArrayBuffer(4)); v.setFloat32(0, x); return [0, 1, 2, 3].map(i => v.getUint8(i)); };
ranking("floats", {
  title: "Four numbers with a fraction",
  alt: "The numbers -1.5, -1, 1 and 1.5 as floats. Flipping the sign puts negative numbers first but in the wrong order. Flipping all their bits corrects that.",
  rows: [-1.5, -1, 1, 1.5].map(x => ({ v: String(x), x })),
  steps: [
    { say: "Floats, already with the largest part first: the sign, then the exponent, then the digits. The positive ones are in order. The negative ones aren't, not even among themselves.", bytes: x => f32(x).map(b => ({ b })) },
    { say: "Flip the sign bit, as before. The negative numbers come first now, but -1 is still before -1.5. A float has a sign and a size, and a larger size means a smaller number here.", bytes: x => f32(x).map((b, i) => ({ b: i ? b : b ^ 128 })) },
    { say: "So for a negative number, flip every bit. What was large becomes small, and the four are in order.", bytes: x => encode("Float", false, f32(x).reverse()).key },
  ],
});

// --------------------------------------------------- Several columns: `glue`

const two = (a, b, end) => [...end(utf8(a), "value"), ...end(utf8(b), "second")];
const none = (v, role) => v.map(b => ({ b, role }));
const zero = (v, role) => [...none(v, role), { b: 0, role: "end" }];
const full = (v, role) => encode("Binary", false, v).key.map(c => c.role === "value" ? { ...c, role } : c);
ranking("glue", {
  title: "Where does the first column end?",
  alt: "The keys ab, c and a, bc give the same bytes when they are put together. An end mark tells them apart. Zeros inside a value need a mark of their own.",
  rows: [{ v: "'a', 'bc'", x: ["a", "bc"], until: 2 }, { v: "'ab', 'c'", x: ["ab", "c"], until: 2 },
    { v: "'a', '\\0'", x: ["a", "\0"], since: 3 }, { v: "'a\\0', ''", x: ["a\0", ""], since: 3 }],
  steps: [
    { say: "Two keys with two columns each. The first columns are 'a' and 'ab', so the key with 'a' comes first. Now write each key as one string of bytes.", bytes: () => [] },
    { say: "Just one column after the other isn't enough. Both keys give 61 62 63, and memcmp calls them equal.", bytes: ([a, b]) => two(a, b, none) },
    { say: "Put a 00 at the end of each column. Now the second byte decides: the 'a' has ended, and the 'ab' goes on. No byte is smaller than 00, so the shorter one comes first, as it should.", bytes: ([a, b]) => two(a, b, zero) },
    { say: "But a string of bytes may contain a 00 itself, written \\0 here. These are two different keys, and the bytes are the same again. Was that 00 an end, or not?", bytes: ([a, b]) => two(a, b, zero) },
    { say: "So a 00 is always followed by one more byte that explains it. 00 01 is a zero that belongs to the value. 00 00 is the end. The third byte tells the two keys apart, and the end still comes before everything else.", bytes: ([a, b]) => two(a, b, full) },
  ],
});

// ------------------------------------------------------------- Text: `pad`

const pad = s => utf8(s);
const cut = s => pad(s.replace(/ +$/, ""));
ranking("pad", {
  title: "What is after the a?",
  alt: "Strings that begin with a, followed by nothing, a space, a tab, or a space and a b. A space needs a second byte that says whether it sorts before or after the end.",
  rows: [{ v: "'a\\t'", x: "a\t" }, { v: "'a \\t'", x: "a \t", since: 4 }, { v: "'a'", x: "a" }, { v: "'a '", x: "a ", tie: true }, { v: "'a  b'", x: "a  b", since: 5 }, { v: "'a b'", x: "a b" }],
  steps: [
    { say: "A tab is written \\t here. For the comparison, each string goes on with spaces for ever. A space is 20. So 'a' and 'a ' are equal, the tab with its 09 is smaller, and the b with its 62 is larger.", bytes: s => [...pad(s).map(b => ({ b })), ...Array(5 - s.length).fill({ b: 32, role: "pad" })] },
    { say: "We can't write spaces for ever, so try the trick with the zeros. It fails twice. 'a' and 'a ' are no longer equal, and 'a' now comes before the tab, although the spaces it stands for are larger than a tab.", bytes: s => encode("Binary", false, pad(s)).key },
    { say: "The end has to look like what it stands for: a space. So drop the spaces at the end and write a single 20 there. The order is right. But in 'a b', the first 20 is a space and the second one is the end, and nothing tells which is which.", bytes: s => [...cut(s).map(b => ({ b })), { b: 32, role: "end" }] },
    { say: "So each 20 gets a second byte. The end is 20 01. The space in 'a b' is 20 02, because the b behind it is larger than a space. That puts it after the end, where it belongs.", bytes: s => encode("PadText", false, pad(s)).key },
    { say: "Now a space with a tab behind it. The tab is smaller than a space, so this string has to come before a plain 'a'. That is the third case: 20 00, which sorts before the end.", bytes: s => encode("PadText", false, pad(s)).key },
    { say: "With several spaces in a row, all of them get the same second byte. The first character after them that isn't a space decides.", bytes: s => encode("PadText", false, pad(s)).key },
  ],
});

// ------------------------------------------------------- Decimals: `decimal`

ranking("decimal", {
  title: "Numbers written as text",
  alt: "The numbers -12, -7, 7 and 12 as text. The number of digits goes in front, then the sign, and for negative numbers everything after the sign is flipped.",
  rows: ["-12", "-7", "7", "12"].map(x => ({ v: `'${x}'`, x })),
  steps: [
    { say: "This is how the four are stored, digit by digit. 2D is the minus sign and 31 is the digit 1. As text, 12 comes before 7.", bytes: s => utf8(s).map((b, k) => ({ b, k: k + 9 - s.length })) },
    { say: "Without leading zeros, a number with more digits is larger. So the number of digits goes first, in two bytes. The minus sign has to go, and now -7 and 7 look the same.", bytes: s => { const d = utf8(s.replace("-", "")); return [{ b: 0, k: 1, role: "mark" }, { b: d.length, k: 2, role: "mark" }, ...d.map((b, i) => ({ b, k: 9 + i - d.length }))]; } },
    { say: "The sign gets a byte at the very front, 00 for negative and 01 for the others. Now all negative numbers come first, but -7 is before -12.", bytes: s => { const d = utf8(s.replace("-", "")); return [{ b: s[0] === "-" ? 0 : 1, k: 0, role: "mark" }, { b: 0, k: 1, role: "mark" }, { b: d.length, k: 2, role: "mark" }, ...d.map((b, i) => ({ b, k: 9 + i - d.length }))]; } },
    { say: "The same cure as for floats: in a negative number, flip every bit after the sign. Then more digits count as less.", bytes: s => { const c = encode("Decimal", false, utf8(s)).key; return c.map((x, i) => ({ ...x, k: i < 3 ? i : 9 + i - c.length })); } },
  ],
});

// ----------------------------------------------- What was lost: `restore`

// Leaf records of the index on (owner, balance); id is the primary key.
story("restore", {
  title: "Where to keep the trailing space",
  alt: "Two leaf records with the keys Mira with a trailing space, 40, and Mira, 60. The number of lost spaces is put behind the owner, which breaks the order, and then at the end of the record, which doesn't.",
  h: 374,
  steps: [
    { say: "Two records of the index on owner and balance. The first owner was written with a space at the end. The encoded owners are the same, as they must be. But whoever reads the row wants that space back.", st: { put: null } },
    { say: "So we count the lost spaces: one here, none there. The first idea is to write the number right behind the column it belongs to.", st: { put: "mid", swap: true, span: true } },
    { say: "Now memcmp sees it. 00 is less than 01, so the balance of 60 comes before the balance of 40. The number was only meant for reading the value back, and it has changed the order.", st: { wrong: true } },
    { say: "It has to be somewhere memcmp never gets to. All such numbers go into one extra field at the very end of the record, the restore field. The order is right again.", st: { put: "end", swap: false, wrong: false } },
    { say: "A 00 at the end of the restore field isn't written at all. 'Mira' has lost nothing, so its restore field is empty, like that of most names.", st: { trim: true } },
    { say: "The page above needs only a key and a page number. Nobody reads an owner from there. The key only shows the way, and for that the order is enough. So these records have no restore field.", st: { node: true, span: false } },
  ],
  draw(s) {
    const W = { owner: 184, count: 44, balance: 128, id: 128, page: 128 }, hx = a => a.map(hex).join(" ");
    const block = (id, x, w, s, role, hot) => {
      const [fill, ink] = hot ? [C.yellow, C.ink] : ROLE[role];
      return group(id, x, 0, [rect(id + ".r", 0, -17, w, 34, fill, { r: 4 }), text(id + ".t", w / 2, 5.5, s, { size: 15, anchor: "middle", fill: ink })], { from: { y: -30, o: 0 } });
    };
    const rows = [{ id: "a", name: "'Mira ', 40, id 7", owner: "Mira ", sum: 40, key: 7 }, { id: "b", name: "'Mira', 60, id 3", owner: "Mira", sum: 60, key: 3 }];
    const X0 = 22, G = 5, xc = X0 + W.owner + G, xb = xc + (s.put === "mid" ? W.count + G : 0), xi = xb + W.balance + G, xe = xi + W.id + G;
    const own = r => encode("PadText", false, utf8(r.owner));
    return [
      rows.map((r, i) => {
        const y = 108 + (s.swap ? 1 - i : i) * 100, n = own(r).restore[0];
        return group(r.id, 0, y, [
          rect(r.id + ".b", 8, -28, 716, 56, C.slot, { r: 8 }),
          label(r.id + ".n", 22, -38, r.name, { size: 14, fill: C.light }),
          block(r.id + ".o", X0, W.owner, hx(own(r).key.map(c => c.b)), "value"),
          block(r.id + ".s", xb, W.balance, hx(uint(r.sum)), "second"),
          block(r.id + ".i", xi, W.id, hx(uint(r.key)), "value"),
          s.put && !(s.trim && n === 0) && block(r.id + ".c", s.put === "mid" ? xc : xe, W.count, hex(n), "mark", s.put === "mid" || !s.trim),
          s.trim && n === 0 && label(r.id + ".e", xe + 4, 5, "empty", { size: 13 }),
          s.wrong && text(r.id + ".w", 712, 5, i ? "comes first?" : "comes second?", { size: 14, fill: C.yellow, anchor: "end" }),
        ]);
      }),
      label("lo", X0, 28, "owner"), label("lb", xb, 28, "balance", { from: {} }), label("li", xi, 28, "id"),
      s.put === "end" && label("lr", xe, 28, "restore", { fill: C.yellow }),
      s.span && [
        rect("span", X0 - 6, 82, xi - X0 + 3.5, 152, null, { r: 8, stroke: C.yellow, sw: 2.5, dash: "6 6" }),
        label("spant", X0, 260, "a search for an owner and a balance compares this much", { size: 13, fill: C.yellow }),
      ],
      s.node && [
        label("ln", 22, 292, "in the page above", { size: 14, fill: C.light }),
        rect("nb", 8, 302, 716, 56, C.slot, { r: 8 }),
        group("node", 0, 330, [
          block("n.o", X0, W.owner, hx(own(rows[0]).key.map(c => c.b)), "value"), block("n.s", xb, W.balance, hx(uint(40)), "second"),
          block("n.i", xi, W.id, hx(uint(7)), "value"), block("n.p", xe, W.page, hx(be32(8)), "mark"),
        ]),
        label("lp", xe + W.page + 10, 335, "page 8", { size: 13, fill: C.light }),
      ],
    ];
  },
});

// -------------------------------------------- The reader's own: `encoder`

{
  /** What was typed, with \0, \t, \\ and \xNN for bytes that are hard to type. */
  const text2bytes = s => {
    const out = [];
    for (const [, esc, plain] of s.matchAll(/\\(x[0-9a-fA-F]{2}|[0t\\])|([^\\]+|\\)/g))
      out.push(...(esc === undefined ? utf8(plain) : [esc[0] === "x" ? parseInt(esc.slice(1), 16) : { 0: 0, t: 9, "\\": 92 }[esc]]));
    return out;
  };
  const float = size => s => {
    if (!/^\s*[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?\s*$/i.test(s)) throw "isn't a number";
    const v = new DataView(new ArrayBuffer(size));
    size === 4 ? v.setFloat32(0, +s, true) : v.setFloat64(0, +s, true);
    return Array.from({ length: size }, (_, i) => v.getUint8(i));
  };
  const int = (min, max, f) => s => {
    if (!/^\s*[+-]?\d+\s*$/.test(s)) throw "isn't a whole number";
    if (+s < min || +s > max) throw `must be between ${min} and ${max}`;
    return f(+s);
  };
  // name: [kind, value as it is stored]
  const TYPES = {
    "VARCHAR": ["PadText", text2bytes],
    "CHAR(4)": ["Raw", s => { const b = text2bytes(s); if (b.length > 4) throw "has more than 4 bytes"; return [...b, 32, 32, 32, 32].slice(0, 4); }],
    "BLOB": ["Binary", text2bytes],
    "INT UNSIGNED": ["Raw", int(0, 4294967295, uint)],
    "INT": ["Raw", int(-2147483648, 2147483647, be32)],
    "FLOAT": ["Float", float(4)],
    "DOUBLE": ["Double", float(8)],
    "DECIMAL": ["Decimal", s => { if (!/^ *-?\+?\d+(\.\d+)?$/.test(s)) throw "isn't a decimal number"; return utf8(s); }],
  };
  const FIRST = { "INT UNSIGNED": ["60", "85"], "INT": ["-1", "1"], "FLOAT": ["-1.5", "1"], "DOUBLE": ["-1.5", "1"], "DECIMAL": ["-12", "7"] };
  const PRESETS = [
    ["a trailing space", [["VARCHAR", false, "Mira ", "Mira"], ["INT UNSIGNED", false, "40", "60"], null]],
    ["space or tab", [["VARCHAR", false, "a \\t", "a"], null, null]],
    ["two columns", [["VARCHAR", false, "ab", "a"], ["VARCHAR", false, "c", "bc"], null]],
    ["NULL", [["VARCHAR", true, null, ""], ["INT UNSIGNED", true, "7", null], null]],
    ["minus zero", [["DOUBLE", false, "-0", "0"], ["DECIMAL", false, "-12", "-007"], null]],
  ];
  const fig = document.getElementById("encoder");
  fig.classList.add("fig");
  const panel = make("div", { className: "panel" }), row = make("div");
  panel.append(make("div", { className: "group" }, "examples", row));
  const form = make("div", { className: "keyform" }), out = make("div", { className: "keyout" });
  const display = make("p", { className: "display" });
  display.setAttribute("aria-live", "polite");
  fig.replaceChildren(panel, make("div", { className: "case" }, make("div", { className: "window" }, form, out), display));

  const cols = [0, 1, 2].map(n => {
    const type = make("select"), nullable = make("input", { type: "checkbox" }), vals = [0, 1].map(() => make("input", { type: "text", spellcheck: false, autocomplete: "off" }));
    const nulls = [0, 1].map(k => make("button", { type: "button", textContent: "NULL", onclick: () => { c.null[k] = !c.null[k]; show(); if (!c.null[k]) vals[k].focus(); } }));
    if (n) type.append(make("option", { value: "", textContent: "no column" }));
    for (const t of Object.keys(TYPES)) type.append(make("option", { value: t, textContent: t }));
    type.setAttribute("aria-label", `Type of column ${n + 1}`);
    vals.forEach((v, k) => { v.setAttribute("aria-label", `Column ${n + 1} of key ${"AB"[k]}`); v.oninput = show; });
    nulls.forEach((b, k) => b.setAttribute("aria-label", `Column ${n + 1} of key ${"AB"[k]} is NULL`));
    nullable.onchange = () => { if (!nullable.checked) c.null = [false, false]; show(); };
    const c = { type, nullable, vals, nulls, null: [false, false] };
    type.onchange = () => {
      // Numbers don't fit into text columns and the other way round.
      const now = type.value, fits = vals.every(v => { try { TYPES[now][1](v.value); return v.value !== ""; } catch { return false; } });
      if (now && !fits) (FIRST[now] || ["a", "b"]).forEach((s, k) => { vals[k].value = s; });
      show();
    };
    c.field = make("div", { className: "keycol" }, make("div", { className: "keytype" }, make("span", { textContent: `column ${n + 1}` }), type, make("label", {}, nullable, "may be NULL")),
      ...[0, 1].map(k => make("div", { className: "keyval" }, make("span", { textContent: `key ${"AB"[k]}` }), vals[k], nulls[k])));
    form.append(c.field);
    return c;
  });
  const lines = [0, 1].map(k => { const bytes = make("div", { className: "keybytes" }), size = make("span", { className: "keysize" }); out.append(make("div", { className: "keyline" }, make("span", { textContent: `key ${"AB"[k]}` }), bytes, size)); return { bytes, size }; });
  out.append(make("p", { className: "keylegend" }, ...[["value", "of the value"], ["mark", "added"], ["end", "end mark"], ["restore", "restore field"], ["diff", "decides"]].flatMap(([c, s]) => [make("i", { className: c }), s])));

  function show() {
    const keys = [[], []], rest = [[], []], plain = [0, 0], parts = [[], []];
    let wrong = null, note = "";
    cols.forEach((c, n) => {
      const t = TYPES[c.type.value];
      c.field.classList.toggle("off", !t);
      c.nullable.disabled = !t;
      [0, 1].forEach(k => {
        const isNull = c.null[k];
        c.vals[k].disabled = !t || isNull;
        c.nulls[k].disabled = !t || !c.nullable.checked;
        c.nulls[k].setAttribute("aria-pressed", isNull);
        c.vals[k].removeAttribute("aria-invalid");
        if (!t) return;
        try {
          const v = isNull ? null : t[1](c.vals[k].value), e = encode(t[0], c.nullable.checked, v);
          plain[k] += v?.length ?? 0;
          parts[k].push([c.type.value, e.key]); keys[k].push(...e.key.map(x => x.b)); rest[k].push(...e.restore);
        } catch (why) {
          if (typeof why !== "string") throw why;
          c.vals[k].setAttribute("aria-invalid", true);
          wrong ??= `Column ${n + 1} of key ${"AB"[k]} ${why}.`;
        }
      });
      // The first bit of integers is as 1.0.6 has it.
      const [a, b] = [0, 1].map(k => c.null[k] ? NaN : +c.vals[k].value);
      if (c.type.value === "INT" && a * b < 0) note = " In an INT column that isn't UNSIGNED, this engine sorts negative numbers after the others. The section on numbers says why.";
      if (c.type.value === "INT UNSIGNED" && (a >= 2 ** 31 && b < 2 ** 31 || b >= 2 ** 31 && a < 2 ** 31)) note = " In an INT UNSIGNED column, this engine sorts numbers from 2147483648 on before the others. The section on numbers says why.";
    });
    out.classList.toggle("stale", !!wrong);
    if (wrong) { display.textContent = wrong; return; }
    const at = keys[0].findIndex((b, i) => b !== keys[1][i]), order = memcmp(...keys);
    lines.forEach(({ bytes, size }, k) => {
      let i = 0;
      const box = (x, role) => {
        const e = make("i", { className: role, textContent: hex(x) });
        if (role !== "restore") {
          e.classList.add(at < 0 || i < at ? "same" : i === at ? "diff" : "unread");
          e.style.setProperty("--n", Math.min(i, at < 0 ? 1e9 : at)); i++;
        }
        return e;
      };
      const r = trim(rest[k]);
      bytes.replaceChildren(...parts[k].map(([t, key]) => make("span", { title: t }, ...key.map(x => box(x.b, x.role)))),
        ...(r.length ? [make("span", { title: "restore field" }, ...r.map(x => box(x, "restore")))] : []));
      size.textContent = `${plain[k]} byte${plain[k] === 1 ? "" : "s"} in the columns, ${keys[k].length} in the key${r.length ? `, ${r.length} to restore` : ""}`;
    });
    display.textContent = (order === 0 ? `The keys are equal: all ${keys[0].length} bytes are the same.${memcmp(...rest) ? " What is different is in the restore field, which isn't compared." : ""}`
      : `Key ${order < 0 ? "A" : "B"} is smaller. ${at ? `The first ${at === 1 ? "byte is" : at + " bytes are"} the same, and byte ${at + 1} decides` : "The first byte decides"}: ${hex(keys[0][at])} against ${hex(keys[1][at])}.`)
      + note;
  }
  function load(preset) {
    preset.forEach((p, n) => {
      const c = cols[n];
      c.type.value = p ? p[0] : ""; c.nullable.checked = !!p?.[1];
      [0, 1].forEach(k => { const v = p ? p[2 + k] : ""; c.null[k] = v === null; c.vals[k].value = v ?? ""; });
    });
    show();
  }
  for (const [name, p] of PRESETS) row.append(make("button", { type: "button", textContent: name, onclick: () => load(p) }));
  load(PRESETS[0][1]);
}
