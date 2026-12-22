"use strict";

// The versions of one row, the readers that need them, and purge.
sim("history", {
  title: "One row, its old versions, and who still needs them",
  alt: "A row's current version in the page, its older versions in undo logs, and readers that each point at the version they see. Purge removes the versions behind the oldest reader.",
  h: 404,
  setup(s) {
    const MAX = 10, READERS = 4, X = i => 24 + i * 92, W = 82, Y = 104, H = 84;
    let next, versions, readers, names, uid;
    // versions[0] is the record in the page. versions[i] is kept in the undo
    // log of the transaction that replaced it, versions[i - 1].trx.
    const reset = () => {
      next = 21; uid = 0; names = 0; readers = [];
      versions = [{ id: uid++, trx: 20, val: 100 }];
    };
    const logs = () => Math.max(0, versions.length - 1);
    // The oldest view's limit, or that of a new view if nobody reads.
    const limit = () => readers.length ? readers[0].low : next;
    const seen = r => versions.findIndex(v => v.trx < r.low);
    const removable = i => i > 0 && versions[i - 1].trx < limit();
    const deadRow = () => versions[0]?.del && versions[0].trx < limit();
    const heldBack = () => {
      const read = new Set(readers.map(seen));
      return versions.filter((_, i) => i > 0 && !removable(i) && !read.has(i)).length;
    };
    // A reader from before the row was inserted stands after the last version.
    const room = () => versions.length < MAX - (readers.some(r => seen(r) < 0) ? 1 : 0);
    const many = (n, one, more = one + "s") => `${n} ${n === 1 ? one : more}`;

    function nodes() {
      const read = new Set(readers.map(seen)), below = new Map();
      return [
        text("hp", X(0), 84, "In the page", { size: 17, fill: C.quiet }),
        logs() > 0 && text("hu", X(1), 84, "In undo logs, newest first", { size: 17, fill: C.quiet }),
        text("len", X(0), 42, logs(), { size: 34, weight: 800, fill: logs() > 5 ? C.dirty : C.paper }),
        text("lent", X(0) + 46, 40, logs() === 1 ? "log in the history list" : "logs in the history list", { size: 18 }),
        text("lim", 936, 40, `Purge may take logs of transactions below ${limit()}`, { size: 17, anchor: "end", fill: C.quiet }),
        !versions.length && rect("gone", X(0), Y, W, H, C.deep, { stroke: C.faint, dash: "5 5" }),
        !versions.length && text("gonet", X(0) + W / 2, Y + 49, "no row", { size: 17, anchor: "middle", fill: C.quiet }),
        versions.map((v, i) => {
          const free = i ? removable(i) : deadRow(), x = X(i), k = "v" + v.id;
          const o = free ? .42 : 1, to = { y: Y + 46 };
          const start = i || v.first ? {} : { from: { x: x, y: Y - 50 } };
          const at = (dx, dy) => start.from ? { from: { x: x + dx, y: Y - 50 + dy } } : {};
          return [
            i > 0 && arrow("r" + v.id, X(i - 1) + W, Y + 42, x, Y + 42, { head: false, sw: 2, stroke: C.quiet, o }),
            rect(k, x, Y, W, H, i ? C.undo : C.paper, { o, to, ...start }),
            text(k + "a", x + 10, Y + 42, v.del ? "deleted" : v.val, { fill: C.ink, size: v.del ? 21 : 30, weight: 800, o, to: { y: Y + 88 }, ...at(10, 42) }),
            text(k + "b", x + 10, Y + 70, `by ${v.trx}`, { fill: C.ink, size: 16, o, to: { y: Y + 116 }, ...at(10, 70) }),
            (free || (i > 0 && !read.has(i))) && text(k + "c", x + W / 2, Y + H + 20, free ? "not needed" : "held back",
              { size: 15, anchor: "middle", weight: free ? 600 : 750, fill: free ? C.quiet : C.lock }),
          ];
        }),
        readers.map(r => {
          const i = seen(r), col = i < 0 ? versions.length : i;
          const k = below.get(col) || 0;
          below.set(col, k + 1);
          const v = versions[i], x = X(col), y = 256 + k * 34;
          return [
            k === 0 && i >= 0 && arrow("a" + r.name, x + W / 2, y - 2, x + W / 2, Y + H + 28),
            box("d" + r.name, x, y, W, 28, r === readers[0] ? C.lock : C.clean,
              !v || v.del ? `${r.name}: no row` : `${r.name} sees ${v.val}`, { size: 14, from: { y: 404 }, to: { y: 404 } }),
          ];
        }),
        readers.length > 0 && text("old", X(0), 392, `${readers[0].name} is the oldest reader`, { size: 16, fill: C.lock }),
      ];
    }
    async function show(message) {
      write.textContent = versions.length ? "Update the row" : "Insert the row again";
      s.draw(nodes(), 650);
      s.say(message);
      await s.wait(500);
    }
    const stuck = () => {
      const n = heldBack();
      return n ? ` ${many(n, "version")} nobody reads ${n === 1 ? "is" : "are"} held back by ${readers[0].name}, the oldest reader.` : "";
    };

    const write = s.button("Update the row", () => {
      const trx = next++;
      if (!versions.length) {
        versions = [{ id: uid++, trx, val: 100 }];
        return show(`Transaction ${trx} inserts the row and commits. An insert has no older version to keep, so the history list doesn't grow.`);
      }
      versions.unshift({ id: uid++, trx, val: versions[0].val + 5 });
      const full = !room() ? " The figure has no room for more. Close a reader and purge." : "";
      return show(`Transaction ${trx} changes the row and commits. The version it replaced goes to the head of the list.${stuck()}${full}`);
    }, { when: () => !versions[0]?.del && room() });
    s.button("Delete the row", () => {
      const trx = next++;
      versions.unshift({ id: uid++, trx, del: true });
      return show(`Transaction ${trx} deletes the row and commits. The record is only marked: it stays in the page, because an older reader may still have to find it.`);
    }, { when: () => versions.length > 0 && !versions[0].del && room() });
    s.button("Open a reader", () => {
      const r = { name: "R" + ++names, low: next };
      readers.push(r);
      const v = versions[seen(r)];
      return show(`${r.name} opens a read view. It ${v && !v.del ? `sees ${v.val}` : "sees no row"}, and nothing from transaction ${next} on will ever be visible to it.`);
    }, { when: () => readers.length < READERS });
    s.button("Close the oldest reader", () => {
      const r = readers.shift(), n = versions.filter((_, i) => removable(i)).length;
      return show(`${r.name} is closed. ${n ? `Purge can now take ${many(n, "version")}.` : "That frees nothing yet."}`);
    }, { when: () => readers.length > 0 });
    s.button("Purge", () => {
      const n = versions.filter((_, i) => removable(i)).length, row = deadRow();
      versions = versions.filter((_, i) => !removable(i));
      if (row) versions = [];
      const by = readers.length ? `Purge works from a copy of ${readers[0].name}'s read view.` : "No reader is open, so purge can take everything that is committed.";
      if (!n && !row) return show(readers.length && logs()
        ? `Purge stops at once. ${readers[0].name} may need every version from here on.${stuck()}`
        : "There is nothing to purge.");
      return show(`${by} It removes ${many(n, "old version")}${row ? " and then the deleted record itself" : ""}.${stuck()}`);
    }, { cls: "hot" });
    s.button("Start again", () => { reset(); versions[0].first = true; return show("One row, one version, nobody reading."); }, { cls: "plain" });

    reset();
    versions = [105, 100].map((val, i) => ({ id: uid++, trx: 21 - i, val, first: true }));
    next = 22;
    s.draw(nodes(), 0);
    s.say("Transaction 21 changed this row from 100 to 105. Nobody is reading, so the old version isn't needed. Open a reader before the next few updates and see what changes.");
  },
});
