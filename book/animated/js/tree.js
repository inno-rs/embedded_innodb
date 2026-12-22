"use strict";

// A B+tree with room for four records per page.
sim("grow", {
  title: "Grow a tree",
  middle: true,
  alt: "A B+tree whose pages hold four records. Full pages split, and the root keeps its page number.",
  h: 372,
  setup(s) {
    const CAP = 4, CELL = 22, NW = CAP * CELL + 6, PITCH = 103, LEAVES = 9;
    let root, nextNo, lit;
    const fresh = level => ({ no: nextNo++, level, recs: [], last: null });
    const reset = () => { nextNo = 3; root = fresh(0); nextNo = 4; lit = {}; };
    const leaves = (n = root) => n.level ? n.recs.flatMap(r => leaves(r.kid)) : [n];
    const count = () => leaves().reduce((a, l) => a + l.recs.length, 0);

    function path(key) {
      const p = [root];
      while (p.at(-1).level) {
        const rs = p.at(-1).recs;
        // The leftmost pointer counts as smaller than any key.
        let i = rs.length - 1;
        while (i > 0 && rs[i].key > key) i--;
        p.push(rs[i].kid);
      }
      return p;
    }
    // Index of the first record after `key`. The first pointer of a page
    // is never after it, whatever its key says.
    const nextAt = (node, key) => {
      const i = node.recs.findIndex((r, j) => (j || !node.level) && r.key > key);
      return i < 0 ? node.recs.length : i;
    };
    function put(node, rec) {
      const i = nextAt(node, rec.key);
      node.recs.splice(i, 0, rec);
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
      return { at: rs.length >> 1 };                        // the middle
    }
    function insert(p, rec, log) {
      const node = p.at(-1);
      if (node.recs.length < CAP) return put(node, rec);
      if (node === root) {
        // The root's records move down; the root itself stays put. A copied
        // page has no last insert, so the split that follows is in the middle.
        const kid = fresh(root.level);
        kid.recs = root.recs;
        root.level++;
        root.recs = [{ key: kid.recs[0].key, kid }];
        root.last = root.recs[0].key;
        log.raised = kid.level + 1;
        return insert([root, kid], rec, log);
      }
      const { at, alone, down } = splitAt(node, rec.key);
      const other = fresh(node.level), parent = p.at(-2);
      const low = node.recs.slice(0, at), high = node.recs.slice(at);
      const upper = high.length && rec.key >= high[0].key;
      const [left, right] = down ? [other, node] : [node, other];
      if (down ? low.length : high.length) node.last = null;
      left.recs = low; right.recs = high;
      if (alone) { high.unshift(rec); right.last = rec.key; }
      else put(upper ? right : left, rec);
      if (down) parent.recs.find(r => r.kid === node).kid = other;
      log.splits.push([node.no, other.no]);
      insert(p.slice(0, -1), { key: right.recs[0].key, kid: right }, log);
    }

    function nodes() {
      const ls = leaves(), at = new Map(), out = [];
      const x0 = 480 - (ls.length * PITCH - 9) / 2;
      ls.forEach((l, i) => at.set(l, x0 + i * PITCH));
      const gap = Math.min(118, 250 / root.level);
      const y = n => 40 + (n === root ? 0 : (root.level - n.level) * gap);
      const place = n => {
        if (n.level) {
          const xs = n.recs.map(r => place(r.kid));
          at.set(n, (xs[0] + xs.at(-1)) / 2);
        }
        return at.get(n);
      };
      place(root);
      const show = (n, edge) => { // edge: the first page of its level
        const x = at.get(n), hot = lit.path?.includes(n), top = y(n);
        n.recs.forEach((r, i) => {
          if (r.kid) out.push(arrow("e" + r.kid.no, x + 14 + i * CELL, top + 40, at.get(r.kid) + NW / 2, y(r.kid) - 2,
            { stroke: lit.path?.includes(r.kid) && hot ? C.dirty : C.quiet, sw: lit.path?.includes(r.kid) && hot ? 4 : 1.5, head: false }));
        });
        out.push(
          rect("n" + n.no, x, top, NW, 40, C.paper, { stroke: hot ? C.dirty : C.stage, sw: hot ? 5 : 0, from: { y: top, o: 0 } }),
          text("no" + n.no, n.level ? x + NW + 9 : x, top + (n.level ? 26 : 60), n === root ? `page ${n.no}, the root` : `page ${n.no}`, { size: 15, fill: C.quiet }));
        n.recs.forEach((r, i) => {
          const isNew = r.key === lit.key && !n.level;
          out.push(box(r.kid ? "ptr" + r.kid.no : "row" + r.key, x + 3 + i * CELL, top + 5, CELL - 1, 30,
            isNew ? C.dirty : n.level ? "#cdd3ff" : C.clean, r.kid && edge && !i ? "min" : r.key, { size: r.kid && edge && !i ? 12 : 14, r: 2, from: { y: isNew ? -40 : top - 30, x: x + 3 + i * CELL } }));
          if (r.kid) show(r.kid, edge && !i);
        });
      };
      show(root, true);
      ls.forEach((l, i) => i && out.push(arrow("s" + l.no, at.get(ls[i - 1]) + NW, y(l) + 20, at.get(l), y(l) + 20, { head: false, sw: 2, stroke: C.quiet })));
      const fill = Math.round(100 * count() / (ls.length * CAP));
      out.push(text("stat", 940, 34, `${count()} rows in ${ls.length} leaf page${ls.length > 1 ? "s" : ""}, ${fill}% full`, { size: 18, anchor: "end" }));
      return out;
    }

    async function add(key, quick) {
      const p = path(key), full = p.at(-1).recs.length === CAP, log = { splits: [] };
      lit = { path: p };
      if (!quick) {
        s.draw(nodes(), 250);
        s.say(full ? `Row ${key} belongs in page ${p.at(-1).no}, which is full.` : `Row ${key} belongs in page ${p.at(-1).no}.`);
        await s.wait(full ? 1100 : 500);
      }
      insert(p, { key }, log);
      lit = { key };
      s.draw(nodes(), quick ? 350 : 700);
      if (log.raised) s.say(`${log.raised > 1 ? "The splits reached the root, and it was full too" : "The full page was the root"}, so its records moved down into a new page, which split. The tree is now ${root.level + 1} levels high, and the root is still page ${root.no}.`);
      else if (log.splits.length) s.say(`Page ${log.splits[0][0]} split. Page ${log.splits[0][1]} is new, and the page above got a pointer to it.`);
      else if (!quick) s.say(`Row ${key} fits, so only one page changed.`);
      await s.wait(quick ? 380 : 500);
    }
    const free = () => { let k; do k = 1 + Math.floor(Math.random() * 99); while (leaves().some(l => l.recs.some(r => r.key === k))); return k; };
    const max = () => Math.max(0, ...leaves().flatMap(l => l.recs.map(r => r.key)));
    const room = () => leaves().length < LEAVES;

    s.button("Insert a random key", () => add(free()), { when: room });
    s.button("Insert the next key", () => add(max() + 1), { when: () => room() && max() < 99 });
    async function fillUp(pick, say) {
      reset(); s.draw(nodes()); await s.wait(400);
      while (room()) await add(pick(), true);
      lit = {}; s.draw(nodes()); s.say(say());
    }
    const pct = () => Math.round(100 * count() / (leaves().length * CAP));
    s.button("Fill in key order", () => fillUp(() => max() + 1, () =>
      `In key order, a full page is left as it is and the next row starts a new one. The leaves are ${pct()}% full.`), { cls: "hot" });
    s.button("Fill at random", () => fillUp(free, () =>
      `At random, most splits cut a page in half and leave room on both sides. The leaves are ${pct()}% full, so the same rows would need more pages.`), { cls: "hot" });
    s.button("Look up a key", async () => {
      const all = leaves().flatMap(l => l.recs.map(r => r.key)), key = all[Math.floor(Math.random() * all.length)];
      const p = path(key);
      for (let i = 1; i <= p.length; i++) {
        lit = { path: p.slice(0, i), key: i === p.length ? key : null };
        s.draw(nodes(), 300);
        s.say(i === p.length ? `Key ${key} is in page ${p[i - 1].no}. The search read ${i} page${i > 1 ? "s" : ""}, one for each level.` : `Looking for ${key}: page ${p[i - 1].no} says which page to read next.`);
        await s.wait(900);
      }
    });
    const begin = () => {
      reset();
      [12, 40, 25, 71].forEach(k => insert(path(k), { key: k }, { splits: [] }));
      s.say("One page, and it is full. The next row will split it.");
    };
    s.button("Start again", async () => { begin(); s.draw(nodes()); }, { cls: "plain" });

    begin();
    s.draw(nodes(), 0);
  },
});

