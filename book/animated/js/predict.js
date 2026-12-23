// Chapter 5.5: predictive translation. A page's favourite frame is its number
// modulo 8. A page that is used again may change places to get there.
"use strict";

machine("guess", {
  title: "Reading before knowing",
  alt: "Eight frames with pages. For each request, one bar shows the search in the hash table and another the reading of the page. With a right guess both run at the same time.",
  h: 452,
  setup(m) {
    const LEN = 8, SEEN = 20, BUSY = [3, 8, 13, 18, 22], X = f => 60 + f * 87.4, FY = 352, T0 = 154, UNIT = 210;
    let guess = true, frames, tick, past, look, n;

    function reset() {
      frames = [8, 25, 18, 13, 36, 3, 22, 31].map((page, i) => ({ page, used: i })); tick = 8;
      past = []; look = {}; n = 0; draw(0);
      m.say("Eight frames, and a favourite for each page: the remainder after dividing by 8. Pages 8, 18 and 22 are in theirs. Pages 13 and 3 aren't.");
    }
    const mean = () => past.length ? (past.reduce((a, p) => a + p.t, 0) / past.length).toFixed(1) : "-";
    function draw(dur) {
      const { page, fav, at, stage, right } = look, parallel = guess && right !== undefined;
      const bar = (id, y, x, len, s, on, fill = C.violet) => on && [
        rect(id, x, y, len, 30, fill, { r: 4, from: { w: 0, o: 1 }, dur: 650, ease: "linear" }),
        text(id + ".t", x + 10, y + 20, s, { size: 13, fill: fill === C.yellow ? C.ink : C.light, delay: 200 }),
      ];
      const k = "." + n;
      m.draw([
        page && chip("ask" + k, 66, 40, `page ${page}`, { w: 96, h: 36, size: 17, from: { x: -40, o: 1 } }),
        page && guess && text("fav", 130, 46, `${page} mod 8 = ${fav}`, { size: 16 }),
        meter("mg", 392, 22, "right guesses", guess && past.length ? `${Math.round(100 * past.filter(p => p.right).length / past.length)}%` : "-", { size: 32 }),
        meter("mt", 560, 22, "average time", mean(), { size: 32, alert: past.length > 0 && +mean() > 1.7 }),
        rect("lanes", 14, 92, 704, 122, C.slot, { r: 8 }),
        label("l1", 28, 124, "hash table"), label("l2", 28, 180, "page"), label("lt", 704, 206, "time", { anchor: "end" }),
        [1, 2].map(i => line("tick" + i, T0 + i * UNIT, 98, T0 + i * UNIT, 208, { stroke: C.faint, sw: 1, dash: "3 6" })),
        bar("h" + k, 104, T0, UNIT - 6, "searching", stage >= 1),
        parallel && bar("g" + k, 160, T0, UNIT - 6, right ? "reading page " + page : "reading the wrong frame", stage >= 1, right ? C.yellow : C.faint),
        (!parallel || !right) && bar("r" + k, 160, T0 + UNIT, UNIT - 6, "reading page " + page, stage >= 2, C.yellow),
        parallel && stage === 1 && line("arrow" + k, T0 + UNIT / 2, 194, X(fav), 296, { stroke: right ? C.yellow : C.faint, sw: 3, head: true }),
        label("lf", 14, 286, "frames"),
        memory("ram", 14, 298, 704, 112),
        frames.map((_, f) => [
          label("fn" + f, X(f), 316, f, { anchor: "middle", size: 14, fill: guess && page && f === fav ? C.yellow : C.lilac }),
        ]),
        frames.map((f, i) => f.page !== null && sheet("p" + f.page, X(i), FY + 6, { w: 58, h: 62, main: f.page, size: 22,
          lit: stage >= 1 && i === at && (stage >= 2 || right), o: BUSY.includes(f.page) || f.page === page ? 1 : .55, state: "clean", via: look.swap?.includes(i) ? [(X(look.swap[0]) + X(look.swap[1])) / 2, FY - 70] : null, from: { y: 490 }, to: { y: 490 } })),
        label("lb", 14, 440, "bright: pages in constant use. dim: the others."),
      ], dur);
    }
    async function step() {
      n++; tick++;
      let page;
      do page = Math.random() < .85 ? BUSY[Math.floor(Math.random() * BUSY.length)] : 1 + Math.floor(Math.random() * 40); while (page === look.last);
      const fav = page % LEN;
      let at = frames.findIndex(f => f.page === page);
      if (at < 0) {
        // Not in memory: this lookup tells nothing about guessing.
        look = { last: page, page, fav, stage: 0 };
        const worst = frames.reduce((a, f, i) => f.used < frames[a].used ? i : a, 0);
        frames[worst] = { page, used: tick };
        m.say(`Page ${page} isn't in memory. It is read into the frame that was free, here ${worst}${worst === fav ? ", which happens to be its favourite" : ". It may never be needed again, so any frame will do"}.`);
        draw(700); await m.wait(1500); return;
      }
      const right = at === fav;
      frames[at].used = tick;
      look = { last: page, page, fav, at, right, stage: 0 };
      draw(350); await m.wait(550);
      look.stage = 1;
      m.say(!guess ? `Page ${page}. The search comes first, then the page.`
        : right ? `Page ${page} should be in frame ${fav}, and it is. Search and page take no longer than one of them.`
        : `Page ${page} should be in frame ${fav}, but it is in ${at}. The hash table notices, and the page is read a second time. That is as slow as not guessing.`);
      draw(300); await m.wait(900);
      if (!guess || !right) { look.stage = 2; draw(300); await m.wait(900); }
      past.push({ right, t: guess && right ? 1 : 2 }); if (past.length > SEEN) past.shift();
      draw(200);
      const rival = frames[fav].page;
      if (guess && !right && (!BUSY.includes(rival) || Math.random() < .3)) {
        await m.wait(600);
        look = { last: page, swap: [at, fav] };
        [frames[at], frames[fav]] = [frames[fav], frames[at]];
        m.say(`Page ${page} was used again, so it moves to its favourite frame. Page ${rival} takes the other one.`);
        draw(900); await m.wait(1500);
      }
      await m.wait(right && guess ? 700 : 900);
    }
    m.choose(m.group("the processor"), [[false, "waits for the table"], [true, "guesses"]], guess, v => { guess = v; m.restart(reset); });
    m.speed();
    reset();
    return step;
  },
});
