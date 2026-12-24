// The contents list and the links between chapters.
"use strict";

const CHAPTERS = [
  ["page.html", "A page", "16 KiB, and where every byte of it goes"],
  ["page-layout.html", "The page, byte by byte", "A map of a real page, and what a search touches", "sub"],
  ["page-prefixes.html", "Key prefixes", "A plan: find a row with fewer jumps", "sub"],
  ["tree.html", "The tree", "Pages that point to pages, and what happens when one is full"],
  ["latches.html", "Latch crabbing", "Many threads in one tree, and nobody gets lost", "sub"],
  ["keys.html", "Normalised keys", "Encode a key once, then compare nothing but bytes", "sub"],
  ["key-integers.html", "Integers", "", "deep"],
  ["key-floats.html", "Floats", "", "deep"],
  ["key-text.html", "Text", "", "deep"],
  ["key-bytes.html", "Bytes", "", "deep"],
  ["key-decimals.html", "Decimals", "", "deep"],
  ["key-null.html", "NULL", "", "deep"],
  ["key-combined.html", "Combined keys", "", "deep"],
  ["space.html", "Finding room", "How a table's file grows without scattering its pages"],
  ["buffer-pool.html", "The buffer pool", "Which pages stay in memory, and what a big scan does to them"],
  ["translation.html", "Finding a page", "From a page number to its frame, and five ways to get there"],
  ["hash.html", "Hash table", "What this engine uses unless told otherwise", "sub"],
  ["vmcache.html", "vmcache", "The option: let the processor do it", "sub"],
  ["array.html", "Array translation", "One entry for every page of the file", "sub"],
  ["pointers.html", "Pointer swizzling", "The tree remembers where its pages are", "sub"],
  ["predict.html", "Predictive translation", "Guess the frame, and check afterwards", "sub"],
  ["redo.html", "Log first", "Why a commit doesn't wait for the page to be written"],
  ["versions.html", "Old versions", "Reading a row while someone else changes it"],
  ["undo-log.html", "One log per transaction", "What this engine does: undo in the order it was written", "sub"],
  ["undo-per-page.html", "Undo pages per data page", "Another design: the past next to the page", "sub"],
  ["undo-compare.html", "Side by side", "The same work on both, counted", "sub"],
  ["past.html", "Reading the past", "The table as it was at an earlier moment", "sub"],
  ["locks.html", "Locks", "Locking a row, locking the space before it, and deadlock"],
  ["purge.html", "Purge", "Clearing out versions that nobody can see any more"],
  ["recovery.html", "After the crash", "Redo everything, then undo what never committed"],
  ["simulation.html", "Testing by simulation", "Bad luck on purpose, and the same bad luck again"],
  ["sim-threads.html", "Every order of threads", "Shuttle decides who runs next", "sub"],
  ["sim-power.html", "When the power fails", "A disk that forgets what wasn't synced", "sub"],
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
