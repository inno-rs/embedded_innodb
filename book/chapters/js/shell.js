// The contents list, the links between chapters, and the colours of code.
"use strict";

// The order of the book: the contents, the cover and the links at the end of
// each page are made from this list. A part has a name, the question that it
// answers, and its pages. A page marked "sub" belongs to the chapter before
// it. An entry without a file is a heading.
const PARTS = [
  ["Rows and pages", "How does a row become bytes that are quick to find?", [
    ["page.html", "A page", "16 KiB, and where every byte of it goes"],
    ["page-layout.html", "The page, byte by byte", "A map of a real page, and what a search touches", "sub"],
    ["keys.html", "Normalised keys", "Encode a key once, then compare nothing but bytes"],
    ["key-integers.html", "Integers", "", "sub"],
    ["key-floats.html", "Floats", "", "sub"],
    ["key-text.html", "Text", "", "sub"],
    ["key-bytes.html", "Bytes", "", "sub"],
    ["key-decimals.html", "Decimals", "", "sub"],
    ["key-null.html", "NULL", "", "sub"],
    ["key-combined.html", "Combined keys", "", "sub"],
  ]],
  ["The tree", "How does a search find one page among millions, while others change the tree?", [
    ["tree.html", "The tree", "Pages that point to pages, and what happens when one is full"],
    ["latches.html", "Latch crabbing", "Many threads in one tree, and nobody gets lost", "sub"],
    ["blink.html", "Splits that let others pass", "A tree that stays open while its pages are cut"],
    ["high-key.html", "What the high key is for", "How a search notices that it is on the wrong page", "sub"],
    ["one-latch.html", "One latch at a time", "A split that holds only the page it cuts", "sub"],
    ["shorter-keys.html", "Shorter keys", "What a page can leave out of its keys, and still find every row"],
    ["page-prefixes.html", "Key prefixes", "Find a row in a page with fewer jumps", "sub"],
    ["prefix-format.html", "The prefix format", "The option: a page that keeps part of its keys at hand", "sub"],
    ["low-key.html", "The common beginning", "The option: store once what all keys of a page begin with", "sub"],
    ["short-separators.html", "Short separators", "A few bytes are enough to show the way", "sub"],
    ["four-bytes.html", "Four bytes that differ", "Which part of a key the directory keeps, and why", "sub"],
  ]],
  ["Memory", "Which pages stay in memory, and how does the engine find them there?", [
    ["buffer-pool.html", "The buffer pool", "Which pages stay in memory, and what a big scan does to them"],
    ["victims.html", "Making room", "Which page has to go, and what if nearly all of them have changes", "sub"],
    ["scan-pages.html", "Pages of its own", "A big scan that doesn't push out everybody else's pages", "sub"],
    ["translation.html", "Finding a page", "From a page number to its frame, and five ways to get there"],
    ["hash.html", "Hash table", "What this engine uses unless told otherwise", "sub"],
    ["vmcache.html", "vmcache", "The option: let the processor do it", "sub"],
    ["array.html", "Array translation", "One entry for every page of the file", "sub"],
    ["pointers.html", "Pointer swizzling", "The tree remembers where its pages are", "sub"],
    ["predict.html", "Predictive translation", "Guess the frame, and check afterwards", "sub"],
    ["resize.html", "Growing and shrinking", "Another size for the buffer pool, while the engine runs", "sub"],
    ["ahead.html", "Ahead of a scan", "Two things that can be ready before a scan asks for them"],
    ["scan-story.html", "A scan from start to end", "One large scan, what goes wrong at each stage, and what helps", "sub"],
    ["read-ahead.html", "Reading ahead", "How a scan has its next pages in memory before it needs them", "sub"],
    ["scan-rows.html", "Several rows at once", "How a scan visits a page less often, and what can go wrong", "sub"],
    ["in-memory.html", "When everything is in memory", "A search that tries it without waiting first"],
    ["steps.html", "Steps that never wait", "Stop, let go of everything, wait, and begin again", "sub"],
  ]],
  ["The disk", "How do changes reach the disk safely, and with little waiting?", [
    ["space.html", "Finding room", "How a table's file grows without scattering its pages"],
    ["file-io.html", "To the disk and back", "How the engine reads and writes its files, and who does the waiting"],
    ["uring.html", "The two rings", "io_uring from the inside, and the life of one read", "sub"],
    ["redo.html", "Log first", "Why a commit doesn't wait for the page to be written"],
    ["log-writer.html", "Who writes the log", "The thread that commits, or a task that writes for many", "sub"],
    ["log-room.html", "Room in the log", "Many writers, one ring, and nobody runs over the beginning", "sub"],
    ["waiting.html", "Spin or sleep", "Two ways to wait, and why threads were woken in vain", "sub"],
    ["where-threads-meet.html", "Where threads meet", "Eight threads, eight tables, and still a queue", "sub"],
    ["no-log.html", "Without a redo log", "Faster, as long as nothing goes wrong", "sub"],
    ["insert-buffer.html", "The insert buffer", "Adding to an index without reading its page"],
  ]],
  ["Transactions", "How can many people work on the same rows without getting in each other's way?", [
    ["versions.html", "Old versions", "Reading a row while someone else changes it"],
    ["readers.html", "Readers without a shared lock", "Why 16 threads were slower than 4", "sub"],
    ["undo.html", "Undo logs", "Who needs the old versions, and two ways to keep them in order"],
    ["undo-log.html", "One log per transaction", "What this engine does: undo in the order it was written", "sub"],
    ["rollback-segments.html", "Rollback segments", "Where the logs are kept, and who waits for whom", "sub"],
    ["undo-per-page.html", "Undo pages per data page", "Another design: the past next to the page", "sub"],
    ["undo-compare.html", "Side by side", "The same work on both, counted", "sub"],
    ["locks.html", "Locks", "Locking a row, locking the space before it, and deadlock"],
    ["foreign-keys.html", "Foreign keys", "Every child has a parent, and who makes sure", "sub"],
    ["purge.html", "Purge", "Clearing out versions that nobody can see any more"],
    ["past.html", "Reading the past", "The table as it was at an earlier moment", "sub"],
    ["ddl.html", "Changing tables", "Creating, renaming and dropping, and taking it back"],
  ]],
  ["When things go wrong", "What is left after a crash or an error, and who puts it right?", [
    ["recovery.html", "After the crash", "Redo everything, then undo what never committed"],
    ["failures.html", "When something fails", "What the engine does then, what you are told, and what is left to do"],
    ["cancelled.html", "A call that is given up", "What happens when nobody waits for the answer", "sub"],
  ]],
  ["How we know that it works", "How do you test for bad luck?", [
    ["simulation.html", "Testing by simulation", "Bad luck on purpose, and the same bad luck again"],
    ["sim-threads.html", "Every order of threads", "Shuttle decides who runs next", "sub"],
    ["sim-power.html", "When the power fails", "A disk that forgets what wasn't synced", "sub"],
    ["sim-errors.html", "When the disk says no", "Every operation fails once, each in its turn", "sub"],
  ]],
  ["How fast it is", "What does each of these ideas bring, in numbers?", [
    ["benchmarks.html", "Benchmarks", "What we measure, and why one number says little"],
    ["", "Pages and keys"],
    ["bench-keys.html", "Are normalised keys faster?", "Reads gain a little, and the reasons why it isn't more", "sub"],
    ["bench-formats.html", "Do key prefixes and the new split help?", "One helps when many threads insert, and the other doesn't", "sub"],
    ["", "Memory and scans"],
    ["bench-pools.html", "Which pool is the fastest?", "Three ways to find a page, alone and in the engine", "sub"],
    ["bench-eviction.html", "LRU or clock?", "Better pages, or less waiting", "sub"],
    ["bench-scan.html", "How fast is a scan?", "Count the rows, not the megabytes", "sub"],
    ["bench-resize.html", "What does another pool size cost?", "Growing is free, and shrinking gets in the way", "sub"],
    ["", "Many threads"],
    ["bench-segments.html", "Do more rollback segments help?", "Three times as many updates with eight threads", "sub"],
    ["bench-threads.html", "The thread behind every call", "One wrong explanation, and how it was found", "sub"],
    ["", "Beside the original"],
    ["bench-now.html", "Where does the engine stand now?", "Before and after its work was cut into steps, and beside the original", "sub"],
    ["bench-disk.html", "And when the data is on a disk?", "Reading is faster than before, and writing waits for the disk", "sub"],
    ["bench-original.html", "Is it as fast as the original?", "The same C programs with both: in memory it isn't, and on a disk it depends", "sub"],
    ["insert-cost.html", "What one insert costs", "The way of a row through the engine, part by part", "sub"],
    ["", "After a crash"],
    ["bench-recovery.html", "What does a safer start cost?", "Writing pages again after a crash, to be sure", "sub"],
  ]],
  ["Where to go from here", "Who has written more about all this?", [
    ["further-reading.html", "Further reading", "Books and papers, and the chapters they go with"],
  ]],
];

