// The machine kit: what every figure in the book is built from.
//
//  1. Stage     draws a list of nodes and animates to the next list.
//  2. Parts     sheets, memory sticks, the log ribbon, shelves, padlocks, wires.
//  3. machine() a figure that runs by itself and takes requests.
//     story()   a figure that is told in steps.
//
// A figure has a clock of its own. Movement and waiting both use it, so the
// speed control and Pause act on everything at once, and a figure that is off
// screen stands still.
"use strict";

// The palette of css/book.css, by name. What each colour means is written there.
const css = getComputedStyle(document.documentElement);
const C = Object.fromEntries("well slot board edge held violet old lilac mist sheet yellow amber pale ink dim".split(" ")
  .map(n => [n, css.getPropertyValue("--" + n).trim()]));
C.light = C.sheet;   // text on the machine

const SVG = "http://www.w3.org/2000/svg";
const calm = matchMedia("(prefers-reduced-motion: reduce)");
const NUMERIC = ["x", "y", "w", "h", "r", "o", "x1", "y1", "x2", "y2", "bend",
  "size", "sw", "rot", "k", "a0", "a1", "amp"];
const COLOUR = ["fill", "stroke"];
const TAG = { rect: "rect", text: "text", circle: "circle", shape: "path", line: "path", arc: "path", wave: "path", group: "g" };
let stages = 0;

const rgb = h => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16));
const warm = h => { const [r, , b] = rgb(h); return r > b; };
/** Between violet and yellow lies brown, so a blend of them goes through white. */
const mix = (a, b, t) => {
  if (a === b || t >= 1) return b;
  if (warm(a) !== warm(b) && a !== C.sheet && b !== C.sheet)
    return t < .5 ? blend(a, C.sheet, t * 2) : blend(C.sheet, b, t * 2 - 1);
  return blend(a, b, t);
};
const blend = (a, b, t) => {
  const p = rgb(a), q = rgb(b);
  return "#" + p.map((v, i) => Math.round(v + (q[i] - v) * t).toString(16).padStart(2, "0")).join("");
};
const EASE = {
  io: t => t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2,
  out: t => 1 - Math.pow(1 - t, 3),
  // Falls, then settles.
  drop: t => t < .7 ? Math.pow(t / .7, 2) : 1 - .07 * Math.sin((t - .7) / .3 * Math.PI),
  linear: t => t,
};

// ---------------------------------------------------------------- 1. Stage

class Stage {
  constructor(svg, w, h) {
    this.svg = svg;
    this.items = new Map();
    this.now = 0;
    svg.setAttribute("viewBox", `0 0 ${w} ${h}`);
    // Colours that fade towards the ends, for waves.
    this.fade = `fade${++stages}-`;
    svg.innerHTML = "<defs>" + [["silk", C.held, C.violet], ["thread", C.lilac, C.sheet]].map(([name, a, b]) =>
      `<linearGradient id="${this.fade}${name}"><stop offset="0" stop-color="${a}" stop-opacity="0"/><stop offset=".16" stop-color="${a}"/><stop offset=".8" stop-color="${b}"/><stop offset="1" stop-color="${b}" stop-opacity="0"/></linearGradient>`).join("") + "</defs>";
  }

