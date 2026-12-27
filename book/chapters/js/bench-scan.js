// Benchmarks: how fast one thread scans a table.
"use strict";

// Names on the left, and the row of the results that each belongs to.
const SCANS = {
  rows: [[["100 bytes", "a row"], "rows of 100 bytes"], [["1 KB", "a row"], "alone"], [["32 KB", "a row"], "rows of 32 KB"]],
  way: [
    ["forwards", "alone"], ["backwards", "backwards"], ["from the disk", "from the disk"],
    [["index", "without the rows"], "secondary index alone"], [["index", "with the rows"], "secondary index, whole rows"],
  ],
};

const measured = (row, s, t = RESULTS.scan.tables.scan) => {
  return t.rows.find(r => [r[0]].flat().join(", ") === row)[1 + t.series.indexOf(s)];
};
// The time that a row takes, and the part of it in which the thread has the
// processor. What is left of it is waiting.
const perRow = (row, t) => {
  const all = 1e6 / middle(measured(row, "rows", t)), work = Math.min(all, middle(measured(row, "cpu", t)) / 1000);
  return [work, all - work];
};

chart("scan", {
  title: "One thread scans a table",
  alt: "MB per second, and the time for each row, for rows of different length, and for other ways to scan.",
  source: RESULTS.scan,
  who: {
    mb: { name: "MB per second", fill: C.sheet, mark: "circle" },
    work: { name: "computing", fill: C.sheet, mark: "circle" },
    wait: { name: "waiting", fill: C.violet, mark: "square" },
  },
  pick: [
    { name: "what changes", options: [["rows", "the length of the rows"], ["way", "the way through the table"]] },
    { name: "show", options: [["mb", "MB per second"], ["us", "time for a row"]] },
  ],
  view(what, show_) {
    const list = SCANS[what], t = RESULTS.scan.tables.scan, mb = show_ === "mb";
    return {
      kind: mb ? "bars" : "stack",
      title: mb ? "MB of rows per second, one scanning thread" : "Microseconds for one row. Shorter is better.",
      data: {
        ...t, digits: mb ? 0 : 1, unit: mb ? "MB per second" : "microseconds for a row", series: mb ? ["mb"] : ["work", "wait"],
        // The table names the length of the rows itself.
        limits: what === "rows" ? RESULTS.scan.limits.replace(" with rows of 1 KB", "") : undefined,
        runs: mb ? t.runs : t.runs + ", and the times are calculated from the medians",
        rows: list.map(([name, row]) => [name, ...(mb ? [measured(row, "mb")] : perRow(row))]),
      },
      say: {
        "rows mb": "The table always has 500 MB, but in rows of different length. The first bar is no mistake. It is that short. The lines at the ends go from the slowest round to the fastest. Point at a row to read more, or use the arrow keys.",
        "rows us": "A row of 1 KB takes only a little longer than one of 100 bytes. That is why long rows give so many more MB.",
        "way mb": "The first bar is the scan with rows of 1 KB. An index without the rows has only two small numbers to give for each row, so its bar is almost too short to see.",
        "way us": "Reading an index alone takes a little less for a row than reading the table. If the scan has to fetch the whole row for each entry, it takes five times as long.",
      }[`${what} ${show_}`],
      read(i) {
        const [name, row] = list[i], [work, wait] = perRow(row), speed = middle(measured(row, "mb"));
        return `${[name].flat().join(" ")}: ${show(speed, speed < 100 ? 1 : 0)} MB and ${show(middle(measured(row, "rows")))} rows a second. `
          + `A row takes ${show(work + wait, 1)} microseconds${wait >= .05 ? `, and for ${show(wait, 1)} of them the thread waits` : ", all of it computing"}.`;
      },
    };
  },
});

chart("parts", {
  title: "What a scan used to do for each row",
  alt: "Percent of the time for the parts of a scan, with rows of 1 KB and of 100 bytes.",
  source: RESULTS.profile,
  who: {
    kb1: { name: "rows of 1 KB", fill: C.sheet, mark: "circle" },
    b100: { name: "rows of 100 bytes", fill: C.old, mark: "square" },
  },
  view: () => ({
    table: "profile", kind: "bars",
    title: "Percent of the time of a scan, before the change",
    say: "The three rows in the middle are parts of the first one. The two bars are nearly the same everywhere, although one row has ten times as many bytes as the other. Point at a row for its numbers.",
  }),
});

