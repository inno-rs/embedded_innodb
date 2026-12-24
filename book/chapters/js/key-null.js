// Chapter 2.2.6: NULL in a normalised key.
"use strict";

const tiny = v => v === null ? null : [v & 255];     // a signed number of one byte

// ----------------------------------------------- One byte in front: `mark`

const second = n => encode("Raw", false, tiny(n)).key.map(c => ({ ...c, role: "second" }));
const first = (nullable, v) => encode("Raw", nullable, tiny(v)).key;
ranking("mark", {
  title: "A bonus that may be NULL",
  alt: "Rows with a bonus of NULL, 0 or 40 and an id, one byte each. Writing nothing for NULL and writing 00 for NULL both give a wrong order. One byte in front of every value puts it right.",
  rows: [{ v: "NULL, id 9", x: [null, 9] }, { v: "NULL, id 12", x: [null, 12], since: 3 }, { v: "0, id 3", x: [0, 3] }, { v: "40, id 1", x: [40, 1] }],
  steps: [
    { say: "An index on a bonus, with the id of the row behind it. Both are small numbers of one byte. For NULL there is nothing to write. But then the id moves up into its place, and memcmp takes the 9 for a bonus.", bytes: ([v, id]) => [...(v === null ? [] : first(false, v)), ...second(id)] },
    { say: "So NULL needs a byte of its own. 00 is the smallest there is. But a bonus of 0 is a 00 as well. The two look the same, and then the ids decide, which have nothing to do with it.", bytes: ([v, id]) => [...(v === null ? first(true, null) : first(false, v)), ...second(id)] },
    { say: "Every value of a byte is taken, so the note has to stand in front. It is 00 for NULL and 01 for anything else, and only then comes the value. Now NULL is smaller than 0.", bytes: ([v, id]) => [...first(true, v), ...second(id)] },
    { say: "Two rows with NULL are the same in this column, and the next column decides between them. Nothing has to be filled in behind the 00.", bytes: ([v, id]) => [...first(true, v), ...second(id)] },
  ],
});

// ----------------------------------------- Header or key: `where`

{
  const own = utf8("Mira"), sum = [0, 0, 0, 40];
  const name = (v, role) => v.map((b, i) => ({ b, k: "o" + i, role }));
  const balance = sum.map((b, i) => ({ b, k: "s" + i, role: "second", gap: i === 0 }));
  const flag = (s, hot) => [{ k: "flag", s, w: 230, role: "mark", b: 0, hot }];
  const key = v => { let n = 0; return encode("PadText", true, v).key.map(c => ({ ...c, k: c.role === "value" ? "o" + n++ : c.role + c.b })); };
  const marks = (from, to) => [[from, to, "owner"], ["s0", "s3", "balance"]];
  lanes("where", {
    title: "Two places for a NULL",
    alt: "A typed record notes in its header that the owner is NULL, and memcmp doesn't see it. A normalised record has a 00 in the owner's field.",
    places: [["head", "the header of the record"], ["data", "its fields"]],
    steps: [
      { say: "A record with typed keys, for an index on owner and balance. The header in front of the fields says, among other things, which of them are NULL.", head: flag("nothing is NULL"), data: [...name(own), ...balance], marks: marks("o0", "o3") },
      { say: "In this record the owner is NULL. A bit in the header says so, and the field itself is empty. That is thrifty, but whoever compares two records has to look into both headers first.", head: flag("owner is NULL", true), data: balance.map(c => ({ ...c, gap: false })), marks: [["s0", "s3", "balance"]] },
      { say: "memcmp starts at the first field, and never sees the header. So a normalised key says it in the field, and in the header no key field counts as NULL.", head: flag("nothing is NULL"), data: [...key(null), ...balance], marks: [["mark0", "mark0", "owner", true], ["s0", "s3", "balance"]] },
      { say: "The price is that every other owner needs a byte that says it isn't NULL.", head: flag("nothing is NULL"), data: [...key(own), ...balance], marks: marks("mark1", "end1") },
    ],
  });
}

encoder("encoder", {
  columns: 2, types: ["VARCHAR", "INT", "FLOAT", "BLOB", "DECIMAL"],
  presets: [
    ["NULL and empty", [["VARCHAR", true, null, ""], null]],
    ["NULL and 0", [["INT", true, null, "0"], null]],
    ["both NULL", [["VARCHAR", true, null, null], ["INT", false, "9", "12"]]],
    ["not allowed", [["VARCHAR", false, "", "a"], null]],
  ],
});
