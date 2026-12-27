// The chart kit of the benchmark pages. It draws with the parts of kit.js.
//
//  RESULTS.<name>  the numbers, in js/results/<name>.js, which come after this
//                  file: { date, version, log, machine, build, limits, tables }.
//                  `version` is a commit, or "PR 7" for the code of a pull
//                  request if the log names no commit. A table
//                  is { unit, runs, series, rows }, and a row is
//                  [name, value, value, ...]. A name can have two parts, and a
//                  value is a number, or [value, lowest, highest]. `digits` in
//                  a table sets how many decimals are shown. `apart` is the
//                  first row that ran on all 32 cores, and not on 24 of them.
//  chart()         a chart with its controls, its key, its source and a table.
//  <p data-measured="scan">  gets a line that says when RESULTS.scan was measured
//                  and with which version. Several names have a space between.
//
// A chart is as wide as the page allows, so it has to be drawn for each width.
"use strict";

const RESULTS = {};

const versionName = v => v.startsWith("PR ") ? v.replace("PR ", "pull request #") : "version " + v;
addEventListener("DOMContentLoaded", () => document.querySelectorAll("[data-measured]").forEach(p => {
  const sources = p.dataset.measured.split(" ").map(name => RESULTS[name]), once = key => [...new Set(sources.map(s => s[key]))];
  const links = once("version").map(v => make("a", { textContent: versionName(v),
    href: "https://github.com/inno-rs/inno-rs/" + (v.startsWith("PR ") ? v.replace("PR ", "pull/") : "commit/" + v) }));
  p.style.marginBottom = "1.6em";
  p.append(`Measured on ${once("date").join(", and on ")}, with `, ...links.flatMap((a, i) => i ? [" and ", a] : [a]), ". ",
    make("a", { href: "#measured", textContent: "How it was measured" }));
}));

// What is measured. The same thing looks the same on every page. The palette
// has only three violets that are easy to tell apart, so each line and bar also
// has a mark or a name. Hollow marks and dashed lines are a second kind of the
// same thing. Yellow is only for what the reader is looking at.
const WHO = {
  hash: { name: "hash table", fill: C.sheet, mark: "circle" },
  vmcache: { name: "vmcache", fill: C.violet, mark: "square" },
  array: { name: "array", fill: C.old, mark: "triangle" },
  "hash+call": { name: "hash table, a thread for every call", fill: C.sheet, mark: "circle", hollow: true },
  before: { name: "typed keys, before", fill: C.old, mark: "square" },
  typed: { name: "typed keys, new code", fill: C.old, mark: "square", hollow: true },
  normalised: { name: "normalised keys", fill: C.sheet, mark: "circle" },
  gain: { name: "normalised keys", fill: C.sheet, mark: "circle" },
};
WHO["typed-search"] = { ...WHO.before, name: "typed keys" };
for (const pool of ["hash", "vmcache"]) {
  WHO[pool + "+lru"] = { ...WHO[pool], name: WHO[pool].name + ", LRU" };
  WHO[pool + "+clock"] = { ...WHO[pool], name: WHO[pool].name + ", clock", hollow: true };
}

const middle = v => Array.isArray(v) ? v[0] : v;
const spread = v => Array.isArray(v) ? v.slice(1) : [v, v];
/** 210513 as 210,513, and as many decimals as `like` has. */
const show = (v, digits = 0) => v.toLocaleString("en", { minimumFractionDigits: digits, maximumFractionDigits: digits }).replace("-", "\u2212");
const signed = (v, digits) => (v > 0 ? "+" : "") + show(v, digits);
const decimals = table => table.digits ?? Math.max(...table.rows.flatMap(r => r.slice(1).flat()).map(v => (String(v).split(".")[1] || "").length));

/** The mark of a thing. (x, y) is its centre. */
function mark(id, x, y, who, o = {}) {
  const d = { circle: "M-5 0A5 5 0 1 1 5 0A5 5 0 1 1 -5 0Z", square: "M-4.6 -4.6H4.6V4.6H-4.6Z", triangle: "M0 -5.8L5.6 4.4H-5.6Z" }[who.mark];
  return shape(id, x, y, d, who.hollow ? C.well : who.fill, { stroke: who.hollow ? who.fill : C.well, sw: 2, ...o });
}

