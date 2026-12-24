// Chapter 2.2.2: floats as normalised keys.
"use strict";

const key = x => encode("Float", false, f32(x).reverse());
const sign = b => b.map((x, i) => i ? x : x ^ 128);

// ------------------------------------------------- Inside a float: `bits`

{
  const steps = [
    { say: "The number 1. The first bit is the sign, and 0 means positive. The next eight are the exponent, which says how large the number is, in powers of two. The other 23 are the fraction, the digits behind the point.", x: 1, on: null },
    { say: "1.5 has the same exponent. Only the fraction is larger.", x: 1.5, on: "fraction" },
    { say: "2 is the next power of two. The exponent goes up by one, and the fraction starts at zero again. It is just how an odometer turns over. So a larger number always has larger bytes, as long as both are positive.", x: 2, on: "exponent" },
    { say: "-2 differs from 2 in a single bit. Everything after the sign only says how far the number is from zero. That is why the bytes of negative numbers run the wrong way.", x: -2, on: "sign" },
    { say: "Now the key. For a positive number like 2, the encoding flips the sign, so that it begins with 1 and comes after the negative ones.", x: 2, coded: true, on: "sign" },
    { say: "For a negative number like -2, it flips all 32 bits. The sign is 0 now, and what was far from zero has become small.", x: -2, coded: true, on: "all" },
  ];
  const bytes = s => s.coded ? key(s.x).key.map(c => c.b) : f32(s.x);
  const bits = b => b.flatMap(x => [7, 6, 5, 4, 3, 2, 1, 0].map(n => x >> n & 1));
  const PARTS = [["sign", 0, 1], ["exponent", 1, 9], ["fraction", 9, 32]];
  // The bits stand in bytes, with a little room between two of them.
  const X = n => 22 + n * 21.2 + Math.floor(n / 8) * 11;
  story("bits", {
    title: "The 32 bits of a float", h: 244, hold: 4600,
    alt: "The bits of 1, 1.5, 2 and -2, in three parts: sign, exponent and fraction. Then the bits of the keys for 2 and -2.",
    steps: steps.map((s, i) => ({ say: s.say, st: { i } })),
    draw({ i }) {
      const s = steps[i], b = bytes(s), now = bits(b), old = s.coded ? bits(f32(s.x)) : i ? bits(bytes(steps[i - 1])) : now;
      return [
        text("x", 14, 38, String(s.x), { size: 26 }),
        text("what", 718, 34, s.coded ? "in the key" : "as a float", { size: 14, anchor: "end", fill: s.coded ? C.yellow : C.dim }),
        now.map((bit, n) => {
          const hot = bit !== old[n];
          return group("b" + n, X(n), 104, [
            rect(`b${n}.r`, -9.5, -17, 19, 34, hot ? C.yellow : bit ? C.sheet : C.board, { r: 3, delay: s.coded ? n * 22 : 0 }),
            text(`b${n}.t`, 0, 5.5, bit, { size: 15, anchor: "middle", fill: hot || bit ? C.ink : C.light, delay: s.coded ? n * 22 : 0 }),
          ]);
        }),
        PARTS.map(([name, a, z]) => {
          const on = s.on === name || s.on === "all";
          return [
            line("l" + name, X(a) - 8, 130, X(z - 1) + 8, 130, { stroke: on ? C.yellow : C.faint, sw: 2.5 }),
            text("t" + name, name === "sign" ? X(0) - 9 : X(a) - 8, 150, name, { size: 13, fill: on ? C.yellow : C.dim, ...(name === "exponent" && { x: X(a) + 22 }) }),
          ];
        }),
        b.map((v, n) => cell("h" + n, X(n * 8 + 3.5), 202, v, { w: 164, h: 34, size: 17 })),
      ];
    },
  });
}

// --------------------------------------------- The order they give: `line`

