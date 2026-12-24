// The split of page 8 as a small machine, for the figure in which the reader
// decides who runs when. Nothing here draws. Every latch is really taken, and
// whoever doesn't get one waits. The rules are those of docs/design/blink-split.md.
"use strict";

const ROOM = 4, FROM = 37;   // rows on a page, and where the new page begins

// What the split does with each click: the latches it takes, in this order, and
// the change. `free`: it lets go of everything.
const PLANS = {
  link: [
    { take: [8, 9], act: "move", say: "Step one begins. The split latches page 8 and moves the upper rows to the new page 9. Nobody can wait for page 9, because nothing leads there." },
    { take: [], act: "cut", say: "Still under the same latch, page 8 gets its new limit, the link to page 9, the row 35, and the flag." },
    { free: true, say: "Step one is over, and the split holds no page. The father doesn't know page 9. Let others run now." },
    { take: [5], say: "Step two. The split has come down from the root again and latches the father." },
    { take: [8], act: "finish", say: "It latches page 8 as well, which has the limit 37 and the flag. The father gets the pointer, and the flag is cleared." },
    { free: true, say: "Done. The split has let go of everything." },
  ],
  pointer: [
    { take: [5], act: "promise", say: "The wrong order. The split begins at the father and adds a pointer to page 9. That page is new and still empty." },
    { free: true, say: "It lets go of the father. The pointer says that rows from 37 on are on page 9. They aren't. Let a search for 37 run now." },
    { take: [8, 9], act: "both", say: "Only now does it latch page 8, move the upper rows and link the two pages." },
    { free: true, say: "Done. The tree looks the same as with the right order. Only those who came by in between know better." },
  ],
};
const STANDS = "Page 8 is full, and an insert of row 35 is about to split it. Nothing is latched yet.";

const newSplit = order => ({
  order, pc: 0, busy: false, wants: null, hold: {}, guests: [], uid: 0, flag: null,
  ptrs: [[1, 7], [30, 8], [50, 11]], truth: [4, 12, 21, 30, 34, 37, 41, 50, 58, 66],
  leaves: { 7: { rows: [4, 12, 21], end: 30, next: 8 }, 8: { rows: [30, 34, 37, 41], end: 50, next: 11 }, 11: { rows: [50, 58, 66], end: null, next: null } },
  right: 0, wrong: 0, said: STANDS,
});

/** Takes a latch, if the others allow it. Nobody overtakes a split that waits. */
function latch(t, who, page, mode) {
  const others = (t.hold[page] || []).filter(h => h.who !== who);
  if (others.some(h => h.mode === "X" || mode === "X") || (who !== "split" && t.wants === page)) return false;
  if (!(t.hold[page] || []).some(h => h.who === who)) (t.hold[page] ||= []).push({ who, mode });
  return true;
}
const letGo = (t, who, page) => {
  for (const p of page ? [page] : Object.keys(t.hold)) {
    t.hold[p] = (t.hold[p] || []).filter(h => h.who !== who);
    if (!t.hold[p].length) delete t.hold[p];
  }
};
const heldBy = (t, who) => Object.keys(t.hold).filter(p => t.hold[p].some(h => h.who === who)).map(Number);
const inOrder = rows => rows.sort((a, b) => a - b);

function change(t, act) {
  const L = t.leaves, upper = () => L[8].rows.filter(r => r >= FROM), lower = () => L[8].rows.filter(r => r < FROM);
  const cut = () => { L[8] = { rows: inOrder([...lower(), 35]), end: FROM, next: 9 }; t.truth = inOrder([...t.truth, 35]); };
  const point = () => { t.ptrs = [[1, 7], [30, 8], [FROM, 9], [50, 11]]; };
  if (act === "move") { L[9] = { rows: upper(), end: L[8].end, next: L[8].next }; L[8] = { ...L[8], rows: lower() }; }
  if (act === "cut") { cut(); t.flag = 8; }
  if (act === "finish") { point(); t.flag = null; }
  if (act === "promise") { L[9] = { rows: [], end: 50, next: 11 }; point(); }
  if (act === "both") { L[9] = { ...L[9], rows: inOrder([...upper(), ...L[9].rows]) }; cut(); }
}

/** One move of the split, after a click. Returns whether anything happened. */
function splitMoves(t) {
  const step = t.busy && PLANS[t.order][t.pc];
  if (!step) return false;
  for (const p of step.take || []) if (!latch(t, "split", p, "X")) {
    const news = t.wants !== p;
    t.wants = p;
    if (news) t.said = `The split wants page ${p}. Somebody is still there, so it waits.`;
    return news;
  }
  t.wants = null;
  if (step.act) change(t, step.act);
  if (step.free) letGo(t, "split");
  t.busy = false; t.pc++; t.said = step.say;
  return true;
}