  /** Animates to `nodes`. Optional fields of any node:
   *  from   start values when it first appears (default: fades in)
   *  to     end values when it leaves (default: fades out)
   *  delay, dur (ms), ease ("io", "out", "drop", "linear")
   *  via    [x, y]: moves in a curve pulled towards this point
   *  spin   degrees per second, on a group or shape
   *  ride   id of a ribbon: a group near it floats on its waves */
  draw(nodes, dur = 600) {
    const seen = new Set();
    // What is inside a group appears and leaves with it, at full strength.
    const put = (n, parent, up, fresh) => {
      if (!n) return;
      if (Array.isArray(n)) return n.forEach(k => put(k, parent, up, fresh));
      if (seen.has(n.id)) throw new Error(`two nodes have the id ${n.id}`);
      seen.add(n.id);
      const { kids, ...goal } = { o: 1, ...n };
      let it = this.items.get(n.id);
      const born = !it;
      if (born) {
        it = { el: document.createElementNS(SVG, TAG[n.t]), cur: { ...goal, o: fresh ? goal.o : 0, ...n.from }, turn: 0 };
        this.items.set(n.id, it);
      }
      it.leaving = false;
      it.up = up;
      it.start = { ...goal };
      // A scale that one end leaves out is 1, and a turn is 0.
      if ("k" in it.cur || n.from?.k !== undefined) goal.k ??= 1;
      if ("rot" in it.cur || n.from?.rot !== undefined) goal.rot ??= 0;
      for (const k of [...NUMERIC, ...COLOUR]) if (k in goal) it.start[k] = it.cur[k] ?? goal[k];
      it.goal = goal;
      it.t0 = this.now + (n.delay || 0);
      it.dur = calm.matches ? 0 : n.dur ?? dur;
      it.done = false;
      if (it.el.parentNode !== parent || parent.lastChild !== it.el) parent.append(it.el);
      put(kids, it.el, n.id, born);
    };
    put(nodes, this.svg);
    for (const [id, it] of this.items) {
      if (seen.has(id) || it.leaving) continue;
      if (it.up && !seen.has(it.up)) { it.leaving = it.done = true; continue; }
      it.leaving = true; it.done = false;
      it.start = { k: 1, rot: 0, ...it.cur };
      it.goal = { ...it.goal, o: 0, via: null, ease: null, ...it.goal.to };
      it.t0 = this.now;
      it.dur = calm.matches ? 0 : it.goal.to?.dur ?? Math.min(dur, 350);
    }
    this.paintAll(0);
  }

  drop(id) {
    this.items.get(id).el.remove();
    this.items.delete(id);
    for (const [k, it] of this.items) if (it.up === id && it.leaving) this.drop(k);
  }

  advance(ms) { this.now += ms; this.paintAll(ms); }

  paintAll(ms) {
    for (const [id, it] of this.items) {
      const g = it.goal;
      if (g.spin && !calm.matches) it.turn = (it.turn + g.spin * ms / 1000) % 360;
      if (g.t === "wave" && !calm.matches) {
        it.flow = (it.flow ?? g.flow) + (g.flow - (it.flow ?? g.flow)) * Math.min(1, ms / 300);
        it.turn += it.flow * ms / 1000;
      }
      if (it.done && !g.spin && !g.ride && g.t !== "wave") continue;
      const p = it.dur ? Math.max(0, Math.min(1, (this.now - it.t0) / it.dur)) : 1;
      const t = (EASE[g.ease] || EASE.io)(p), cur = { ...it.start };
      for (const k of NUMERIC) if (k in g) cur[k] = it.start[k] + (g[k] - it.start[k]) * t;
      for (const k of COLOUR) if (g[k]) cur[k] = mix(it.start[k], g[k], Math.min(1, Math.max(0, t)));
      if (g.via) {
        const q = 1 - t;
        cur.x = q * q * it.start.x + 2 * q * t * g.via[0] + t * t * g.x;
        cur.y = q * q * it.start.y + 2 * q * t * g.via[1] + t * t * g.y;
      }
      it.cur = cur;
      const under = g.ride && this.items.get(g.ride);
      if (g.t === "wave") paintWave(it.el, cur, it.turn, this.fade);
      else if (under) {
        const w = under.cur, near = Math.max(0, 1 - Math.abs(cur.y - w.y) / 45);
        const at = x => swell(w, x, under.turn);
        paint(it.el, { ...cur, y: cur.y + near * at(cur.x), rot: (cur.rot || 0) + near * Math.atan((at(cur.x + 8) - at(cur.x - 8)) / 16) * 57.3 }, it.turn);
      } else paint(it.el, cur, it.turn);
      if (p >= 1) {
        it.done = true;
        if (it.leaving) this.drop(id);
      }
    }
  }
}

