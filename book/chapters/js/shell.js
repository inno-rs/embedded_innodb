// The contents list, the links between chapters, and the colours of code.
"use strict";

const CHAPTERS = [
  ["page.html", "A page", "16 KiB, and where every byte of it goes"],
  ["page-layout.html", "The page, byte by byte", "A map of a real page, and what a search touches", "sub"],
  ["page-prefixes.html", "Key prefixes", "A plan: find a row with fewer jumps", "sub"],
  ["prefix-format.html", "The prefix format", "The option: a page that keeps part of its keys at hand", "sub"],
  ["low-key.html", "The common beginning", "Being built: store once what all keys of a page begin with", "sub"],
  ["four-bytes.html", "Four bytes that differ", "Being built: which part of a key the directory should keep", "sub"],
  ["tree.html", "The tree", "Pages that point to pages, and what happens when one is full"],
  ["latches.html", "Latch crabbing", "Many threads in one tree, and nobody gets lost", "sub"],
  ["blink.html", "Splits that let others pass", "", "deep"],
  ["one-latch.html", "One latch at a time", "", "deep"],
  ["high-key.html", "What the high key is for", "", "deep"],
  ["keys.html", "Normalised keys", "Encode a key once, then compare nothing but bytes", "sub"],
  ["key-integers.html", "Integers", "", "deep"],
  ["key-floats.html", "Floats", "", "deep"],
  ["key-text.html", "Text", "", "deep"],
  ["key-bytes.html", "Bytes", "", "deep"],
  ["key-decimals.html", "Decimals", "", "deep"],
  ["key-null.html", "NULL", "", "deep"],
  ["key-combined.html", "Combined keys", "", "deep"],
  ["short-separators.html", "Short separators", "Being built: a few bytes are enough to show the way", "sub"],
  ["space.html", "Finding room", "How a table's file grows without scattering its pages"],
  ["buffer-pool.html", "The buffer pool", "Which pages stay in memory, and what a big scan does to them"],
  ["read-ahead.html", "Reading ahead", "How a scan has its next pages in memory before it needs them", "sub"],
  ["scan-rows.html", "Several rows at once", "How a scan visits a page less often, and what can go wrong", "sub"],
  ["victims.html", "Making room", "Which page has to go, and what if nearly all of them have changes", "sub"],
  ["translation.html", "Finding a page", "From a page number to its frame, and five ways to get there"],
  ["hash.html", "Hash table", "What this engine uses unless told otherwise", "sub"],
  ["vmcache.html", "vmcache", "The option: let the processor do it", "sub"],
  ["array.html", "Array translation", "One entry for every page of the file", "sub"],
  ["pointers.html", "Pointer swizzling", "The tree remembers where its pages are", "sub"],
  ["predict.html", "Predictive translation", "Guess the frame, and check afterwards", "sub"],
  ["resize.html", "Growing and shrinking", "Another size for the buffer pool, while the engine runs", "sub"],
  ["insert-buffer.html", "The insert buffer", "Adding to an index without reading its page"],
  ["redo.html", "Log first", "Why a commit doesn't wait for the page to be written"],
  ["log-room.html", "Room in the log", "Many writers, one ring, and nobody runs over the beginning", "sub"],
  ["no-log.html", "Without a redo log", "Faster, as long as nothing goes wrong", "sub"],
  ["file-io.html", "To the disk and back", "How the engine reads and writes its files, and who does the waiting"],
  ["uring.html", "The two rings", "io_uring from the inside, and the life of one read", "sub"],
  ["versions.html", "Old versions", "Reading a row while someone else changes it"],
  ["readers.html", "Readers without a shared lock", "Why 16 threads were slower than 4", "sub"],
  ["undo-log.html", "One log per transaction", "What this engine does: undo in the order it was written", "sub"],
  ["rollback-segments.html", "Rollback segments", "Where the logs are kept, and who waits for whom", "sub"],
  ["undo-per-page.html", "Undo pages per data page", "Another design: the past next to the page", "sub"],
  ["undo-compare.html", "Side by side", "The same work on both, counted", "sub"],
  ["past.html", "Reading the past", "The table as it was at an earlier moment", "sub"],
  ["locks.html", "Locks", "Locking a row, locking the space before it, and deadlock"],
  ["foreign-keys.html", "Foreign keys", "Every child has a parent, and who makes sure", "sub"],
  ["cancelled.html", "A call that is given up", "What happens when nobody waits for the answer", "sub"],
  ["purge.html", "Purge", "Clearing out versions that nobody can see any more"],
  ["ddl.html", "Changing tables", "Creating, renaming and dropping, and taking it back"],
  ["recovery.html", "After the crash", "Redo everything, then undo what never committed"],
  ["failures.html", "When something fails", "What the engine does then, what you are told, and what is left to do"],
  ["simulation.html", "Testing by simulation", "Bad luck on purpose, and the same bad luck again"],
  ["sim-threads.html", "Every order of threads", "Shuttle decides who runs next", "sub"],
  ["sim-power.html", "When the power fails", "A disk that forgets what wasn't synced", "sub"],
  ["sim-errors.html", "When the disk says no", "Every operation fails once, each in its turn", "sub"],
  ["benchmarks.html", "Benchmarks", "What we measure, and why one number says little"],
  ["bench-keys.html", "Are normalised keys faster?", "Reads gain a little, and the reasons why it isn't more", "sub"],
  ["bench-pools.html", "Which pool is the fastest?", "Three ways to find a page, alone and in the engine", "sub"],
  ["bench-eviction.html", "LRU or clock?", "Better pages, or less waiting", "sub"],
  ["bench-scan.html", "How fast is a scan?", "Count the rows, not the megabytes", "sub"],
  ["bench-formats.html", "Do key prefixes and the new split help?", "One helps when many threads insert, and the other doesn't", "sub"],
  ["bench-segments.html", "Do more rollback segments help?", "Three times as many updates with eight threads", "sub"],
  ["bench-original.html", "Is it as fast as the original?", "The same C program with both, and the answer is no", "sub"],
  ["insert-cost.html", "What one insert costs", "The way of a row through the engine, part by part", "sub"],
  ["bench-recovery.html", "What does a safer start cost?", "Writing pages again after a crash, to be sure", "sub"],
  ["bench-resize.html", "What does another pool size cost?", "Growing is free, and shrinking gets in the way", "sub"],
  ["bench-threads.html", "The thread behind every call", "One wrong explanation, and how it was found", "sub"],
];

