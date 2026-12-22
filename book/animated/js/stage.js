// The drawing and playback code that every figure uses.
//
// A figure describes what it looks like now, as a list of nodes with ids.
// Stage.draw() compares that list with the previous one and animates the
// difference: nodes with a known id move, new ones appear, missing ones
// leave. Because a frame is only a description, stepping back works like
// stepping forward.
"use strict";

const C = {
  paper: "#ffffff", ink: "#171b45", quiet: "#c3c9f5", faint: "#5661c9",
  stage: "#2a35a8", deep: "#1e2785", clean: "#e4e8ff",
  dirty: "#ffd23f", redo: "#ff9db0", undo: "#7be0c3", lock: "#ff9a4d",
};

const SVG = "http://www.w3.org/2000/svg";
const calm = matchMedia("(prefers-reduced-motion: reduce)");
const wait = ms => new Promise(r => setTimeout(r, ms));

const NUMERIC = ["x", "y", "w", "h", "r", "o", "x1", "y1", "x2", "y2", "bend",
  "size", "sw", "cx", "cy", "rad", "a0", "a1"];
const COLOUR = ["fill", "stroke"];
const TAG = { rect: "rect", text: "text", arrow: "path", arc: "path" };

const rgb = h => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16));
const mix = (a, b, t) => {
  if (a === b || t >= 1) return b;
  const p = rgb(a), q = rgb(b);
  return "#" + p.map((v, i) =>
    Math.round(v + (q[i] - v) * t).toString(16).padStart(2, "0")).join("");
};
const ease = t => t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;

class Stage {
  constructor(svg, w, h) {
    this.svg = svg;
    this.items = new Map();
    this.running = false;
    svg.setAttribute("viewBox", `0 0 ${w} ${h}`);
  }

  /** Animates to `nodes`. Per node: `delay` (ms), `from` (start values of
   * a new node), `to` (end values when it leaves), `lift` (arc height). */
  draw(nodes, dur = 600) {
    const now = performance.now(), seen = new Set();
    for (const n of nodes.flat(Infinity)) {
      if (!n) continue;
      if (seen.has(n.id)) throw new Error(`two nodes have the id ${n.id}`);
      seen.add(n.id);
      const goal = { o: 1, ...n };
      let it = this.items.get(n.id);
      if (!it) {
        const el = document.createElementNS(SVG, TAG[n.t]);
        it = { el, cur: { ...goal, o: 0, ...n.from } };
        this.items.set(n.id, it);
      }
      it.leaving = false;
      // Text changes at once; everything else is interpolated.
      it.start = { ...goal };
      for (const k of [...NUMERIC, ...COLOUR])
        if (k in goal) it.start[k] = it.cur[k] ?? goal[k];
      it.goal = goal;
      it.t0 = now + (n.delay || 0);
      it.dur = n.dur ?? dur;
      this.svg.append(it.el);
    }
    for (const [id, it] of this.items) {
      if (seen.has(id) || it.leaving) continue;
      it.leaving = true;
      it.start = { ...it.cur };
      it.goal = { ...it.goal, o: 0, ...it.goal.to };
      it.t0 = now;
      it.dur = Math.min(dur, 400);
    }
    if (calm.matches) for (const it of this.items.values()) it.dur = it.t0 = 0;
    if (!this.running) { this.running = true; this.tick(performance.now()); }
  }

  tick(now) {
    let busy = false;
    for (const [id, it] of this.items) {
      const raw = it.dur ? (now - it.t0) / it.dur : 1;
      const p = Math.max(0, Math.min(1, raw)), t = ease(p);
      const cur = { ...it.start };
      for (const k of NUMERIC)
        if (k in it.goal) cur[k] = it.start[k] + (it.goal[k] - it.start[k]) * t;
      for (const k of COLOUR)
        if (it.goal[k]) cur[k] = mix(it.start[k], it.goal[k], t);
      it.cur = cur;
      this.paint(it.el, cur, (it.goal.lift || 0) * Math.sin(Math.PI * t));
      if (p < 1) busy = true;
      else if (it.leaving) { it.el.remove(); this.items.delete(id); }
    }
    if (busy) requestAnimationFrame(t => this.tick(t));
    else this.running = false;
  }