/** How far a wave is from its middle line at x. */
const swell = (n, x, turn) => n.amp * Math.sin((x + turn) / n.len * 2 * Math.PI + (n.ph || 0));

/** A wave from x1 to x2: a line, or with `h` a band that is woven from a
 *  thread at both ends. */
function paintWave(el, n, turn, fade) {
  const top = [], low = [], ease = t => { t = Math.max(0, Math.min(1, t)); return t * t * (3 - 2 * t); };
  for (let i = 0, N = Math.ceil((n.x2 - n.x1) / 10); i <= N; i++) {
    const x = n.x1 + (n.x2 - n.x1) * i / N, y = n.y + swell(n, x, turn);
    const half = (n.h || 0) / 2 * ease((x - n.x1) / 90) * ease((n.x2 - x) / 34);
    top.push(`${x.toFixed(1)} ${(y - half).toFixed(1)}`);
    if (n.h) low.unshift(`${x.toFixed(1)} ${(y + half).toFixed(1)}`);
  }
  el.setAttribute("d", "M" + [...top, ...low].join("L") + (n.h ? "Z" : ""));
  el.setAttribute("opacity", Math.max(0, n.o));
  el.setAttribute("fill", n.h ? `url(#${fade}silk)` : "none");
  el.setAttribute("stroke", n.h ? "none" : `url(#${fade}thread)`);
  el.setAttribute("stroke-width", n.sw ?? 1.5);
}

function paint(el, n, turn) {
  const set = (k, v) => el.setAttribute(k, v);
  set("opacity", Math.max(0, Math.min(1, n.o)));
  const line = () => {
    if (!n.stroke) return el.removeAttribute("stroke");
    set("stroke", n.stroke); set("stroke-width", n.sw ?? 2);
    set("stroke-linecap", "round"); set("stroke-linejoin", "round");
    set("stroke-dasharray", n.dash || "none");
  };
  switch (n.t) {
    case "rect":
      set("x", n.x); set("y", n.y); set("rx", n.r ?? 4);
      set("width", Math.max(0, n.w)); set("height", Math.max(0, n.h));
      set("fill", n.fill || "none"); line(); break;
    case "circle":
      set("cx", n.x); set("cy", n.y); set("r", Math.max(0, n.r));
      set("fill", n.fill || "none"); line(); break;
    case "text":
      set("x", n.x); set("y", n.y); set("fill", n.fill || C.light);
      set("font-size", n.size || 14); set("text-anchor", n.anchor || "start");
      if (el.textContent !== String(n.s)) el.textContent = n.s;
      break;
    case "group": case "shape":
      set("transform", `translate(${n.x || 0} ${n.y || 0}) rotate(${(n.rot || 0) + turn}) scale(${n.k ?? 1})`);
      if (n.t === "shape") { set("d", n.d); set("fill", n.fill || "none"); line(); }
      break;
    case "line": {
      // Two points and a bend. `p` draws only the first part of it.
      const dx = n.x2 - n.x1, dy = n.y2 - n.y1, len = Math.hypot(dx, dy) || 1, b = n.bend || 0;
      const mx = (n.x1 + n.x2) / 2 + dy / len * b, my = (n.y1 + n.y2) / 2 - dx / len * b;
      let d = `M${n.x1} ${n.y1}Q${mx} ${my} ${n.x2} ${n.y2}`;
      if (n.head && len > 4) {
        const a = Math.atan2(n.y2 - my, n.x2 - mx);
        const q = s => `${n.x2 - 8 * Math.cos(a + s)} ${n.y2 - 8 * Math.sin(a + s)}`;
        d += `M${q(.5)}L${n.x2} ${n.y2}L${q(-.5)}`;
      }
      set("d", d); set("fill", "none"); line(); break;
    }
    case "arc": {
      // Part of a ring; angles in turns, clockwise from the top.
      const span = Math.min(n.a1 - n.a0, .9999);
      const at = a => { const q = (a - .25) * 2 * Math.PI; return `${n.x + n.r * Math.cos(q)} ${n.y + n.r * Math.sin(q)}`; };
      set("d", span <= .0005 ? "" : `M${at(n.a0)}A${n.r} ${n.r} 0 ${span > .5 ? 1 : 0} 1 ${at(n.a0 + span)}`);
      set("fill", "none"); line(); set("stroke-linecap", "butt");
    }
  }
}

