// Chapter 2: a tree that grows, and a lookup through a second tree.
"use strict";

/** Parts that are there at once instead of fading in. */
const solid = n => Array.isArray(n) ? n.map(solid) : n && { ...n, from: { ...n.from, o: 1 }, ...(n.kids && { kids: solid(n.kids) }) };

machine("grow", {
  title: "A tree that grows",
  middle: true,
  alt: "Keys roll down from the root to a leaf. A full page is cut in two and the page above gets another pointer. The root always stays page 3.",
  h: 442,
  setup(m) {
    const CAP = 4, LEAVES = 9, W = 70, H = 99, ROW = 19, PITCH = 79, MID = 366, TOP = 24;
    let root, nextNo, uid = 0, order = "random";
    let queue = [], read = 0;
    let look = {};               // what the next drawing points at
    let orphan = null;           // a new page that no pointer leads to yet
    const best = {};             // how full the leaves were, by order
    const seat = new Map();      // where each page was drawn last

    // ---- The tree
    const fresh = level => ({ no: nextNo++, level, recs: [], last: null });
    const kids = n => n.recs.flatMap(r => orphan?.left === r.kid ? [r.kid, orphan.rec.kid] : [r.kid]);
    const leaves = (n = root) => n.level ? kids(n).flatMap(k => leaves(k)) : [n];
    const count = () => leaves().reduce((a, l) => a + l.recs.length, 0);
    const full = () => count() / (leaves().length * CAP);

    // Index of the pointer to follow. The leftmost one counts as smaller
    // than any key.
    const follow = (n, key) => {
      let i = n.recs.length - 1;
      while (i > 0 && n.recs[i].key > key) i--;
      return i;
    };
    function path(key) {
      const p = [root];
      while (p.at(-1).level) p.push(p.at(-1).recs[follow(p.at(-1), key)].kid);
      return p;
    }
    // Index of the first record after `key`. The first pointer of a page
    // is never after it, whatever its key says.
    const nextAt = (node, key) => {
      const i = node.recs.findIndex((r, j) => (j || !node.level) && r.key > key);
      return i < 0 ? node.recs.length : i;
    };
    function put(node, rec) {
      node.recs.splice(nextAt(node, rec.key), 0, rec);
      node.last = rec.key;
    }
    // Where to split, as btr_page_split_and_insert decides: the index of
    // the first record of the upper half. `alone`: the new record starts
    // the upper half. `down`: the new page takes the lower half.
    function splitAt(node, key) {
      const rs = node.recs, after = nextAt(node, key), prev = after - 1;
      if (prev >= 0 && rs[prev].key === node.last)          // rising keys
        return after >= rs.length - 1 ? { at: after, alone: true } : { at: after + 1 };
      if (after < rs.length && rs[after].key === node.last) // falling keys
        return { at: prev > 0 ? prev : after, down: true };
      return { at: rs.length >> 1, middle: true };
    }
    // `tell` shows each stage of the work before the next one starts.
    async function insert(p, rec, tell) {
      const node = p.at(-1);
      if (node.recs.length < CAP) {
        put(node, rec);
        orphan = null;
        return tell("put", { node, rec });
      }
      if (node === root) {
        // The root's records move down; the root itself stays put. A copied
        // page has no last insert, so the split that follows is in the middle.
        await tell("full", { node, rec });
        const kid = fresh(root.level);
        kid.recs = root.recs;
        root.level++;
        root.recs = [{ id: ++uid, key: kid.recs[0].key, kid }];
        root.last = root.recs[0].key;
        await tell("raise", { node: kid, rec, from: root });
        return insert([root, kid], rec, tell);
      }
      const cut = splitAt(node, rec.key), { at, alone, down } = cut;
      if (p[0] !== root || p.length > 2 || root.recs.length > 1) await tell("full", { node, rec });
      await tell("cut", { node, rec, cut });
      const other = fresh(node.level), parent = p.at(-2);
      const low = node.recs.slice(0, at), high = node.recs.slice(at);
      const upper = high.length && rec.key >= high[0].key;
      const [left, right] = down ? [other, node] : [node, other];
      if (down ? low.length : high.length) node.last = null;
      left.recs = low; right.recs = high;
      if (alone) { high.unshift(rec); right.last = rec.key; }
      else put(upper ? right : left, rec);
      if (down) parent.recs.find(r => r.kid === node).kid = other;
      const ptr = { id: ++uid, key: right.recs[0].key, kid: right };
      orphan = { left, rec: ptr };
      await tell("split", { node, other, rec, cut });
      return insert(p.slice(0, -1), ptr, tell);
    }
    // Whether the drawing has room for this key: nine leaves, three levels.
    function fits(key) {
      const p = path(key), isFull = p.map(n => n.recs.length === CAP);
      if (!isFull.at(-1)) return true;
      return leaves().length < LEAVES && !(root.level === 2 && isFull.every(Boolean));
    }

    // ---- The keys that arrive
    function nextKey() {
      const used = new Set([...leaves().flatMap(l => l.recs), ...queue].map(r => r.key));
      if (order === "order") return Math.max(0, ...used) + 1;
      let k;
      do k = 1 + Math.floor(Math.random() * 99); while (used.has(k));
      return k;
    }
    const refill = () => { while (queue.length < 5) queue.push({ id: ++uid, key: nextKey() }); };

    // ---- The drawing
    const top = n => TOP + (root.level - n.level) * (root.level > 1 ? 151 : 190);
    const slot = (n, i) => top(n) + 19 + i * ROW + ROW / 2;
    function draw(dur) {
      const was = new Map(seat), ls = leaves(), out = { lines: [], under: [], pages: [], rows: [] };
      seat.clear();
      ls.forEach((l, i) => seat.set(l, MID + (i - (ls.length - 1) / 2) * PITCH));
      const place = n => {
        if (n.level) {
          const xs = kids(n).map(place);
          seat.set(n, n === root ? MID : (xs[0] + xs.at(-1)) / 2);
        }
        return seat.get(n);
      };
      place(root);
      const key = (r, x, y, fill, o) => chip("k" + r.id, x, y, o?.s ?? r.key, { w: 60, h: 17, size: 13, fill, ink: fill === C.edge ? C.light : C.ink, ...o });
      const page = (n, edge) => {      // edge: the first page of its level
        const x = seat.get(n), y = top(n), hot = look.path?.includes(n), cut = look.cut?.node === n && look.cut.at;
        const src = look.born?.page === n && look.born.from, x0 = was.get(src || n) ?? x;
        // A new page slides out from under the one it comes from.
        const parts = [
          sheet("n" + n.no, x, y + H / 2, { w: W, h: H, lit: hot, state: look.born?.page === n ? "new" : "clean",
            from: src ? { x: x0, y: look.born.y } : { y: y + H / 2 - 30 } }),
          text("no" + n.no, x - 29, y + 14, "page " + n.no, { size: 12, fill: C.ink, from: { x: x0 - 29, y: src ? look.born.y - H / 2 + 14 : y - 16 } }),
          Array.from({ length: CAP }, (_, i) => i >= n.recs.length && rect(`e${n.no}.${i}`, x - 30, slot(n, i) - 8.5, 60, 17, look.born?.page === n ? C.amber : "#e6dafa", { r: 4, from: { x: x0 - 30, ...(src && { y: look.born.y - H / 2 + 19 + i * ROW + 1 }) } })),
        ];
        if (src) out.under.push(solid(parts)); else out.pages.push(parts);
        n.recs.forEach((r, i) => {
          const on = look.key === r.id || look.on?.has(r.id);
          if (r.kid) {
            out.lines.push(line("l" + r.id, x - 24 + i * 16, y + H, seat.get(r.kid), top(r.kid), { stroke: on ? C.yellow : C.faint, sw: on ? 4 : 2 }));
            page(r.kid, edge && !i);
          }
          out.rows.push(key(r, x, slot(n, i) + (cut !== false && i >= cut ? 4 : 0), on ? C.yellow : r.kid ? C.edge : C.lilac, {
            s: r.kid && edge && !i ? "min" : r.key,
            from: r.kid ? { x: seat.get(r.kid), y: top(r.kid) } : { y: y - 20 },
          }));
        });
        if (cut !== false && cut < n.recs.length)
          out.rows.push(shape("tear", x, y + 20 + cut * ROW, "M-37 0L-30 5L-22 -3L-14 5L-6 -3L2 5L10 -3L18 5L26 -3L37 3", null, { stroke: C.well, sw: 5 }));
      };
      page(root, true);
      if (orphan) {
        // The pointer to a new page waits on top of it.
        const k = orphan.rec.kid;
        page(k);
        out.rows.push(key(orphan.rec, seat.get(k), top(k) - 12, C.yellow, { from: { x: was.get(look.born?.from) ?? seat.get(k), y: top(k) + 20 } }));
      }
      ls.slice(1).forEach((l, i) => out.lines.push(line("s" + l.no, seat.get(ls[i]) + 35, top(l) + 60, seat.get(l) - 35, top(l) + 60, { stroke: C.faint })));
      const { carry, lens: eye } = look;
      const by = c => c.i === undefined ? [seat.get(c.node), top(c.node) - 12] : [seat.get(c.node) + (seat.get(c.node) > 650 ? -42 : 42), slot(c.node, c.i)];
      const bar = (id, y, name) => {
        const live = id === order, v = live ? full() : best[id] ?? 0;
        return [
          label("b" + id, 440, y + 12, name, { fill: live ? C.light : C.dim }),
          rect("t" + id, 516, y, 156, 15, C.slot, { r: 3 }),
          rect("f" + id, 516, y, 156 * v, 15, live ? C.yellow : C.lilac, { r: 3 }),
          label("v" + id, 718, y + 12, v ? Math.round(100 * v) + "%" : "", { anchor: "end", fill: live ? C.yellow : C.light }),
        ];
      };
      m.draw([
        label("ql", 14, 28, "next rows"),
        rect("chute", 14, 38, 290, 36, C.slot, { r: 6 }),
        meter("mr", 440, 28, "rows", count(), { size: 22 }),
        meter("ml", 516, 28, "leaves", ls.length, { size: 22 }),
        meter("mp", 620, 28, "pages read", read, { size: 22, alert: !!eye }),
        label("bl", 440, 84, "how full the leaves are"),
        bar("order", 94, "in order"), bar("random", 116, "at random"),
        note("rn", 214, 108, "the root", MID - 37, 88, { anchor: "end", drop: -5 }),
        out.lines, out.under, out.pages, out.rows,
        queue.map((q, i) => key(q, 276 - i * 56, 56, C.lilac, { w: 46, h: 24, from: { x: 40, y: 56 } })),
        carry && key(carry, ...by(carry), C.yellow, {}),
        eye && lens("eye", ...by(eye), "", { fill: C.yellow, from: { x: MID, y: -20 } }),
      ], dur);
    }

    // ---- What the machine does
    async function tell(what, { node, other, rec, cut, from }) {
      const no = node.no, who = rec.kid ? "The pointer" : `Row ${rec.key}`;
      const carry = rec.kid ? null : { ...rec, node };
      if (what === "full") {
        look = { path: [node], carry };
        m.say(node === root ? `Page ${no} is full, and it is the root.` : rec.kid ? `Page ${no} above is full as well, so it has to split too.` : `Row ${rec.key} belongs in page ${no}, but page ${no} is full.`);
        draw(400); await m.wait(1500);
      } else if (what === "raise") {
        look = { path: [root], carry, born: { page: node, from, y: TOP + H / 2 } };
        m.say(`The root keeps its place. Everything it holds slides down into a new page, page ${no}.`);
        draw(1000); await m.wait(2300);
      } else if (what === "cut") {
        if (cut.at === node.recs.length) return;
        look = { path: [node], carry, cut: { node, at: cut.at } };
        m.say(cut.middle ? `Page ${no} is cut in the middle.` : `The last insert was right beside it, so page ${no} is cut there.`);
        draw(350); await m.wait(900);
      } else if (what === "split") {
        look = { key: rec.id, born: { page: other, from: node, y: top(node) + H / 2 } };
        m.say(cut.at === CAP ? `${who} comes right after the last insert, so page ${no} stays whole. A new page, ${other.no}, starts with it.`
          : `Part of it slides out into a new page, ${other.no}. Now both have room.`);
        draw(1000); await m.wait(1900);
      } else {
        look = { key: rec.id, path: rec.kid && [node] };
        if (rec.kid) m.say(`A pointer to page ${rec.kid.no} goes into page ${no} above.`);
        draw(700); await m.wait(rec.kid ? 1500 : 650);
      }
    }
    async function add(rec) {
      const p = path(rec.key), on = new Set();
      m.say(p.length > 1 ? `Row ${rec.key} rolls down from the root to page ${p.at(-1).no}.` : `Row ${rec.key} goes into page ${p[0].no}, the only page there is.`);
      for (const n of p.slice(0, -1)) {
        const i = follow(n, rec.key);
        on.add(n.recs[i].id);
        look = { carry: { ...rec, node: n, i }, on };
        draw(420); await m.wait(470);
      }
      await insert(p, rec, tell);
      look = {};
    }
    async function step() {
      if (fits(queue[0].key)) {
        queue.push({ id: ++uid, key: nextKey() });
        return add(queue.shift());
      }
      best[order] = full();
      look = {}; draw(400);
      const pct = Math.round(100 * full());
      m.say(order === "order" ? `The drawing is full. In order, almost every page was left whole: ${count()} rows, and the leaves are ${pct}% full.`
        : `The drawing is full. At random, pages are cut in half and only partly filled again: ${count()} rows, and the leaves are ${pct}% full.`);
      await m.wait(6000);
      reset(); await m.wait(1200);
    }
    async function find() {
      const all = leaves().flatMap(l => l.recs), r = all[Math.floor(Math.random() * all.length)];
      const on = new Set(), p = path(r.key);
      read = 0;
      for (const n of p) {
        const i = n.level ? follow(n, r.key) : n.recs.indexOf(r);
        read++; on.add(n.recs[i].id);
        look = { lens: { node: n, i }, on, path: [n] };
        m.say(n.level ? `Looking for ${r.key}. Page ${n.no} says to go on in page ${n.recs[i].kid.no}.`
          : `Here is ${r.key}, in page ${n.no}. It took ${read} page${read > 1 ? "s, one for each level" : ""}.`);
        draw(700); await m.wait(n.level ? 1500 : 2600);
      }
      look = {}; draw(400);
    }

    function reset() {
      nextNo = 3; root = fresh(0); orphan = null; look = {}; queue = []; read = 0; seat.clear();
      for (let i = 0; i < 3; i++) put(root, { id: ++uid, key: nextKey() });
      refill();
      draw(600);
      m.say("One page with room for four rows. It is a leaf and the root at the same time.");
    }
    // With reduced motion the machine waits to be asked, so ask it.
    const again = () => { m.restart(reset); if (calm.matches) m.jobs.push(async () => { while (fits(queue[0].key)) await step(); await step(); }); };

    m.choose(m.group("keys arrive"), [["order", "in order"], ["random", "at random"]], order, v => { order = v; again(); });
    const row = m.group("the tree");
    m.button(row, "find a key", find, "go");
    m.instant(row, "start again", again);
    m.speed();
    reset();
    return step;
  },
});

