// Chapter 2.2.3: text as a normalised key.
"use strict";

const text8 = s => encode("PadText", false, utf8(s));
const show = b => b === 32 ? "␣" : b === 9 ? "\\t" : String.fromCharCode(b);

// ------------------------------------------------ The rule: `spaces`

{
  // Two texts, filled up with spaces to the same length.
  const pair = (a, b, n, hot) => Object.fromEntries([["a", a], ["b", b]].map(([place, s]) => {
    const v = utf8(s);
    return [place, Array.from({ length: n }, (_, i) => ({ k: place + i, b: v[i] ?? 32, c: show(v[i] ?? 32), role: i < v.length ? i < (hot ?? n) ? "second" : "value" : "pad", hot: i === hot }))];
  }));
  lanes("spaces", {
    title: "Two texts and the spaces behind them",
    alt: "Mira is compared with Mira and a space, with Mira and a tab, and with Mira B. The shorter text goes on with spaces.",
    places: [["a", "'Mira'"], ["b", "the other text"]],
    steps: [
      { say: "'Mira' and 'Mira ', the second one with a space at the end. The space has no partner, so the shorter text goes on with spaces of its own, drawn with a dashed line.", ...pair("Mira", "Mira ", 7) },
      { say: "They stay the same for ever. So the two texts are equal, and a search for one also finds the other.", ...pair("Mira", "Mira ", 9), notes: { b: "equal" } },
      { say: "Now the other text has a tab at the end. The space that stands behind 'Mira' meets the tab. 09 is less than 20, so the longer text comes first.", ...pair("Mira", "Mira\t", 7, 4), notes: { b: "smaller" } },
      { say: "And 'Mira B'. The space in it meets a space of ours, which decides nothing. Then the B meets another one, and it is larger. So this text comes after 'Mira'.", ...pair("Mira", "Mira B", 7, 5), notes: { b: "larger" } },
    ],
  });
}

// --------------------------------------------- Two bytes for a space: `look`

{
  const s = "a  b \tc  ", v = utf8(s), { key, restore } = text8(s);
  // The key's bytes, each named after the character it belongs to.
  let at = -1;
  const named = key.map(c => c.role === "value" ? { ...c, k: "k" + ++at, src: "v" + at, c: show(c.b) } : { ...c, k: c.role + (c.role === "end" ? c.b : at) });
  // Without the spaces at the end, and with the first `done` bytes behind us.
  const cells = (done, n = 7) => v.slice(0, n).map((b, i) => ({ b, k: "v" + i, c: show(b), role: i >= 7 ? "pad" : i < done ? "second" : "value" }));
  const upTo = k => named.slice(0, k === undefined ? named.length : named.findIndex(c => c.k === k) + 1);
  const rest = [{ b: restore[0], k: "rest", role: "restore", hot: true }];
  lanes("look", {
    title: "Each space looks ahead",
    alt: "The text a, two spaces, b, a space, a tab, c and two spaces is encoded. Each space gets a second byte that depends on the next character that isn't a space.",
    places: [["value", "the text"], ["key", "the key"], ["rest", "to restore"]],
    steps: [
      { say: "A text with spaces in three places: two before the b, one before a tab, and two at the end.", value: cells(0, 9) },
      { say: "First the end. The last two spaces don't count, so they aren't part of the key. Their number, 2, is noted for the restore field.", value: cells(0), rest },
      { say: "The a is written as it is. Then come two spaces. Each one looks ahead to the next character that isn't a space. That is the b, 62, and it is larger than a space. So both are written as 20 02.", value: cells(3), looks: [["v1", "v3"], ["v2", "v3"]], key: upTo("mark2"), rest: rest.map(c => ({ ...c, hot: false })) },
      { say: "The next space sees a tab, 09, which is smaller than a space. It is written as 20 00.", value: cells(5), looks: [["v4", "v5"]], key: upTo("mark4"), rest: rest.map(c => ({ ...c, hot: false })) },
      { say: "The tab and the c are written as they are, and 20 01 marks the end.", value: cells(7), key: upTo(), rest: rest.map(c => ({ ...c, hot: false })) },
    ],
  });
}

// ----------------------------------------------------- The order: `names`

const withRest = ({ key, restore }) => [...key, ...trim(restore).map(b => ({ b, role: "restore" }))];
ranking("names", {
  title: "Five names",
  alt: "Al with a tab, Al, Al with a space, Al B and Alma. With 00 as the end mark the order is wrong. With two bytes for each space it is right.",
  rows: [["'Al\\t'", "Al\t"], ["'Al'", "Al"], ["'Al '", "Al ", true], ["'Al B'", "Al B"], ["'Alma'", "Alma"]].map(([v, x, tie]) => ({ v, x, tie })),
  steps: [
    { say: "The simple way: write the text, and a 00 to mark the end. 'Al' and 'Al ' come out different, although they are equal. And 'Al' stands before 'Al' with a tab, although it should come after it.", bytes: s => [...utf8(s).map(b => ({ b })), { b: 0, role: "end" }] },
    { say: "The encoding of this engine. The third byte is 09, 20 or 6D, and that settles the tab and 'Alma'. Among those with a 20, the byte behind it decides: 01 for the end comes before 02 for a space with something larger behind it.", bytes: s => text8(s).key },
    { say: "'Al' and 'Al ' have the same key now. Only the restore field, drawn with a dashed line, knows that one of them had a space. It isn't compared.", bytes: s => withRest(text8(s)) },
  ],
});

// ----------------------------------------------------- Reading back: `back`

{
  const s = "Al B ", { key, restore } = text8(s), k = key.map((c, i) => ({ ...c, k: "k" + i }));
  const chars = [0, 1, 2, 4];                     // where the characters are in the key
  const got = chars.map((n, i) => ({ b: key[n].b, k: "v" + i, src: "k" + n, c: show(key[n].b), hot: false }));
  const rest = [{ b: restore[0], k: "r", role: "restore" }];
  lanes("back", {
    title: "Back to the text",
    alt: "The key of Al B with a space at the end. The second byte after each 20 is dropped, 20 01 is the end, and the restore field adds one space.",
    places: [["key", "in the key"], ["rest", "in the restore field"], ["value", "the text"]],
    steps: [
      { say: "Going back is easier, because nothing has to look ahead. Here is a key and its restore field.", key: k, rest },
      { say: "Every byte is copied. Only a 20 needs care, because the byte behind it says what it was. After 02 or 00 it was a space, and the second byte is dropped.", key: k.map((c, i) => ({ ...c, hot: i === 3 })), rest, value: got },
      { say: "20 01 is the end. The restore field says that 1 space was there, so one is added. The program gets back exactly what it wrote.", key: k.map((c, i) => ({ ...c, hot: i > 4 })), rest: rest.map(c => ({ ...c, hot: true })), value: [...got, { b: 32, k: "v4", src: "r", c: "␣", hot: true }] },
    ],
  });
}

encoder("encoder", {
  columns: 1, types: ["VARCHAR", "CHAR(4)"],
  presets: [
    ["a space at the end", [["VARCHAR", false, "Mira ", "Mira"]]],
    ["space, then a tab", [["VARCHAR", false, "a \\t", "a"]]],
    ["space, then a letter", [["VARCHAR", false, "a b", "a"]]],
    ["é and z", [["VARCHAR", false, "é", "z"]]],
    ["nothing at all", [["VARCHAR", false, "", "   "]]],
  ],
});