/** Somebody comes by. kind: "search", "insert", "scan" or "back". */
function arrive(t, kind, key) {
  const g = { id: "g" + t.uid++, kind, at: 0, waits: null, back: kind === "back" };
  g.key = kind === "scan" ? 1 : kind === "back" ? 1e9 : key;
  if (kind === "scan" || kind === "back") { g.seen = []; g.all = [...t.truth]; }
  t.guests.push(g);
  return g;
}

const verdict = (t, g, ok, s) => { t[ok ? "right" : "wrong"]++; g.over = true; g.sad = !ok; t.said = s; };

/** One move of a guest. A backward scan looks for the last key *below* its
 *  limit, so an equal limit doesn't send it to the right. */
function guestMoves(t, g) {
  if (g.over) { letGo(t, g.id); t.guests = t.guests.filter(o => o !== g); return true; }
  const go = (page, why) => {
    const from = g.at;
    if (!latch(t, g.id, page, g.kind === "insert" && page !== 5 ? "X" : "S")) {
      const news = g.waits !== page;
      g.waits = page;
      if (news) t.said = `Page ${page} is latched, so the ${NAMES[g.kind]} waits${from ? `, and keeps page ${from}` : ""}.`;
      return news;
    }
    if (from) letGo(t, g.id, from);
    g.at = page; g.waits = null;
    if (why) t.said = why;
    return true;
  };
  if (!g.at) return go(5);
  if (g.at === 5) {
    const [low, page] = t.ptrs.filter(([k]) => g.back ? k < g.key : k <= g.key).at(-1);
    const moved = go(page);
    if (g.at === page) g.low = low;
    return moved;
  }
  const { rows, end, next } = t.leaves[g.at], page = g.at;
  if (!g.walks && end !== null && (g.back ? g.key > end : g.key >= end)) {
    const moved = go(next, g.back ? `Page ${page} ends at ${end}, but the scan wants everything below ${g.key}. It goes right.` : `Page ${page} ends at ${end}, and ${g.key} isn't below that. So the ${NAMES[g.kind]} goes right.`);
    if (g.at === next) g.low = end;
    return moved;
  }
  if (g.kind === "search") {
    const found = rows.includes(g.key), exists = t.truth.includes(g.key);
    verdict(t, g, found === exists, found ? `The search has found row ${g.key} on page ${page}.` : `The search says that there is no row ${g.key}. That is wrong. It is on page ${Object.keys(t.leaves).find(p => t.leaves[p].rows.includes(g.key))}.`);
  } else if (g.kind === "insert") {
    if (rows.includes(g.key)) verdict(t, g, true, `Row ${g.key} is there already.`);
    else if (rows.length >= ROOM) { g.over = true; t.said = `Page ${page} is full. This insert would have to split it as well, so it gives up here. Try it again after step one.`; }
    else { rows.push(g.key); inOrder(rows); t.truth = inOrder([...t.truth, g.key]); verdict(t, g, true, `Row ${g.key} belongs on page ${page}, and there it is.`); }
  } else if (g.kind === "scan") {
    if (!g.read) { g.seen.push(...rows); g.read = g.walks = true; t.said = `The scan has read page ${page}.`; return true; }
    if (next) { const moved = go(next); if (g.at === next) g.read = false; return moved; }
    ends(t, g);
  } else {
    g.seen.unshift(...rows.filter(r => r < g.key));
    if (g.low === 1) ends(t, g);
    else { letGo(t, g.id); g.at = 0; g.key = g.low; t.said = `The scan has read page ${page}, which begins at ${g.low}. Next it searches from the top for the last row below ${g.low}.`; }
  }
  return true;
}
const NAMES = { search: "search", insert: "insert", scan: "scan", back: "scan" };
function ends(t, g) {
  const lost = g.all.filter(r => !g.seen.includes(r));
  verdict(t, g, !lost.length, lost.length ? `The scan has missed ${lost.join(" and ")}. ${lost.length > 1 ? "They were" : "It was"} there all the time.` : "The scan has read every row, and none of them twice.");
}

/** Everybody makes one move. Returns whether anything happened. */
function tick(t) {
  const first = splitMoves(t);
  return t.guests.slice().map(g => guestMoves(t, g)).some(Boolean) || first;
}
