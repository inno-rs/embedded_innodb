//! A prototype of 4-byte key prefixes in the page directory (issue #304,
//! docs/design/key-prefixes.md). Only the benchmark and its test use it;
//! the engine neither writes nor reads these arrays.
//!
//! The arrays lie in the free space of a real page, in two copies: one
//! entry per directory slot, and one per record. From the end of the page
//! down:
//!
//! ```text
//! | ... free | shared | record prefixes | record pointers
//!            | shared | slot prefixes   | directory | trailer |
//! ```
//!
//! - *directory*: that of InnoDB, 2 bytes per slot;
//! - *slot prefixes*: 4 bytes for every slot but infimum and supremum;
//! - *record pointers*, *record prefixes*: 2 and 4 bytes for every record;
//! - *shared*: [`SHARED`] bytes. The last two are the length of the prefix
//!   that all keys of the page share, and its bytes end right before them,
//!   so that a short one is in the cache line of the first prefixes.
//!
//! A record pointer array would replace the directory. It is as close to
//! its prefixes here as it would be then. Prefixes and pointers go up with
//! the key and with the address, as little-endian integers. All places
//! follow from two counts of the page header, which are in one cache line.
#![allow(dead_code)] // the benchmark and the test use different parts

use std::cmp::Ordering;

use innodb::{
    data::data0types::{DATA_INT, DATA_NOT_NULL, DATA_VARCHAR, DTuple},
    page::{
        page0cur::{
            MatchCache, PAGE_CUR_G, PAGE_CUR_GE, PAGE_CUR_LE, page_cur_search,
            page_cur_tuple_insert_logged,
        },
        page0page::{
            PAGE_DIR, PAGE_DIR_SLOT_SIZE, PAGE_HEAP_TOP, page_create,
            page_dir_get_n_slots, page_dir_slot_get_rec, page_get_infimum_rec,
            page_get_n_recs, page_get_supremum_rec, page_get_user_recs,
            page_header_get_field, page_rec_get_next,
        },
        page0types::NoLog,
    },
    rem::{
        rem0cmp::TupleKey,
        rem0key::{KeyCol, cmp_key},
        rem0rec::{REC_INFO_MIN_REC_FLAG, rec_get_info_bits, rec_get_offsets},
        rem0types::{
            DICT_CLUSTERED, DICT_NORMALIZED, DICT_UNIQUE, FieldDef, IndexDef,
        },
    },
};
use rand::{Rng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;

pub const PAGE_SIZE: usize = 16384;
/// Bytes for the shared prefix and its length.
pub const SHARED: usize = 64;

/// The encoded key fields of a row.
pub type Key = Vec<Vec<u8>>;

// ---------------------------------------------------------------------------
// The arrays.

/// Prefixes in key order, and what all keys of the page start with.
#[derive(Clone, Copy)]
pub struct Prefixes<'a> {
    pub shared: &'a [u8],
    pub array: &'a [[u8; 4]],
}

/// The `n` prefixes that end at `end`, and the shared prefix below them.
#[inline]
fn prefixes_at(p: &[u8], end: usize, n: usize) -> Prefixes<'_> {
    let start = end - 4 * n;
    let len = u16::from_le_bytes([p[start - 2], p[start - 1]]) as usize;
    Prefixes {
        shared: &p[start - 2 - len..start - 2],
        array: p[start..end].as_chunks().0,
    }
}

#[inline]
fn directory_start(n_slots: usize) -> usize {
    PAGE_SIZE - PAGE_DIR - PAGE_DIR_SLOT_SIZE * n_slots
}

/// The prefixes of the directory slots, without infimum and supremum.
#[inline]
pub fn slot_prefixes(p: &[u8]) -> Prefixes<'_> {
    let n_slots = page_dir_get_n_slots(p);
    prefixes_at(p, directory_start(n_slots), n_slots - 2)
}

/// The pointers and the prefixes of all records.
#[inline]
pub fn rec_prefixes(p: &[u8]) -> (&[[u8; 2]], Prefixes<'_>) {
    let n_slots = page_dir_get_n_slots(p);
    let n = page_get_n_recs(p);
    let end = directory_start(n_slots) - 4 * (n_slots - 2) - SHARED;
    let pointers = end - 2 * n;
    (p[pointers..end].as_chunks().0, prefixes_at(p, pointers, n))
}

