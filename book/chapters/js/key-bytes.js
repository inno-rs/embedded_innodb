// Chapter 2.2.4: plain bytes as normalised keys.
"use strict";

const plain = (v, role) => v.map(b => ({ b, role }));

// ------------------------------------------------ Where it ends: `ends`

const binary = v => encode("Binary", false, v).key;
ranking("ends", {
  title: "How to say where the bytes end",
  alt: "Three values with their length in front sort wrongly. With a 00 at the end they sort correctly, until a value contains a 00 itself. Then every 00 needs a second byte.",
  rows: [["'aa'", "aa"], ["'ab'", "ab"], ["'b'", "b"]].map(([v, a]) => ({ v, x: [utf8(a), []], until: 1 }))
    .concat([["'a', 72", "a", 72], ["'a\\0', 5", "a\0", 5]].map(([v, a, n]) => ({ v, x: [utf8(a), encode("Raw", false, [n]).key.map(c => c.b)], since: 2 }))),
  steps: [
    { say: "The first idea is to write the length in front, as InnoDB's records do. But then memcmp compares the lengths before it sees a single letter, and 'b' comes first because it is short.", bytes: ([a, n]) => [{ b: a.length, role: "mark" }, ...plain(a), ...plain(n, "second")] },
    { say: "So the mark has to come at the end. No byte is smaller than 00, so a value that ends there comes before all longer ones that begin the same way.", bytes: ([a, n]) => [...plain(a), { b: 0, role: "end" }, ...plain(n, "second")] },
    { say: "Now a value with a 00 of its own, written \\0 here, and a second column with a small number. The third byte should tell that 'a\\0' is longer. Instead, its own end mark meets the number 72 of the other key, and it comes first.", bytes: ([a, n]) => [...plain(a), { b: 0, role: "end" }, ...plain(n, "second")] },
    { say: "With two bytes there is no doubt. 00 00 is the end, and 00 01 is a zero that belongs to the value. The end is still the smaller of the two, so 'a' comes first, whatever the second column holds.", bytes: ([a, n]) => [...binary(a), ...plain(n, "second")] },
  ],
});

// --------------------------------------------------- There and back: `zeros`

{
  const v = [97, 0, 0, 98], key = binary(v), show = b => b ? String.fromCharCode(b) : "\\0";
  let at = -1;
  const k = key.map((c, i) => c.role === "value" ? { ...c, k: "k" + ++at, src: "v" + at, c: show(c.b) } : { ...c, k: c.role + i });
  const value = v.map((b, i) => ({ b, k: "v" + i, c: show(b) }));
  lanes("zeros", {
    title: "A value with two zeros",
    alt: "The bytes 61 00 00 62. Each 00 gets a 01 behind it, and 00 00 is added at the end. On the way back the added bytes are dropped.",
    places: [["value", "the value"], ["key", "the key"]],
    steps: [
      { say: "Four bytes: the letter a, two zeros, and the letter b.", value },
      { say: "All of them go into the key, and each zero gets a 01 behind it.", value, key: k.filter(c => c.role !== "end") },
      { say: "Then 00 00 marks the end. The key has 8 bytes now: the four of the value, one for each zero, and two for the end.", value, key: k },
      { say: "To read the value back, look at the byte behind each 00. If it is 01, drop it and keep the zero. If it is 00, this is the end. Nothing was lost, so nothing has to be kept in the restore field.", key: k.map(c => ({ ...c, hot: c.role !== "value" })), value: value.map(c => ({ ...c, role: "second" })), notes: { value: "the same four bytes" } },
    ],
  });
}

// ----------------------------------------- Typed keys and new ones: `exact`

ranking("exact", {
  title: "Four values of a VARBINARY column",
  alt: "The values a, a with a tab, a with a space, and a with an exclamation mark. Typed keys treat a and a with a space as equal. Normalised keys sort them as plain bytes.",
  rows: [["'a'", "a"], ["'a\\t'", "a\t"], ["'a '", "a "], ["'a!'", "a!"]].map(([v, x]) => ({ v, x: utf8(x) })),
  steps: [
    { say: "The typed keys of 1.0.6. When it compares two records, it fills the shorter value up with spaces, as if this were text. So 'a' and 'a ' are equal, and the tab comes before both.", bytes: v => Array.from({ length: 4 }, (_, i) => i < v.length ? { b: v[i] } : { b: 32, role: "pad" }) },
    { say: "The normalised keys. All four are different, and they stand in the order of their bytes.", bytes: binary },
  ],
});

encoder("encoder", {
  columns: 1, types: ["VARBINARY", "BLOB", "BINARY(4)"],
  presets: [
    ["a zero at the end", [["VARBINARY", false, "a\\0", "a"]]],
    ["a space at the end", [["VARBINARY", false, "a ", "a"]]],
    ["short and long", [["BLOB", false, "b", "aaaa"]]],
    ["only zeros", [["BLOB", false, "\\0\\0\\0\\0", ""]]],
    ["BINARY(4)", [["BINARY(4)", false, "ab", "ab\\0\\0"]]],
  ],
});
