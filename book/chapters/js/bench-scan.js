// Benchmarks: how fast one thread scans a table.
"use strict";

// Names on the left, and the row of the results that each belongs to.
const SCANS = {
  rows: [[["100 bytes", "a row"], "rows of 100 bytes"], [["1 KB", "a row"], "alone"], [["32 KB", "a row"], "rows of 32 KB"]],
  others: [
    ["nobody", "alone"],
    [["1 thread", "reads"], "reads, 1 thread"], [["8 threads", "read"], "reads, 8 threads"], [["24 threads", "read"], "reads, 24 threads"],
    [["1 thread", "inserts"], "inserts, 1 thread"], [["8 threads", "insert"], "inserts, 8 threads"], [["24 threads", "insert"], "inserts, 24 threads"],
    [["1 thread", "updates"], "updates, 1 thread"], [["8 threads", "update"], "updates, 8 threads"], [["24 threads", "update"], "updates, 24 threads"],
  ],
  way: [
    ["forwards", "alone"], ["backwards", "backwards"], ["from the disk", "from the disk"],
    [["index", "without the rows"], "secondary index alone"], [["index", "with the rows"], "secondary index, whole rows"],
  ],
};

const measured = (row, s) => {
  const t = RESULTS.scan.tables.scan;
  return t.rows.find(r => [r[0]].flat().join(", ") === row)[1 + t.series.indexOf(s)];
};
// The time that a row takes, and the part of it in which the thread has the
// processor. What is left of it is waiting.
const perRow = row => {
  const all = 1e6 / middle(measured(row, "rows")), work = Math.min(all, middle(measured(row, "cpu")) / 1000);
  return [work, all - work];
};

chart("scan", {
  title: "One thread scans a table",
  alt: "MB per second, and the time for each row, for rows of different length, with other threads at work, and for other ways to scan.",
  source: RESULTS.scan,
  who: {
    mb: { name: "MB per second", fill: C.sheet, mark: "circle" },
    work: { name: "computing", fill: C.sheet, mark: "circle" },
    wait: { name: "waiting", fill: C.violet, mark: "square" },
  },
  pick: [
    { name: "what changes", options: [["others", "what others do"], ["rows", "the length of the rows"], ["way", "the way through the table"]] },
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
        "others mb": "The rows have 1 KB, and all of them are in memory. The lines at the ends go from the slowest round to the fastest. Point at a row to read more, or use the arrow keys.",
        "others us": "With one other thread, all the extra time is computing. With 8 or 24 threads that insert or update, the scan also has to wait, and mostly that is the larger part.",
        "rows mb": "The table always has 500 MB, but in rows of different length. The first bar is no mistake. It is that short.",
        "rows us": "A row of 1 KB takes hardly longer than one of 100 bytes. That is why long rows give so many more MB.",
        "way mb": "The first bar is the same scan as before. An index without the rows has only two small numbers to give for each row, so its bar is almost too short to see.",
        "way us": "Reading an index alone takes as long for a row as reading the table. If the scan has to fetch the whole row for each entry, it takes about three times as long.",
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
  title: "What a scan does for each row",
  alt: "Percent of the time for the parts of a scan, with rows of 1 KB and of 100 bytes.",
  source: RESULTS.scan,
  who: {
    kb1: { name: "rows of 1 KB", fill: C.sheet, mark: "circle" },
    b100: { name: "rows of 100 bytes", fill: C.old, mark: "square" },
  },
  view: () => ({
    table: "profile", kind: "bars",
    title: "Percent of the time of a scan",
    say: "The three rows in the middle are parts of the first one. The two bars are nearly the same everywhere, although one row has ten times as many bytes as the other. Point at a row for its numbers.",
  }),
});
