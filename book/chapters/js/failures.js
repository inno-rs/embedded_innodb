// "When something fails": the reader chooses a failure and watches what
// happens to the memory, the log and the files.
"use strict";

(() => {
  const NAMES = ["Ada", "Mira", "Ines", "Omar"], X = i => 72 + i * 106;
  const MEM = 72, WAIT = 166, ROW = 228, DISK = 394, COPY = 515, SLOT = i => 82 + i * 82;
  const PAGE = { w: 86, h: 66, size: 22 };

  // A page is [value, state]. In memory the state is "new" for a changed page.
  // In the file it is "new" before the fsync, "ghost" if nobody knows whether
  // it is there, "torn", or "none". A log record is [text, state]; "gone"
  // leaves a hole.
  const OK = [[100], [100], [100], [100]];
  const set = (pages, i, ...page) => pages.map((p, n) => n === i ? page : p);
  const FRESH = { mem: OK, disk: OK, copy: null, log: [], ckpt: 0, eng: "running", got: "", lock: "" };
  const two = set(set(OK, 0, 80, "new"), 1, 120, "new");
  const T1 = [["A=80"], ["M=120"], ["commit"]];
  const crash = { eng: "off", mem: null, lock: "", got: "" };

  /** `st` stays for the next steps, `now` is for one step: fall (page on its
   *  way to the file), fail ([x, y] of a cross), lit (page in memory), at
   *  (page in the file at work), roll (the log at work), wait (someone above
   *  the log), note. */
  const FAILURES = {
    fsync: ["a sync of the data file", [
      { say: "A transfer from Ada to Mira has committed. Its changes are in the log on the disk. The two pages have only changed in memory so far.",
        st: { mem: two, log: T1, got: "ok" } },
      { say: "In the background, Ada's page is written: first a copy to the doublewrite area, then to its place. The system has it now, but perhaps only in its own memory. That is what the sync is for.",
        st: { copy: [0, 80], disk: set(OK, 0, 80, "new") }, now: { fall: 0, at: 0 } },
      { say: "The sync fails. Linux says so only once. If you ask again, it answers that all is well, although the page may never have reached the disk.",
        st: { disk: set(OK, 0, 80, "ghost") }, now: { fail: [X(0) + 34, DISK - 26] } },
      { say: "So the engine doesn't ask again. From now on, it writes nothing to any data file. The page counts as changed, as before. The log and the copy stay.",
        st: { lock: "data", eng: "limping" } },
      { say: "Reading and even committing still work, because the log is fine. But without writing pages, no checkpoint can move on. One day the log is full, and then changes fail.",
        st: { log: [...T1, ["O=70"], ["commit"]], mem: set(two, 3, 70, "new"), got: "ok" }, now: { roll: 1 } },
      { say: "Start the engine again when it suits you, but don't put it off for long. Recovery writes every page again that has changes in the log, even one that looks right. Nothing is lost.",
        st: { lock: "", eng: "started again", mem: [[80], [120], [100], [70]], disk: [[80], [120], [100], [70]], copy: null, log: [], got: "" }, now: { at: 1 } },
    ]],
    write: ["writing a page", [
      { say: "Ada's page has changed in memory. The transfer has committed, so its log is on the disk.",
        st: { mem: two, log: T1, got: "ok" } },
      { say: "The page is copied to the doublewrite area, and then it is written to its place.",
        st: { copy: [0, 80] }, now: { fall: 0, at: 0 } },
      { say: "The disk reports an error. The page in the file can now be half new and half old.",
        st: { disk: set(OK, 0, "?", "torn") }, now: { fail: [X(0) + 34, DISK - 26] } },
      { say: "The engine stops writing to data files. If it went on, it would soon put other copies into the doublewrite area, and this one is the only good copy on the disk.",
        st: { lock: "data", eng: "limping" } },
      { say: "Start the engine again. The copy takes the place of the torn page, and the log brings the rest.",
        st: { lock: "", eng: "started again", mem: [[80], [120], [100], [100]], disk: [[80], [120], [100], [100]], copy: null, log: [], got: "" }, now: { at: 0 } },
    ]],
    full: ["the disk is full", [
      { say: "This file system can't reserve space. Omar is new, and so is Omar's page. It is in memory and in the log, but it has no space on the disk yet.",
        st: { mem: set(OK, 3, 50, "new"), disk: set(OK, 3, "", "none"), log: [["new page"], ["O=50"], ["commit"]], got: "ok" } },
      { say: "Now the page is written, and the disk has no space left. At most a part of the page is written. On most file systems, pages that are in the file already have their space, so this can't happen to them.",
        st: { disk: set(OK, 3, "?", "torn") }, now: { fail: [X(3) + 34, DISK - 26] } },
      { say: "This is no broken disk, so the engine doesn't give up. The page stays in memory. Its log stays too, and it is enough to make the page from nothing if the power fails now.",
        now: { lit: 3 } },
      { say: "Most file systems can reserve space, and the engine asks for it when a table has to grow. Then your statement gets this error at once, and all that it did is undone. The transaction can go on.",
        st: { got: "DB_OUT_OF_ FILE_SPACE" }, now: { wait: "insert" } },
      { say: "Make some space. You don't have to start the engine again. It tries to write its pages from time to time, and now it succeeds.",
        st: { got: "ok", mem: set(OK, 3, 50), disk: set(OK, 3, 50), log: [] }, now: { at: 3, fall: 3 } },
    ]],
    read: ["reading a page", [
      { say: "A statement wants to take 30 from Ines and give it to Omar. Omar's page isn't in memory.",
        st: { mem: set(OK, 3, "", "ghost") } },
      { say: "Ines's page changes first, and the change is logged. The old value is kept for an undo.",
        st: { mem: set(set(OK, 3, "", "ghost"), 2, 70, "new"), log: [["I=70"]] }, now: { lit: 2, roll: 1 } },
      { say: "Now Omar's page is needed, and the disk can't read it.",
        now: { fail: [X(3) + 34, DISK - 26], at: 3 } },
      { say: "The statement gets the error. Everything that it had already done is taken back, so no half statement stays. What the transaction did before is still there.",
        st: { mem: set(set(OK, 3, "", "ghost"), 2, 100, "new"), log: [["I=70"], ["I=100", "old"]], got: "DB_ERROR" }, now: { lit: 2 } },
      { say: "Try the statement again, or roll back. If the disk was only having a bad moment, it works now.",
        st: { mem: [[100], [100], [70, "new"], [130, "new"]], log: [["I=70"], ["I=100", "old"], ["I=70"], ["O=130"]], got: "ok" }, now: { roll: 1 } },
    ]],
    half: ["damage, halfway through a change", [
      { say: "Some changes need several pages at once. When a page is full, half of its rows move to a new page, and the page above must learn about it. The log takes this as one piece, or not at all.",
        st: { log: T1, mem: [[80], [120], [100], [100]], disk: [[80], [120], [100], [100]], got: "ok" } },
      { say: "Two pages have changed in memory. Nothing of it is in the log yet.",
        st: { mem: [[80], ["half", "new"], ["half", "new"], [100]] }, now: { lit: 1 } },
      { say: "Then the third page turns out to be damaged. The change can't be finished. It can't be taken back either, because there is no old value for a change like this.",
        now: { fail: [X(3) + 34, MEM - 26] } },
      { say: "So the engine stops at once, before anybody else can look at these pages. Nothing goes to the data files, and every call gets an error from now on.",
        st: { lock: "ram", eng: "stopped", got: "DB_ERROR" } },
      { say: "Start the engine again. The files never heard of the half change, so it is as if it had not happened. Transactions that were open are rolled back.",
        st: { lock: "", eng: "started again", mem: [[80], [120], [100], [100]], log: [], got: "" }, now: { at: 1 } },
    ]],
    logsync: ["writing the log", [
      { say: "A transfer wants to commit. For that, its log has to reach the disk.",
        st: { mem: two, log: [["A=80"], ["M=120"]] }, now: { roll: 1 } },
      { say: "The log can't be written, or its sync fails.",
        st: { log: [["A=80"], ["M=120"], ["commit", "maybe"]] }, now: { fail: [SLOT(2) + 28, ROW - 22] } },
      { say: "The commit returns an error. That does not mean that it was undone! A part of the log may have reached the disk, and the commit may be in it.",
        st: { got: "DB_ERROR", lock: "log", eng: "limping" } },
      { say: "The log takes nothing any more, so no later commit can succeed either. You can still read.",
        now: { wait: "commit" } },
      { say: "Start the engine again, and look whether the transfer is there before you repeat it. It is there as a whole or not at all.",
        st: { lock: "", eng: "started again", mem: [["80?"], ["120?"], [100], [100]], disk: [["80?"], ["120?"], [100], [100]], log: [], got: "" }, now: { at: 0 } },
    ]],
    logfull: ["the log is full", [
      { say: "The log files have a fixed size and are written in turn, round and round. What the changed pages still need must not be overwritten. The white mark shows where that begins.",
        st: { mem: [[80, "new"], [120, "new"], [70, "new"], [130, "new"]], log: [["A=80"], ["M=120"], ["commit"], ["I=70"], ["O=130"], ["commit"]], got: "ok" } },
      { say: "A statement wants to write, and there is no room. It has to say so before it starts, so it waits here with empty hands and is in nobody's way.",
        st: { got: "wait" }, now: { wait: "insert" } },
      { say: "Meanwhile, the oldest changed pages are written to the data file.",
        st: { mem: [[80], [120], [70, "new"], [130, "new"]], disk: [[80], [120], [100], [100]] }, now: { fall: 0, at: 1, wait: "insert" } },
      { say: "Now a checkpoint can move on. The room behind it is free again.",
        st: { ckpt: 3 }, now: { wait: "insert" } },
      { say: "And the statement goes on. It was slow, but there was no error. If this happens often, the log files are too small.",
        st: { log: [["A=80"], ["M=120"], ["commit"], ["I=70"], ["O=130"], ["commit"], ["A=60"]], mem: [[60, "new"], [120], [70, "new"], [130, "new"]], got: "ok" }, now: { roll: 1 } },
    ]],
    large: ["a value larger than the log", [
      { say: "A row has a value that is larger than the whole log. The engine used to do the sum first and to say no, because the whole value had to fit into the log at once.",
        st: { got: "wait" }, now: { big: 1, note: "larger than the log" } },
      { say: "Now each page of the value is a step of its own. It reserves its own room in the log, and between two steps nothing is latched.",
        st: { log: [["row"], ["page 1"], ["page 2"], ["page 3"], ["page 4"], ["page 5"]] }, now: { roll: 1 } },
      { say: "When the log is nearly full, the next step waits. The pages that are done go to the data file, and the checkpoint moves on.",
        st: { ckpt: 5 }, now: { wait: "page 6" } },
      { say: "So the value goes round the log as often as it has to. If the power fails on the way, the next start finds the pages that are stored already, and gives them back.",
        st: { log: [["row"], ["page 1"], ["page 2"], ["page 3"], ["page 4"], ["page 5"], ["page 6"]], got: "ok" }, now: { roll: 1 } },
    ]],
    call: ["nobody waits any more", [
      { say: "Your program calls the engine and waits. Then it stops waiting, for example because of a timeout. In Rust, the future is dropped. This isn't an error, but it can happen in the middle of a change.",
        st: { got: "wait", mem: set(OK, 2, 70, "new"), log: [["I=70"]] }, now: { lit: 2, roll: 1 } },
      { say: "Nobody will ever ask about this statement again. A task in the background takes it over.",
        st: { got: "nobody asks" } },
      { say: "The next row of the statement is locked by somebody else. The task doesn't wait for that. It puts the old value back. Without the lock, it would finish the statement. There is nothing in between.",
        st: { mem: set(OK, 2, 100, "new"), log: [["I=70"], ["I=100", "old"]] }, now: { lit: 2, roll: 1 } },
      { say: "The transaction can go on. Its next call waits until the background task is done.",
        st: { mem: set(set(OK, 0, 80, "new"), 2, 100, "new"), log: [["I=70"], ["I=100", "old"], ["A=80"]], got: "ok" }, now: { lit: 0, roll: 1 } },
      { say: "A commit has to wait for nobody. If you drop it, it is always finished. So a commit that nobody waited for has usually happened.",
        st: { log: [["I=70"], ["I=100", "old"], ["A=80"], ["commit"]], got: "nobody asks" }, now: { roll: 1 } },
    ]],

    torn: ["a torn page", [
      { say: "The power fails while Mira's page is being written. The first half is new, the second half is old.",
        st: { ...crash, disk: set(OK, 1, "?", "torn"), copy: [1, 120], log: T1 }, now: { fail: [X(1) + 34, DISK - 26] } },
      { say: "At the start, the two halves don't match. But before a page goes to its place, a copy goes to the doublewrite area. That one is whole.",
        st: { eng: "starting" }, now: { at: 1 } },
      { say: "The copy takes the place of the torn page.",
        st: { disk: set(OK, 1, 120) }, now: { fromCopy: 1, at: 1 } },
      { say: "Then the log brings all pages up to date. You notice nothing, except for a line in the messages of the engine.",
        st: { eng: "running", copy: null, mem: [[80], [120], [100], [100]], disk: [[80], [120], [100], [100]], log: [], got: "ok" } },
    ]],
    old: ["a torn page and an old copy", [
      { say: "This engine ran without the doublewrite area for a while, to be faster. The copy there is from the time before: Mira had 100 then. Now Mira's page is torn.",
        st: { ...crash, disk: [[80], ["?", "torn"], [100], [100]], copy: [1, 100, "old"], log: [["O=70"], ["commit"]] }, now: { fail: [X(1) + 34, DISK - 26] } },
      { say: "The copy is older than the last checkpoint. The log begins at the checkpoint, so what happened to Mira before that is nowhere any more.",
        st: { eng: "starting" }, now: { ck: 1 } },
      { say: "If the engine took this copy, Mira would lose 20, and nobody would ever know. 1.0.6 does take it. We don't.",
        now: { fail: [COPY + 34, DISK - 26] } },
      { say: "The start is refused, and no table has changed. Restore a backup. Or copy the files, and use force_recovery=1 to save the rows of the other pages.",
        st: { eng: "refused", got: "DB_ CORRUPTION" } },
    ]],
    hole: ["a part of the log is missing", [
      { say: "After a crash, recovery wants to begin at the last checkpoint. But something has overwritten the log there.",
        st: { ...crash, log: [["", "gone"], ["M=120"], ["commit"]] }, now: { fail: [SLOT(0), ROW], ck: 1 } },
      { say: "The log is always on the disk before a checkpoint is written that points to it. So this can't be the normal end of the log. Something was here.",
        st: { eng: "starting" }, now: { ck: 1 } },
      { say: "The start is refused before a data file is touched. 1.0.6 prints a message and goes on with an empty log, and committed changes are gone.",
        st: { eng: "refused", got: "DB_ CORRUPTION" } },
      { say: "Restore a backup. If you have none, copy the files and start with force_recovery=6. This reads the pages as they are, without the log. Save what you can.",
        now: {} },
    ]],
    file: ["a log file is missing", [
      { say: "There are two log files, and one has disappeared. Perhaps a file was forgotten when the database was moved.",
        st: { ...crash, half: 1, log: [["A=80"], ["M=120"]] }, now: { fail: [540, ROW] } },
      { say: "The start is refused. The engine doesn't create an empty file for the missing one either, or the next start would take that for the real one.",
        st: { eng: "refused", got: "DB_ERROR" } },
      { say: "Put the file back into its place. Then everything goes on as if nothing had happened.",
        st: { half: 0, log: T1, eng: "running", got: "ok", mem: [[80], [120], [100], [100]], disk: [[80], [120], [100], [100]] } },
    ]],
    nolog: ["a crash without a redo log", [
      { say: "This engine runs with the redo log switched off. A mark in the first data file says so. Two pages have changed, and one of them is in the file already.",
        st: { nolog: 1, mem: [[80], [120, "new"], [100], [100]], disk: set(OK, 0, 80), mark: 1, got: "ok" } },
      { say: "The power fails. The file has a half transfer now: 20 have left Ada and never came to Mira. There is no log that knows it.",
        st: { ...crash } },
      { say: "The files can't be repaired, and nobody could say what is wrong with them. But the mark is still there. Only a shutdown that has written everything removes it.",
        st: { eng: "starting" }, now: { note: "the mark" } },
      { say: "The start is refused. Fetch the backup, or load the data again. With force_recovery=6 you can look at what is left.",
        st: { eng: "refused", got: "DB_ CORRUPTION" } },
    ]],
    ibd: ["a table's file can't be opened", [
      { say: "Each table can have a file of its own. After a crash, Omar's can't be opened. Perhaps the permissions are wrong, or there are too many open files.",
        st: { ...crash, log: [["O=70"], ["commit"]], disk: set(OK, 3, "?", "ghost") }, now: { fail: [X(3) + 34, DISK - 26] } },
      { say: "The file is there, it just can't be read. That is something else than a table that was dropped. If the engine mixed the two up, it would throw away Omar's changes.",
        st: { eng: "starting" }, now: { at: 3 } },
      { say: "So the start is refused. The message names the file.",
        st: { eng: "refused", got: "DB_ERROR" } },
      { say: "Repair the cause and start again. Omar's change is still in the log, and gets to its page.",
        st: { eng: "running", got: "ok", log: [], mem: set(OK, 3, 70), disk: set(OK, 3, 70) }, now: { at: 3 } },
      { say: "Only if the file can't be saved, force_recovery=1 starts without it. Its table can't be found then, and what the log had for it is lost: Omar's 70 is gone for good.",
        st: { mem: set(OK, 3, "", "ghost"), disk: set(OK, 3, "?", "ghost") }, now: { fail: [X(3) + 34, DISK - 26] } },
    ]],
  };
  const GROUPS = [
    ["while it runs", ["fsync", "write", "full", "read", "half", "logsync", "logfull", "large", "call"]],
    ["when it starts", ["torn", "old", "hole", "file", "nolog", "ibd"]],
  ];

  function draw(steps) {
    return (s, step) => {
      const now = steps[step].now || {}, off = !s.mem, lit = C.yellow;
      const stop = (id, x, y) => padlock(id, x, y, { k: 1.25, from: { y: y - 20 } });
      const inFile = ([v, state = "clean"], i) => {
        if (state === "none") return null;
        if (state === "torn") return torn("t" + i, X(i), DISK, { top: NAMES[i], main: v });
        // A page that comes from the doublewrite area flies in.
        const fly = now.fromCopy === i && { from: { x: COPY, o: 1 }, via: [(X(i) + COPY) / 2, DISK - 130], dur: 1200 };
        return sheet("d" + i, X(i), DISK, { ...PAGE, top: NAMES[i], main: v, state, ...fly });
      };
      const pieces = String(s.got).split(" ");
      const good = s.got === "ok" || s.got === "wait";
      return [
        NAMES.map((_, i) => line("w" + i, X(i), 134, X(i), 342, { stroke: C.slot, sw: 5 })),
        memory("ram", 14, 14, 556, 116, { dead: off || s.lock === "ram" }),
        off && label("off", 292, 78, "nothing is in memory", { anchor: "middle" }),
        label("gl", 592, 34, "your program"),
        s.got === "" ? label("g0", 592, 62, "-", { size: 15 })
          : s.got === "wait" ? text("gw", 592, 62, "waits", { size: 20, fill: C.dim })
          : pieces[0] === "nobody" ? pieces.map((p, i) => text("gn" + i, 592, 62 + i * 21, p, { size: 16, fill: C.dim }))
          : pieces.map((p, i) => text("g" + i + s.got, 592, 62 + i * 21, p, { size: good ? 20 : 15, fill: good ? C.light : lit })),
        label("el", 592, 302, "the engine"),
        String(s.eng).split(" ").map((p, i) => text("e" + i + s.eng, 592, 328 + i * 21, p, { size: 16, fill: ["running", "started again", "starting"].includes(s.eng) ? C.light : s.eng === "off" ? C.dim : lit })),

        // The log. With one of its files missing, it ends halfway.
        s.nolog ? rect("nolog", 30, ROW - 20, 672, 40, C.well, { r: 8, stroke: C.edge, sw: 1.5, dash: "4 6" })
          : ribbon("log", 14, ROW, s.half ? 352 : 704, { tip: s.half ? 318 : Math.max(SLOT(s.log.length) - 20, 120), on: !!now.roll }),
        s.nolog && label("nol", 366, ROW + 4, "no redo log", { anchor: "middle" }),
        s.half === 1 && rect("lost", 384, ROW - 20, 318, 40, C.well, { r: 8, stroke: C.edge, sw: 1.5, dash: "4 6" }),
        s.half === 1 && [label("f0", 30, 190, "ib_logfile0"), label("f1", 396, 190, "ib_logfile1")],
        !s.nolog && !s.half && label("tl", 30, 272, "log"),
        s.log.map(([what, state], i) => state === "gone"
          ? rect("hole" + i, SLOT(i) - 36, ROW - 15, 72, 30, C.well, { r: 4, stroke: C.edge, sw: 1.5, dash: "4 5" })
          : chip("r" + i + what, SLOT(i), ROW, what, {
            w: 72, ride: "log", fill: i < s.ckpt ? C.edge : state === "old" ? C.old : state === "maybe" ? C.lilac : C.yellow,
            ink: i < s.ckpt ? C.light : C.ink, from: { y: WAIT, o: 0 } })),
        !s.nolog && !s.half && s.log.length > 0 && group("ck", SLOT(s.ckpt) - 44, ROW, [rect("ck.r", -3, -19, 6, 38, C.sheet, { r: 2 })], { ride: "log", dur: 900 }),
        now.ck && note("ckn", 116, 176, "the last checkpoint", SLOT(0) - 44, ROW - 20),
        now.wait && chip("wait", SLOT(s.log.length) + (s.log.length > 5 ? 10 : 0), WAIT, now.wait, { w: 78, h: 30, fill: C.sheet, size: 13, from: { y: WAIT - 40, o: 0 } }),
        now.big && [
          rect("big", 118, WAIT - 19, 720, 38, C.sheet, { r: 5, from: { x: 500, o: 0 } }),
          text("bigs", 410, WAIT + 6, "one very large value", { size: 16, fill: C.ink, anchor: "middle" }),
        ],

        label("dl", 30, 332, "data files"),
        shelf("file", 14, 342, 432, 122, { on: now.at !== undefined, ...(now.at !== undefined && { at: X(now.at) }) }),
        label("dw", 476, 332, "doublewrite"),
        shelf("copy", 460, 342, 110, 122, { on: now.fromCopy !== undefined, ...(now.fromCopy !== undefined && { at: COPY }) }),
        s.copy && sheet("c" + s.copy[0], COPY, DISK, { ...PAGE, top: NAMES[s.copy[0]], main: s.copy[1], state: s.copy[2] || "clean", o: now.fromCopy === undefined ? 1 : .5 }),
        s.disk.map(inFile),
        s.mark && group("mark", 122, 328, [rect("mark.r", -14, -9, 28, 18, C.yellow, { r: 3 }), text("mark.t", 0, 5, "!", { size: 14, fill: C.ink, anchor: "middle" })]),
        now.note === "the mark" && note("mk", 170, 300, now.note, 132, 318),
        now.note === "larger than the log" && note("lg", 440, 290, now.note, 480, WAIT + 14),

        s.mem && s.mem.map(([v, state = "clean"], i) => sheet("m" + i, X(i), MEM, {
          ...PAGE, top: NAMES[i], main: v, state, size: v === "half" || String(v).length > 3 ? 18 : 22, lit: now.lit === i, to: { y: MEM + 40, k: .8 } })),
        now.fall !== undefined && s.mem && sheet("fall" + step, X(now.fall), DISK, {
          ...PAGE, top: NAMES[now.fall], main: s.mem[now.fall][0], state: "new", o: 0, from: { y: MEM, o: 1 }, ease: "io", dur: 1100 }),

        s.lock === "data" && [stop("ld", 446, 362), stop("lc", 556, 362)],
        s.lock === "log" && stop("ll", 690, ROW),
        s.lock === "ram" && [stop("ld", 446, 362), stop("lr", 556, 34)],
        now.fail && cross("x" + step, ...now.fail),
      ];
    };
  }

  function show(key) {
    const fig = document.getElementById("fail"), scroll = fig.querySelector(".window")?.scrollLeft;
    const [name, steps] = FAILURES[key];
    const first = { ...steps[0], st: { ...FRESH, half: 0, nolog: 0, mark: 0, ...steps[0].st } };
    const all = [first, ...steps.slice(1)];
    const f = story("fail", {
      title: `What happens: ${name}`,
      alt: "Four account pages in memory, the log below them, and the same pages in the data files, with a doublewrite area beside. On the right: what your program is told, and the state of the engine.",
      h: 478, steps: all, draw: draw(all), dur: 800,
    });
    // The failures come before the controls of the story.
    const rows = GROUPS.map(([title, keys]) => {
      const row = f.group(title);
      for (const k of keys) {
        const b = f.button(row, FAILURES[k][0], () => {
          f.cancel();
          const next = show(k);
          next.panel.querySelector("[aria-pressed=true]").focus({ preventScroll: true });
          next.panel.querySelector(".go").click();
        });
        b.setAttribute("aria-pressed", k === key);
      }
      return row.parentNode;
    });
    f.panel.prepend(...rows);
    if (scroll) fig.querySelector(".window").scrollLeft = scroll;
    return f;
  }
  show("fsync");
})();
