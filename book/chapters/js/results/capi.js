// The test program ib_perf1 of Embedded InnoDB 1.0.6, with the original library and with this engine
// before and after issue #890, and YCSB, before and after the C interface lost its global mutex.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.capi = {
  date: "28 December 2026",
  version: "eb982cbb",
  log: "performance/log.html#2026-12-28--ib_perf1-and-ycsb-a-after-the-steps-of-890",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "640,000 tiny rows of two columns, tables of its own for each thread, files in memory, nothing else on the machine",
  tables: {
    "1 thread": { unit: "rows per second", runs: "median of 5 runs, and the range", series: ["c106", "before", "port"],
      rows: [
        ["insert", [674054, 668469, 676313], [112309, 110395, 114639], [321205, 316522, 321399]],
        ["copy", [513370, 509256, 516597], [78411, 77350, 78944], [251544, 250849, 253918]],
        ["join", [1204015, 1195292, 1217066], [398219, 397003, 403536], [715460, 712462, 719310]],
      ] },
    "8 threads": { unit: "rows per second", runs: "median of 5 runs, of 4 before issue #890, and the range", series: ["c106", "before", "port"],
      rows: [
        ["insert", [420960, 417360, 424360], [442766, 436934, 446335], [573029, 568388, 588721]],
        ["copy", [357237, 355255, 358853], [374631, 371348, 379357], [631148, 600736, 637563]],
        ["join", [3001482, 2849459, 3088818], [1069500, 1027515, 1107817], [4652718, 4434682, 4761657]],
      ] },
    "32 threads": { unit: "rows per second", runs: "median of 5 runs, and the range", series: ["c106", "before", "port"],
      rows: [
        ["insert", [199621, 198599, 203926], [186803, 182242, 194251], [213660, 210631, 217875]],
        ["copy", [159118, 158887, 165729], [185478, 180057, 192405], [207301, 204426, 211377]],
        ["join", [2222052, 2188229, 2273575], [1092872, 1084176, 1132904], [5622568, 5293325, 6405509]],
      ] },
  },
};

RESULTS.handles = {
  date: "27 December 2026",
  version: "3f3baced",
  log: "performance/log.html#2026-12-27--the-c-interface-without-a-global-mutex-750",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no sync at a commit, each thread on a core of its own",
  tables: {
    "C": { unit: "operations per second", runs: "median of 2 to 3 runs, and the range", series: ["before", "after"],
      rows: [
        [1, [69966, 69582, 70349], [71511, 70543, 74243]],
        [8, [319441, 312224, 326119], [370341, 368531, 372151]],
        [16, [169621, 165425, 171699], [455574, 451944, 459204]],
        [32, [75677, 75366, 76048], [524037, 512942, 531220]],
      ] },
    "A": { unit: "operations per second", runs: "median of 2 to 6 runs, and the range", series: ["before", "after"],
      rows: [
        [1, [28466, 27977, 28956], [28788, 28432, 28982]],
        [8, [118116, 113772, 121643], [118374, 107766, 123778]],
        [16, [93844, 91012, 99330], [99944, 92850, 103368]],
        [32, [78598, 75583, 81613], [77790, 76905, 78674]],
      ] },
  },
};
