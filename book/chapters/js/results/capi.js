// The test program ib_perf1 of Embedded InnoDB 1.0.6, with the original library and with this engine,
// and YCSB, before and after the C interface lost its global mutex.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.capi = {
  date: "27 December 2026",
  version: "3f3baced",
  log: "performance/log.html#2026-12-27--the-c-interface-without-a-global-mutex-750",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "640,000 tiny rows of two columns, tables of its own for each thread, files in memory, nothing else on the machine",
  tables: {
    "1 thread": { unit: "rows per second", runs: "median of 2 to 4 runs, and the range", series: ["c106", "noahi", "before", "port"],
      rows: [
        ["insert", [556284, 551969, 558653], [404724, 402608, 406840], [105387, 104339, 108049], [104493, 102636, 106349]],
        ["copy", [414921, 414167, 416508], [326078, 326029, 326128], [69375, 64361, 69845], [66203, 65639, 66768]],
        ["join", [1026143, 1019921, 1029975], [1023820, 1017737, 1029903], [230597, 229523, 230715], [245215, 245138, 245292]],
      ] },
    "8 threads": { unit: "rows per second", runs: "median of 2 to 4 runs, and the range", series: ["c106", "noahi", "before", "port"],
      rows: [
        ["insert", [352872, 347473, 353222], [299685, 298528, 300842], [421017, 412500, 429355], [432839, 413541, 438390]],
        ["copy", [287980, 286196, 288667], [273469, 273168, 273770], [301740, 294485, 321901], [332807, 311513, 334898]],
        ["join", [2502650, 2356806, 2552303], [2526255, 2470701, 2581810], [359627, 337702, 384741], [726149, 719951, 737876]],
      ] },
    "32 threads": { unit: "rows per second", runs: "median of 2 to 4 runs, and the range", series: ["c106", "noahi", "before", "port"],
      rows: [
        ["insert", [181515, 179155, 183876], [165367, 163732, 167003], [185888, 182543, 187339], [188943, 186534, 191351]],
        ["copy", [138158, 137757, 138559], [140048, 139727, 140368], [186912, 180249, 198839], [193782, 187022, 200541]],
        ["join", [1695198, 1653947, 1736448], [1623152, 1614012, 1632292], [95232, 63239, 95920], [702225, 695749, 708702]],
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