  paint(el, n, lift) {
    const set = (k, v) => el.setAttribute(k, v);
    set("opacity", n.o);
    if (n.t === "rect") {
      set("x", n.x); set("y", n.y - lift);
      set("width", Math.max(0, n.w)); set("height", Math.max(0, n.h));
      set("rx", n.r ?? 3);
      set("fill", n.fill || "none");
      if (n.stroke) { set("stroke", n.stroke); set("stroke-width", n.sw ?? 2); }
      else el.removeAttribute("stroke");
      set("stroke-dasharray", n.dash || "none");
    } else if (n.t === "text") {
      set("x", n.x); set("y", n.y - lift);
      set("fill", n.fill || C.paper);
      set("font-size", n.size || 17);
      set("font-weight", n.weight || 600);
      set("text-anchor", n.anchor || "start");
      if (n.mono) set("font-family", "Sometype Mono, monospace");
      if (el.textContent !== String(n.s)) el.textContent = n.s;
    } else if (n.t === "arrow") {
      // A quadratic curve; `bend` moves its middle sideways.
      const dx = n.x2 - n.x1, dy = n.y2 - n.y1, len = Math.hypot(dx, dy) || 1;
      const b = n.bend || 0;
      const mx = (n.x1 + n.x2) / 2 + dy / len * b;
      const my = (n.y1 + n.y2) / 2 - dx / len * b;
      let d = `M${n.x1} ${n.y1}Q${mx} ${my} ${n.x2} ${n.y2}`;
      if (n.head !== false && len > 4) {
        const a = Math.atan2(n.y2 - my, n.x2 - mx), s = 9;
        const p = q => `${n.x2 - s * Math.cos(a + q)} ${n.y2 - s * Math.sin(a + q)}`;
        d += `M${p(.5)}L${n.x2} ${n.y2}L${p(-.5)}`;
      }
      set("d", d); set("fill", "none");
      set("stroke", n.stroke || C.paper); set("stroke-width", n.sw ?? 2);
      set("stroke-linecap", "round"); set("stroke-linejoin", "round");
      set("stroke-dasharray", n.dash || "none");
    } else if (n.t === "arc") {
      // Part of a ring; angles in turns, clockwise from the top.
      const span = Math.min(n.a1 - n.a0, .9999);
      const at = a => {
        const q = (a - .25) * 2 * Math.PI;
        return `${n.cx + n.rad * Math.cos(q)} ${n.cy + n.rad * Math.sin(q)}`;
      };
      set("d", span <= .0005 ? "" :
        `M${at(n.a0)}A${n.rad} ${n.rad} 0 ${span > .5 ? 1 : 0} 1 ${at(n.a0 + span)}`);
      set("fill", "none"); set("stroke", n.stroke); set("stroke-width", n.sw);
    }
  }
}

// Node constructors.
const rect = (id, x, y, w, h, fill, o = {}) => ({ id, t: "rect", x, y, w, h, fill, ...o });
const text = (id, x, y, s, o = {}) => ({ id, t: "text", x, y, s, ...o });
const arrow = (id, x1, y1, x2, y2, o = {}) => ({ id, t: "arrow", x1, y1, x2, y2, ...o });
const arc = (id, cx, cy, rad, a0, a1, stroke, sw) => ({ id, t: "arc", cx, cy, rad, a0, a1, stroke, sw });
/** A rectangle with one centred line of text. `o` applies to both. */
const box = (id, x, y, w, h, fill, s, o = {}) => {
  const { size = 17, ink = C.ink, weight = 700, mono, from, stroke, sw, dash, ...rest } = o;
  const shift = from && (f => ({
    ...f, ...("x" in f && { x: f.x + w / 2 }), ...("y" in f && { y: f.y + h / 2 + size * .34 }),
  }))(from);
  return [
    rect(id, x, y, w, h, fill, { ...rest, stroke, sw, dash, ...(from && { from }) }),
    text(id + ":s", x + w / 2, y + h / 2 + size * .34, s,
      { ...rest, size, weight, mono, fill: ink, anchor: "middle", ...(shift && { from: shift }) }),
  ];
};

// Figure chrome.
const make = (tag, props = {}, ...kids) => {
  const el = Object.assign(document.createElement(tag), props);
  el.append(...kids);
  return el;
};