/// The key bytes of `rec`.
fn rec_key<'a>(p: &'a [u8], index: &IndexDef, rec: usize) -> &'a [u8] {
    let offsets = rec_get_offsets(p, rec, index, index.n_uniq).unwrap();
    let (at, len) = offsets.nth(index.n_uniq - 1);
    &p[rec..rec + at + len.unwrap()]
}

/// The shared prefix of the page's keys (at most `max` bytes), and the
/// prefixes of `recs` after it.
pub fn make_prefixes(
    p: &[u8],
    index: &IndexDef,
    recs: &[usize],
    max: usize,
) -> (Vec<u8>, Vec<[u8; 4]>) {
    let all = page_get_user_recs(p).unwrap();
    let mut shared: &[u8] = &[];
    if let (Some(&first), Some(&last)) = (all.first(), all.last()) {
        // The keys are sorted, so these two decide.
        let (a, b) = (rec_key(p, index, first), rec_key(p, index, last));
        let n = a.iter().zip(b).take_while(|(a, b)| a == b).count();
        shared = &a[..n.min(max)];
    }
    let prefix = |&rec: &usize| {
        let key = &rec_key(p, index, rec)[shared.len()..];
        first_4(key, 0).to_le_bytes()
    };
    (shared.to_vec(), recs.iter().map(prefix).collect())
}

/// The records of the directory slots, without infimum and supremum.
pub fn slot_recs(p: &[u8]) -> Vec<usize> {
    let last = page_dir_get_n_slots(p) - 1;
    (1..last).map(|i| page_dir_slot_get_rec(p, i)).collect()
}

/// Writes both sets of arrays into the free space of `p`. Returns whether
/// there is room.
pub fn write_arrays(p: &mut [u8], index: &IndexDef, max: usize) -> bool {
    let (slots, recs) = (slot_recs(p), page_get_user_recs(p).unwrap());
    let end = directory_start(slots.len() + 2);
    let need = 4 * slots.len() + 6 * recs.len() + 2 * SHARED;
    if page_header_get_field(p, PAGE_HEAP_TOP) + need > end {
        return false;
    }
    let mut put = |end: usize, recs: &[usize]| {
        let (shared, array) = make_prefixes(p, index, recs, max);
        let start = end - 4 * array.len();
        p[start..end].copy_from_slice(array.as_flattened());
        let len = (shared.len() as u16).to_le_bytes();
        p[start - 2..start].copy_from_slice(&len);
        p[start - 2 - shared.len()..start - 2].copy_from_slice(&shared);
        start - SHARED
    };
    let end = put(end, &slots);
    let pointers = end - 2 * recs.len();
    put(pointers, &recs);
    for (at, rec) in (pointers..end).step_by(2).zip(recs) {
        p[at..at + 2].copy_from_slice(&(rec as u16).to_le_bytes());
    }
    true
}

// ---------------------------------------------------------------------------
// The searches.

/// The first 4 bytes of `key` as a number, filled up with `pad`.
#[inline]
fn first_4(key: &[u8], pad: u8) -> u32 {
    if let Some(b) = key.first_chunk() {
        return u32::from_be_bytes(*b);
    }
    let mut b = [pad; 4];
    b[..key.len()].copy_from_slice(key);
    u32::from_be_bytes(b)
}

/// Counts the prefixes below `lo`, and those not above `hi`.
pub trait Count {
    fn count(array: &[[u8; 4]], lo: u32, hi: u32) -> (usize, usize);
}

/// A plain loop, which the compiler vectorises for the baseline CPU.
pub struct Loop;

impl Count for Loop {
    #[inline]
    fn count(array: &[[u8; 4]], lo: u32, hi: u32) -> (usize, usize) {
        let (mut below, mut above) = (0u32, 0u32);
        for &b in array {
            let x = u32::from_le_bytes(b);
            below += u32::from(x < lo);
            above += u32::from(x > hi);
        }
        (below as usize, array.len() - above as usize)
    }
}

/// AVX2 if the CPU has it, otherwise [`Loop`].
pub struct Avx2;

