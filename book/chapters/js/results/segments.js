// One rollback segment against 64.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.segments = {
  date: "25 and 26 December 2026",
  version: "fb51a994",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no sync at a commit, on cores 0 to 23, while others used the rest of the machine, but with more than 16 threads on the whole machine",
  tables: {
    "A": { apart: 5, unit: "operations per second", runs: "median of 4 rounds, and the range", series: ["seg1", "seg64"],
      rows: [
        [1, [26154, 25526, 26297], [28218, 26703, 29166]],
        [2, [34877, 34359, 37383], [54598, 53195, 56099]],
        [4, [36002, 35286, 36394], [84736, 84118, 85321]],
        [8, [34924, 34744, 35490], [107652, 103074, 111267]],
        [16, [31696, 31511, 31874], [84304, 81742, 87291]],
        [32, [30458, 30225, 30650], [57245, 56474, 58164]],
        [64, [21725, 21417, 21856], [27487, 27409, 27845]],
      ] },
    "A, difference": { unit: "% of the operations with one segment, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        [1, [7.7, 4.6, 11.2]],
        [2, [56.1, 46.9, 59.1]],
        [4, [136, 133.1, 138.4]],
        [8, [206.1, 196.7, 217.9]],
        [16, [166, 156.5, 177]],
        [32, [87.5, 85.2, 92.4]],
        [64, [27.5, 25.5, 28]],
      ] },
    "D": { apart: 5, unit: "operations per second", runs: "median of 4 rounds, and the range", series: ["seg1", "seg64"],
      rows: [
        [1, [53683, 52585, 55582], [53448, 52872, 54418]],
        [2, [105996, 97243, 108330], [98578, 96731, 103861]],
        [4, [140485, 135350, 142319], [145188, 143544, 146047]],
        [8, [141136, 138841, 150287], [143846, 142481, 144813]],
        [16, [77710, 74174, 85591], [76616, 73224, 81415]],
        [32, [59560, 58734, 59879], [59960, 59397, 60544]],
        [64, [47700, 47523, 47778], [50584, 50255, 50913]],
      ] },
    "D, difference": { unit: "% of the operations with one segment, within a round", runs: "median of 4 rounds, and the range", series: ["gain"],
      rows: [
        [1, [-1.1, -3.5, 3.5]],
        [2, [-5.1, -7.9, -0.5]],
        [4, [3.7, 0.9, 7.1]],
        [8, [1.9, -3.6, 2.6]],
        [16, [-1.4, -11.9, 7]],
        [32, [1.1, 0.3, 1.2]],
        [64, [6.1, 5.4, 6.9]],
      ] },
  },
};