// ---------------------------------------------------------------- 2. Parts

const rect = (id, x, y, w, h, fill, o = {}) => ({ id, t: "rect", x, y, w, h, fill, ...o });
const circle = (id, x, y, r, fill, o = {}) => ({ id, t: "circle", x, y, r, fill, ...o });
const text = (id, x, y, s, o = {}) => ({ id, t: "text", x, y, s, ...o });
const line = (id, x1, y1, x2, y2, o = {}) => ({ id, t: "line", x1, y1, x2, y2, stroke: C.lilac, ...o });
const arrow = (id, x1, y1, x2, y2, o = {}) => line(id, x1, y1, x2, y2, { head: true, ...o });
const arc = (id, x, y, r, a0, a1, stroke, sw, o = {}) => ({ id, t: "arc", x, y, r, a0, a1, stroke, sw, ...o });
const shape = (id, x, y, d, fill, o = {}) => ({ id, t: "shape", x, y, d, fill, ...o });
/** Things that move together. The kids' coordinates are relative to it. */
const group = (id, x, y, kids, o = {}) => ({ id, t: "group", x, y, kids, ...o });

/** A page: a sheet of paper with a folded corner. (x, y) is its centre.
 *  state: "clean", "new" (just changed), "old" (an old version), "ghost". */
function sheet(id, x, y, { w = 76, h = 60, top = "", main = "", state = "clean", lit, size = 20, ...o } = {}) {
  const f = 12, a = -w / 2, b = -h / 2;
  const fill = { clean: C.sheet, new: C.yellow, old: C.old, ghost: C.slot }[state];
  const ink = state === "ghost" ? C.dim : C.ink;
  return group(id, x, y, [
    shape(id + ".p", 0, 0, `M${a + 3} ${b}H${-a - f}L${-a} ${b + f}V${-b - 3}Q${-a} ${-b} ${-a - 3} ${-b}H${a + 3}Q${a} ${-b} ${a} ${-b - 3}V${b + 3}Q${a} ${b} ${a + 3} ${b}Z`,
      fill, { stroke: lit ? (state === "new" ? C.light : C.yellow) : state === "ghost" ? C.edge : fill, sw: lit ? 4 : 1, dash: state === "ghost" ? "4 5" : null }),
    shape(id + ".f", 0, 0, `M${-a - f} ${b}V${b + f}H${-a}Z`, state === "ghost" ? C.slot : { clean: C.lilac, new: C.amber, old: C.violet }[state]),
    top !== "" && text(id + ".t", a + 9, b + 17, top, { size: 12, fill: ink }),
    main !== "" && text(id + ".m", top === "" ? 0 : a + 9, top === "" ? size * .36 : -b - 11, main, { size, fill: ink, anchor: top === "" ? "middle" : "start" }),
  ], o);
}

/** A group that leaves in one piece: its parts don't fade before it does. */
const whole = g => {
  const hold = k => { if (Array.isArray(k)) k.forEach(hold); else if (k) { k.to = { o: 1, dur: g.to.dur }; hold(k.kids); } };
  hold(g.kids);
  return g;
};

/** A sheet that was only half written: the upper half is new, the lower
 *  half is old, and they don't line up. (x, y): centre, as for sheet(). */
