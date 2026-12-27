// "Undo logs": the same undo records in two orders, and who has to visit how
// many piles of them.
"use strict";

{
  // The order in which the records were written: the transaction, and the data page.
  const RECS = [[0, 0], [0, 1], [1, 0], [1, 2], [2, 1], [2, 0], [0, 2], [2, 2]].map(([tx, page], n) => ({ tx, page, n }));
  const NAME = ["A", "B", "C"], X = p => 130 + p * 236;
  const WHO = {
    rollback: { want: r => r.tx === 2, what: "Rollback takes back transaction 3." },
    reader: { want: r => r.page === 0, what: "A reader needs the older versions of the rows on page A." },
    purge: { want: r => r.tx === 0, what: "Purge clears what transaction 1 has left behind." },
  };
  machine("orders", {
    title: "Undo records in two orders",
    alt: "Eight undo records of three transactions, in three piles. The piles are either one for each transaction or one for each data page. The records that the chosen user needs are marked.",
    h: 310,
    setup(m) {
      let by = "tx", who = "rollback";
      const draw = (ms = 900) => {
        const { want, what } = WHO[who], wanted = RECS.filter(want), piles = new Set(wanted.map(r => r[by])).size;
        const seen = [0, 0, 0];
        m.draw([
          [0, 1, 2].map(p => {
            const on = wanted.some(r => r[by] === p);
            return [
              rect("p" + p, X(p) - 108, 44, 216, 214, C.board, { r: 8, stroke: on ? C.yellow : C.edge, sw: on ? 3 : 1.5 }),
              text("t" + p, X(p), 30, by === "tx" ? `transaction ${p + 1}` : `data page ${NAME[p]}`, { size: 14, fill: on ? C.yellow : C.lilac, anchor: "middle" }),
            ];
          }),
          // The newest record is on top.
          [...RECS].reverse().map(r => chip("r" + r.n, X(r[by]), 76 + seen[r[by]]++ * 48, `page ${NAME[r.page]}, by ${r.tx + 1}`, { w: 184, h: 36, size: 14, fill: want(r) ? C.yellow : C.old })),
          text("n", 366, 292, `piles to visit: ${piles}`, { size: 16, anchor: "middle", fill: C.yellow }),
        ], ms);
        m.say(`${what} Its ${wanted.length} records are ${piles === 1 ? "all in one pile" : `spread over ${piles} piles`}.`);
      };
      m.display.setAttribute("aria-live", "polite");
      m.choose(m.group("one pile for each"), [["tx", "transaction"], ["page", "data page"]], by, v => { by = v; draw(); });
      m.choose(m.group("who needs them"), [["rollback", "rollback"], ["reader", "a reader"], ["purge", "purge"]], who, v => { who = v; draw(300); });
      draw(0);
      return () => m.wait(1000);
    },
  });
}