function frame(id, title, alt, w, h, middle) {
  const fig = document.getElementById(id);
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", alt);
  const say = make("p", { className: "say" });
  say.setAttribute("aria-live", "polite");
  const bar = make("div", { className: "bar" });
  // Narrow screens scroll the drawing sideways, with the keyboard too.
  const scroll = make("div", { className: "scroll" }, svg);
  const reach = () => { scroll.tabIndex = scroll.scrollWidth > scroll.clientWidth ? 0 : -1; };
  new ResizeObserver(reach).observe(scroll);
  // `middle`: a narrow screen shows the middle of the drawing first.
  if (middle) requestAnimationFrame(() => {
    scroll.scrollLeft = (scroll.scrollWidth - scroll.clientWidth) / 2;
  });
  fig.classList.add("fig");
  fig.replaceChildren(make("figcaption", { textContent: title }),
    make("p", { className: "hint", textContent: "Swipe the drawing sideways to see all of it." }), scroll, say, bar);
  return { fig, say, bar, stage: new Stage(svg, w, h) };
}

/** A figure that tells a story in steps. Each step changes some of the
 * state (`st`); `draw(state)` turns the state into nodes. */
function story(id, { title, alt, w = 960, h, steps, draw, middle, hold = 3600 }) {
  const f = frame(id, title, alt, w, h, middle);
  const states = [];
  for (const s of steps) states.push({ ...states.at(-1), ...s.st });
  let at = 0, timer = null;

  const play = make("button", { onclick: () => timer ? stop() : start() });
  const back = make("button", { className: "plain", textContent: "Back", onclick: () => { stop(); go(at - 1); } });
  const next = make("button", { className: "plain", textContent: "Next", onclick: () => { stop(); go(at + 1); } });
  const dots = steps.map((s, i) => {
    const b = make("button", { onclick: () => { stop(); go(i); } });
    b.setAttribute("aria-label", `Step ${i + 1} of ${steps.length}`);
    return b;
  });
  f.bar.append(play, back, next, make("div", { className: "steps" }, ...dots));

  function go(i) {
    at = Math.max(0, Math.min(steps.length - 1, i));
    f.stage.draw(draw(states[at], at), 800);
    f.say.textContent = steps[at].say;
    back.disabled = at === 0;
    next.disabled = at === steps.length - 1;
    dots.forEach((d, j) => {
      d.classList.toggle("past", j <= at);
      if (j === at) d.setAttribute("aria-current", "step"); else d.removeAttribute("aria-current");
    });
    label();
  }
  function label() {
    play.textContent = timer ? "Pause" : at === steps.length - 1 ? "Play again" : "Play";
  }
  // Longer captions stay longer.
  function queue() {
    timer = setTimeout(() => {
      go(at + 1);
      if (at === steps.length - 1) stop(); else queue();
    }, Math.max(hold, steps[at].say.length * 52));
    label();
  }
  function start() {
    if (at === steps.length - 1) { go(0); queue(); return; }
    go(at + 1);
    if (at < steps.length - 1) queue();
  }
  function stop() { clearTimeout(timer); timer = null; label(); }
  go(0);
  return { go, steps };
}

/** A figure the reader operates. `setup(sim)` adds the controls. */
function sim(id, { title, alt, w = 960, h, middle, setup }) {
  const f = frame(id, title, alt, w, h, middle);
  const controls = [];
  let busy = false;
  const s = {
    bar: f.bar,
    draw: (nodes, dur) => f.stage.draw(nodes, dur),
    say: t => { f.say.textContent = t; },
    wait: ms => wait(calm.matches ? Math.min(ms, 350) : ms),
    /** A button; all controls are off while its action runs. */
    button(label, act, { cls = "", when } = {}) {
      const b = make("button", { textContent: label, className: cls });
      controls.push({ el: b, when });
      b.onclick = () => s.run(act);
      f.bar.append(b);
      return b;
    },
    toggle(label, on, act) {
      const i = make("input", { type: "checkbox", checked: on });
      i.onchange = () => act(i.checked);
      controls.push({ el: i });
      f.bar.append(make("label", {}, i, label));
      return i;
    },
    async run(act) {
      if (busy) return;
      busy = true; s.sync();
      try { await act(); } finally { busy = false; s.sync(); }
    },
    sync() {
      for (const c of controls) c.el.disabled = busy || (c.when ? !c.when() : false);
    },
  };
  setup(s);
  s.sync();
  return s;
}