function torn(id, x, y, { w = 86, h = 66, top = "", pos = "", end = "", main = "", size = 22, ...o } = {}) {
  const a = w / 2, b = h / 2, n = 6, s = w / n;
  const edge = i => `${a - i * s} ${i % 2 ? 6 : -2}`;
  const cut = Array.from({ length: n + 1 }, (_, i) => edge(i));
  return whole(group(id, x, y, [
    group(id + ".lo", 10, 8, [
      shape(id + ".lp", 0, 0, `M${cut.join("L")}V${b}H${a}Z`, C.old),
      main !== "" && text(id + ".lm", 9 - a, b - 8, main, { size, fill: C.ink }),
      text(id + ".le", a - 8, b - 8, end, { size: 12, fill: C.ink, anchor: "end" }),
    ], { from: { x: 0, y: 0, o: 1 } }),
    group(id + ".up", 0, 0, [
      shape(id + ".hp", 0, 0, `M${cut.join("L")}V${-b}H${a - 12}L${a} ${12 - b}Z`, C.sheet),
      shape(id + ".hf", 0, 0, `M${a - 12} ${-b}V${12 - b}H${a}Z`, C.lilac),
      text(id + ".ht", 9 - a, 17 - b, top, { size: 12, fill: C.ink }),
      text(id + ".hs", a - 14, 17 - b, pos, { size: 12, fill: C.held, anchor: "end" }),
    ]),
  ], { rot: 0, to: { y: y + 34, rot: 8, dur: 500 }, ...o }));
}

/** A small labelled piece, such as a log record or a key. (x, y): centre. */
const chip = (id, x, y, s, { w = 52, h = 26, fill = C.yellow, ink = C.ink, size = 12, stroke, dash, ...o } = {}) =>
  group(id, x, y, [
    rect(id + ".r", -w / 2, -h / 2, w, h, fill, { r: 4, ...(stroke && { stroke, sw: dash ? 1.5 : 3, dash }) }),
    text(id + ".s", 0, size * .36, s, { size, fill: ink, anchor: "middle" }),
  ], o);

/** A memory stick: a board with contacts along its lower edge. */
const memory = (id, x, y, w, h, { dead } = {}) => group(id, x, y, [
  rect(id + ".b", 0, 0, w, h, dead ? C.slot : C.board, { r: 6, stroke: dead ? C.board : C.edge, sw: 2 }),
  Array.from({ length: Math.floor((w - 24) / 15) }, (_, i) =>
    rect(`${id}.c${i}`, 14 + i * 15, h - 9, 9, 13, dead ? C.edge : C.lilac, { r: 1.5 })),
  [[10, 10], [w - 10, 10]].map(([cx, cy], i) => circle(`${id}.h${i}`, cx, cy, 3.5, C.well)),
]);

/** The light that reads and writes, in the log and in the data file. Yellow
 *  and larger while it is at work. */
const light = (id, x, y, on, o = {}) => {
  const c = on ? C.yellow : C.lilac;
  return group(id, x, y, [
    circle(id + ".g3", 0, 0, on ? 34 : 18, c, { o: .13 }),
    circle(id + ".g2", 0, 0, on ? 20 : 11, c, { o: .25 }),
    circle(id + ".g1", 0, 0, on ? 8 : 5, on ? C.pale : C.sheet),
  ], o);
};

/** The data file: a shelf that pages stand on, with a line of light along its
 *  edge. (x, y) is the top left corner. `at`: x of the light, which goes to
 *  the page that is read or written. `on`: it is at work. */
const shelf = (id, x, y, w, h, { at = x + w - 26, on = false } = {}) => [
  rect(id, x, y, w, h, C.slot, { r: 10 }),
  line(id + ".e", x + 18, y + h - 15, x + w - 18, y + h - 15, { stroke: C.violet, sw: 7, o: .3 }),
  line(id + ".f", x + 18, y + h - 15, x + w - 18, y + h - 15, { stroke: C.lilac, sw: 1.6 }),
  light(id + ".at", at, y + h - 15, on),
];

/** The log: a ribbon woven from a thread of light. y is its middle line, and
 *  pieces with `ride: id` float on it.
 *  `tip`: x of the light that writes or reads. `on`: it is at work.
 *  `end`: where the woven part ends (the light, unless given).
 *  `flow`: speed in units per second, leftwards; below 0, rightwards. */