// Reading through a secondary index.
(() => {
  const small = (id, x, y, rows, hot, w = 150) => [
    rect(id, x, y, w, rows.length * 28 + 8, C.paper, { stroke: hot >= 0 ? C.dirty : C.stage, sw: hot >= 0 ? 5 : 0 }),
    rows.map((r, i) => [
      rect(`${id}r${i}`, x + 4, y + 4 + i * 28, w - 8, 26, hot === i ? C.dirty : C.clean, { r: 2 }),
      text(`${id}t${i}`, x + 12, y + 23 + i * 28, r, { fill: C.ink, size: 16 }),
    ]),
  ];
  story("secondary", {
    title: "Finding Mira through an index on owner",
    alt: "A lookup in a secondary index finds the primary key, and a second lookup in the clustered index finds the row.",
    h: 380,
    steps: [
      { say: "The table is a tree ordered by id, and its leaves hold whole rows. An index on owner is a second tree.", st: { a: -1, b: -1, c: -1, d: -1 } },
      { say: "To find Mira, the search goes down the owner index first.", st: { a: 1 } },
      { say: "Its leaf doesn't have the row. It has the owner and the row's primary key, 42.", st: { b: 0 } },
      { say: "So there is a second search, for 42, in the table's own tree.", st: { c: 1, hop: 1 } },
      { say: "This leaf has everything: the id, the owner, the balance, and two hidden columns that later chapters depend on.", st: { d: 1 } },
    ],
    draw: s => [
      text("h1", 40, 36, "Index on owner", { size: 20 }),
      text("h2", 520, 36, "The table, ordered by id", { size: 20 }),
      small("a", 130, 60, ["Ada…", "Mira…"], s.a),
      arrow("a0", 170, 128, 110, 220, { stroke: C.quiet, head: false }),
      arrow("a1", 230, 128, 300, 220, { stroke: s.b >= 0 ? C.dirty : C.quiet, sw: s.b >= 0 ? 4 : 2, head: false }),
      small("l", 40, 222, ["Ada, 7", "Ines, 63", "Lena, 12"], -1),
      small("b", 225, 222, ["Mira, 42", "Omar, 19", "Theo, 30"], s.b),
      small("c", 640, 60, ["7…", "30…"], s.c),
      arrow("c0", 680, 128, 600, 220, { stroke: C.quiet, head: false }),
      arrow("c1", 740, 128, 790, 220, { stroke: s.d >= 0 ? C.dirty : C.quiet, sw: s.d >= 0 ? 4 : 2, head: false }),
      small("e", 520, 222, ["7, Ada, 80", "12, Lena, 45", "19, Omar, 100"], -1, 150),
      small("d", 690, 222, ["30, Theo, 60", "42, Mira, 120, trx, roll", "63, Ines, 95"], s.d, 230),
      s.hop && arrow("hop", 382, 238, 632, 106, { stroke: C.dirty, sw: 4, bend: 30 }),
      s.hop && text("hopt", 440, 140, "42", { size: 26, weight: 800, fill: C.dirty }),
    ],
  });
})();
