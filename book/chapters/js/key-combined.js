// Chapter 2.2.7: several columns in one normalised key.
"use strict";

const owner = s => encode("PadText", false, utf8(s));
const num = n => encode("Raw", false, uint(n)).key;

// ------------------------------------------- One key from a row: `build`

{
  // The columns owner VARCHAR, balance and id INT UNSIGNED, none may be NULL.
  const o = owner("Mira ");
  const cells = (list, p, role, extra = {}) => list.map((c, i) => ({ ...c, k: p + i, role: c.role === "end" ? "end" : role, ...extra }));
  const row = [
    ...cells(utf8("Mira ").map(b => ({ b })), "o", "value"),
    ...cells(num(40), "b", "second").map((c, i) => ({ ...c, gap: i === 0 })),
    ...cells(num(7), "i", "value").map((c, i) => ({ ...c, gap: i === 0 })),
  ];
  const from = (list, p) => list.map((c, i) => ({ ...c, src: p + i }));
  const ko = from(cells(o.key, "ko", "value"), "o"), kb = from(cells(num(40), "kb", "second"), "b"), ki = from(cells(num(7), "ki", "value"), "i");
  const gap = list => list.map((c, i) => ({ ...c, gap: i === 0 }));
  const rest = hot => [{ b: o.restore[0], k: "rest", role: "restore", src: "o4", hot }];
  const above = [["o0", "o4", "'Mira '"], ["b0", "b3", "40"], ["i0", "i3", "7"]];
  lanes("build", {
    title: "From a row to a key",
    alt: "The owner Mira with a space, the balance 40 and the id 7 are encoded one after another and put together into one string of 14 bytes. The lost space is noted in the restore field.",
    places: [["row", "the values of the row"], ["key", "the key"], ["rest", "the restore field"]],
    steps: [
      { say: "An index on owner and balance. These are the values of one row, and behind them its id, the primary key. An index needs it to find the whole row.", row, marks: above },
      { say: "The owner comes first. It is encoded as text, with 20 01 at its end. The space that doesn't count is noted for the restore field.", row, key: ko, rest: rest(true), marks: [...above, ["ko0", "ko5", "owner", true]] },
      { say: "Then the balance. A number is copied as it is, and it always has 4 bytes, so it needs no end mark.", row, key: [...ko, ...gap(kb)], rest: rest(false), marks: [...above, ["ko0", "ko5", "owner"], ["kb0", "kb3", "balance", true]] },
      { say: "And the id, in the same way.", row, key: [...ko, ...gap(kb), ...gap(ki)], rest: rest(false), marks: [...above, ["ko0", "ko5", "owner"], ["kb0", "kb3", "balance"], ["ki0", "ki3", "id", true]] },
      { say: "Now forget the columns. For a comparison this is one string of 14 bytes, and memcmp goes through it from left to right. The restore field stays outside.", key: [...ko, ...kb, ...ki].map(c => ({ ...c, role: "value", hot: false })), rest: rest(false), marks: [["ko0", "ki3", "one key", true]] },
    ],
  });
}

// ------------------------------------------ Columns that leak: `leak`

ranking("leak", {
  title: "A number that looks like a letter",
  alt: "Three keys of a name and a small number. Without an end mark, the number behind Al is compared with a letter of Alma. With the end mark, it isn't.",
  rows: [["'Al', 110", "Al", 110], ["'Al B', 2", "Al B", 2], ["'Alma', 1", "Alma", 1]].map(([v, s, n]) => ({ v, x: [s, encode("Raw", false, [n]).key.map(c => ({ ...c, role: "second" }))] })),
  steps: [
    { say: "A name and a number of one byte, put together without an end mark. The names differ, so the numbers shouldn't matter. But 'Al' is over after two bytes, and its number stands where the others have their third letter. 110 is 6E, which is an n to memcmp. So 'Al' lands behind 'Alma'.", bytes: ([s, n]) => [...utf8(s).map(b => ({ b })), ...n] },
    { say: "With the encoding for text, 'Al' says that it is over: 20 01. That is what meets the third letter of the others, and the names are told apart before any number is reached.", bytes: ([s, n]) => [...owner(s).key, ...n] },
  ],
});

// ------------------------------------ One field for what is lost: `rest`