const ribbon = (id, x, y, w, { tip = x + w - 100, end = tip, on = false, flow = on ? 150 : 22 } = {}) => {
  const wave = (k, x2, o) => ({ id: id + k, t: "wave", x1: x, x2, y, amp: 5, len: 330, flow, ...o });
  return [
    wave("", end + 6, { h: 44 }),
    // Two loose threads twist round the band; the middle one runs on.
    wave(".a", x + w, { amp: 17, len: 250, ph: 1, o: .5, sw: 1.2 }),
    wave(".b", x + w, { amp: 13, len: 190, ph: 3.6, o: .4, sw: 1.2 }),
    wave(".c", x + w, { sw: 1.6, o: .85 }),
    light(id + ".tip", tip, y, on, { ride: id }),
  ];
};

/** A padlock: yellow if exclusive, lilac if shared, dim if open. The dark rim
 *  keeps it visible on a page. (x, y) is the middle of its body. */
const padlock = (id, x, y, { open, fill = C.yellow, k = 1, ...o } = {}) => group(id, x, y, [
  shape(id + ".q", 0, open ? -13 : -8, "M-7 2V-4A7 7 0 0 1 7 -4V2", null, { stroke: C.ink, sw: 6.5 }),
  rect(id + ".o", -12.5, -9.5, 25, 20, C.ink, { r: 4 }),
  shape(id + ".s", 0, open ? -13 : -8, "M-7 2V-4A7 7 0 0 1 7 -4V2", null, { stroke: fill, sw: 3.5 }),
  rect(id + ".b", -11, -8, 22, 17, fill, { r: 3 }), circle(id + ".k", 0, 0, 2.6, C.well),
], { k, ...o });

/** The mark of an error. (x, y) is its centre. */
const cross = (id, x, y, o = {}) => group(id, x, y, [
  circle(id + ".c", 0, 0, 15, C.yellow, { stroke: C.well, sw: 3 }),
  line(id + ".a", -5.5, -5.5, 5.5, 5.5, { stroke: C.ink, sw: 4 }),
  line(id + ".b", 5.5, -5.5, -5.5, 5.5, { stroke: C.ink, sw: 4 }),
], { k: 1, from: { k: 2.4, o: 0 }, ease: "out", delay: 350, dur: 500, ...o });

/** Someone looking: a lens with a name under it. (x, y): its centre. */
const lens = (id, x, y, name = "", { fill = C.light, ...o } = {}) => group(id, x, y, [
  circle(id + ".g", 0, 0, 13, C.slot, { stroke: fill, sw: 3.5 }),
  line(id + ".h", 9.5, 9.5, 18, 18, { stroke: fill, sw: 5 }),
  name !== "" && text(id + ".n", 0, 38, name, { size: 12, anchor: "middle", fill }),
], o);

/** A label with a leader line to the part it names, at (px, py). */
const note = (id, x, y, s, px, py, { anchor = "start", drop = 6 } = {}) => [
  text(id, x, y, s, { size: 13, fill: C.yellow, anchor }),
  line(id + ".l", x + (anchor === "start" ? 4 : anchor === "end" ? -4 : 0), y + (py > y ? drop : -14), px, py, { stroke: C.yellow, sw: 1.2 }),
  circle(id + ".d", px, py, 3.5, C.yellow),
];

/** A number with a name above it. */
const meter = (id, x, y, name, value, { alert, size = 26, anchor = "start" } = {}) => [
  text(id + ".n", x, y, name, { size: 12, fill: C.dim, anchor }),
  text(id + ".v", x, y + size + 3, value, { size, fill: alert ? C.yellow : C.light, anchor }),
];
/** A plain label on the machine. */
const label = (id, x, y, s, o = {}) => text(id, x, y, s, { size: 12, fill: C.dim, ...o });

// -------------------------------------------------------------- 3. Figures

