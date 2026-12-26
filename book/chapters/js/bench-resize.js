// Benchmarks: how long another size of the buffer pool takes, and what the
// others get done meanwhile.
"use strict";

const LARGE = [1024, 2048, 4096], SMALL = 512, PAUSE = 5;   // MB, and seconds
const part = (what, s, table = "resize") => {
  const t = RESULTS.resize.tables[table], row = t.rows.find(r => [r[0]].flat().join(", ") === what);
  return row[1 + t.series.indexOf(s)];
};
const shrink = (mb, state) => `${mb} to ${SMALL} MB, ${state}`;

chart("resize", {
  title: "The time for another size",
  alt: "Milliseconds to shrink the pool to 512 MB and to grow it, with and without other work.",
  source: RESULTS.resize,
  who: {
    idle: { name: "nobody else works", fill: C.sheet, mark: "circle" },
    load: { name: "8 threads read and update", fill: C.violet, mark: "square" },
  },
  pick: [{ name: "the pool gets", options: [["down", "smaller"], ["up", "larger"]] }],
  view: way => ({
    data: {
      ...RESULTS.resize.tables.resize, series: ["idle", "load"], ...(way === "down" ? { unit: "seconds", digits: 1 } : { unit: "milliseconds", digits: 2 }),
      rows: LARGE.map(mb => [way === "down" ? `${mb} to ${SMALL} MB` : `${SMALL} to ${mb} MB`,
        ...["idle", "under YCSB"].map(s => part(way === "down" ? shrink(mb, s) : `${SMALL} to ${mb} MB, ${s}`, "ms").map(ms => way === "down" ? ms / 1000 : ms))]),
    },
    kind: "bars",
    title: way === "down" ? "Seconds until the pool has 512 MB. Shorter is better." : "Milliseconds until the pool has its new size. Shorter is better.",
    say: way === "down" ? "Alone, the time grows with the number of pages that have to leave. With others at work it takes several seconds each time. Point at a row for its numbers."
      : "The scale has milliseconds now, and not seconds. All six are below two of them, with others at work and without.",
  }),
});

chart("others", {
  title: "What the others get done",
  alt: "Operations per second of 8 threads, and the slowest hundredth of them, while the pool shrinks and while it keeps its size.",
  source: RESULTS.resize,
  who: {
    calm: { name: "the pool keeps its size", fill: C.sheet, mark: "circle" },
    shrinks: { name: "it shrinks to 512 MB", fill: C.violet, mark: "square" },
  },
  pick: [{ name: "show", options: [["ops", "operations per second"], ["longest", "the slowest operation"]] }],
  view: what => ({
    data: {
      ...RESULTS.resize.tables.resize, series: ["calm", "shrinks"], digits: 0,
      unit: what === "ops" ? "operations per second" : "milliseconds",
      ...(what === "ops" && { runs: RESULTS.resize.tables.resize.runs + ", and calculated from the medians" }),
      rows: LARGE.map(mb => {
        const calm = s => part(`${mb} MB`, s, "no resize"), down = s => part(shrink(mb, "under YCSB"), s);
        return [`a pool of ${mb} MB`, ...(what === "ops" ? [calm("ops")[0] / PAUSE, down("ops")[0] / down("ms")[0] * 1000] : [calm("longest"), down("longest")])];
      }),
    },
    kind: "bars",
    title: what === "ops" ? "Operations per second of 8 threads" : "Milliseconds for the slowest operation. Shorter is better.",
    say: what === "ops" ? "While the pool shrinks, the others get between a sixtieth and a tenth of their usual work done. Point at a row for its numbers."
      : "Without a shrink, no operation took much longer than 15 milliseconds in these pools. With one, the slowest took over half a second.",
  }),
});