impl Count for Avx2 {
    #[inline]
    fn count(array: &[[u8; 4]], lo: u32, hi: u32) -> (usize, usize) {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has AVX2.
            return unsafe { count_avx2(array, lo, hi) };
        }
        Loop::count(array, lo, hi)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn count_avx2(array: &[[u8; 4]], lo: u32, hi: u32) -> (usize, usize) {
    use std::arch::x86_64::*;
    // There is only a signed comparison, so flip the sign bits.
    let flip = _mm256_set1_epi32(i32::MIN);
    let lo8 = _mm256_xor_si256(_mm256_set1_epi32(lo as i32), flip);
    let hi8 = _mm256_xor_si256(_mm256_set1_epi32(hi as i32), flip);
    let (chunks, rest) = array.as_chunks::<8>();
    let (mut below, mut above) =
        (_mm256_setzero_si256(), _mm256_setzero_si256());
    for c in chunks {
        // SAFETY: `c` has 32 bytes, and the load needs no alignment.
        let x = unsafe { _mm256_loadu_si256(c.as_ptr().cast()) };
        let x = _mm256_xor_si256(x, flip);
        // A lane of a comparison is -1 where it holds.
        below = _mm256_sub_epi32(below, _mm256_cmpgt_epi32(lo8, x));
        above = _mm256_sub_epi32(above, _mm256_cmpgt_epi32(x, hi8));
    }
    let sum = |x: __m256i| {
        // SAFETY: both have 32 bytes, and any bytes are integers.
        let lanes: [u32; 8] = unsafe { std::mem::transmute(x) };
        lanes.iter().sum::<u32>() as usize
    };
    let (rest_below, rest_not_above) = Loop::count(rest, lo, hi);
    (sum(below) + rest_below, 8 * chunks.len() - sum(above) + rest_not_above)
}

/// Halves the array, then looks at the few that are equal.
pub struct Halve;

impl Count for Halve {
    #[inline]
    fn count(array: &[[u8; 4]], lo: u32, hi: u32) -> (usize, usize) {
        let below = array.partition_point(|&b| u32::from_le_bytes(b) < lo);
        let equal = array[below..]
            .iter()
            .take_while(|&&b| u32::from_le_bytes(b) <= hi)
            .count();
        (below, below + equal)
    }
}

/// What the prefixes say: entries `..below` are below the key and entries
/// `not_above..` above it. The ones in between must be compared. Also the
/// bytes matched with the entries on both sides, if there are any.
pub struct Range {
    pub below: usize,
    pub not_above: usize,
    pub low: Option<usize>,
    pub up: Option<usize>,
}

#[inline]
pub fn prefix_range<C: Count>(key: &[u8], prefixes: Prefixes) -> Range {
    let Prefixes { shared, array } = prefixes;
    let n = array.len();
    let (order, matched) = cmp_key(key, shared);
    if matched < shared.len() && order != Ordering::Equal {
        // On one side of all records.
        let some = (n > 0).then_some(matched);
        return if order == Ordering::Less {
            Range { below: 0, not_above: 0, low: None, up: some }
        } else {
            Range { below: n, not_above: n, low: some, up: None }
        };
    }
    // A search key may be shorter than the keys of the records, if it has
    // fewer fields. Then it stands for all records that start with it.
    let rest = key.get(shared.len()..).unwrap_or(&[]);
    let (lo, hi) = (first_4(rest, 0), first_4(rest, 0xFF));
    let (below, not_above) = C::count(array, lo, hi);
    let matched = |i: usize, bound: u32| {
        let x = u32::from_le_bytes(array[i]) ^ bound;
        shared.len() + (x.leading_zeros() / 8) as usize
    };
    Range {
        below,
        not_above,
        low: (below > 0).then(|| matched(below - 1, lo)),
        up: (not_above < n).then(|| matched(not_above, hi)),
    }
}

/// A search key and the page's index.
pub struct Search<'a> {
    pub index: &'a IndexDef,
    pub tuple: &'a DTuple,
    pub key: &'a TupleKey,
    pub mode: usize,
}