// A page marked "sub" belongs to the chapter before it: 5.1, 5.2... One marked
// "deep" belongs to the sub before it: 2.2.1, 2.2.2...
let major = 0, minor = 0, third = 0;
const NUMBERS = CHAPTERS.map(([, , , level]) => {
  if (level === "deep") return `${major}.${minor}.${++third}`;
  third = 0;
  return level ? `${major}.${++minor}` : (minor = 0, String(++major));
});

(() => {
  const here = location.pathname.split("/").pop() || "index.html";
  const i = CHAPTERS.findIndex(c => c[0] === here);
  const el = (tag, props = {}, ...kids) => {
    const e = Object.assign(document.createElement(tag), props);
    e.append(...kids);
    return e;
  };
  const list = document.querySelector(".chapters");
  // On the cover, the third level is one line of links below its page.
  if (list) CHAPTERS.forEach(([href, name, about, sub = ""], n) => {
    if (sub !== "deep") return list.append(el("li", { className: sub }, el("a", { href }, el("span", { textContent: NUMBERS[n] }),
      el("b", { textContent: name }), el("span", { textContent: about }))));
    if (list.lastChild.className !== sub) list.append(el("li", { className: sub }));
    list.lastChild.append(el("a", { href, textContent: name }));
  });
  // The list is always open where there is room for it beside the text.
  const fit = toc => {
    const wide = matchMedia("(min-width: 1080px)");
    const open = () => { toc.open = wide.matches; };
    wide.addEventListener("change", open);
    open();
  };
  // Reference pages come with their own list.
  const own = document.querySelector(".toc");
  if (own) fit(own);
  if (own || i < 0) return;

  // The third level is listed only near its pages.
  let up = i;
  while (CHAPTERS[up][3] === "deep") up--;
  const near = n => { while (CHAPTERS[n][3] === "deep") n--; return n === up; };
  const items = CHAPTERS.map(([href, name, , sub = ""], n) => {
    if (sub === "deep" && !near(n)) return "";
    const a = el("a", { href }, el("span", { textContent: NUMBERS[n] }), el("span", { textContent: name }));
    if (n === i) a.setAttribute("aria-current", "page");
    return el("li", { className: sub }, a);
  });
  const toc = el("details", { className: "toc" }, el("summary", { textContent: "Contents" }),
    el("nav", {}, el("a", { className: "home", href: "index.html", textContent: "InnoDB, page by page" }),
      el("ol", {}, ...items), el("a", { className: "home", href: "reference.html", textContent: "Reference" })));
  fit(toc);
  document.querySelector(".layout").prepend(toc);
  // The list may be longer than the window: show where we are in it.
  const current = toc.querySelector("[aria-current]");
  toc.scrollTop = current.offsetTop - toc.offsetTop - toc.clientHeight / 2;

  const turn = el("nav", { className: "turn" });
  turn.setAttribute("aria-label", "Chapters");
  if (i > 0) turn.append(el("a", { href: CHAPTERS[i - 1][0], textContent: "<- " + CHAPTERS[i - 1][1], rel: "prev" }));
  turn.append(i + 1 < CHAPTERS.length
    ? el("a", { className: "next", href: CHAPTERS[i + 1][0], rel: "next" }, CHAPTERS[i + 1][1] + " ", el("span", { textContent: "->" }))
    : el("a", { className: "next", href: "index.html", textContent: "cover ->" }));
  document.querySelector("main").append(turn);
})();

