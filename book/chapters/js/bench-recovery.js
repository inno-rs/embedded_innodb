// Benchmarks: the start after a crash, before and after recovery writes every
// page again.
"use strict";

// The log has milliseconds. Tenths of a second are exact enough here.
const inSeconds = t => ({
  ...t, unit: "seconds", digits: 1,
  rows: t.rows.map(([name, ...values]) => [name, ...values.map(v => [v].flat().map(ms => ms / 1000))]),
});

chart("recovery", {
  title: "The start after a crash",
  alt: "Seconds for the start after a crash with 64, 256 and 1024 MB of log, before and after the change.",
  source: RESULTS.recovery,
  who: {
    before: { name: "before", fill: C.old, mark: "square" },
    after: { name: "pages are written again", fill: C.sheet, mark: "circle" },
  },
  view: () => ({
    data: inSeconds(RESULTS.recovery.tables.start), kind: "bars", max: 55,
    title: "Seconds until the engine is open. Shorter is better.",
    say: "The bar is the middle of four rounds. The line at its end goes from the fastest round to the slowest, and some of these lines are long. Point at a row for its numbers.",
  }),
});