impl Search<'_> {
    /// The comparison of `search_normalized`: whether `rec` is a lower
    /// limit, and the number of bytes matched.
    #[inline(always)]
    fn cmp(&self, p: &[u8], rec: usize, complete: &mut bool) -> (bool, usize) {
        let info = rec_get_info_bits(p, rec, self.index.comp);
        if info & REC_INFO_MIN_REC_FLAG != 0 {
            return (true, 0);
        }
        let (order, n) = cmp_key(self.key.bytes(), &p[rec..]);
        let is_low = match order {
            Ordering::Less => false,
            Ordering::Greater => true,
            Ordering::Equal => {
                *complete = self.key.is_complete(p, rec, self.index);
                *complete && matches!(self.mode, PAGE_CUR_G | PAGE_CUR_LE)
            }
        };
        (is_low, n)
    }

    /// The result, from the records on both sides.
    #[inline(always)]
    fn result(
        &self,
        (low_rec, low): (usize, Option<usize>),
        (up_rec, up): (usize, Option<usize>),
        complete: bool,
    ) -> (usize, MatchCache) {
        let mut m = MatchCache::default();
        let fields = |n| self.key.matched_fields(self.tuple, n, complete);
        if let Some(n) = up {
            (m.up_fields, m.up_bytes) = fields(n);
        }
        if let Some(n) = low {
            (m.low_fields, m.low_bytes) = fields(n);
        }
        (if self.mode <= PAGE_CUR_GE { up_rec } else { low_rec }, m)
    }

    /// With a prefix per directory slot. `visit` is called for every
    /// record whose key is compared.
    #[inline(always)]
    pub fn slots<C: Count>(
        &self,
        p: &[u8],
        prefixes: Prefixes,
        visit: impl FnMut(),
    ) -> (usize, MatchCache) {
        let r = prefix_range::<C>(self.key.bytes(), prefixes);
        self.in_slots(p, r, visit)
    }

    /// The loop of `search_normalized`, from the slots that `r` leaves.
    #[inline(always)]
    pub fn in_slots(
        &self,
        p: &[u8],
        r: Range,
        mut visit: impl FnMut(),
    ) -> (usize, MatchCache) {
        let mut complete = false;
        // The entries leave out the slot of infimum.
        let (mut low_slot, mut up_slot) = (r.below, r.not_above + 1);
        let mut low = (page_dir_slot_get_rec(p, low_slot), r.low);
        let mut up = (page_dir_slot_get_rec(p, up_slot), r.up);
        loop {
            let mid_slot = (low_slot + up_slot) / 2;
            let in_slot = mid_slot == low_slot;
            let mid = if in_slot {
                page_rec_get_next(p, low.0).unwrap()
            } else {
                page_dir_slot_get_rec(p, mid_slot)
            };
            if in_slot && mid == up.0 {
                break;
            }
            visit();
            let (is_low, n) = self.cmp(p, mid, &mut complete);
            if is_low {
                (low_slot, low) = (mid_slot, (mid, Some(n)));
            } else {
                if !in_slot {
                    up_slot = mid_slot;
                }
                up = (mid, Some(n));
            }
        }
        self.result(low, up, complete)
    }

    /// With a pointer and a prefix per record.
    #[inline(always)]
    pub fn recs<C: Count>(
        &self,
        p: &[u8],
        pointers: &[[u8; 2]],
        prefixes: Prefixes,
        mut visit: impl FnMut(),
    ) -> (usize, MatchCache) {
        let r = prefix_range::<C>(self.key.bytes(), prefixes);
        let mut complete = false;
        // Records `..low` are below the key, `up..` above it.
        let (mut low, mut up) = (r.below, r.not_above);
        let (mut low_n, mut up_n) = (r.low, r.up);
        while low < up {
            let mid = (low + up) / 2;
            let rec = u16::from_le_bytes(pointers[mid]) as usize;
            visit();
            let (is_low, n) = self.cmp(p, rec, &mut complete);
            if is_low {
                (low, low_n) = (mid + 1, Some(n));
            } else {
                (up, up_n) = (mid, Some(n));
            }
        }
        let rec = |i: usize| u16::from_le_bytes(pointers[i]) as usize;
        let low_rec =
            if low > 0 { rec(low - 1) } else { page_get_infimum_rec(p) };
        let up_rec = if up < pointers.len() {
            rec(up)
        } else {
            page_get_supremum_rec(p)
        };
        self.result((low_rec, low_n), (up_rec, up_n), complete)
    }
}

// ---------------------------------------------------------------------------
// Keys and pages.

pub const SHAPES: [&str; 7] = [
    "int",
    "bigint",
    "bigint_random",
    "text",
    "name",
    "three_columns",
    "customer_order",
];

fn columns(shape: &str) -> Vec<FieldDef> {
    let not_null = DATA_NOT_NULL as u32;
    let int = |n| FieldDef::new(DATA_INT as u16, not_null, n, true);
    let text = |null| FieldDef::new(DATA_VARCHAR as u16, null, 40, true);
    match shape {
        "int" => vec![int(4)],
        "bigint" | "bigint_random" => vec![int(8)],
        "text" | "name" => vec![text(not_null)],
        "three_columns" => vec![int(4), text(0), int(8)],
        "customer_order" => vec![int(4), int(8)],
        _ => unreachable!("{shape}"),
    }
}

