// YCSB C and A by the number of threads.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.threads = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no sync at a commit, nothing else on the machine",
  tables: {
    "C": { unit: "operations per second", runs: "median of 3 rounds, and the range", series: ["before", "after"],
      rows: [
        [1, [61792, 61182, 63983], [72066, 68160, 72357]],
        [2, [117610, 115719, 119931], [148112, 146102, 149829]],
        [4, [168148, 164690, 168419], [270855, 263365, 274962]],
        [8, [155391, 151899, 161105], [335874, 331407, 337582]],
        [16, [80985, 76438, 85388], [189678, 186962, 272916]],
        [32, [62887, 62383, 62891], [77242, 76892, 78742]],
        [64, [51876, 51514, 52159], [68404, 68052, 69249]],
      ] },
    "A": { unit: "operations per second", runs: "median of 3 rounds, and the range", series: ["before", "after"],
      rows: [
        [1, [26586, 26476, 27388], [29270, 28509, 31086]],
        [2, [51379, 50740, 52919], [55415, 54612, 56463]],
        [4, [83903, 83349, 86201], [86836, 86114, 87588]],
        [8, [107595, 107326, 109517], [118601, 115593, 118982]],
        [16, [88324, 81643, 89123], [94686, 94056, 95971]],
        [32, [57508, 57317, 59301], [78598, 78497, 82412]],
        [64, [27147, 26969, 27301], [42719, 42623, 43323]],
      ] },
  },
};
