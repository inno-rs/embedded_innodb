// Chapter 1.1: the page, byte by byte. Everything is read from the real page
// in page-bytes.js.
"use strict";

// -------------------------------------------------- Bytes that can be chosen

/** The case, the buttons above it and the description below it that the two
 *  figures with bytes share. An item is { at, len, name, area, code, value,
 *  say, bytes }. `draw(host, pick)` fills the window, with a button for each
 *  item that has data-i; `items()` lists the items of the moment. */
function inspector(id, { label: name, hint, draw, items, onpick }) {
  const fig = document.getElementById(id);
  fig.classList.add("fig");
  const panel = make("div", { className: "panel" }), view = make("div", { className: "window bytemap" });
  const title = make("b"), where = make("span"), bytes = make("code"), means = make("span"), say = make("p");
  const card = make("div", { className: "bytecard" }, make("div", {}, title, where), make("div", {}, bytes, means), say);
  card.setAttribute("aria-live", "polite");
  view.setAttribute("role", "group");
  view.setAttribute("aria-label", name);
  fig.replaceChildren(panel, make("p", { className: "bytehint", textContent: hint }), make("div", { className: "case" }, view, card));
  const f = { at: 0 };
  const group = title => { const row = make("div"); panel.append(make("div", { className: "group" }, title, row)); return row; };
  f.button = (row, s, onclick) => { const b = make("button", { type: "button", textContent: s, onclick }); row.append(b); return b; };
  f.group = group;
  f.pick = (i, focus) => {
    const list = items();
    f.at = Math.max(0, Math.min(list.length - 1, i));
    const it = list[f.at];
    for (const b of view.querySelectorAll("[data-i]")) {
      const on = +b.dataset.i === f.at;
      b.classList.toggle("on", on);
      if (b.tagName !== "BUTTON" || b.ariaHidden) continue;
      b.setAttribute("aria-pressed", on);
      b.tabIndex = on ? 0 : -1;
      if (on && focus) b.focus();
    }
    // One of the buttons can always be reached with the tab key.
    if (!view.querySelector("button[tabindex='0']")) view.querySelector("button:not([aria-hidden])").tabIndex = 0;
    title.textContent = it.name;
    where.textContent = it.where ?? `${it.len === 1 ? `byte ${it.at.toLocaleString("en")}` : `bytes ${it.at.toLocaleString("en")} to ${(it.at + it.len - 1).toLocaleString("en")}`}, ${it.len === 1 ? "1 byte" : it.len.toLocaleString("en") + " bytes"}${it.code ? ", " + it.code : ""}`;
    bytes.textContent = it.bytes ?? hexes((it.from ?? PAGE).subarray(it.at, it.at + it.len));
    means.textContent = it.value;
    say.textContent = it.say;
    onpick?.(it);
  };
  view.addEventListener("click", e => { const b = e.target.closest("[data-i]"); if (b) f.pick(+b.dataset.i); });
  view.addEventListener("keydown", e => {
    const by = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
    if (!by || !e.target.closest("button")) return;
    e.preventDefault();
    const shown = [...view.querySelectorAll("button[data-i]:not([aria-hidden])")].map(b => +b.dataset.i);
    f.pick(shown[Math.max(0, Math.min(shown.length - 1, shown.indexOf(+e.target.dataset.i) + by))], true);
  });
  // Half as many bytes to a row on a phone.
  const narrow = matchMedia("(max-width: 700px)");
  f.redraw = () => { view.replaceChildren(...draw(narrow.matches ? 8 : 16)); f.pick(f.at); };
  narrow.addEventListener("change", f.redraw);
  return f;
}

/** The bytes from `from` to `to`, `cols` to a row, with one button per item. */
function byteRows(items, from, to, cols, p = PAGE) {
  const box = make("div", { className: "bytes" });
  box.style.setProperty("--cols", cols);
  for (let at = from; at < to; at += cols) box.append(make("span", { className: "off", textContent: at }));
  items.forEach((it, i) => {
    const parts = [];
    for (let at = Math.max(it.at, from); at < Math.min(it.at + it.len, to);) {
      const row = Math.floor((at - from) / cols), end = Math.min(it.at + it.len, to, from + (row + 1) * cols);
      parts.push([at, end, row]);
      at = end;
    }
    // The name is on the longest part, and only that one is a stop.
    const main = parts.reduce((a, b) => b[1] - b[0] > a[1] - a[0] ? b : a, parts[0]);
    for (const part of parts) {
      const [at, end, row] = part, b = make("button", { type: "button", className: "byte " + it.area }, make("span", { textContent: part === main ? it.short ?? it.name : "" }),
        make("span", { className: "hx" }, ...[...p.subarray(at, end)].map(x => make("i", { textContent: hex2(x) }))));
      b.dataset.i = i;
      b.tabIndex = -1;
      if (part !== main) b.ariaHidden = "true"; else b.setAttribute("aria-label", it.name);
      b.style.gridArea = `${row + 1} / ${at - from - row * cols + 2} / auto / span ${end - at}`;
      box.append(b);
    }
  });
  return box;
}
const caption = (s, more = "") => make("p", { className: "bytecap" }, make("span", { textContent: s }), make("span", { textContent: more }));