const line16 = [-8, -6, -4, -3, -2, -1.5, -1, -.5, .5, 1, 1.5, 2, 3, 4, 6, 8];
bars("order", {
  title: "Sixteen floats", shown: 2,
  alt: "Sixteen floats from -8 to 8 as bars in the order of their bytes. Plain, the negative ones come last and run backwards. With the sign flipped they come first and still run backwards. With all bits flipped they are in order.",
  steps: [
    { say: "The plain bytes, with the sign first. Two things are wrong. The negative numbers come last, and they run backwards, from -0.5 down to -8.", values: line16, bytes: f32 },
    { say: "Flip the sign bit of all of them, as for an integer. The halves change places. But the negative half still runs backwards.", values: line16, bytes: x => sign(f32(x)) },
    { say: "For the negative numbers, flip the other bits as well. That turns their half round, and all sixteen are in order.", values: line16, bytes: x => key(x).key.map(c => c.b) },
  ],
});

// ----------------------------------------------------- Two zeros: `zeros`

ranking("zeros", {
  title: "Two zeros",
  alt: "The numbers -1, -0, 0 and 1. By the rule alone, the two zeros have different keys. The encoding gives them the same key and notes the sign in the restore field.",
  rows: [{ v: "-1", x: -1 }, { v: "-0", x: -0 }, { v: "0", x: 0, tie: true }, { v: "1", x: 1 }],
  steps: [
    { say: "The rule from above, followed to the letter. The two zeros stand next to each other, but they aren't equal. A search for 0 would miss a row with -0.", bytes: x => { const b = f32(x); return (b[0] & 128 ? b.map(v => v ^ 255) : sign(b)).map(v => ({ b: v })); } },
    { say: "So -0 is encoded as 0, and the two have the same key. The lost sign becomes a 01 in the restore field, which is drawn with a dashed line here, because it is never compared. Every other number has nothing to restore.", bytes: x => { const e = key(x); return [...e.key, ...trim(e.restore).map(b => ({ b, role: "restore" }))]; } },
  ],
});

// ----------------------------------------------------- Reading back: `back`

{
  const stored = f32(-1.5).reverse(), k = key(-1.5).key, plain = f32(-1.5);
  lanes("back", {
    title: "Back to -1.5",
    alt: "The key 40 3F FF FF. Its first byte is below 80, so every bit is flipped back, and then the bytes are turned round.",
    places: [["key", "in the key"], ["value", "the value"]],
    steps: [
      { say: "These four bytes come from an index. The first one is below 80, and only negative numbers have that. So all the bits were flipped.", key: k.map((c, i) => ({ ...c, k: "k" + i, hot: i === 0 })) },
      { say: "Flip them again. If the first byte had been 80 or more, only the first bit would have to be flipped back.", key: k.map((c, i) => ({ ...c, k: "k" + i })), value: plain.map((b, i) => ({ b, k: "v" + i, src: "k" + i, hot: true })), notes: { value: "sign first" } },
      { say: "A float is stored with its smallest part first, so the bytes are turned round at the end. This is -1.5, bit for bit as the program wrote it.", key: k.map((c, i) => ({ ...c, k: "k" + i })), value: stored.map((b, i) => ({ b, k: "v" + (3 - i) })), notes: { value: "-1.5 as it is stored" } },
    ],
  });
}

for (const e of document.querySelectorAll("[data-float]")) e.textContent = key(+e.dataset.float).key.map(c => hex(c.b)).join(" ");

encoder("encoder", {
  columns: 1, types: ["FLOAT", "DOUBLE"],
  presets: [
    ["-1.5 and -1", [["FLOAT", false, "-1.5", "-1"]]],
    ["two zeros", [["FLOAT", false, "-0", "0"]]],
    ["large and small", [["FLOAT", false, "1e30", "0.001"]]],
    ["0.1 as DOUBLE", [["DOUBLE", false, "0.1", "0.2"]]],
  ],
});
