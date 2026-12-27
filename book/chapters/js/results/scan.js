// One thread scans a table, alone and beside other work.
// mb: MB of columns per second. rows: rows per second. cpu: ns of CPU time of
// the scanning thread for each row. others: operations per second of the other
// threads during the scan. alone: the same before the scan.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.scan = {
  date: "25 and 26 December 2026",
  version: "fb51a994",
  log: "performance/log.html#2026-12-25--the-round-of-benchmarks-of-341",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--release",
  limits: "a table of 500 MB with rows of 1 KB, a pool of 2 GB, files in memory unless the line says otherwise, on cores 0 to 23, while others used the rest of the machine, but with 24 threads on the whole machine",
  tables: {
    "scan": { unit: "several, see the series", runs: "median of 4 rounds, and the range", series: ["mb", "rows", "cpu", "others", "alone"],
      rows: [
        ["alone", [375, 359, 378], [375354, 358551, 377498], [2665, 2650, 2790], null, null],
        ["array pool", [368, 367, 387], [368329, 367381, 386952], [2716, 2586, 2723], null, null],
        ["vmcache pool", [368, 366, 373], [368530, 366367, 372953], [2716, 2684, 2733], null, null],
        ["prefix format", [360, 358, 373], [360400, 358212, 373204], [2776, 2678, 2792], null, null],
        ["backwards", [306, 298, 315], [306100, 297502, 314580], [3267, 3180, 3360], null, null],
        ["rows of 100 bytes", [39.2, 36, 40.7], [391518, 359536, 407178], [2555, 2454, 2780], null, null],
        ["rows of 32 KB", [3696, 3580, 3740], [115486, 111875, 116869], [8668, 8572, 8948], null, null],
        ["secondary index alone", [6.3, 6.3, 6.3], [393182, 391016, 395989], [2542, 2524, 2557], null, null],
        ["secondary index, whole rows", [129, 128, 130], [129142, 128107, 129879], [7739, 7694, 7802], null, null],
        ["from the disk", [82.3, 80.9, 84.6], [82324, 80925, 84622], [4098, 4078, 4204], null, null],
        ["reads, 1 thread", [265, 263, 270], [265041, 263089, 269913], [3776, 3706, 3804], [45988, 45544, 47139], [64062, 61325, 65520]],
        ["reads, 8 threads", [250, 240, 258], [249990, 240301, 258463], [4005, 3872, 4164], [60408, 58678, 67259], [64399, 61700, 68580]],
        ["reads, 24 threads", [278, 256, 292], [278172, 255471, 292163], [3598, 3426, 3917], [50731, 48502, 55967], [52943, 51562, 60502]],
        ["inserts, 1 thread", [295, 287, 296], [294898, 287021, 296020], [3380, 3329, 3401], [13926, 13757, 14156], [14420, 14286, 14945]],
        ["inserts, 8 threads", [154, 147, 204], [154255, 147026, 203863], [3647, 3567, 3879], [14623, 14110, 16160], [16015, 15629, 16471]],
        ["inserts, 24 threads", [42.3, 37.6, 149], [42294, 37585, 148959], [4238, 3604, 4406], [17055, 16890, 17344], [14632, 13860, 15744]],
        ["updates, 1 thread", [260, 250, 287], [260160, 249664, 286677], [3696, 3392, 3834], [17164, 16967, 17298], [20638, 18822, 20876]],
        ["updates, 8 threads", [73.8, 68.8, 78.2], [73768, 68751, 78224], [5095, 4942, 5379], [19342, 18862, 20119], [33614, 31394, 35841]],
        ["updates, 24 threads", [61.2, 50.1, 78.8], [61278, 50102, 78838], [5561, 5056, 5805], [22030, 21317, 22578], [33654, 30222, 34468]],
        ["reads of another table, on a disk, 1 thread", [356, 350, 367], [355725, 349668, 366928], [2815, 2727, 2862], [3343, 3272, 4697], [3026, 2718, 4263]],
        ["reads of another table, on a disk, 8 threads", [136, 131, 155], [136362, 131371, 155124], [3716, 3615, 3837], [37780, 31307, 38666], [23769, 17410, 24577]],
        ["reads of another table, on a disk, 24 threads", [95.5, 93.4, 106], [95468, 93353, 105653], [4371, 4025, 4530], [40736, 38945, 41252], [32900, 31322, 35690]],
      ] },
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