// ---------------------------------------------------- The whole page: `map`

{
  const n = (at, len) => num(at, len).toLocaleString("en"), page = (at, what) => num(at, 4) === 0xFFFFFFFF ? `none: there is no ${what} page` : `page ${num(at, 4)}`;
  const seg = at => `space ${num(at, 4)}, page ${num(at + 4, 4)}, byte ${num(at + 8)}`;
  const field = (area, at, len, short, name, code, value, say, to) => ({ area, at, len, short, name, code, value, say, to });
  const items = [
    field("fil", 0, 4, "checksum", "checksum", "FIL_PAGE_SPACE_OR_CHKSUM", "a number made from the bytes of the page", "It is worked out from nearly all other bytes just before the page is written. If it doesn't fit when the page is read again, the disk has changed something."),
    field("fil", 4, 4, "page number", "page number", "FIL_PAGE_OFFSET", page(4), "The page's own number in its file. This is page 3, so it starts at byte 3 x 16,384 of the file. A page that says something else has ended up in the wrong place."),
    field("fil", 8, 4, "previous", "previous page", "FIL_PAGE_PREV", page(8, "previous"), "The left neighbour on the same level of the tree. This tree is only one page large, so there is none."),
    field("fil", 12, 4, "next", "next page", "FIL_PAGE_NEXT", page(12, "next"), "The right neighbour. A scan goes from page to page along these numbers."),
    field("fil", 16, 8, "log position", "log position", "FIL_PAGE_LSN", n(16, 8), "Where the log was when the page was last changed. Recovery compares it with the log and skips what the page already has."),
    field("fil", 24, 2, "type", "page type", "FIL_PAGE_TYPE", `${num(24)}: an index page`, "What the page is used for. There are other numbers for undo pages, for pages of long values, and for the maps of free space."),
    field("fil", 26, 8, "flushed up to", "flushed up to", "FIL_PAGE_FILE_FLUSH_LSN", "0: not used here", "Only the very first page of the database uses it, to note the log position of a clean shutdown."),
    field("fil", 34, 4, "tablespace", "tablespace", "FIL_PAGE_SPACE_ID", `space ${num(34, 4)}`, "The number of the file the page belongs to. Together with the page number it is the page's full name."),
    field("idx", 38, 2, "slots", "directory slots", "PAGE_N_DIR_SLOTS", n(38), "How many slots the directory has. A search starts by reading this."),
    field("idx", 40, 2, "heap top", "top of the heap", "PAGE_HEAP_TOP", `byte ${n(40)}`, "Where the free space begins. The next row goes here, unless the place of a deleted one is large enough.", "free"),
    field("idx", 42, 2, "heap count", "records in the heap", "PAGE_N_HEAP", `${num(42) & 0x7FFF}, in the compact format`, "All records there are: 300 rows, 4 deleted ones, infimum and supremum. The first bit isn't part of the number. It says that the records are in the compact format."),
    field("idx", 44, 2, "free list", "first deleted record", "PAGE_FREE", `the record at byte ${n(44)}`, "Deleted records whose space can be used again. Each one points to the next, and this is where the list begins.", num(44)),
    field("idx", 46, 2, "garbage", "bytes in deleted records", "PAGE_GARBAGE", `${num(46)} bytes`, "How much space the deleted records take together. If a new row doesn't fit, this tells whether tidying up the page would help."),
    field("idx", 48, 2, "last insert", "last insert", "PAGE_LAST_INSERT", "0: none", "The record that was inserted last. A delete sets it back to 0, and that is what happened here."),
    field("idx", 50, 2, "direction", "direction", "PAGE_DIRECTION", `${num(50)}: none`, "Whether rows have lately arrived to the left or to the right of each other. A page that is filled in key order is split near the end, so that it stays full."),
    field("idx", 52, 2, "in a row", "inserts in that direction", "PAGE_N_DIRECTION", n(52), "How many inserts in a row went in the same direction."),
    field("idx", 54, 2, "rows", "rows", "PAGE_N_RECS", n(54), "The rows on the page, without the deleted ones and without infimum and supremum."),
    field("idx", 56, 8, "newest transaction", "newest transaction", "PAGE_MAX_TRX_ID", "0: not used here", "In a secondary index, the newest transaction that has changed the page. There the records have no transaction id of their own. In the tree of a table, like this one, they do."),
    field("idx", 64, 2, "level", "level in the tree", "PAGE_LEVEL", `${num(64)}: a leaf`, "Leaves are level 0. The pages above them count up, so the root has the highest number."),
    field("idx", 66, 8, "index number", "index number", "PAGE_INDEX_ID", n(66, 8), "Which index the page belongs to."),
    field("seg", 74, 10, "leaf segment", "leaf segment", "PAGE_BTR_SEG_LEAF", seg(74), "Only used in the root. It says where to find the list of all pages that were set aside for the leaves of this tree."),
    field("seg", 84, 10, "inner segment", "inner segment", "PAGE_BTR_SEG_TOP", seg(84), "The same for the pages above the leaves. In every page that isn't the root, these 20 bytes are unused."),
    field("sys", 94, 13, "infimum", "infimum", "", "5 bytes of header, then the text infimum", "A record that is smaller than every key. The first row in key order comes after it."),
    field("sys", 107, 13, "supremum", "supremum", "", "5 bytes of header, then the text supremum", "A record that is larger than every key. The last row links to it, so a search never runs off the end."),
  ];
  const live = new Map(ROWS.map((r, pos) => [r.at, pos]));
  const heap = ROWS.slice(1, -1).map(r => ({ ...r }));
  for (let at = num(44); at; at = num(at - 2) ? nextOf(at) : 0) heap.push({ ...rowAt(at), gone: true });
  for (const r of heap.sort((a, b) => a.start - b.start)) {
    const pos = live.get(r.at), next = ROWS[pos + 1], name = x => x.name ?? `row ${x.id}`;
    items.push({
      area: r.gone ? "gone" : "rec", at: r.start, len: r.end - r.start, origin: r.at, short: `row ${r.id}`, name: r.gone ? "a deleted record" : `row ${r.id}`, code: "",
      value: `${r.gone ? "was row " + r.id : `id ${r.id}`}, ${r.owner ?? "no owner"}, balance ${r.balance}`,
      say: r.gone ? "Its row was deleted, and purge has taken it out of the key order. The bytes stay as they are until a new row takes the space."
        : `The record's own position is byte ${r.at.toLocaleString("en")}, where the key begins, and its header is in front of that. The next record in key order is ${name(next)}${next.name ? "" : `, at byte ${next.at.toLocaleString("en")}`}.${r.owned ? ` A directory slot points to this record, because it is the last of a group of ${r.owned}.` : ""}`,
      to: r.gone ? null : next.at,
    });
  }
  const FREE_END = slotAt(SLOTS - 1);
  items.push({ area: "free", at: HEAP_TOP, len: FREE_END - HEAP_TOP, name: "free space", code: "", value: "all zeros", bytes: "00 00 00 ...", say: "New records are taken from the top of it and new directory slots from the bottom. When the two would meet, the page is full." });
  for (let s = SLOTS - 1; s >= 0; s--) {
    const r = ROWS[SLOT_POS[s]];
    items.push({ area: "dir", at: slotAt(s), len: 2, short: `slot ${s}`, name: `directory slot ${s}`, code: "", to: r.at, value: `byte ${r.at.toLocaleString("en")}: ${r.name ?? "row " + r.id}`,
      say: `The slot is only a position in this page. ${s === 0 ? "Slot 0 is the last one in the page and always leads to infimum." : s === SLOTS - 1 ? "The highest slot always leads to supremum." : `The record there says that its group has ${r.owned} members.`} The slots are in key order, counted from the end of the page.` });
  }
  items.push(
    field("fil", 16376, 4, "old checksum", "old checksum", "FIL_PAGE_END_LSN_OLD_CHKSUM", "a second number made from the page", "A second checksum with an older formula. It is still written, because InnoDB 1.0.6 checks both."),
    field("fil", 16380, 4, "log position, end", "log position, second half", "FIL_PAGE_END_LSN_OLD_CHKSUM + 4", n(16380, 4), "The lower half of the log position in the file header. If the two differ, only part of the page reached the disk."));

  // The page to scale: 32 rows of 512 bytes.
  const NS = "http://www.w3.org/2000/svg", PER = 512, H = 10;
  const find = at => items.findIndex(it => at >= it.at && at < it.at + it.len);
  function whole() {
    const svg = document.createElementNS(NS, "svg");
    svg.setAttribute("viewBox", `0 0 ${PER} ${16384 / PER * H}`);
    svg.setAttribute("preserveAspectRatio", "none");
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", "The whole page to scale. The headers are a thin strip at the top. The records fill the page down to a little more than half, free space follows, and the directory and the trailer are at the very end.");
    items.forEach((it, i) => {
      let d = "";
      for (let at = it.at; at < it.at + it.len;) {
        const row = Math.floor(at / PER), end = Math.min(it.at + it.len, (row + 1) * PER), x = at - row * PER;
        d += `M${x} ${row * H + .8}h${end - at - (it.area === "rec" || it.area === "gone" ? 1.6 : 0)}v${H - 1.6}H${x}Z`;
        at = end;
      }
      const p = document.createElementNS(NS, "path");
      p.setAttribute("d", d);
      p.setAttribute("class", "byte " + it.area);
      p.dataset.i = i;
      svg.append(p);
    });
    const offs = make("div", { className: "scale" }, ...[0, 4096, 8192, 12288].map(x => make("span", { textContent: x.toLocaleString("en") })));
    return make("div", { className: "whole" }, offs, svg);
  }
  const f = inspector("map", {
    label: "An index page of 16,384 bytes", hint: "Select anything: tap it, or use the arrow keys.",
    items: () => items,
    draw: cols => [
      caption("the whole page, to scale", "512 bytes to a row"), whole(),
      caption("the first 128 bytes", `${cols} to a row`), byteRows(items, 0, 128, cols),
      caption("the last 64 bytes", "the directory, from right to left"), byteRows(items, 16320, 16384, cols),
      make("p", { className: "bytelegend" }, ...[["fil", "file header and trailer"], ["idx", "page header"], ["seg", "segments"], ["sys", "infimum and supremum"], ["rec", "rows"], ["gone", "deleted"], ["free", "free"], ["dir", "directory"]].map(([c, s]) =>
        make("span", {}, make("i", { className: "byte " + c }), s))),
    ],
    // What the chosen thing points to.
    onpick(it) {
      const to = it.to === "free" ? items.find(x => x.area === "free") : it.to ? items.find(x => x.origin === it.to) ?? items.find(x => x.area === "sys" && it.to > x.at && it.to < x.at + x.len) : null;
      document.querySelectorAll("#map .to").forEach(e => e.classList.remove("to"));
      if (to) document.querySelectorAll(`#map [data-i="${items.indexOf(to)}"]`).forEach(e => e.classList.add("to"));
    },
  });
  const jump = f.group("go to");
  for (const [s, at] of [["file header", 0], ["page header", 38], ["segments", 74], ["infimum", 94], ["rows", 120], ["free space", HEAP_TOP], ["directory", 16374], ["trailer", 16376]])
    f.button(jump, s, () => f.pick(find(at)));
  const step = f.group("one by one");
  f.button(step, "<-", () => f.pick(f.at - 1)).setAttribute("aria-label", "Previous part of the page");
  f.button(step, "->", () => f.pick(f.at + 1)).setAttribute("aria-label", "Next part of the page");
  f.at = find(40);
  f.redraw();
}

