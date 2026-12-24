// Chapter 2.2.1: integers and other fixed lengths as normalised keys.
"use strict";

const raw = v => encode("Raw", false, v).key;
const small = b => [b & 255];                     // a number of one byte
const flipped = b => [b & 255 ^ 128];

// --------------------------------------------------- Byte order: `ends`

ranking("ends", {
  title: "Which end first?",
  alt: "The numbers 7, 255, 256 and 65536 as four bytes each. With the smallest part first they sort wrongly, with the largest part first correctly.",
  rows: [7, 255, 256, 65536].map(x => ({ v: String(x), x })),
  steps: [
    { say: "Four numbers in the memory of a common processor. It puts the smallest part first, which is called little-endian. 256 is one times 256 and nothing else, so it begins with 00, and that puts it before 7.", bytes: n => be32(n).map((b, k) => ({ b, k })).reverse() },
    { say: "Turn the bytes round. The largest part comes first now, as in the numbers we write. If two numbers differ there, the rest can't make up for it, and memcmp is right to stop.", bytes: n => be32(n).map((b, k) => ({ b, k })) },
  ],
});

// ----------------------------------------------- The first bit: `halves`

const signed = Array.from({ length: 16 }, (_, n) => -128 + n * 16), unsigned = signed.map(v => v + 128);
bars("halves", {
  title: "What one bit does to the order",
  alt: "Sixteen numbers of one byte, drawn as bars in the order of their bytes. Signed numbers are in order only when their first bit is flipped, unsigned numbers only when it isn't.",
  steps: [
    { say: "Signed numbers of one byte, as a processor writes them. The first bit is the sign, and it is 1 for negative numbers. To memcmp that is a large byte, so -128 comes right after 112.", values: signed, bytes: small },
    { say: "Flip the first bit, and the two halves change places. Now -128 is 00 and the numbers rise from left to right. This is what MySQL does before it hands a signed number to InnoDB.", values: signed, bytes: flipped },
    { say: "Unsigned numbers have no sign. They are in order as they are, and there is nothing to flip.", values: unsigned, bytes: small },
    { say: "The API of Embedded InnoDB 1.0.6 flips the bit for these. So the upper half comes first, and the smallest number of all, 0, sits in the middle.", values: unsigned, bytes: flipped },
    { say: "And it leaves the signed ones alone, which brings us back to the first picture. The bit is flipped in just the wrong columns.", values: signed, bytes: small },
  ],
});

// ------------------------------------------------ This engine: `engine`

const pick = (names, f, since) => names.map(v => ({ v: String(v), x: raw(f(v)), since, until: since }));
ranking("engine", {
  title: "The same three columns, in this engine",
  alt: "Signed numbers in an INT column, large numbers in an INT UNSIGNED column, and signed numbers that a program writes into an INT UNSIGNED column. Only the last ones are in order.",
  rows: [...pick([-2, -1, 1, 2], be32, 0), ...pick([1, 2, 2147483648, 4294967295], uint, 1), ...pick([-2, -1, 1, 2], uint, 2)],
  steps: [
    { say: "An INT column in this engine. The bytes are those of the number, with the largest part first, and nothing is flipped. The negative numbers come last.", bytes: b => b },
    { say: "An INT UNSIGNED column. The first bit is flipped, so everything from 2147483648 on begins with a small byte and comes first. Below that, all is well.", bytes: b => b },
    { say: "If a program needs the right order for negative numbers, it can use the mistake. It writes the signed number into an INT UNSIGNED column as if it were unsigned. The API flips the bit, and that is just the flip that was missing.", bytes: b => b },
  ],
});

// ----------------------------------------------------------- `char`

ranking("char", {
  title: "Texts that all have four bytes",
  alt: "The texts Al, Al B and Alma in a CHAR(4) column. Short ones are filled up with spaces, and then the plain bytes sort.",
  rows: [["'Al'", "Al"], ["'Al B'", "Al B"], ["'Alma'", "Alma"]].map(([v, x]) => ({ v, x })),
  steps: [
    { say: "Three texts for a CHAR(4) column, before they are stored.", bytes: s => utf8(s).map(b => ({ b })) },
    { say: "The API fills them up with spaces, 20, until each has its 4 bytes. These are the bytes of the key as well. They all have the same length, so there is no end to mark, and nothing more to do.", bytes: s => { const v = TYPES["CHAR(4)"][1](s); return raw(v).map((c, i) => ({ ...c, role: i < s.length ? "value" : "pad", k: "value" + i })); } },
  ],
});

// ---------------------------------------------------------- `encoder`

encoder("encoder", {
  columns: 1, types: ["INT", "INT UNSIGNED", "CHAR(4)", "BINARY(4)"], why: "The section on 1.0.6 says why.",
  presets: [
    ["1 and 256", [["INT", false, "1", "256"]]],
    ["-1 and 1", [["INT", false, "-1", "1"]]],
    ["a large one", [["INT UNSIGNED", false, "1", "4000000000"]]],
    ["CHAR", [["CHAR(4)", false, "Al", "Al  "]]],
    ["may be NULL", [["INT", true, null, "0"]]],
  ],
});
