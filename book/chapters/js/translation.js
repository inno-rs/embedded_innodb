// Chapter 5: five ways from a page number to a frame.
"use strict";

// A light goes from the page number to the frame, along the stations of the
// chosen design. `both`: two stations are visited at the same time.
machine("designs", {
  title: "Five ways to frame 4",
  alt: "A request for page 7 on the left, frame 4 with page 7 on the right, and between them the stations that the chosen design has to pass.",
  h: 336,
  setup(m) {
    const WAYS = {
      hash: { stops: [["scramble the number", "slot 6"], ["search the table", "page 7: frame 4"]],
        by: "the engine", grows: "pages in memory", tree: "no", here: "the default",
        say: "Hash table. The number is scrambled into a slot, and the search goes on from there until page 7 is found." },
      vm: { stops: [["calculate an address", "start + 7 x 16 KiB"], ["the page table", "address: frame 4"]],
        by: "the system", grows: "pages of the file", tree: "no", here: "an option",
        say: "vmcache. Every page has a fixed address. The processor finds out what is behind it, as it does for every other address." },
      array: { stops: [["array of space 5", "found in a note"], ["entry 7", "frame 4"]],
        by: "the engine", grows: "pages of the file", tree: "no", here: "an option",
        say: "Array translation. The tablespace picks an array, and the page number is the position in it. The entry is the frame." },
      swizzle: { stops: [["the parent page", "pointer to frame 4"]],
        by: "the tree", grows: "nothing extra", tree: "yes", here: "not built",
        say: "Pointer swizzling. The page above already holds a pointer to the frame. There is nothing to look up." },
      guess: { both: true, stops: [["search the table", "page 7: frame 4"], ["guess at once", "probably frame 4"]],
        by: "the engine", grows: "pages in memory", tree: "no", here: "not built",
        say: "Predictive translation. The processor reads the frame where page 7 usually is, while the hash table checks that it really is there." },
    };
    let way = "hash", at = 0;
    const FX = 640, Y = 126;

    function draw(dur) {
      const w = WAYS[way], n = w.stops.length;
      const pos = w.both ? [[366, 72], [366, 180]] : n === 1 ? [[366, Y]] : [[266, Y], [466, Y]];
      const lit = i => w.both ? at === 1 : at === i + 1;
      const wire = (id, x1, y1, x2, y2, on) => line(id, x1, y1, x2, y2, { stroke: on ? C.yellow : C.faint, sw: on ? 3.5 : 2, head: true });
      const end = n + (w.both ? 0 : 1);
      m.draw([
        w.both ? pos.map(([x, y], i) => [wire(`w${i}a`, 122, Y, x - 98, y, at === 1), wire(`w${i}b`, x + 96, y, FX - 58, Y + (i ? 14 : -14), at === 2)])
          : [...pos.map(([x], i) => wire(`v${i}`, i ? pos[i - 1][0] + 94 : 122, Y, x - 96, Y, at === i + 1)), wire("v9", pos[n - 1][0] + 94, Y, FX - 58, Y, at === end)],
        chip("ask", 68, Y, "page 7", { w: 96, h: 44, size: 18, fill: at === 0 ? C.yellow : C.sheet }),
        w.stops.map(([name, what], i) => group(way + i, ...pos[i], [
          rect(`${way}${i}.r`, -90, -40, 180, 80, C.board, { r: 8, stroke: lit(i) ? C.yellow : C.edge, sw: lit(i) ? 4 : 2 }),
          text(`${way}${i}.n`, 0, -10, name, { size: 13, anchor: "middle", fill: C.lilac }),
          text(`${way}${i}.v`, 0, 18, what, { size: 14, anchor: "middle" }),
        ], { from: { k: .8 }, to: { k: .8 } })),
        memory("ram", FX - 54, 66, 130, 126),
        label("fl", FX + 11, 88, "frame 4", { anchor: "middle", fill: C.lilac, size: 13 }),
        sheet("pg", FX + 11, 132, { w: 66, h: 72, main: 7, size: 28, lit: at === end }),
        rect("bar", 14, 250, 704, 66, C.slot, { r: 8 }),
        [["kept by", w.by], ["grows with", w.grows], ["changes the tree", w.tree], ["in this engine", w.here]].map(([k, v], i) => meter("m" + i, 32 + i * 177, 276, k, v, { size: 16, alert: i === 2 && v === "yes" })),
      ], dur);
    }
    async function step() {
      const w = WAYS[way], end = w.stops.length + (w.both ? 0 : 1);
      for (at = 0; at <= end; at++) { draw(350); await m.wait(at === end ? 2200 : 1000); }
      at = 0;
    }
    const reset = () => { at = 0; m.say(WAYS[way].say); draw(500); };
    m.choose(m.group("the design"), [["hash", "hash table"], ["vm", "vmcache"], ["array", "array"], ["swizzle", "pointers"], ["guess", "guessing"]], way, v => { way = v; m.restart(reset); });
    m.speed();
    reset();
    return step;
  },
});