// ---------------------------------------------------------- One row: `record`

{
  const row = ROWS.find(r => r.id === 42), bare = ROWS.find(r => r.id === 88);
  // An entry of the index on owner in the same file, from byte 167 of page 4.
  const entry = new Uint8Array(16384);
  entry.set([0x01, 0x07, 0x07, 0x00, 0x28, 0xFF, 0xD1, 0x01, 0x4D, 0x69, 0x72, 0x61, 0x20, 0x01, 0x80, 0x00, 0x00, 0x13, 0x01], 167);

  const bits = (p, at) => [...p.subarray(at, at + 5)].map(b => b.toString(2).padStart(8, "0")).join("");
  /** The five bytes in front of every record, and what is in their bits. */
  function header(p, at) {
    const b = bits(p, at - 5), info = b.slice(0, 4), next = num(at - 2, 2, p), to = (at + next) % 16384;
    const part = (from, n, name, value, say) => ({ bit: from, n, name, where: `${n} bits of the header`, bytes: b.slice(from, from + n), value, say, area: "idx", at: -1, len: 0 });
    return [
      { area: "idx", at: at - 5, len: 5, name: "header", value: "opened up below, bit by bit", say: "Every record in the compact format has these five bytes. They are in front of the record's position, so that the key can begin exactly there.", from: p },
      part(0, 4, "flags", info === "0000" ? "none is set" : info, "Two of the four are in use. 0010 marks a deleted record that purge hasn't removed yet. 0001 marks the first record of a level above the leaves, which counts as smaller than every key."),
      part(4, 4, "group", `${parseInt(b.slice(4, 8), 2)}`, parseInt(b.slice(4, 8), 2) ? "A directory slot points here. This is how many records its group has, counting this one." : "How many records the group has. It is 0, because no directory slot points here. Only the last record of a group has a number."),
      part(8, 13, "arrival number", `${parseInt(b.slice(8, 21), 2)}`, "The record's number in the heap. Infimum is 0 and supremum is 1, so the first row gets 2. The lock system uses it to say which row is locked."),
      part(21, 3, "kind", `${parseInt(b.slice(21, 24), 2)}: a record in a leaf`, "0 is a record in a leaf, 1 a record that points to a page further down, 2 is infimum and 3 is supremum."),
      part(24, 16, "next", `${next > 32767 ? next - 65536 : "+" + next}: the next record is at byte ${to.toLocaleString("en")}`, "The next record in key order, as a distance from this one. It may lie further up or further down in the page, and past the end the count goes on from the beginning."),
    ];
  }
  const it = (p, area, at, len, name, value, say) => ({ area, at, len, name, value, say, from: p, short: name.startsWith("length") ? "len" : name === "NULL bits" ? "NULL" : name === "restore" ? "lost" : name });
  const VIEWS = [
    ["a row", PAGE, row.start, row.end, () => [
      it(PAGE, "seg", row.at - 7, 1, "length of owner", "4 bytes", "One entry for each column whose length varies, here only the owner. If there are more, they are stored backwards, from the header towards the front."),
      it(PAGE, "sys", row.at - 6, 1, "NULL bits", "nothing is NULL", "One bit for each column that may be NULL. Only the owner may be. A value that is NULL takes no other space."),
      ...header(PAGE, row.at),
      it(PAGE, "key", row.at, 4, "id", "42, as a normalised key", "The key. The first bit of the number is flipped, so 42 is 80 00 00 2A. Other types of key need more work, but the result can always be compared byte by byte."),
      it(PAGE, "rec", row.at + 4, 6, "transaction", `transaction ${num(row.at + 4, 6)}`, "The transaction that wrote this version of the row. A reader looks at it to decide whether it may see the row."),
      it(PAGE, "rec", row.at + 10, 7, "roll pointer", `an insert, with its undo record on page ${num(row.at + 11, 4)} at byte ${num(row.at + 15)}`, "Where to find the undo record with the version before this one. The first bit says that the row was inserted, so there is no older version."),
      it(PAGE, "rec", row.at + 17, 4, "owner", "Mira", "The other columns are stored as they are, because nobody compares them."),
      it(PAGE, "rec", row.at + 21, 4, "balance", `${row.balance}`, "Four bytes, always. A column with a fixed length needs no entry in front of the record."),
    ]],
    ["a row without an owner", PAGE, bare.start, bare.end, () => [
      it(PAGE, "sys", bare.at - 6, 1, "NULL bits", "the owner is NULL", "The bit for the owner is set. So there is no entry for its length and no value further on, and the whole record is 5 bytes shorter than the one for Mira."),
      ...header(PAGE, bare.at),
      it(PAGE, "key", bare.at, 4, "id", "88, as a normalised key", "The key is where the record's position points to, in every record."),
      it(PAGE, "rec", bare.at + 4, 6, "transaction", `transaction ${num(bare.at + 4, 6)}`, "The transaction that wrote this version of the row."),
      it(PAGE, "rec", bare.at + 10, 7, "roll pointer", `an insert, with its undo record on page ${num(bare.at + 11, 4)} at byte ${num(bare.at + 15)}`, "Where to find the undo record. It is on the same page as the one for row 42, because both rows came with the same transaction."),
      it(PAGE, "rec", bare.at + 17, 4, "balance", `${bare.balance}`, "The balance follows the roll pointer directly, because there is no owner in between."),
    ]],
    ["an entry of an index", entry, 167, 186, () => [
      it(entry, "seg", 167, 1, "length of restore", "1 byte", "The lengths are stored backwards, so the one of the last field comes first."),
      it(entry, "seg", 168, 1, "length of owner", "7 bytes", "The owner is a normalised key here, and longer than the name itself. There are no NULL bits, because a NULL is part of the key."),
      ...header(entry, 174),
      it(entry, "key", 174, 7, "owner", "'Mira ', as a normalised key", "01 says that it isn't NULL, then come the letters, and 20 01 is the end mark. The space at the end of the name isn't here, because it doesn't count in the order."),
      it(entry, "key", 181, 4, "id", "19", "The key of the row. An entry has no other columns. With the id, the row itself can be found in the tree of the table."),
      it(entry, "end", 185, 1, "restore", "1 space was dropped", "What the normalised key has lost: the number of spaces at the end. It is never compared. If nothing was lost, the field is empty, and integers never lose anything. That is why the two rows of the table have no such field."),
    ]],
  ];
  let view = 0, items = VIEWS[0][4]();
  function bitRow(p, at) {
    const all = bits(p, at - 5), box = make("div", { className: "bits" });
    items.forEach((x, i) => {
      if (x.bit === undefined) return;
      const b = make("button", { type: "button", className: "byte " + x.area }, make("span", { textContent: x.name === "arrival number" ? "arrival no." : x.name }), make("span", { className: "hx" }, ...[...all.slice(x.bit, x.bit + x.n)].map(c => make("i", { textContent: c }))));
      b.dataset.i = i;
      b.style.gridColumn = `span ${x.n}`;
      b.setAttribute("aria-label", x.name);
      box.append(b);
    });
    return box;
  }
  const f = inspector("record", {
    label: "One record", hint: "Select a field to see what it is for.",
    items: () => items,
    draw: cols => {
      const [, p, from, to] = VIEWS[view], at = items.find(x => x.area === "key").at;
      return [
        caption(view === 2 ? "an entry of the index on owner, 19 bytes" : `row ${view ? 88 : 42}, ${to - from} bytes`, `the record's position is byte ${at}`), byteRows(items, from, to, cols, p),
        caption("the 5 bytes of the header", "40 bits"), bitRow(p, at),
      ];
    },
  });
  const pick = f.group("look at"), buttons = VIEWS.map(([name], i) => f.button(pick, name, () => show(i)));
  function show(i) {
    view = i;
    items = VIEWS[i][4]();
    buttons.forEach((b, j) => b.setAttribute("aria-pressed", j === i));
    f.at = items.findIndex(x => i === 0 ? x.area === "key" : i === 1 ? x.name === "NULL bits" : x.name === "restore");
    f.redraw();
  }
  show(0);
}

