// Benchmarks: normalised keys against typed keys.
"use strict";

chart("gain", {
  title: "Normalised keys against typed keys",
  alt: "The change in operations per second with normalised keys, for the workloads of YCSB, with the range of the rounds.",
  source: RESULTS.keys,
  pick: [{ name: "show", options: [["gain", "the difference"], ["ops", "operations per second"]] }],
  view: what => what === "gain" ? {
    table: "gain", kind: "range", title: "Change in operations per second with normalised keys",
    say: "Right of zero, normalised keys are faster. The mark is the middle of nine rounds, and the bar goes from the lowest to the highest. Point at a row to read it, or use the arrow keys.",
  } : {
    table: "ops", kind: "bars", title: "Operations per second with one thread",
    say: "The same runs in full numbers. The first bar is the engine before the change, the second the new code with the old keys, and the third the new keys.",
  },
});

chart("search", {
  title: "One search in a page",
  alt: "The time of a search in one page, with typed and with normalised keys.",
  source: { ...RESULTS.keys, limits: RESULTS.keys.tables.search.runs, tables: { search: { ...RESULTS.keys.tables.search, runs: "The log has no spread for it" } } },
  view: () => ({
    table: "search", kind: "bars", title: "Nanoseconds for one search in a page. Shorter is better.",
    say: "This is the search alone, without the engine around it. Normalised keys take about a third of the time.",
  }),
});
