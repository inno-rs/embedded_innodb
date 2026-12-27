// The encodings of a normalised key, and the figures that several chapters use
// to show them. All bytes in the pages about normalised keys come from `encode`, which
// does the same as KeyCol::encode in src/rem/rem0key.rs.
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
/** A FLOAT with the sign first. It is stored the other way round. */
const f32 = x => { const v = new DataView(new ArrayBuffer(4)); v.setFloat32(0, x); return [0, 1, 2, 3].map(i => v.getUint8(i)); };
const ROLE = { value: [C.sheet, C.ink], second: [C.lilac, C.ink], mark: [C.violet, C.sheet], end: [C.held, C.light], pad: [C.slot, C.dim], restore: [C.slot, C.lilac] };

/** Two hexadecimal digits (or the text `s`) in a box. (x, y) is its middle. */
const cell = (id, x, y, b, { role = "value", hot, s = hex(b), w = 36, h = 32, size = 15, ...o } = {}) => {
  const [fill, ink] = hot ? [C.yellow, C.ink] : ROLE[role], outside = role === "pad" || role === "restore";
  return group(id, x, y, [
    rect(id + ".r", -w / 2, -h / 2, w, h, fill, { r: 4, stroke: outside ? C.edge : fill, sw: 1, dash: outside ? "3 4" : null }),
    text(id + ".t", 0, size * .36, s, { size, anchor: "middle", fill: ink }),
  ], o);
};

/** A story in which rows of bytes sort themselves, in each step by another
 *  encoding. `rows` are listed in the order they should have: { v: its name,
 *  tie: same place as the row before, since, until }. A step's `bytes(row)`
 *  gives [{ b, role, k }], where k names a byte that moves about. Bytes with the
 *  role "restore" are shown behind the others and not compared. */
function ranking(id, { rows, steps, ...opts }) {
  const GAP = 54, TOP = 74, most = Math.max(...steps.map((_, i) => rows.filter(r => shown(r, i)).length));
  function shown(r, i) { return i >= (r.since ?? 0) && i <= (r.until ?? 1e9); }
  // A byte keeps its name when others are put in front of it, so that it moves.
  const named = cells => {
    const n = { value: 0, mark: 0, end: 0, pad: 0, restore: 0 };
    return cells.map(({ role = "value", ...c }) => {
      const what = role === "second" ? "value" : role, k = what === "mark" ? `mark${n.value}.${n.mark++}` : what + n[what]++;
      return { k, role, ...c };
    });
  };
  const NTH = ["", "1st", "2nd", "3rd", "4th", "5th", "6th"];
  const states = steps.map((s, i) => {
    const here = rows.map((r, n) => ({ ...r, n, id: "r" + n })).filter(r => shown(r, i));
    here.forEach((r, j) => { r.want = r.tie ? here[j - 1].want : j + 1; r.cells = named(s.bytes(r.x)); });
    const key = r => r.cells.filter(c => c.role !== "restore").map(c => c.b), cmp = (a, b) => memcmp(key(a), key(b));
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
              return cell(`${r.id}.c${c.k}`, 222 + j * 41 + (c.role === "restore" ? 14 : 0), 0, c.b, { role: c.role, hot: was && (!old || old.b !== c.b),
                ...(old && oldAt !== j && { via: [222 + (j + oldAt) / 2 * 41, (j < oldAt ? -1 : 1) * 24] }) });
            }),
            r.cells.length > 0 && text(r.id + ".p", 710, 5, right ? NTH[r.got] + (ties ? ", equal" : "") : `${NTH[r.got]}, should be ${NTH[r.want]}`, { size: 13, anchor: "end", fill: right ? C.dim : C.yellow }),
          ], { from: { y: y + 50, o: 0 } });
        }),
      ];
    },
  });
}

// ------------------------------------------- Bytes on their way: `lanes`

/** A story about one value on its way from one place to another. `places`:
 *  [name, title], one below the other. In a step, each place that is shown has
 *  a list of cells { k, b, role, s, w, c, gap, hot, src }. k is the cell's own
 *  name: it moves when it is somewhere else in the next step. c: a caption
 *  below it. src: a cell it is copied from. `marks`: [first k, last k, title]
 *  under some cells. `looks`: [k, k], one cell that depends on another.
 *  `notes`: { place: text } at its right end. */