const make = (tag, props = {}, ...kids) => {
  const el = Object.assign(document.createElement(tag), props);
  el.append(...kids);
  return el;
};
const STOP = Symbol("stop");

/** The case, the clock and the controls that both kinds of figure share. */
function frame(id, { title, alt, w = 732, h, middle }) {
  const fig = document.getElementById(id);
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", `${title}. ${alt}`);
  const panel = make("div", { className: "panel" });
  const view = make("div", { className: "window" }, svg);
  const display = make("p", { className: "display" });
  const box = make("div", { className: "case" }, view, display);
  fig.classList.add("fig");
  fig.replaceChildren(panel, make("p", { className: "hint", textContent: "swipe the machine sideways" }), box);
  new ResizeObserver(() => { view.tabIndex = view.scrollWidth > view.clientWidth ? 0 : -1; }).observe(view);
  if (middle) requestAnimationFrame(() => { view.scrollLeft = (view.scrollWidth - view.clientWidth) / 2; });

  const stage = new Stage(svg, w, h);
  const f = {
    fig, panel, display, box, stage, rate: 1, paused: false, seen: false, waits: new Set(),
    draw: (nodes, dur) => stage.draw(nodes, dur),
    say(s) { display.textContent = s; },
    /** Waits in the figure's own time. */
    wait(ms) { return new Promise((ok, no) => f.waits.add({ at: stage.now + ms, ok, no })); },
    /** Ends every wait, so that whatever was running stops. */
    cancel() { const ws = [...f.waits]; f.waits.clear(); ws.forEach(w => w.no(STOP)); },
    /** A named group of controls. */
    group(name) {
      const row = make("div");
      panel.append(make("div", { className: "group" }, name, row));
      return row;
    },
    button(row, s, act, cls = "") {
      const b = make("button", { type: "button", textContent: s, className: cls, onclick: act });
      row.append(b);
      return b;
    },
  };
  let last = null;
  const tick = t => {
    if (!f.seen) { last = null; return; }
    // After a pause of the browser, go on from here rather than jump.
    const ms = last === null ? 0 : Math.min(50, t - last) * f.rate;
    last = t;
    if (!f.paused) {
      stage.advance(ms);
      for (const w of [...f.waits]) if (stage.now >= w.at) { f.waits.delete(w); w.ok(); }
    }
    requestAnimationFrame(tick);
  };
  new IntersectionObserver(es => {
    const was = f.seen;
    f.seen = es.at(-1).isIntersecting;   // the latest, if several came at once
    if (f.seen && !was) requestAnimationFrame(tick);
  }, { rootMargin: "80px" }).observe(box);
  fig.machine = f;
  return f;
}

/** A machine that runs until it is paused.
 *
 *  setup(m) adds controls and returns `async step()`, one round of what the
 *  machine does by itself. Requests from buttons run between rounds:
 *  m.button(row, label, act) queues `act`. m.speed() adds Pause, which it
 *  returns, and the speed control. m.restart(reset) drops everything and starts over.
 *  Display text is not read out while the machine runs by itself. */