// The chapters are counted through all parts, and their pages are 5.1, 5.2...
let major = 0, minor = 0;
const PAGES = PARTS.flatMap(([, , pages], part) => pages.map(([href, name, about = "", level = ""]) =>
  ({ href, name, about, level, part, number: !href ? "" : level ? `${major}.${++minor}` : (minor = 0, String(++major)) })));
const CHAPTERS = PAGES.filter(p => p.href);

(() => {
  const here = location.pathname.split("/").pop() || "index.html";
  const i = CHAPTERS.findIndex(p => p.href === here);
  const el = (tag, props = {}, ...kids) => {
    const e = Object.assign(document.createElement(tag), props);
    e.append(...kids);
    return e;
  };
  const cover = document.querySelector(".book");
  if (cover) PARTS.forEach(([name, question], part) => {
    const list = el("ol", { className: "chapters" });
    for (const p of PAGES.filter(p => p.part === part)) {
      if (!p.href) list.append(el("li", { className: "head", textContent: p.name }));
      // Pages that need no description share one line.
      else if (p.level && !p.about) {
        if (list.lastChild.className !== "row") list.append(el("li", { className: "row" }));
        list.lastChild.append(el("a", { href: p.href, textContent: p.name }));
      } else list.append(el("li", { className: p.level }, el("a", { href: p.href }, el("span", { textContent: p.number }),
        el("b", { textContent: p.name }), el("span", { textContent: p.about }))));
    }
    cover.append(el("section", {}, el("h3", { textContent: `Part ${part + 1}: ${name}` }), el("p", { textContent: question }), list));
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

  // The part with this page is listed in full, the others only with their chapters.
  const now = CHAPTERS[i], before = CHAPTERS[i - 1], after = CHAPTERS[i + 1];
  const parts = PARTS.map(([name], part) => {
    const full = part === now.part;
    const items = PAGES.filter(p => p.part === part && (full || p.href && !p.level)).map(p => {
      if (!p.href) return el("li", { className: "head", textContent: p.name });
      const a = el("a", { href: p.href }, el("span", { textContent: p.number }), el("span", { textContent: p.name }));
      if (p === now) a.setAttribute("aria-current", "page");
      return el("li", { className: p.level }, a);
    });
    return el("li", { className: full ? "part here" : "part" }, name, el("ol", {}, ...items));
  });
  const toc = el("details", { className: "toc" },
    el("summary", {}, "Contents ", el("span", { textContent: `Part ${now.part + 1}: ${PARTS[now.part][0]}` })),
    el("nav", {}, el("a", { className: "home", href: "index.html", textContent: "InnoDB, page by page" }),
      el("ol", {}, ...parts), el("a", { className: "home", href: "reference.html", textContent: "Reference" })));
  fit(toc);
  document.querySelector(".layout").prepend(toc);
  // The list may be longer than the window: show where we are in it.
  const current = toc.querySelector("[aria-current]");
  toc.scrollTop = current.offsetTop - toc.offsetTop - toc.clientHeight / 2;

  const turn = el("nav", { className: "turn" });
  turn.setAttribute("aria-label", "Chapters");
  if (before) turn.append(el("a", { href: before.href, textContent: "<- " + before.name, rel: "prev" }));
  // At the end of a part, the link also names the next one.
  turn.append(after
    ? el("a", { className: "next", href: after.href, rel: "next" },
      ...(after.part === now.part ? [] : [el("small", { textContent: `Part ${after.part + 1}: ${PARTS[after.part][0]}` })]),
      after.name + " ", el("span", { textContent: "->" }))
    : el("a", { className: "next", href: "index.html" }, "cover ", el("span", { textContent: "->" })));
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
