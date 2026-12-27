// The two I/O backends, with and without O_DIRECT.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.io = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "files on a disk, and none of them in the memory of the system before a run",
  tables: {
    "reads": { unit: "reads per second", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["1 task", [5075, 4687, 5092], [5710, 5686, 5873], [5020, 5016, 5079], [5766, 4936, 5816]],
        ["8 tasks", [28623, 28458, 28648], [30588, 29800, 33292], [22408, 21769, 22416], [29889, 29887, 29942]],
        ["64 tasks", [74752, 71960, 75240], [83483, 81814, 83865], [76889, 76699, 78033], [91044, 90519, 92121]],
      ] },
    "slow": { unit: "microseconds", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["1 task", [468, 466, 508], [347, 342, 351], [470, 465, 471], [338, 338, 418]],
        ["8 tasks", [723, 718, 726], [621, 603, 629], [882, 880, 920], [630, 621, 632]],
        ["64 tasks", [3273, 2873, 3418], [1907, 1898, 1960], [3294, 3290, 3828], [1702, 1692, 1708]],
      ] },
    "cpu": { unit: "microseconds", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["1 task", [150, 149, 150], [125, 121, 129], [154, 153, 155], [125, 125, 126]],
        ["8 tasks", [166, 166, 167], [137, 135, 138], [147, 146, 147], [110, 110, 111]],
        ["64 tasks", [305, 287, 324], [138, 138, 142], [310, 303, 337], [111, 110, 112]],
      ] },
    "commits": { unit: "commits per second", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["1 thread", [833, 826, 834], [836, 831, 837], [796, 795, 807], [805, 803, 810]],
        ["8 threads", [3348, 3275, 3378], [3313, 3303, 3404], [3265, 3209, 3272], [3291, 3231, 3297]],
        ["64 threads", [16191, 15158, 16333], [16136, 16095, 16434], [16323, 16202, 16339], [15701, 15454, 15802]],
      ] },
    "ycsb": { unit: "operations per second", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["small pool", [41031, 40600, 41215], [46164, 45909, 47438], [37770, 37119, 39177], [43063, 43062, 44799]],
        ["large pool", [111754, 109321, 114794], [107850, 103913, 108632], [119366, 117528, 120359], [116461, 112582, 118032]],
      ] },
    "tpcc": { unit: "new orders per minute", runs: "median of 3 rounds, and the range", series: ["pool", "direct", "ring", "ringdirect"],
      rows: [
        ["small pool", [46697, 46280, 47190], [52093, 51645, 52450], [44843, 44683, 45351], [50678, 50170, 51274]],
        ["large pool", [191213, 187290, 194216], [192812, 189442, 199796], [199792, 190195, 201694], [201443, 200537, 201980]],
        [["large pool", "sync at commits"], [76247, 76229, 76617], [75436, 74268, 78576], [79220, 76961, 80207], [78014, 77970, 79693]],
      ] },
  },
};