{
  // The columns are a VARCHAR, a FLOAT and a DECIMAL.
  const ROLES = ["value", "second", "value"], P = ["t", "f", "d"];
  const make3 = (t, f, d) => [utf8(t), f32(f).reverse(), utf8(d)].map((v, n) => ({ v, ...encode(["PadText", "Float", "Decimal"][n], false, v) }));
  const values = cols => cols.flatMap(({ v }, n) => v.map((b, i) => ({ b, k: P[n] + i, role: ROLES[n], gap: n > 0 && i === 0 })));
  const keys = cols => cols.flatMap(({ key }, n) => key.map((c, i) => ({ ...c, k: "k" + P[n] + i, src: P[n] + Math.min(i, cols[n].v.length - 1), role: c.role === "value" ? ROLES[n] : c.role, hot: false, gap: n > 0 && i === 0 })));
  const rests = cols => {
    const all = cols.flatMap(({ restore }, n) => restore.map((b, i) => ({ b, k: "r" + P[n] + i, role: "restore", gap: n > 0 && i === 0 })));
    return all.slice(0, trim(all.map(c => c.b)).length);
  };
  const under = (cols, names) => cols.map(({ v }, n) => [P[n] + 0, P[n] + (v.length - 1), names[n]]);
  const a = make3("Mira ", -0, "-07"), b = make3("Mira", -0, "7"), c = make3("Mira", 1, "7");
  const na = ["'Mira '", "-0", "'-07'"], nb = ["'Mira'", "-0", "'7'"], nc = ["'Mira'", "1", "'7'"];
  const lost = [["rt0", "rt0", "text"], ["rf0", "rf0", "float"], ["rd0", "rd2", "decimal"]];
  if (rests(b).length !== 2 || rests(c).length) throw new Error("the captions below are about other bytes");
  lanes("rest", {
    title: "One restore field for three columns",
    alt: "A text, a float and a decimal. What each encoding loses is written into one field, in the order of the columns. Zeros at its end are left out.",
    places: [["value", "the values"], ["key", "the key"], ["rest", "the restore field"]],
    steps: [
      { say: "A key with three columns that all lose something: a text with a space at the end, a float that is minus zero, and a decimal with a sign and a leading zero.", value: values(a), marks: under(a, na) },
      { say: "This is the key. The space, the sign of the zero and the characters in front of the 7 are gone.", value: values(a), key: keys(a), marks: under(a, na) },
      { say: "They are all in one field, in the order of the columns. 01 is one space. 01 is a minus zero. 02 2D 30 is two characters, a minus sign and a 0.", value: values(a), key: keys(a), rest: rests(a).map(x => ({ ...x, hot: true })), marks: [...under(a, na), ...lost] },
      { say: "Reading goes from left to right as well. Each column takes from the front of the field what it needs, and leaves the rest to the next one. So the field needs no marks between the columns.", value: values(a), key: keys(a), rest: rests(a), marks: [...under(a, na), ...lost] },
      { say: "Another row. The text has lost nothing, which is a 00, and the float has a 01. The decimal has lost nothing either, but its 00 would be the last byte, and zeros at the end aren't written.", value: values(b), key: keys(b), rest: rests(b), marks: [...under(b, nb), ...lost.slice(0, 2)] },
      { say: "And a row in which nothing is lost. All three would write 00, so the field is empty. Whoever reads past its end gets zeros, and that is just right.", value: values(c), key: keys(c), rest: [], notes: { rest: "empty" }, marks: under(c, nc) },
    ],
  });
}

// --------------------------------------- Searching with less: `search`