// ----------------------------------------------- A few slots, up close: `slots`

{
  const FIRST = 10, FOCUS = 12, X = at => 20 + at / HEAP_TOP * 692, group = ROWS.slice(SLOT_POS[FOCUS - 1], SLOT_POS[FOCUS] + 1);
  const last = group.at(-1), before = group[0];
  story("slots", {
    title: "Four slots and their records",
    alt: "Four neighbouring directory slots with their bytes. Arrows lead from them to records that lie far apart in the heap. The records of one group are linked in key order.",
    h: 438,
    steps: [
      { say: `Four neighbouring slots of the directory. It begins at the end of the page, so slot ${FIRST} is on the right and slot ${FIRST + 3} on the left. Each has two bytes.`, st: { n: 0 } },
      { say: `Slot ${FOCUS} says ${hexes(PAGE.subarray(slotAt(FOCUS), slotAt(FOCUS) + 2))}. That is the number ${last.at}, and at byte ${last.at} of the page the key of row ${last.id} begins. The slot doesn't contain the key itself.`, st: { n: 1 } },
      { say: "The other three lead to rows as well. The slots are beside each other, but their rows are thousands of bytes apart, because each row lies where there was room when it arrived.", st: { n: 4 } },
      { say: `Row ${last.id} is the last of its group. Its header says that the group has ${last.owned} members. The others are the rows between the one of slot ${FOCUS - 1} and this one.`, st: { group: true } },
      { say: `To see them, one has to start at row ${before.id} and follow the links in the headers. Each step goes to another part of the page.`, st: { walk: true } },
    ],
    draw(s) {
      const SX = n => 120 + (FIRST + 3 - n) * 164, HY = 218, KY = 356;
      return [
        label("ls", 14, 28, "in the directory"),
        [13, 12, 11, 10].map(n => {
          const at = slotAt(n), hot = s.n === 1 ? n === FOCUS : s.group && n === FOCUS;
          return [
            rect("s" + n, SX(n) - 76, 42, 152, 58, C.board, { r: 6, stroke: hot ? C.yellow : C.edge, sw: hot ? 3 : 1 }),
            label("sn" + n, SX(n) - 66, 61, `slot ${n}`), label("sa" + n, SX(n) + 66, 61, `byte ${at}`, { anchor: "end" }),
            text("sh" + n, SX(n), 88, s.n ? `${hexes(PAGE.subarray(at, at + 2))} = ${num(at)}` : hexes(PAGE.subarray(at, at + 2)), { size: 16, anchor: "middle", fill: hot ? C.yellow : C.light }),
          ];
        }),
        !s.group && label("lh", 14, HY + 68, `the heap, from byte 0 on the left to byte ${HEAP_TOP.toLocaleString("en")} on the right`),
        rect("heap", 14, HY - 16, 704, 32, C.slot, { r: 4 }),
        ROWS.slice(1, -1).map(r => rect("h" + r.id, X(r.start), HY - 12, 1.5, 24, C.board, { r: 0 })),
        [10, 11, 12, 13].map(n => {
          const r = ROWS[SLOT_POS[n]], hot = s.n === 1 || s.group ? n === FOCUS : true, show = s.n > 1 || s.n === 1 && n === FOCUS;
          return show && [
            arrow("a" + n, SX(n), 102, X(r.at), HY - 20, { stroke: n === FOCUS ? C.yellow : C.lilac, sw: n === FOCUS ? 2.5 : 1.5, o: hot ? 1 : .35, from: { x2: SX(n), y2: 102, o: 1 } }),
            rect("m" + n, X(r.start) - 1, HY - 16, 5, 32, n === FOCUS ? C.yellow : C.lilac, { r: 1 }),
            !s.group && label("mn" + n, X(r.at) + 1, HY + 34, `row ${r.id}`, { size: 13, anchor: "middle", fill: n === FOCUS ? C.yellow : C.light }),
          ];
        }),
        s.group && [
          label("lk", 366, KY + 56, "the group in key order", { anchor: "middle" }),
          group.map((r, i) => {
            const x = 54 + i * 104, own = i === group.length - 1;
            return [
              s.walk && rect("g" + r.id, X(r.start) - 1, HY - 16, 5, 32, own ? C.yellow : C.lilac, { r: 1 }),
              line("t" + r.id, X(r.at) + 1, HY + 18, x, KY - 18, { stroke: own ? C.yellow : i ? C.lilac : C.faint, sw: 1.2, o: s.walk ? .9 : 0 }),
              i > 0 && arrow("k" + r.id, x - 64, KY, x - 41, KY, { stroke: s.walk ? C.yellow : C.faint, delay: s.walk ? i * 200 : 0 }),
              chip("c" + r.id, x, KY, r.id, { w: 78, h: 32, size: 16, fill: i === 0 ? C.board : own ? C.yellow : C.sheet, ink: i === 0 ? C.light : C.ink }),
              label("cb" + r.id, x, KY + 36, `byte ${r.at}`, { anchor: "middle" }),
            ];
          }),
          label("w0", 54, KY + 56, `slot ${FOCUS - 1}`, { anchor: "middle" }), label("w1", 54 + (group.length - 1) * 104, KY + 56, `group of ${last.owned}`, { anchor: "middle", fill: C.yellow }),
        ],
      ];
    },
  });
}