function machine(id, opts) {
  const m = frame(id, opts);
  const jobs = [], plain = m.button;
  let step, pause, begin;
  m.jobs = jobs;
  const resume = on => {
    m.paused = !on;
    if (pause) pause.textContent = on ? "pause" : "run";
  };
  m.button = (row, s, act, cls) => plain(row, s, () => {
    m.display.setAttribute("aria-live", "polite");
    resume(true);
    jobs.push(act);
  }, cls);
  /** A button that acts at once instead of waiting its turn. */
  m.instant = (row, s, act, cls) => plain(row, s, () => { resume(true); act(); }, cls);
  /** A switch with a few positions; `act(value)` runs at once. */
  m.choose = (row, options, value, act) => {
    const bs = options.map(([v, s]) => plain(row, s, () => { mark(v); act(v); }));
    const mark = v => bs.forEach((b, i) => b.setAttribute("aria-pressed", options[i][0] === v));
    mark(value);
  };
  m.slider = (row, min, max, value, name, act) => {
    const i = make("input", { type: "range", min, max, value });
    i.setAttribute("aria-label", name);
    i.oninput = () => { resume(true); act(+i.value); };
    row.append(i);
    return i;
  };
  m.speed = () => {
    const row = m.group("speed"), show = make("output", { textContent: "1x" });
    const set = v => { m.rate = Math.max(.25, Math.min(4, v)); show.textContent = m.rate + "x"; };
    const slow = plain(row, "-", () => set(m.rate / 2)); slow.setAttribute("aria-label", "Slower");
    row.append(show);
    const fast = plain(row, "+", () => set(m.rate * 2)); fast.setAttribute("aria-label", "Faster");
    return pause = plain(row, "pause", () => resume(m.paused));
  };
  async function loop() {
    try {
      for (;;) {
        const job = jobs.shift();
        // With reduced motion, the machine only does what it is asked to.
        if (job) await job(); else if (calm.matches) await m.wait(120); else await step();
      }
    } catch (e) { if (e !== STOP) throw e; }
  }
  m.restart = reset => {
    jobs.length = 0;
    m.cancel();
    reset?.();
    // Only one loop, also if this is called again before it has begun.
    clearTimeout(begin);
    begin = setTimeout(loop);
  };
  step = opts.setup(m);
  loop();
  return m;
}

/** A figure in steps. Each step changes some of the state (`st`);
 *  `draw(state, i)` turns the state into nodes. */
function story(id, { steps, draw, hold = 3400, dur = 900, ...opts }) {
  const f = frame(id, opts);
  const states = [];
  for (const s of steps) states.push({ ...states.at(-1), ...s.st });
  let at = 0, playing = false;
  f.display.setAttribute("aria-live", "polite");
  const row = f.group("play it, or go step by step");
  const back = f.button(row, "<-", () => { stop(); go(at - 1); });
  const play = f.button(row, "play", () => playing ? stop() : start(), "go");
  const next = f.button(row, "->", () => { stop(); go(at + 1); });
  back.setAttribute("aria-label", "Previous step"); next.setAttribute("aria-label", "Next step");
  const track = make("div", { className: "track" }, ...steps.map((s, i) => {
    const b = make("button", { type: "button", onclick: () => { stop(); go(i); } });
    b.setAttribute("aria-label", `Step ${i + 1} of ${steps.length}`);
    return b;
  }));
  f.box.append(track);
  function go(i, ms = dur) {
    at = Math.max(0, Math.min(steps.length - 1, i));
    f.draw(draw(states[at], at), ms);
    f.say(steps[at].say);
    back.disabled = at === 0;
    next.disabled = at === steps.length - 1;
    [...track.children].forEach((b, j) => {
      b.classList.toggle("past", j <= at);
      if (j === at) b.setAttribute("aria-current", "step"); else b.removeAttribute("aria-current");
    });
    play.textContent = playing ? "pause" : at === steps.length - 1 ? "play again" : "play";
  }
  async function start() {
    playing = true;
    go(at === steps.length - 1 ? 0 : at + 1);
    try {
      while (at < steps.length - 1) {
        await f.wait(Math.max(hold, steps[at].say.length * 48));
        go(at + 1);
      }
      playing = false; go(at);
    } catch (e) { if (e !== STOP) throw e; }
  }
  function stop() { playing = false; f.cancel(); go(at); }
  f.redraw = ms => go(at, ms);
  go(0, 0);   // there from the start, before anyone scrolls to it
  return f;
}

/** Lets a figure have a second layout for narrow screens. */
function fits(f, wide, slim, redraw) {
  f.fig.classList.add("fits");
  let narrow = false;
  new ResizeObserver(() => {
    const is = f.fig.clientWidth < 600;
    if (is === narrow) return;
    narrow = is;
    f.stage.svg.setAttribute("viewBox", `0 0 ${(is ? slim : wide).join(" ")}`);
    redraw(is);
  }).observe(f.fig);
}