/** Round steps from 0, or from below it, to `max`. */
function ticks(min, max, about) {
  const rough = (max - min) / about, ten = 10 ** Math.floor(Math.log10(rough));
  const step = [1, 2, 5, 10].find(n => n * ten >= rough) * ten, out = [];
  for (let i = Math.ceil(min / step - 1e-9); i * step <= max * (1 + 1e-9); i++) out.push(i * step + 0);   // and not -0
  return out;
}

/** A chart in <figure id>.
 *
 *  source   one of RESULTS
 *  pick     [{ name, options: [[value, label], ...], start }]: the controls. At
 *           the beginning, `start` is on, or else the first option.
 *  view     (choices) => { table, kind, title, say, max, series, tables }
 *    kind     "bars": a row for each name, and a bar for each series.
 *             "range": one series, each value with its lowest and highest.
 *             "lines": the names are numbers of threads, along the bottom.
 *             "stack": a row for each name, and one bar with all series in it.
 *    say      what the chart shows. It stands below until the reader chooses a
 *             row.
 *    read     (row) => what stands there for a row, if not just its values.
 *    series   which columns are drawn. All of them, unless given.
 *    max      the end of the scale, if it must not change with the choices.
 *  who      { series: ... }: what is only measured on this page, as in WHO */
function chart(id, { title, alt, source, pick = [], view, who: own = {} }) {
  const WHOS = { ...WHO, ...own };
  const f = frame(id, { title, alt, h: 300 });
  f.fig.classList.add("chart");
  const svg = f.stage.svg, choices = pick.map(p => p.start ?? p.options[0][0]);
  const name = make("p", { className: "charttitle" }), key = make("div", { className: "chartkey" });
  f.box.prepend(name, key);
  const from = make("p", { className: "chartsource" });
  const numbers = make("div", { className: "table" });
  f.fig.append(from, make("details", { className: "numbers" }, make("summary", { textContent: "The exact numbers" }), numbers));

  pick.forEach((p, i) => {
    const row = f.group(p.name);
    const buttons = p.options.map(([value, s]) => f.button(row, s, () => { choices[i] = value; press(); at = null; update(); }));
    const press = () => buttons.forEach((b, k) => b.setAttribute("aria-pressed", p.options[k][0] === choices[i]));
    press();
  });

  let v, table, digits, series, width = 0, at = null, spots = [];

  function update(dur = 700) {
    v = view(...choices);
    table = v.data ?? source.tables[v.table];
    digits = decimals(table);
    series = v.series ?? table.series;
    name.textContent = v.title;
    key.replaceChildren(...(series.length > 1 ? series.map(s => sample(WHOS[s], v.kind)) : []));
    from.replaceChildren(`${source.date}, ${versionName(source.version)}. ${source.machine}, ${source.build}. ${table.limits ?? source.limits}. ${table.runs}. `,
      make("a", { href: source.log, textContent: "The entry in the log" }));
    from.firstChild.data = from.firstChild.data.replace(/\. [a-z]/g, s => s.toUpperCase());
    list();
    draw(dur);
  }

  /** One thing in the key above the chart. */
  function sample(who, kind) {
    const el = document.createElementNS(SVG, "svg");
    el.setAttribute("viewBox", "0 0 30 14");
    el.setAttribute("aria-hidden", "true");
    const s = new Stage(el, 30, 14);
    s.draw(kind === "lines" ? [line("l", 1, 7, 29, 7, { stroke: who.fill, dash: who.hollow ? "5 5" : null }), mark("m", 15, 7, who)]
      : bar("b", 1, 2, 28, 10, who), 0);
    return make("span", {}, el, who.name);
  }

  /** The same numbers as a table, with the range where there is one. */
  function list() {
    const head = make("tr", {}, make("th", { textContent: v.kind === "lines" ? "Threads" : table.unit }), ...series.map(s => make("th", { textContent: WHOS[s].name })));
    const one = v.kind === "range" ? signed : show;
    const value = x => Array.isArray(x) ? `${one(x[0], digits)} (${one(x[1], digits)} to ${one(x[2], digits)})` : one(x, digits);
    numbers.replaceChildren(make("table", {}, make("thead", {}, head), make("tbody", {}, ...table.rows.map(([n, ...values]) =>
      make("tr", {}, make("th", { textContent: [n].flat().join(", ") }), ...series.map(s => make("td", { textContent: value(values[table.series.indexOf(s)]) })))))));
  }

  const value = (row, s) => table.rows[row][1 + table.series.indexOf(s)];
  const rowName = i => v.kind === "lines" ? `${table.rows[i][0]} thread${table.rows[i][0] > 1 ? "s" : ""}` : [table.rows[i][0]].flat().join(", ");
  const read = i => v.read ? v.read(i) : rowName(i) + ": " + series.map(s => {
    const x = value(i, s);
    return v.kind === "range" ? `${signed(x[0], digits)} %, and in the single rounds from ${signed(x[1], digits)} to ${signed(x[2], digits)}\u00a0%`
      : (series.length > 1 ? WHOS[s].name + " " : "") + show(middle(x), digits) + (Array.isArray(x) ? ` (${show(x[1], digits)} to ${show(x[2], digits)})` : "");
  }).join("; ") + (v.kind === "range" ? "." : ` ${table.unit}.`);

  /** A bar with a round end. A hollow one is a second kind of the same thing. */
  function bar(id, x, y, w, h, who) {
    return rect(id, x + (who.hollow ? 1 : 0), y + (who.hollow ? 1 : 0), Math.max(w - (who.hollow ? 2 : 0), 1), h - (who.hollow ? 2 : 0),
      who.hollow ? C.slot : who.fill, { r: w < 14 ? 1 : 3, ...(who.hollow && { stroke: who.fill, sw: 2 }) });
  }

  function draw(dur = 0) {
    if (!width) return;
    const { nodes, h } = (v.kind === "lines" ? lines : rows)();
    svg.setAttribute("viewBox", `0 0 ${width} ${h}`);
    f.draw(nodes, dur);
    f.say(at === null ? v.say : read(at));
    const count = table.rows.length;
    for (const [k, x] of Object.entries({ valuemin: 1, valuemax: count, valuenow: (at ?? 0) + 1, valuetext: at === null ? v.say : read(at) })) svg.setAttribute("aria-" + k, x);
  }

  /** From the lowest to the highest round. */
  function whisker(id, x1, y1, x2, y2) {
    return Math.abs(x2 - x1 + y2 - y1) > 3 && [
      line("w" + id, x1, y1, x2, y2, { stroke: C.well, sw: 6 }),
      line("x" + id, x1, y1, x2, y2, { stroke: C.lilac, sw: 2 }),
    ];
  }

  const thousands = n => n >= 1e6 ? show(n / 1e6, n % 1e6 ? 1 : 0) + "M" : show(n / 1000) + (n ? "K" : "");

  /** The bars and the ranges: one row below the other. */
  function rows() {
    const stack = v.kind === "stack", bars = stack ? 1 : series.length;
    const sum = i => series.reduce((n, s) => n + middle(value(i, s)), 0);
    const narrow = width < 560, all = table.rows.flatMap((_, i) => stack ? sum(i) : series.map(s => value(i, s))).flat();
    const ranges = v.kind === "range", BAR = 13, TOP = 12;
    const left = narrow ? 14 : ranges ? 256 : 226, right = ranges ? 74 : 66;
    const least = Math.min(0, ...all), most = v.max ?? Math.max(...all);
    const scale = ticks(least, most, narrow ? 3 : 5), step = scale[1] - scale[0];
    const lo = least * 1.1;
    const X = n => left + (n - lo) / (most - lo) * (width - left - right);
    const each = (narrow ? 20 : 0) + (ranges ? 16 : bars * BAR) + (bars > 1 || narrow ? 20 : 16);
    const bottom = TOP + table.rows.length * each;
    spots = table.rows.map((_, i) => ({ y: TOP + (i + .5) * each }));
    const short = n => most >= 10000 ? thousands(n) : ranges ? signed(n) + " %" : show(n, Number.isInteger(step) ? 0 : 1);
    return {
      h: bottom + 34,
      nodes: [
        at !== null && rect("look", 4, TOP + at * each, width - 8, each, C.slot, { r: 6, dur: 0 }),
        at !== null && rect("look.b", 4, TOP + at * each + 5, 3, each - 10, C.yellow, { r: 1.5, dur: 0 }),
        scale.map(n => [
          line("grid" + n, X(n), TOP, X(n), bottom, { stroke: n ? C.board : C.edge, sw: n ? 1 : 1.5 }),
          label("tick" + n, X(n), bottom + 20, short(n), { anchor: "middle" }),
        ]),
        table.rows.map(([n], i) => {
          const [main, more] = [n].flat(), y = TOP + i * each + (each - (narrow ? 20 : 0) - (ranges ? 16 : bars * BAR)) / 2;
          const in_ = y + (narrow ? 20 : 0), mid = in_ + (ranges ? 8 : bars * BAR / 2);
          // One part of the name below the other if there is room for that.
          const tall = !narrow && bars > 1;
          return [
            // Without it, the lines of the scale would go through the name.
            narrow && rect("nb" + i, 17, y - 1, 7 + main.length * 8.4 + (more ? 15 + more.length * 7.3 : 0), 17, at === i ? C.slot : C.well, { r: 0, dur: 0 }),
            text("n" + i, narrow ? 20 : 14, narrow ? y + 11 : tall ? mid - 4 : mid + 5, main, { size: 14 }),
            more && label("m" + i, tall ? 14 : (narrow ? 20 : 14) + (main.length + 1.5) * 8.4, narrow ? y + 11 : tall ? mid + 13 : mid + 4, more),
            stack && series.reduce(([x, out], s) => {
              const w = X(middle(value(i, s))) - X(0);
              return [x + w, [...out, w > 1 && bar(`b${i}.${s}`, x, in_, w - 1, BAR - 2, WHOS[s])]];
            }, [X(0), []])[1],
            stack && text("v" + i, X(sum(i)) + 7, in_ + 10, show(sum(i), digits), { size: 12 }),
            !stack && series.map((s, k) => {
              const x = value(i, s), who = WHOS[s], id = i + "." + k;
              if (ranges) return [
                line("r" + id, X(x[1]), mid, X(x[2]), mid, { stroke: C.edge, sw: 5 }),
                mark("d" + id, X(x[0]), mid, who),
                text("v" + id, width - 10, mid + 5, signed(x[0], digits) + " %", { size: 13, anchor: "end" }),
              ];
              const end = X(middle(x)), y = in_ + k * BAR, [lo, hi] = spread(x).map(X);
              // Numbers at all bars only where there are few of them.
              const said = series.length < 3 && table.rows.length * series.length < 13 || at === i;
              return [
                middle(x) > 0 && bar("b" + id, X(0), y, end - X(0), BAR - 2, who),
                whisker(id, lo, y + 5.5, hi, y + 5.5),
                said && text("v" + id, Math.max(end, hi) + 7, y + 10, show(middle(x), digits), { size: 12 }),
              ];
            }),
          ];
        }),
      ],
    };
  }

  /** The lines over the number of threads. */
  function lines() {
    const narrow = width < 560, TOP = 20, H = narrow ? 270 : 300, left = 46, right = narrow ? 18 : 170;
    const most = (v.max ?? Math.max(...table.rows.flatMap((_, i) => series.map(s => value(i, s))).flat())) * 1.06, bottom = TOP + H;
    const X = i => left + 14 + i * (width - left - right - 14) / (table.rows.length - 1), Y = n => bottom - middle(n) / most * H;
    spots = table.rows.map((_, i) => ({ x: X(i) }));
    const last = table.rows.length - 1;
    // Names at the ends of the lines, moved apart where they would touch.
    const ends = series.map(s => ({ s, y: Y(value(last, s)) })).sort((a, b) => a.y - b.y);
    ends.forEach((e, i) => { e.at = Math.max(e.y, i ? ends[i - 1].at + 18 : 0); });
    const over = Math.max(0, ends.at(-1).at - bottom);
    const scale = ticks(0, most, 5), small = scale[1] < 1;
    return {
      h: bottom + 48,
      nodes: [
        scale.map(n => [
          line("grid" + n.toFixed(3), left, Y(n), width - right + 4, Y(n), { stroke: n ? C.board : C.edge, sw: n ? 1 : 1.5 }),
          label("tick" + n.toFixed(3), left - 8, Y(n) + 4, most >= 10000 ? thousands(n) : show(n, small ? 1 : 0), { anchor: "end" }),
        ]),
        table.rows.map(([n], i) => label("th" + i, X(i), bottom + 20, n, { anchor: "middle", fill: at === i ? C.light : C.dim })),
        label("threads", (left + width - right) / 2, bottom + 40, "threads", { anchor: "middle" }),
        at !== null && line("look", X(at), TOP, X(at), bottom, { stroke: C.yellow, sw: 1.5, dur: 0 }),
        // Points that were measured on other cores are not joined by a line.
        table.apart && [
          line("apart", (X(table.apart - 1) + X(table.apart)) / 2, 0, (X(table.apart - 1) + X(table.apart)) / 2, bottom, { stroke: C.edge, sw: 1 }),
          label("few", (X(table.apart - 1) + X(table.apart)) / 2 - 8, 11, "24 cores", { anchor: "end" }),
          label("all", (X(table.apart - 1) + X(table.apart)) / 2 + 8, 11, "32 cores"),
        ],
        series.map(s => table.rows.slice(1).map((_, i) => i + 1 !== table.apart &&
          line(`l${s}${i}`, X(i), Y(value(i, s)), X(i + 1), Y(value(i + 1, s)), { stroke: WHOS[s].fill, dash: WHOS[s].hollow ? "6 6" : null }))),
        series.map(s => table.rows.map((_, i) => whisker(s + i, X(i), Y(spread(value(i, s))[0]), X(i), Y(spread(value(i, s))[1])))),
        series.map(s => table.rows.map((_, i) => mark(`p${s}${i}`, X(i), Y(value(i, s)), WHOS[s]))),
        !narrow && ends.map(e => [
          line("e" + e.s, X(last) + 9, e.y, X(last) + 24, e.at - over, { stroke: C.edge, sw: 1 }),
          text("en" + e.s, X(last) + 29, e.at - over + 4, WHOS[e.s].name, { size: 12 }),
        ]),
      ],
    };
  }

  // The row that the pointer or the arrow keys have reached.
  const look = i => { if (i !== at) { at = i; draw(); } };
  const point = e => {
    const box = svg.getBoundingClientRect(), k = width / box.width, x = (e.clientX - box.x) * k, y = (e.clientY - box.y) * k;
    const far = spots.map(s => Math.abs("x" in s ? s.x - x : s.y - y));
    look(far.indexOf(Math.min(...far)));
  };
  svg.addEventListener("pointermove", point);
  svg.addEventListener("pointerdown", point);
  svg.addEventListener("pointerleave", e => { if (e.pointerType !== "touch") look(null); });
  svg.addEventListener("keydown", e => {
    const last = table.rows.length - 1, i = at ?? -1;
    const to = { ArrowDown: i + 1, ArrowRight: i + 1, ArrowUp: i - 1, ArrowLeft: i - 1, Home: 0, End: last, Escape: null }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    look(to === null ? null : Math.max(0, Math.min(last, to)));
  });
  svg.addEventListener("blur", () => look(null));
  svg.tabIndex = 0;
  svg.setAttribute("role", "slider");
  f.panel.hidden = !pick.length;

  new ResizeObserver(() => {
    const w = Math.round(svg.parentNode.clientWidth);
    if (w && w !== width) { width = w; draw(); }
  }).observe(svg.parentNode);
  update(0);
  return f;
}
