// What the two pages about the layout of a page share: reading the real page in
// page-bytes.js, and searching it. Both searches work on positions in key
// order, where 0 is infimum and the last one is supremum.
"use strict";

const hex2 = b => b.toString(16).toUpperCase().padStart(2, "0");
const hexes = bytes => [...bytes].map(hex2).join(" ");
/** The number in `n` bytes at `at`, as the engine writes it: big-endian. */
const num = (at, n = 2, p = PAGE) => p.subarray(at, at + n).reduce((v, b) => v * 256 + b, 0);
const ascii = bytes => String.fromCharCode(...bytes);
const INFIMUM = 99, SUPREMUM = 112, TRAILER = 16376, SLOTS = num(38), HEAP_TOP = num(40), LINE = 64;
const slotAt = n => TRAILER - 2 * (n + 1);
const nextOf = at => (at + num(at - 2)) % 16384;

/** A row of the page, given its origin. */
function rowAt(at) {
  const isNull = PAGE[at - 6] & 1, len = isNull ? 0 : PAGE[at - 7];
  return {
    at, start: at - (isNull ? 6 : 7), end: at + 21 + len, id: num(at, 4) - 2 ** 31, owned: PAGE[at - 5] & 15, heap: num(at - 4) >> 3,
    owner: isNull ? null : ascii(PAGE.subarray(at + 17, at + 17 + len)), balance: num(at + 17 + len, 4) - 2 ** 31,
  };
}
/** Every record in key order, and for each slot the position of its record. */
const ROWS = [{ at: INFIMUM, owned: 1, heap: 0, name: "infimum" }];
for (let at = nextOf(INFIMUM); at !== SUPREMUM; at = nextOf(at)) ROWS.push(rowAt(at));
ROWS.push({ at: SUPREMUM, owned: PAGE[SUPREMUM - 5] & 15, heap: 1, name: "supremum" });
const SLOT_POS = Array.from({ length: SLOTS }, (_, n) => ROWS.findIndex(r => r.at === num(slotAt(n))));

/** Below 0, 0 or above 0, as the first byte that differs says. */
const byteOrder = (a, b) => {
  const i = a.findIndex((x, j) => x !== b[j]);
  return i < 0 ? a.length - b.length : i < b.length ? a[i] - b[i] : 1;
};

/** The search in the plain format (search_normalized in src/page/page0cur.rs), for the
 *  last record that isn't larger than `key`. `keys[pos]` are the keys of the
 *  records, without infimum and supremum. Gives the comparisons made:
 *  { pos, slot (null in the walk), order, low, up: the slots left after it }. */
function halveAndWalk(keys, key, low = 0, up = SLOTS - 1) {
  const seen = [];
  const compare = (pos, slot) => { const order = byteOrder(key, keys[pos]); seen.push({ pos, slot, order }); return order >= 0; };
  while (up - low > 1) {
    const mid = (low + up) >> 1;
    if (compare(SLOT_POS[mid], mid)) low = mid; else up = mid;
    Object.assign(seen.at(-1), { low, up });
  }
  let pos = SLOT_POS[low];
  while (pos + 1 < SLOT_POS[up] && compare(pos + 1, null)) pos++;
  return { seen, low, up, pos };
}

// For the pages about key prefixes: other keys for the 300 rows, encoded as in
// src/rem/rem0key.rs.
const bytesOf = s => [...new TextEncoder().encode(s)], four = n => [24, 16, 8, 0].map(s => n >>> s & 255);
const flipped = n => [128, ...four(n).slice(1)];           // INT UNSIGNED, up to 2 ** 24
const IDS = ROWS.slice(1, -1).map(r => r.id);
const CITIES = ["Berlin", "Madrid", "Oslo"], city = id => CITIES[id * 7 % 3];
const user = id => "user" + String(id).padStart(6, "0");
// name: the key of a row, and what to call it. All columns are NOT NULL.
const TYPES_OF_KEY = {
  "INT": { key: flipped, name: String },
  "BIGINT": { key: id => [128, 0, 0, 0, ...four(id)], name: String },
  "text": { key: id => [...bytesOf(user(id)), 0x20, 1], name: user },
  "city and id": { key: id => [...bytesOf(city(id)), 0x20, 1, ...flipped(id)], name: id => `${city(id)} ${id}`, ids: [...IDS].sort((a, b) => CITIES.indexOf(city(a)) - CITIES.indexOf(city(b)) || a - b) },
};
/** Puts the keys of a type on the page, and finds what they all begin with. */
function pageOf(type) {
  const { key, name, ids = IDS } = TYPES_OF_KEY[type], keys = [null, ...ids.map(key), null];
  let shared = 0;
  while (keys.slice(1, -1).every(k => k[shared] === keys[1][shared])) shared++;
  return { type, keys, ids, shared, name: pos => pos === 0 ? "infimum" : pos === keys.length - 1 ? "supremum" : name(ids[pos - 1]) };
}
const next4 = (key, from) => [0, 1, 2, 3].map(i => key[from + i] ?? 0);