const names = (...counts) => [["nobody", "alone"], ...["read", "insert", "update"].flatMap(work => counts.map(n =>
  [[`${n} thread${n > 1 ? "s" : ""}`, work + (n > 1 ? "" : "s")], `${work}s, ${n} thread${n > 1 ? "s" : ""}`]))];

chart("beside", {
  title: "A scan beside other threads",
  alt: "MB per second of one scanning thread, and the time for each row, while 1, 8 or 24 other threads read, insert or update.",
  source: RESULTS.scan,
  who: {
    mb: { name: "MB per second", fill: C.sheet, mark: "circle" },
    work: { name: "computing", fill: C.sheet, mark: "circle" },
    wait: { name: "waiting", fill: C.violet, mark: "square" },
  },
  pick: [{ name: "show", options: [["mb", "MB per second"], ["us", "time for a row"]] }],
  view(what) {
    const t = RESULTS.scan.tables.scan, mb = what === "mb";
    return {
      kind: mb ? "bars" : "stack",
      title: mb ? "MB of rows per second, one scanning thread" : "Microseconds for one row. Shorter is better.",
      data: {
        digits: mb ? 0 : 1, unit: mb ? "MB per second" : "microseconds for a row", series: mb ? ["mb"] : ["work", "wait"],
        runs: t.runs + (mb ? "" : ", and the times are calculated from the medians"),
        rows: names(1, 8, 24).map(([name, row]) => [name, ...(mb ? [measured(row, "mb")] : perRow(row))]),
      },
      say: mb ? "Inserts cost the scan less than a quarter of its speed, however many threads there are. Many readers cost it the most. Point at a row to read more, or use the arrow keys."
        : "Beside many readers, a row takes much longer, and all of it is computing. Only beside 24 threads that update does the scan wait for a part of the time.",
    };
  },
});

const BESIDE = names(1, 8);

chart("room", {
  title: "Before and after the scan stopped asking for room",
  alt: "MB per second of one scanning thread, and the time for each row, while other threads read, insert or update, before and after reads stopped waiting for room in the log.",
  source: RESULTS.beside,
  who: {
    before: { name: "before", fill: C.old, mark: "square" },
    after: { name: "after", fill: C.sheet, mark: "circle" },
    work: { name: "computing", fill: C.sheet, mark: "circle" },
    wait: { name: "waiting", fill: C.violet, mark: "square" },
  },
  pick: [{ name: "show", options: [["mb", "MB per second"], ["before", "time for a row, before"], ["after", "time for a row, after"]] }],
  view(what) {
    const { before, after } = RESULTS.beside.tables, mb = what === "mb", t = RESULTS.beside.tables[what];
    return {
      kind: mb ? "bars" : "stack",
      title: mb ? "MB of rows per second, one scanning thread" : `Microseconds for one row, ${what} the correction. Shorter is better.`,
      // The same scale for both, so that they can be compared.
      max: mb ? undefined : 15,
      data: {
        digits: mb ? 0 : 1, unit: mb ? "MB per second" : "microseconds for a row", series: mb ? ["before", "after"] : ["work", "wait"],
        runs: after.runs + (mb ? "" : ", and the times are calculated from the medians"),
        rows: BESIDE.map(([name, row]) => [name, ...(mb ? [measured(row, "mb", before), measured(row, "mb", after)] : perRow(row, t))]),
      },
      say: {
        mb: "Beside eight threads that update, the scan became nearly four times as fast, and beside eight that insert twice as fast. Point at a row to read more, or use the arrow keys.",
        before: "Beside eight threads that insert, the scan waited for nearly half of its time, and beside eight that update for more than 60 percent.",
        after: "The same scans after the correction. Nearly all of the time is computing.",
      }[what],
    };
  },
});