/// `n` different keys of a table, sorted.
pub fn sorted_keys(shape: &str, n: usize, rng: &mut ChaCha8Rng) -> Vec<Key> {
    let cols: Vec<_> = columns(shape).iter().map(KeyCol::of).collect();
    let name = |rng: &mut ChaCha8Rng, different: usize| {
        // One of `different` made-up names.
        let (mut x, mut s) = (rng.random_range(0..different), String::new());
        for i in 0..3 {
            let (a, b) = (x % 11, x / 11 % 5 + i);
            s.push(b"bdfklmnrstv"[a] as char);
            s.push(b"aeiou"[b % 5] as char);
            x /= 55;
        }
        s
    };
    let mut keys: Vec<Key> = (0..n)
        .map(|i| {
            let int = |x: u32| Some(x.to_be_bytes().to_vec());
            let bigint = |x: u64| Some(x.to_be_bytes().to_vec());
            let row = match shape {
                "int" => vec![int(i as u32)],
                "bigint" => vec![bigint(i as u64)],
                "bigint_random" => vec![bigint(rng.random())],
                "text" => vec![Some(format!("user{i:09}").into_bytes())],
                "name" => {
                    let (a, b) = (name(rng, 300), name(rng, 20_000));
                    let x: u32 = rng.random_range(0..1000);
                    vec![Some(format!("{a}.{b}{x}@mail.com").into_bytes())]
                }
                // Few different values in the first two columns.
                "three_columns" => {
                    let a = rng.random_range(0..4);
                    let b = [rng.random_range(b'a'..=b'z'); 8].to_vec();
                    let b = rng.random_bool(0.9).then_some(b);
                    vec![int(a), b, bigint(rng.random())]
                }
                // About ten orders per customer.
                _ => {
                    let customer =
                        rng.random_range(0..(n as u32).div_ceil(10));
                    vec![int(customer), bigint(i as u64)]
                }
            };
            let encode = |(c, v): (&KeyCol, Option<Vec<u8>>)| {
                let mut key = Vec::new();
                c.encode(v.as_deref(), &mut key, &mut Vec::new()).unwrap();
                key
            };
            cols.iter().zip(row).map(encode).collect()
        })
        .collect();
    keys.sort_by_cached_key(|k| k.concat());
    keys.dedup();
    keys
}

/// An index with these keys and `payload` bytes after them.
pub fn index_of(shape: &str, payload: usize) -> IndexDef {
    let mut fields: Vec<_> = columns(shape)
        .iter()
        .map(|f| FieldDef::encoded(KeyCol::of(f).fixed_len()))
        .collect();
    let n = fields.len();
    fields.push(FieldDef::encoded(payload as u16));
    let type_ = DICT_CLUSTERED | DICT_UNIQUE | DICT_NORMALIZED;
    IndexDef::new(1, 0, 3, true, type_, n, fields)
}

pub fn tuple(index: &IndexDef, fields: &[Vec<u8>]) -> DTuple {
    let mut t = DTuple::new(fields.len());
    for ((f, v), def) in t.fields.iter_mut().zip(fields).zip(&index.fields) {
        f.dtype = def.dtype();
        f.dfield_set_data(v.clone(), v.len());
    }
    t.n_fields_cmp = index.n_uniq.min(fields.len());
    t
}

/// A page with `keys`, inserted in key order or in random order; `None` if
/// they don't fit.
pub fn build_page(
    index: &IndexDef,
    keys: &[Key],
    payload: usize,
    shuffle: Option<&mut ChaCha8Rng>,
) -> Option<Vec<u8>> {
    let mut p = vec![0; PAGE_SIZE];
    page_create(&mut p, true).unwrap();
    let mut order: Vec<_> = keys.iter().collect();
    if let Some(rng) = shuffle {
        order.shuffle(rng);
    }
    for key in order {
        let mut row = key.clone();
        row.push(vec![7; payload]);
        let t = tuple(index, &row);
        let at = page_cur_search(&p, index, &t, PAGE_CUR_LE).unwrap();
        page_cur_tuple_insert_logged(&mut p, at, index, &t, 0, &mut NoLog)
            .unwrap()?;
    }
    Some(p)
}

/// The size of a record with an average key of `keys`, without the
/// directory.
pub fn rec_size(index: &IndexDef, keys: &[Key], payload: usize) -> usize {
    let sum: usize = keys.iter().flatten().map(Vec::len).sum();
    let var = index.fields.iter().filter(|f| f.fixed_len == 0).count();
    5 + var + sum.div_ceil(keys.len()) + payload
}