function lanes(id, { places, steps, ...opts }) {
  const GAP = 108, CW = 41, Y = n => 66 + n * GAP;
  const states = steps.map(s => {
    const at = new Map();
    places.forEach(([name], n) => {
      let x = 18;
      for (const c of s[name] ?? []) {
        const w = c.w ?? CW - 5;
        x += c.gap ? 16 : 0;
        at.set(c.k, { ...c, x: x + w / 2, y: Y(n), w });
        x += w + 5;
      }
    });
    return at;
  });
  return story(id, {
    h: 12 + places.length * GAP, hold: 4200, dur: 1000, ...opts,
    steps: steps.map((s, i) => ({ say: s.say, st: { i } })),
    draw({ i }) {
      const s = steps[i], now = states[i], was = i ? states[i - 1] : null;
      return [
        places.map(([name, title], n) => s[name] && [
          rect("p" + name, 8, Y(n) - 26, 716, 70, C.slot, { r: 8 }),
          label("t" + name, 14, Y(n) - 36, title, { size: 13 }),
          s.notes?.[name] && label("n" + name + s.notes[name], 718, Y(n) - 36, s.notes[name], { size: 13, anchor: "end", fill: C.yellow }),
        ]),
        [...now.values()].map(({ k, x, y, b, role = "value", c, hot, src, s: words, w }) => {
          const old = was?.get(k), from = src && !old ? was?.get(src) ?? now.get(src) : null;
          hot ??= was && (old ? old.b !== b : role !== "value" && role !== "second");
          return [
            cell("c" + k, x, y, b, { role, hot, w, ...(words !== undefined && { s: words, size: 13 }), ...(from && { from: { x: from.x, y: from.y, o: 1 } }) }),
            c !== undefined && text("cap" + k, x, y + 34, c, { size: 13, anchor: "middle", fill: C.dim, from: { x, y: y + 34, o: 0 } }),
          ];
        }),
        s.marks?.map(([a, b, title, on]) => {
          const p = now.get(a), q = now.get(b), x1 = p.x - p.w / 2, x2 = q.x + q.w / 2;
          return [
            line("m" + a, x1 + 2, p.y + 21, x2 - 2, p.y + 21, { stroke: on ? C.yellow : C.edge, sw: 2.5 }),
            text("mt" + a, (x1 + x2) / 2, p.y + 38, title, { size: 13, anchor: "middle", fill: on ? C.yellow : C.dim }),
          ];
        }),
        s.looks?.map(([a, b], n) => {
          const p = now.get(a), q = now.get(b);
          return arrow("l" + a + b, p.x, p.y - 19, q.x, q.y - 19, { stroke: C.yellow, sw: 2.2, bend: 24 + n * 5 });
        }),
      ];
    },
  });
}

// ------------------------------------------- What order bytes give: `bars`

/** A story in which sixteen numbers stand in the order of their bytes. A step
 *  has `values`, and `bytes(v)`. `shown`: how many of the bytes to print. */
function bars(id, { steps, shown = 1, ...opts }) {
  const W = 716 / 16, TOP = 58, H = 190;
  return story(id, {
    h: 326, hold: 4600, dur: 1100, ...opts,
    steps: steps.map((s, i) => ({ say: s.say, st: { i } })),
    draw({ i }) {
      const { values, bytes } = steps[i];
      const row = values.map((v, n) => ({ v, n, key: bytes(v) })).sort((a, b) => memcmp(a.key, b.key));
      const top = Math.max(0, ...values), low = Math.min(0, ...values), scale = H / (top - low), axis = TOP + top * scale;
      return [
        label("tv", 14, 22, "the numbers, in the order of their bytes", { size: 13 }), label("tb", 14, 316, shown > 1 ? "how their bytes begin" : "their bytes", { size: 13 }),
        row.map(({ v, n, key }, j) => {
          const x = 8 + W * j, tall = Math.max(2, Math.abs(v) * scale), y = v < 0 ? axis : axis - tall;
          return [
            rect("b" + n, x + 3, y, W - 6, tall, v < 0 ? C.violet : C.sheet, { r: 3 }),
            text("v" + n, x + W / 2, v < 0 ? axis - 7 : axis + 17, v, { size: 12, anchor: "middle", fill: C.light }),
            text("k" + n, x + W / 2, 294, key.slice(0, shown).map(hex).join(" "), { size: shown > 1 ? 11.5 : 13, anchor: "middle", fill: C.lilac }),
          ];
        }),
        line("axis", 8, axis, 724, axis, { stroke: C.edge, sw: 1.5 }),
        // Where a number is followed by a smaller one, the order is wrong.
        row.map(({ v }, j) => j > 0 && v < row[j - 1].v && line("w" + j, 8 + W * j, TOP - 22, 8 + W * j, TOP + H + 16, { stroke: C.yellow, sw: 2.5, dash: "2 7" })),
        row.every(({ v }, j) => !j || v > row[j - 1].v) ? text("ok", 718, 22, "in order", { size: 13, anchor: "end" })
          : text("no", 718, 22, "a smaller number follows at each yellow line", { size: 13, anchor: "end", fill: C.yellow }),
      ];
    },
  });
}