// Code in the colours of Atom One Dark (css/book.css). A block names its
// language in its class; "text" stays plain. Each rule is a class and what it
// matches; the first one that fits at a place wins.
const LANGUAGES = {
  text: [],
  rust: [
    ["comment", /\/\/.*|\/\*[^]*?\*\//],
    ["string", /b?r?"(?:\\[^]|[^"\\])*"|b?'(?:\\.[^']*|[^'\\])'/],
    ["escape", /'[a-z_]\w*/],                                  // a lifetime
    ["name", /#!?\[[^\]]*\]/],
    ["number", /\b\d[\w.]*\b/],
    ["keyword", /\b(?:as|async|await|break|const|continue|crate|dyn|else|enum|extern|fn|for|if|impl|in|let|loop|match|mod|move|mut|pub|ref|return|static|struct|super|trait|type|unsafe|use|where|while)\b/],
    ["number", /\b(?:true|false|[A-Z][A-Z\d_]+)\b/],
    ["name", /\bself\b/],
    ["escape", /\b[a-z_]\w*!(?!=)/],                           // a macro
    ["type", /\b(?:[A-Z]\w*|[iuf](?:8|16|32|64|128|size)|bool|char|str)\b/],
    ["call", /\b[a-z_]\w*(?=\(|::<)/],
    ["", /\w+/],
  ],
  c: [
    ["comment", /\/\/.*|\/\*[^]*?\*\//],
    ["string", /"(?:\\[^]|[^"\\])*"|'(?:\\.|[^'\\])'|(?<=#include\s*)<[^>]*>/],
    ["keyword", /#\w+|\b(?:break|case|const|continue|default|do|else|enum|for|goto|if|return|sizeof|static|struct|switch|typedef|while)\b/],
    ["number", /\b\d[\w.]*\b|\b[A-Z][A-Z\d_]+\b/],
    ["type", /\b(?:void|char|short|int|long|unsigned|signed|float|double|\w+_t)\b/],
    ["call", /\b[a-z_]\w*(?=\()/],
    ["", /\w+/],
  ],
  sh: [
    ["comment", /(?<![^\s])#.*/],
    ["string", /"(?:\\[^]|[^"\\])*"|'[^']*'/],
    ["name", /\$\w+|\$\{[^}]*\}|\$@|\b[A-Z_]+(?==)/],
    ["number", /(?<=\s)--?[\w-]+/],                            // an option
    ["keyword", /\b(?:if|then|else|fi|for|in|do|done|while|export)\b/],
    ["call", /(?<=^\s*|[|;&]\s*|^\s*(?:[A-Z_]+=\S+\s+)+)[a-z][\w.\/-]*/],
    ["", /[\w.\/-]+/],
  ],
};
for (const code of document.querySelectorAll("pre code")) {
  const rules = LANGUAGES[/language-(\w+)/.exec(code.className)?.[1]];
  if (!rules?.length) continue;
  const any = new RegExp(rules.map(([, r]) => `(${r.source})`).join("|"), "gm");
  const parts = [], src = code.textContent;
  let at = 0;
  for (const m of src.matchAll(any)) {
    const [name] = rules[m.slice(1).findIndex(g => g !== undefined)];
    if (!name) continue;
    parts.push(src.slice(at, m.index), Object.assign(document.createElement("span"), { className: "c-" + name, textContent: m[0] }));
    at = m.index + m[0].length;
  }
  code.replaceChildren(...parts, src.slice(at));
}
