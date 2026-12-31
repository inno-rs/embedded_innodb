// The engine before the synchronous core, right after it and on 31 December 2026, and InnoDB 1.0.6.
// Every number is from the entry of the results log that `log` names.
"use strict";

RESULTS.now = {
  date: "31 December 2026",
  version: "16f3b526",
  log: "performance/log.html#2026-12-31--before-and-after-the-synchronous-core-and-106-1056",
  machine: "Threadripper 3970X, 32 cores, Linux",
  build: "--profile release-lto",
  limits: "files in memory",
  tables: {
    insert: { unit: "rows per second", runs: "median of 5 runs with one thread, and 25 with more, and the range", series: ["before", "after", "now", "c106"],
      limits: "640,000 tiny rows of two columns, 10,000 in each transaction, tables of its own for each thread, a pool of 5 MB, files in memory",
      rows: [
        [1, [384788, 382176, 386354], [319500, 318118, 321702], [352177, 349949, 355485], [690649, 687442, 692196]],
        [8, [589340, 554457, 630925], [774787, 698883, 794032], [858232, 841170, 901313], [425440, 413788, 437717]],
        [32, [215297, 210695, 219508], [390877, 371510, 407052], [796289, 773362, 824817], [202043, 191321, 207679]],
      ] },
    copy: { unit: "rows per second", runs: "median of 5 runs with one thread, and 25 with more, and the range", series: ["before", "after", "now", "c106"],
      limits: "640,000 tiny rows of two columns, 10,000 in each transaction, tables of its own for each thread, a pool of 5 MB, files in memory",
      rows: [
        [1, [289377, 288655, 291422], [248525, 248305, 249650], [271997, 270312, 272701], [493862, 487554, 495824]],
        [8, [623209, 607098, 656394], [857382, 831066, 867658], [863006, 837414, 917540], [362405, 347102, 392342]],
        [32, [211987, 209368, 217977], [376313, 366600, 388048], [737607, 722991, 749775], [161858, 157295, 166521]],
      ] },
    join: { unit: "rows per second", runs: "median of 5 runs with one thread, and 25 with more, and the range", series: ["before", "after", "now", "c106"],
      limits: "640,000 tiny rows of two columns, 10,000 in each transaction, tables of its own for each thread, a pool of 5 MB, files in memory",
      rows: [
        [1, [849468, 839993, 857981], [773930, 766298, 777094], [857875, 854146, 868028], [1028750, 1026227, 1041679]],
        [8, [6141976, 5171634, 6653567], [5925213, 4792177, 6270944], [6414561, 6044864, 6764470], [2948724, 2768693, 3055695]],
        [32, [5836594, 4655460, 7330035], [5989593, 4624946, 7381265], [6561411, 4352883, 7894607], [2224315, 2159426, 2365455]],
      ] },
    A: { unit: "operations per second", runs: "median of 5 runs with one thread, and 25 with more, and the range", series: ["before", "after", "now", "c106"],
      limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no write of the log at a commit",
      rows: [
        [1, [79490, 78914, 80050], [70971, 70052, 71460], [85366, 84712, 85902], [136135, 134822, 136798]],
        [8, [227153, 214179, 237312], [223604, 210229, 229751], [229872, 207020, 261530], [130362, 128478, 131448]],
        [32, [114388, 111604, 116129], [83577, 77393, 120506], [117058, 112177, 137974], [64092, 63220, 67784]],
      ] },
    C: { unit: "operations per second", runs: "median of 5 runs, and the range", series: ["before", "after", "now", "c106"],
      limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no write of the log at a commit",
      rows: [
        [1, [163985, 163698, 165677], [134643, 132218, 135651], [160975, 159799, 161455], [297881, 292098, 300283]],
        [8, [1101634, 1077823, 1105475], [840453, 835694, 851242], [1022266, 1005135, 1031234], [255381, 250465, 256868]],
        [32, [2334640, 2288236, 2344362], [1393564, 1389906, 1397902], [2199853, 2184743, 2266213], [139436, 125845, 149807]],
      ] },
    E: { unit: "operations per second", runs: "median of 5 runs with one thread, 13 with 8 and 25 with 32, and the range", series: ["before", "after", "now", "c106"],
      limits: "200,000 rows of 1 KB, some much busier than others, a pool of 1 GB, files in memory, no write of the log at a commit",
      rows: [
        [1, [11958, 11918, 12166], [12518, 12272, 12672], [12959, 12925, 13188], [18637, 18481, 18778]],
        [8, [88233, 83397, 89912], [74009, 69955, 75346], [92911, 86275, 95233], [108834, 107758, 110127]],
        [32, [134775, 114033, 149543], [89492, 84131, 91709], [130829, 117126, 140096], [114365, 110072, 116545]],
      ] },
    tpcc: { unit: "transactions per second", runs: "median of 5 runs with one thread, 18 with 8 and 5 with 32, and the range", series: ["before", "after", "now", "c106"],
      limits: "8 warehouses, a pool of 3 GB, files in memory, no write of the log at a commit",
      rows: [
        [1, [2045, 2031, 2049], [1961, 1958, 1962], [2344, 2337, 2355], [4599, 4511, 4602]],
        [8, [10275, 9396, 10508], [9477, 9024, 10597], [10614, 10204, 11051], [12626, 11976, 12943]],
        [32, [8583, 8570, 8684], [8452, 8310, 8577], [9108, 8970, 9127], [10412, 10312, 10440]],
      ] },
    commit: { unit: "transactions per second", runs: "median of 5 runs with one thread, 5 with 8 and 6 with 32, and the range", series: ["before", "after", "now", "c106"],
      limits: "One row in each transaction, each commit writes the log without a sync, files in memory",
      rows: [
        [1, [104210, 102324, 104884], [96096, 95500, 96631], [99933, 98531, 101130], [121447, 119571, 121737]],
        [8, [87140, 85772, 87499], [85212, 84414, 87629], [87950, 85013, 89788], [114263, 112961, 116018]],
        [32, [69463, 68458, 69969], [68984, 67621, 70039], [116924, 114435, 121165], [66134, 65403, 66935]],
      ] },
    random: { unit: "rows per second", runs: "median of 5 runs with one thread, 9 with 8 and 6 with 32, and the range", series: ["before", "after", "now"],
      limits: "3 million rows, a pool of 32 MB, an insert buffer that is full from the start, files in memory with the delays of a disk",
      rows: [
        [1, [2209, 2177, 2216], [1967, 1948, 1997], [2397, 2349, 2427]],
        [8, [7145, 7048, 7405], [8090, 7771, 8460], [11572, 11311, 11830]],
        [32, [6602, 6526, 6673], [9380, 9304, 9869], [10771, 10681, 10865]],
      ] },
    rising: { unit: "rows per second", runs: "median of 9 runs with one thread, 6 with 8 and 5 with 32, and the range", series: ["before", "after", "now"],
      limits: "3 million rows, a pool of 32 MB, an insert buffer that is full from the start, files in memory with the delays of a disk",
      rows: [
        [1, [10458, 10363, 10545], [8277, 7912, 8461], [11485, 10948, 12066]],
        [8, [17898, 17456, 18479], [12396, 12013, 12647], [28704, 28081, 29203]],
        [32, [15483, 15282, 15592], [12443, 12211, 12581], [28325, 28238, 28774]],
      ] },
  },
};
