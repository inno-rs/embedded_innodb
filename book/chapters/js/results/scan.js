// One thread scans a table, alone and beside other work.
// mb: MB of columns per second. rows: rows per second. cpu: ns of CPU time of
// the scanning thread for each row. others: operations per second of the other
// threads during the scan. alone: the same before the scan.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.scan = {
  date: "27 December 2026",
  version: "785d6cf0",
  log: "performance/log.html#2026-12-27--the-round-of-benchmarks-of-828",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "a table of 500 MB with rows of 1 KB, a pool of 2 GB, files in memory unless the line says otherwise, nothing else on the machine",
  tables: {
    "scan": { unit: "several, see the series", runs: "median of 3 rounds, and the range", series: ["mb", "rows", "cpu", "others", "alone"],
      rows: [
        ["alone", [678, 674, 681], [678373, 674371, 681203], [1476, 1469, 1484], null, null],
        ["array pool", [684, 680, 690], [683811, 680367, 690385], [1463, 1450, 1470], null, null],
        ["vmcache pool", [690, 689, 691], [689501, 688728, 691083], [1453, 1450, 1454], null, null],
        ["prefix format", [680, 680, 681], [680407, 679483, 680579], [1471, 1470, 1472], null, null],
        ["backwards", [517, 516, 521], [517165, 516331, 521413], [1935, 1918, 1937], null, null],
        ["rows of 100 bytes", [81.9, 80.7, 82.2], [819027, 807447, 821623], [1220, 1216, 1238], null, null],
        ["rows of 32 KB", [4445, 4368, 4547], [138913, 136489, 142094], [7219, 7046, 7343], null, null],
        ["secondary index alone", [14, 13.9, 14.2], [872201, 871344, 887505], [1146, 1127, 1147], null, null],
        ["secondary index, whole rows", [129, 127, 131], [129061, 126729, 130761], [7743, 7642, 7885], null, null],
        ["from the disk", [426, 419, 428], [426162, 419009, 428113], [1645, 1643, 1663], null, null],
        ["reads, 1 thread", [532, 527, 533], [532520, 526700, 533438], [1879, 1876, 1902], [64426, 63477, 64731], [84288, 82666, 84654]],
        ["reads, 8 threads", [213, 211, 222], [212618, 211204, 222448], [4705, 4498, 4738], [323562, 320414, 341593], [384051, 382780, 385453]],
        ["reads, 24 threads", [91, 85.5, 91.3], [91015, 85509, 91254], [10990, 10961, 11696], [505993, 502608, 507902], [525389, 525043, 535257]],
        ["inserts, 1 thread", [560, 556, 571], [559961, 556514, 570611], [1787, 1749, 1790], [15845, 15832, 17083], [15408, 15203, 15643]],
        ["inserts, 8 threads", [552, 548, 563], [552395, 548376, 563390], [1807, 1774, 1823], [19862, 19776, 20018], [16791, 16580, 16983]],
        ["inserts, 24 threads", [541, 540, 546], [541431, 539997, 546216], [1843, 1820, 1844], [19033, 18671, 19301], [14989, 13997, 15832]],
        ["updates, 1 thread", [554, 554, 555], [554360, 554042, 555272], [1800, 1796, 1800], [17986, 17487, 18138], [20355, 18567, 21295]],
        ["updates, 8 threads", [434, 432, 501], [433622, 431847, 501026], [2237, 1942, 2237], [41779, 41537, 42222], [63143, 62153, 64128]],
        ["updates, 24 threads", [338, 335, 368], [338526, 334609, 368490], [2284, 2108, 2313], [31052, 30188, 31145], [42411, 41374, 43111]],
        ["reads of another table, on a disk, 1 thread", [673, 672, 676], [672760, 672449, 676039], [1489, 1481, 1489], [3969, 3936, 4027], [3709, 3686, 3781]],
        ["reads of another table, on a disk, 8 threads", [275, 270, 280], [275188, 270088, 280082], [1789, 1770, 1800], [37097, 36357, 38373], [25107, 24781, 25459]],
        ["reads of another table, on a disk, 24 threads", [214, 212, 215], [213566, 212511, 214973], [2048, 2026, 2049], [70060, 69815, 70060], [64738, 61643, 64980]],
      ] },
  },
};

// What a scan did for each row before it took several rows at once.
RESULTS.profile = {
  date: "25 and 26 December 2026",
  version: "fb51a994",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "a table of 500 MB, a pool of 2 GB, all rows in memory, nobody else at work, on cores 0 to 23",
  tables: {
    "profile": { unit: "% of the time", runs: "one profile of each, so the numbers are rough", limits: "a table of 500 MB, a pool of 2 GB, all rows in memory, nobody else at work, on cores 0 to 23", series: ["kb1", "b100"],
      rows: [
        ["getting the next row", 74, 74],
        [["restoring the position", "part of that"], 15, 17],
        [["copying the row", "part of that"], 10, 7],
        [["storing the position", "part of that"], 7, 8],
        ["reading the columns", 22, 22],
      ] },
  },
};

// The same scan beside other threads, before and after reads stopped waiting
// for room in the log (#750).
RESULTS.beside = {
  date: "25 and 26 December 2026",
  version: "35b10480",
  log: "performance/log.html#2026-12-26--reads-without-room-in-the-log",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "a table of 500 MB with rows of 1 KB, a pool of 2 GB, files in memory, on cores 0 to 23, while others used the rest of the machine",
  tables: {
    "before": { unit: "several, see the series", runs: "median of 4 rounds, and the range", series: ["mb", "rows", "cpu"],
      rows: [
        ["alone", [375, 359, 378], [375354, 358551, 377498], [2665, 2650, 2790]],
        ["reads, 1 thread", [265, 263, 270], [265041, 263089, 269913], [3776, 3706, 3804]],
        ["reads, 8 threads", [250, 240, 258], [249990, 240301, 258463], [4005, 3872, 4164]],
        ["inserts, 1 thread", [295, 287, 296], [294898, 287021, 296020], [3380, 3329, 3401]],
        ["inserts, 8 threads", [154, 147, 204], [154255, 147026, 203863], [3647, 3567, 3879]],
        ["updates, 1 thread", [260, 250, 287], [260160, 249664, 286677], [3696, 3392, 3834]],
        ["updates, 8 threads", [73.8, 68.8, 78.2], [73768, 68751, 78224], [5095, 4942, 5379]],
      ] },
    "after": { unit: "several, see the series", runs: "median of 4 rounds, and the range", series: ["mb", "rows", "cpu"],
      rows: [
        ["alone", [355, 353, 357], [354709, 353250, 357194], [2821, 2800, 2833]],
        ["reads, 1 thread", [274, 266, 287], [273660, 266360, 287171], [3657, 3485, 3756]],
        ["reads, 8 threads", [252, 245, 260], [252508, 245350, 259800], [3963, 3852, 4077]],
        ["inserts, 1 thread", [304, 298, 315], [303965, 297696, 314633], [3292, 3178, 3354]],
        ["inserts, 8 threads", [301, 285, 311], [300580, 284652, 310984], [3325, 3208, 3509]],
        ["updates, 1 thread", [275, 272, 276], [274794, 271644, 276274], [3635, 3603, 3664]],
        ["updates, 8 threads", [273, 268, 278], [273443, 268128, 278076], [3606, 3550, 3683]],
      ] },
  },
};
