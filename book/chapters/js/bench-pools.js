// Benchmarks: the three ways to find a page.
"use strict";

chart("ycsb", {
  title: "Three pools in the whole engine",
  alt: "Operations per second for the workloads of YCSB with the hash table, vmcache and the array.",
  source: RESULTS.pools,
  pick: [
    { name: "at the same time", options: [["8 threads", "8 threads"], ["1 thread", "1 thread"]] },
    { name: "the data", options: [["larger than memory", "is larger than memory"], ["in memory", "fits in memory"]] },
  ],
  view: (threads, data) => ({
    table: `${threads}, ${data}`, kind: "bars",
    title: `Operations per second, ${threads}, ${data === "in memory" ? "all data in memory" : "more data than memory"}`,
    say: data === "in memory" ? "All pages are in memory. The three are close together, and vmcache is a little behind with reads. Point at a row for its numbers."
      : "Pages have to leave all the time. The hash table and the array stay together, and vmcache is behind wherever there are many reads. Point at a row for its numbers.",
  }),
});

chart("alone", {
  title: "Three pools alone",
  alt: "Million pages per second from 1 to 32 threads with the hash table, vmcache and the array.",
  source: RESULTS.pools,
  pick: [{ name: "the pages", options: [["hits", "are all in memory"], ["misses", "come and go"]] }],
  view: what => ({
    table: what, kind: "lines", title: `Million pages per second, ${what === "hits" ? "every page in memory" : "pages come and go"}`,
    say: what === "hits" ? "Vmcache and the array lie on each other from 4 threads on, and the hash table is below them. Point at a number of threads to read the values."
      : "The scale is much smaller now, because bringing in a page is a lot of work. The hash table and the array are ahead, until at 32 threads all three are about equal.",
  }),
});