machine("secondary", {
  title: "One lookup, two trees",
  middle: true,
  alt: "On the left an index on owner, on the right the table ordered by id. A lens goes down the index, picks up an id, and goes down the table with it.",
  h: 344,
  setup(m) {
    const PEOPLE = [["Ada", 7, 80], ["Ines", 63, 95], ["Lena", 12, 45], ["Mira", 42, 120], ["Omar", 19, 100], ["Theo", 30, 60]];
    const byId = [...PEOPLE].sort((a, b) => a[1] - b[1]);
    const ROOT = 62, LEAF = 218, R = 24;
    // Two trees of three pages each.
    const T = {
      owner: { x: 142, leaf: i => 82 + i * 120, w: 110, rows: PEOPLE, seps: ["min", "Mira"], heads: [["owner", 10], ["id", 72]], cols: r => [[r[0], 8], [r[1], 70]] },
      id: { x: 536, leaf: i => 442 + i * 188, w: 178, rows: byId, seps: ["min", "30"], heads: [["id", 10], ["owner", 48], ["balance", 104]], cols: r => [[r[1], 8], [r[0], 46], [r[2], 102]] },
    };
    let by = "owner", look = {}, read = 0, turn = 0;

    function tree(name) {
      const t = T[name], at = look.tree === name ? look : {};
      return [
        [0, 1].map(i => line(`${name}l${i}`, t.x - 16 + i * 32, ROOT + 74, t.leaf(i), LEAF,
          { stroke: at.leaf === i ? C.yellow : C.faint, sw: at.leaf === i ? 4 : 2 })),
        sheet(name + "r", t.x, ROOT + 37, { w: 92, h: 74, lit: at.level === 0 }),
        t.seps.map((s, i) => chip(`${name}s${i}`, t.x, ROOT + 26 + i * R, s, { w: 76, h: 20, size: 14, fill: at.leaf === i ? C.yellow : C.edge, ink: at.leaf === i ? C.ink : C.light })),
        [0, 1].map(i => {
          const x = t.leaf(i), left = x - t.w / 2;
          return [
            sheet(`${name}p${i}`, x, LEAF + 50, { w: t.w, h: 100, lit: at.level === 1 && at.leaf === i }),
            t.heads.map(([s, dx], c) => text(`${name}h${i}${c}`, left + dx, LEAF + 16, s, { size: 12, fill: C.ink })),
            t.rows.slice(i * 3, i * 3 + 3).map((r, j) => {
              const on = at.level === 1 && look.who === r;
              return [
                rect(`${name}b${i}${j}`, left + 5, LEAF + 23 + j * R, t.w - 10, 20, on ? C.yellow : C.lilac),
                t.cols(r).map(([s, dx], c) => text(`${name}t${i}${j}${c}`, left + dx + 3, LEAF + 38 + j * R, s, { size: 14, fill: C.ink })),
              ];
            }),
          ];
        }),
      ];
    }
    function draw(dur) {
      const t = T[look.tree];
      let at = null;
      if (t) {
        const j = t.rows.indexOf(look.who) % 3;
        at = look.level ? [t.leaf(look.leaf) + t.w / 2 - (look.tree === "id" ? 21 : -2), LEAF + 33 + j * R] : [t.x + 48, ROOT + 26 + look.leaf * R];
      }
      const hop = look.tree === "id" && look.level === 0 && by === "owner";
      m.draw([
        label("t1", 27, 32, "index on owner", { size: 14, fill: by === "owner" ? C.light : C.dim }),
        label("t2", 353, 32, "the table, ordered by id", { size: 14, fill: C.light }),
        meter("mp", 718, 32, "pages read", read, { anchor: "end", alert: read > 0 }),
        tree("owner"), tree("id"),
        look.id && chip("id", ...(look.tree === "owner" ? [at[0] - 22, at[1] - 34] : [at[0] + 38, at[1]]), look.who[1], {
          w: 38, h: 26, size: 16, from: { x: at[0] - 30, y: at[1] }, ...(hop && { via: [330, 20] }) }),
        at && lens("eye", ...at, "", { fill: C.yellow, from: { x: t.x + 48, y: 10 }, ...(hop && { via: [330, 60] }) }),
      ], dur);
    }

    async function visit(tree, level, who, say, id, ms = 1900) {
      const leaf = Math.floor(T[tree].rows.indexOf(who) / 3);
      read++;
      look = { tree, level, who, leaf, id };
      m.say(say);
      draw(tree === "id" && !level ? 1300 : 800);
      await m.wait(ms);
    }
    async function step() {
      const who = PEOPLE[(turn += 5) % 6 ^ 1], [name, id] = who;
      read = 0; look = {}; draw(300); await m.wait(500);
      if (by === "owner") {
        await visit("owner", 0, who, `Find the row of ${name}. The search goes down the index on owner first.`);
        await visit("owner", 1, who, `The leaf has the name, but not the row. It only has the row's id, ${id}.`);
        look.id = true; draw(500); await m.wait(900);
        await visit("id", 0, who, `So the search starts over with ${id}, at the root of the table.`, true, 2300);
        await visit("id", 1, who, `Here is the whole row. It took ${read + 1} pages, because it took two trees.`, false, 3200);
      } else {
        await visit("id", 0, who, `Find row ${id}. The table itself is ordered by id, so one tree is enough.`);
        await visit("id", 1, who, `Here is the whole row, after ${read + 1} pages.`, false, 2800);
      }
    }
    m.choose(m.group("search by"), [["owner", "owner"], ["id", "id"]], by, v => {
      by = v;
      m.restart(() => { look = {}; read = 0; draw(300); });
      if (calm.matches) m.jobs.push(step);
    });
    m.button(m.group("lookup"), "find another", step, "go");
    m.speed();
    m.say("Six rows, kept in a table ordered by id. The index on owner is a second, smaller tree.");
    draw(0);
    return step;
  },
});
