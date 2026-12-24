// Chapter 2.2.5: decimals as normalised keys.
"use strict";

const coded = s => encode("Decimal", false, utf8(s));

// ----------------------------------------------- Sign, length, digits: `order`

{
  const digits = s => utf8(s.replace("-", ""));
  const parts = s => { const d = digits(s); return d.map((b, i) => ({ b, k: 9 + i - d.length })); };
  const count = s => [{ b: 0, k: 1, role: "mark" }, { b: digits(s).length, k: 2, role: "mark" }];
  ranking("order", {
    title: "Four amounts",
    alt: "The amounts -12.50, -3.75, 3.75 and 12.50 as text. The number of characters goes in front, then the sign, and for negative numbers everything after the sign is flipped.",
    rows: ["-12.50", "-3.75", "3.75", "12.50"].map(x => ({ v: `'${x}'`, x })),
    steps: [
      { say: "Four amounts, as a program writes them. 2D is the minus sign, 2E is the point, and the digits are 30 to 39. As text, 12.50 comes before 3.75, because 31 is less than 33.", bytes: s => utf8(s).map((b, k) => ({ b, k: k + 9 - s.length })) },
      { say: "All of them have two digits behind the point. So the one with more characters has more digits before the point, and is larger. Write the number of characters in front, in two bytes. The minus sign isn't counted, and it is gone now.", bytes: s => [...count(s), ...parts(s)] },
      { say: "The sign has to decide before anything else. It becomes the first byte: 00 for negative numbers, 01 for the others. Only the negative ones are the wrong way round now.", bytes: s => [{ b: s[0] === "-" ? 0 : 1, k: 0, role: "mark" }, ...count(s), ...parts(s)] },
      { say: "For a negative number, more digits mean less. So all bits after the sign are flipped, as for floats. The 05 becomes FA, the 04 becomes FB, and -12.50 comes first.", bytes: s => { const c = coded(s).key; return c.map((x, i) => ({ ...x, k: i < 3 ? i : 9 + i - c.length })); } },
    ],
  });
}

// ------------------------------------------- What doesn't count: `front`

{
  const s = " -007.50", v = utf8(s), { key, restore } = coded(s), n = restore[0];
  const value = v.map((b, i) => ({ b, k: "v" + i, c: b === 32 ? "␣" : s[i] }));
  const front = value.map((c, i) => ({ ...c, role: i < n ? "pad" : "value" }));
  const rest = restore.map((b, i) => i ? { b, k: "r" + i, src: "v" + (i - 1), role: "restore", c: b === 32 ? "␣" : s[i - 1] } : { b, k: "r0", role: "restore", c: "count" });
  const still = rest.map(c => ({ ...c, hot: false }));
  const place = i => i === 0 ? { c: "sign" } : i === 1 ? { c: "" } : i === 2 ? { c: "count" } : { c: s[n + i - 3], src: "v" + (n + i - 3) };
  const full = key.map((c, i) => ({ ...c, k: "k" + i, ...place(i) }));
  const before = full.map(c => ({ ...c, b: c.role === "mark" && c.k === "k0" ? c.b : c.b ^ 255 }));
  lanes("front", {
    title: "What stands before the first digit",
    alt: "The text space, minus, 007.50. The four characters before the 7 go to the restore field. The key holds the sign, the count and the digits, all flipped after the sign.",
    places: [["value", "as the program wrote it"], ["key", "the key"], ["rest", "to restore"]],
    steps: [
      { say: "The same number can be written in more than one way. This is -7.50 with a space in front and two zeros too many.", value },
      { say: "Everything before the first digit that counts goes to the restore field: how many characters there were, and then the characters.", value: front, rest },
      { say: "The key gets the sign, the number of the characters that are left, and those characters. A 7, a point, a 5 and a 0 make 4.", value: front, key: before.map(c => ({ ...c, hot: false })), rest: still },
      { say: "The number is negative, so all bits after the sign are flipped. '-7.50' has exactly the same key, and the two are equal, as they should be.", value: front, key: full.map((c, i) => ({ ...c, hot: i > 0 })), rest: still },
      { say: "To read it back, take the characters from the restore field, and then those of the key. The first byte of the key is 00, so their bits have to be flipped back.", key: full, rest: still, value: value.map((c, i) => ({ ...c, role: "second" })), notes: { value: "all as it was" } },
    ],
  });
}

// ----------------------------------------------- The point: `scale`

ranking("scale", {
  title: "The same digits behind the point",
  alt: "The texts 7.5 and 10 in one column. 7.5 has more characters and counts as larger. Written as 7.5 and 10.0 they are in order.",
  rows: [{ v: "'7.5'", x: "7.5" }, { v: "'10'", x: "10", until: 0 }, { v: "'10.0'", x: "10.0", since: 1 }],
  steps: [
    { say: "7.5 has three characters and 10 has two. The count comes before the digits, so 7.5 counts as the larger number. That is wrong, and the typed comparison gets it wrong in the same way.", bytes: s => coded(s).key },
    { say: "If every number in the column has the same number of digits behind the point, the count is right again. The engine doesn't check this. The program that writes the numbers has to see to it.", bytes: s => coded(s).key },
  ],
});

encoder("encoder", {
  columns: 1, types: ["DECIMAL"],
  presets: [
    ["7 and 12", [["DECIMAL", false, "7", "12"]]],
    ["-12 and -7", [["DECIMAL", false, "-12", "-7"]]],
    ["leading zeros", [["DECIMAL", false, "-7.50", " -007.50"]]],
    ["below one", [["DECIMAL", false, "0.50", "1.25"]]],
    ["7.5 and 10", [["DECIMAL", false, "7.5", "10"]]],
    ["-0 and 0", [["DECIMAL", false, "-0", "0"]]],
  ],
});