{
  const ROWS = [["Ines", 110], ["Mira", 60], ["Mira", 85], ["Mira", 240], ["Miro", 60], ["Noor", 95]];
  const full = ([o, n]) => [...owner(o).key, ...num(n).map(c => ({ ...c, role: "second" }))];
  const rows = ROWS.map(r => ({ name: `${r[0]}, ${r[1]}`, key: full(r) }));
  const less = (a, b) => memcmp(a.map(c => c.b), b.map(c => c.b));
  if (rows.some((r, i) => i && less(rows[i - 1].key, r.key) >= 0)) throw new Error("the index isn't in order");
  const steps = [
    { say: "An index on owner and balance, in order. We search with both columns, for Mira with 85. The key has 10 bytes, and exactly one record agrees in all of them.", name: "Mira, 85", key: full(["Mira", 85]) },
    { say: "Now only the owner. The key is shorter, and only its 6 bytes are compared. Three records agree with it. They stand next to each other, because the owner comes first in the key.", name: "Mira", key: owner("Mira").key },
    { say: "The end mark is part of the key, so 'Mira' doesn't find 'Miro', and it wouldn't find 'Mirabel' either. A whole value is wanted, not just the beginning of one.", name: "Mira", key: owner("Mira").key, end: true },
    { say: "To find all names that begin with 'Mir', the engine searches with 'Mir' as if it were a whole name. No record has that key. But the search ends right before the first name that goes on.", name: "Mir", key: owner("Mir").key, begin: "Mir", land: true },
    { say: "From there it goes through the records, reads each name and checks how it begins. At 'Noor' it stops.", name: "Mir", key: owner("Mir").key, begin: "Mir" },
    { say: "And the balance alone? The records with 60 are scattered over the index, and their bytes for 60 stand behind the name. There is no key to search with. The order of the columns decides what an index is good for.", name: "?, 60", key: num(60).map(c => ({ ...c, role: "second" })), only: 60 },
  ];
  story("search", {
    title: "Searching with a part of the key", h: 408, hold: 4600,
    alt: "Six records of an index on owner and balance. A search with both columns finds one of them, a search with the owner finds three neighbours, a search with the beginning of a name finds four. A search with only the balance has no place to start.",
    steps: steps.map((s, i) => ({ say: s.say, st: { i } })),
    draw({ i }) {
      const s = steps[i], X = n => 204 + n * 40, Y = n => 134 + n * 46, shift = s.only ? 6 : 0;
      const want = s.key.map(c => c.b), at = rows.findIndex(r => memcmp(r.key.map(c => c.b), want) >= 0);
      const hits = rows.map((r, n) => s.only ? ROWS[n][1] === s.only : s.begin ? !s.land && ROWS[n][0].startsWith(s.begin) : memcmp(r.key.slice(0, want.length).map(c => c.b), want) === 0);
      return [
        label("lk", 14, 20, s.only ? "looking for" : "the search key"), text("nk" + s.name, 20, 52, s.name, { size: 17 }),
        s.key.map((c, n) => cell(`k${n + shift}`, X(n + shift), 46, c.b, { role: c.role, hot: s.end && c.role === "end" })),
        label("li", 14, 96, "the index"),
        rows.map((r, n) => [
          rect("r" + n, 8, Y(n) - 21, 716, 42, C.slot, { r: 8, stroke: hits[n] ? C.yellow : C.slot, sw: 2 }),
          text("n" + n, 20, Y(n) + 6, r.name, { size: 16, fill: hits[n] ? C.yellow : C.light }),
          r.key.map((c, j) => {
            const used = s.only ? j >= 6 && hits[n] : hits[n] && j < (s.begin ? s.begin.length : want.length);
            return cell(`c${n}.${j}`, X(j), Y(n), c.b, { role: c.role, h: 28, hot: used, o: s.only || hits.some(Boolean) ? used ? 1 : .45 : 1 });
          }),
          hits[n] && text("hit" + n, 712, Y(n) + 5, "found", { size: 13, anchor: "end", fill: C.yellow }),
        ]),
        s.land && [
          line("land", 8, Y(at) - 23, 724, Y(at) - 23, { stroke: C.yellow, sw: 4 }),
          text("landt", 712, Y(at) + 5, "begin here", { size: 13, anchor: "end", fill: C.yellow }),
        ],
      ];
    },
  });
}

encoder("encoder", {
  presets: [
    ["owner and balance", [["VARCHAR", false, "Mira", "Mira"], ["INT UNSIGNED", false, "85", "240"], ["INT UNSIGNED", false, "7", "3"]]],
    ["the first column decides", [["VARCHAR", false, "Al", "Alma"], ["INT UNSIGNED", false, "4000", "1"], null]],
    ["NULL in the middle", [["VARCHAR", false, "Al", "Al"], ["DECIMAL", true, null, "7.50"], ["INT", false, "9", "3"]]],
    ["everything lost", [["VARCHAR", false, "Mira ", "Mira"], ["FLOAT", false, "-0", "0"], ["DECIMAL", false, "-07", "-7"]]],
  ],
});