// ---------------------------------------------- Typed values, and `encoder`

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
  "VARBINARY": ["Binary", text2bytes],
  "BINARY(4)": ["Raw", s => { const b = text2bytes(s); if (b.length > 4) throw "has more than 4 bytes"; return [...b, 0, 0, 0, 0].slice(0, 4); }],
  "INT UNSIGNED": ["Raw", int(0, 4294967295, uint)],
  "INT": ["Raw", int(-2147483648, 2147483647, be32)],
  "FLOAT": ["Float", float(4)],
  "DOUBLE": ["Double", float(8)],
  "DECIMAL": ["Decimal", s => { if (!/^ *-?\+?\d+(\.\d+)?$/.test(s)) throw "isn't a decimal number"; return utf8(s); }],
};

/** Writes the bytes of a value into the elements that ask for them:
 *  data-key="VARCHAR" data-v="Mira ". Without data-v it is NULL. data-nullable:
 *  the column may be NULL. data-part: "restore" or "stored" instead of the key. */
for (const e of document.querySelectorAll("[data-key]")) {
  const [kind, stored] = TYPES[e.dataset.key], v = e.dataset.v === undefined ? null : stored(e.dataset.v);
  const { key, restore } = encode(kind, "nullable" in e.dataset, v);
  e.textContent = ({ stored: v, restore: trim(restore) }[e.dataset.part] ?? key.map(c => c.b)).map(hex).join(" ") || "none";
}

/** A form for two keys, and the bytes it gives. presets: [name, [column...]],
 *  a column being [type, may be NULL, value in key A, in key B]. */
function encoder(id, { presets, columns = 3, types = ["VARCHAR", "CHAR(4)", "BLOB", "INT UNSIGNED", "INT", "FLOAT", "DOUBLE", "DECIMAL"], why = "The section on numbers says why." }) {
  const FIRST = { "INT UNSIGNED": ["60", "85"], "INT": ["-1", "1"], "FLOAT": ["-1.5", "1"], "DOUBLE": ["-1.5", "1"], "DECIMAL": ["-12", "7"] };
  const fig = document.getElementById(id);
  fig.classList.add("fig");
  const panel = make("div", { className: "panel" }), row = make("div");
  panel.append(make("div", { className: "group" }, "examples", row));
  const form = make("div", { className: "keyform" }), out = make("div", { className: "keyout" });
  const display = make("p", { className: "display" });
  display.setAttribute("aria-live", "polite");
  fig.replaceChildren(panel, make("div", { className: "case" }, make("div", { className: "window" }, form, out), display));

  const cols = Array.from({ length: columns }, (_, n) => {
    const type = make("select"), nullable = make("input", { type: "checkbox" }), vals = [0, 1].map(() => make("input", { type: "text", spellcheck: false, autocomplete: "off" }));
    const nulls = [0, 1].map(k => make("button", { type: "button", textContent: "NULL", onclick: () => { c.null[k] = !c.null[k]; show(); if (!c.null[k]) vals[k].focus(); } }));
    if (n) type.append(make("option", { value: "", textContent: "no column" }));
    for (const t of types) type.append(make("option", { value: t, textContent: t }));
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
      const [a, b] = [0, 1].map(k => +c.vals[k].value), both = !c.null[0] && !c.null[1];
      if (both && c.type.value === "INT" && a < 0 !== b < 0) note = " In an INT column that isn't UNSIGNED, this engine sorts negative numbers after the others. " + why;
      if (both && c.type.value === "INT UNSIGNED" && (a >= 2 ** 31 && b < 2 ** 31 || b >= 2 ** 31 && a < 2 ** 31)) note = " In an INT UNSIGNED column, this engine sorts numbers from 2147483648 on before the others. " + why;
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
  for (const [name, p] of presets) row.append(make("button", { type: "button", textContent: name, onclick: () => load(p) }));
  load(presets[0][1]);
}