// ---------------------------------------- A search, and what it touches: `search`

{
  const WANT = 179, keyOf = r => [...PAGE.subarray(r.at, r.at + 4)], key = keyOf(ROWS.find(r => r.id === WANT));
  const { seen, pos } = halveAndWalk(ROWS.map(r => r.name ? null : keyOf(r)), key), halves = seen.filter(c => c.slot !== null).length;
  // The lines of 64 bytes that each step reads. The comparison looks at the
  // flags in the header, 5 bytes before the key, and at the key. A step in the
  // group has read the link in front of the last record that wasn't larger.
  const lines = [[38, 42, slotAt(0), slotAt(SLOTS - 1)]];
  let from = null;
  for (const c of seen) {
    const at = ROWS[c.pos].at;
    if (c.slot !== null) { lines.push([slotAt(c.slot), at - 5, at + 3]); if (c.order >= 0) from = at; }
    else { lines.push([from - 2, at - 5, at + 3]); if (c.order >= 0) from = at; }
  }
  const done = lines.map(l => new Set(l.map(at => Math.floor(at / LINE))));
  const upTo = i => new Set(done.slice(0, i + 1).flatMap(s => [...s]));
  const all = upTo(done.length - 1).size, dir = [...upTo(done.length - 1)].filter(l => l * LINE + LINE > slotAt(SLOTS - 1)).length;
  const count = n => ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"][n] ?? n;
  const say = seen.map((c, i) => {
    const r = ROWS[c.pos], slot = c.slot !== null;
    if (slot) return `${i ? "Halve again" : "The search begins in the middle"}. Slot ${c.slot} leads to byte ${r.at.toLocaleString("en")}, to row ${r.id}. ${c.order < 0 ? `${WANT} is smaller, so the slots after it are out.` : `${WANT} isn't smaller, so the slots before it are out.`}${c.up - c.low === 1 ? ` Only the group between slots ${c.low} and ${c.up} is left.` : ""}`;
    if (c.order === 0) return `Row ${r.id} is the one.${i + 1 < seen.length ? " This kind of search wants the last record that isn't larger, so it looks at one more." : i && seen[i - 1].order > 0 ? " It is the last of its group, so the search is over." : ""}`;
    return c.order > 0 ? `${i === halves ? "Now the search follows the links from record to record. The first one is" : "Next is"} row ${r.id}, at byte ${r.at.toLocaleString("en")}. ${WANT} is larger, so the search goes on.` : `Row ${r.id} is larger, so the search is over. Row ${ROWS[pos].id} was the one.`;
  });
  story("search", {
    title: `Where a search for row ${WANT} goes`,
    alt: "On the left the page as 256 squares of 64 bytes each. On the right the directory. With each step of the search a slot is read, and one or two squares somewhere in the heap light up.",
    h: 420,
    steps: [
      { say: `The page as 256 squares of 64 bytes, from the top left to the bottom right. We look for row ${WANT}. The page header says that there are ${SLOTS} slots, so the search is about slots 0 to ${SLOTS - 1}.`, st: { i: 0 } },
      ...say.map((s, i) => ({ say: s, st: { i: i + 1 } })),
      { say: `${count(seen.length)[0].toUpperCase() + count(seen.length).slice(1)} records were compared, and nearly every one was in a square of its own. A processor fetches memory in pieces of 64 bytes, so this search needs ${all} of them. Only ${count(dir)} belong to the directory.`, st: { i: seen.length + 1 } },
    ],
    draw({ i }) {
      const k = Math.min(i, seen.length), end = i > seen.length, touched = upTo(k), now = end ? new Set() : done[k], c = k && !end ? seen[k - 1] : null;
      const left = [...seen.slice(0, k)].reverse().find(x => x.slot !== null) ?? { low: 0, up: SLOTS - 1 };
      const DX = n => 372 + n * 6.2, rec = c && ROWS[c.pos];
      const boxes = (id, y, bytes, other) => [...bytes].map((b, j) => {
        const at = other ? [...bytes].findIndex((x, q) => x !== other[q]) : -1, hot = j === at;
        return chip(id + j, 530 + j * 44, y, hex2(b), { w: 40, h: 34, size: 17, fill: hot ? C.yellow : other && (at < 0 || j < at) ? C.lilac : other ? C.board : C.sheet, ink: other && at >= 0 && j > at ? C.dim : C.ink });
      });
      return [
        label("lp", 14, 24, "the page, 64 bytes to a square"),
        Array.from({ length: 256 }, (_, l) => {
          const at = l * LINE, area = at < 120 ? C.held : at + LINE > slotAt(SLOTS - 1) ? C.held : at < HEAP_TOP ? C.board : C.slot;
          return rect("l" + l, 14 + l % 16 * 20.5, 36 + Math.floor(l / 16) * 20.5, 18.5, 18.5, now.has(l) ? C.yellow : touched.has(l) ? C.lilac : area, { r: 3, delay: now.has(l) ? 200 : 0 });
        }),
        label("lb", 14, 384, "header"), label("lb2", 340, 384, "directory", { anchor: "end" }),
        label("ld", 372, 24, "the slots that are left"),
        Array.from({ length: SLOTS }, (_, n) => rect("d" + n, DX(n), 36, 4.6, 26, c?.slot === n ? C.yellow : n >= left.low && n <= left.up ? C.violet : C.slot, { r: 1 })),
        label("dl0", 372, 80, `slot ${left.low}`), label("dl1", 718, 80, `slot ${left.up}`, { anchor: "end" }),
        label("kw", 372, 128, "looking for"), text("kw.v", 372, 150, `row ${WANT}`, { size: 17 }), boxes("k", 142, key),
        rec && [
          label("rw", 372, 188, c.slot === null ? "in the group" : `slot ${c.slot}`), text("rw.v", 372, 210, `row ${rec.id}`, { size: 17 }), boxes("r", 202, keyOf(rec), key),
          text("res", 718, 246, c.order === 0 ? "equal" : `${WANT} is ${c.order > 0 ? "larger" : "smaller"}`, { size: 14, anchor: "end", fill: C.yellow }),
        ],
        meter("m1", 372, 290, "records compared", k, { size: 32, alert: end }), meter("m2", 560, 290, "squares touched", touched.size, { size: 32, alert: end }),
        i > 0 && [
          label("w1.t", 372, 358, `${Math.min(k, halves)} by halving the directory`),
          k > halves && label("w2.t", 372, 378, `${k - halves} by walking through the group`),
        ],
      ];
    },
  });
}
