//! Today's search in a page against searches that look at 4-byte key
//! prefixes first (issue #304, docs/design/key-prefixes.md).
//!
//! ```text
//! cargo bench --bench key_prefix_search            # the times
//! cargo bench --bench key_prefix_search -- cold/text/
//! cargo bench --bench key_prefix_search -- table   # what prefixes leave
//! ```
//!
//! All variants search the same page bytes with `PAGE_CUR_LE`, and return
//! the record and the matched fields and bytes. `cached` searches one page
//! again and again. `cold` picks one of [`COLD_PAGES`] copies at random, so
//! that its lines are in no CPU cache. The next search depends on the
//! record found by the last one, as the next page of a descent does.

mod key_prefix;

use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    hint::black_box,
    time::Duration,
};

use criterion::{BenchmarkId, Criterion};
use innodb::{
    data::data0types::DTuple,
    page::{
        page0cur::{MatchCache, PAGE_CUR_LE, page_cur_search_with_key},
        page0page::{
            page_dir_get_n_slots, page_get_n_recs, page_get_user_recs,
        },
    },
    rem::{rem0cmp::TupleKey, rem0types::IndexDef},
};
use key_prefix::*;
use rand::Rng;
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};

/// 1 GiB of pages: the lines that a search touches in each of them are far
/// more than the 16 MiB of L3 cache that a core can use.
const COLD_PAGES: usize = 1 << 16;

/// Keys of a table, of which a page takes a small part.
const TABLE: usize = 1_000_000;

/// Copies of one page, aligned as in the buffer pool.
struct Frames {
    ptr: *mut u8,
    n: usize,
}

impl Frames {
    fn layout(n: usize) -> Layout {
        Layout::from_size_align(n * PAGE_SIZE, PAGE_SIZE).unwrap()
    }

    fn new(n: usize) -> Self {
        // SAFETY: the size is not zero.
        let ptr = unsafe { alloc_zeroed(Self::layout(n)) };
        if ptr.is_null() {
            handle_alloc_error(Self::layout(n));
        }
        Frames { ptr, n }
    }

    fn fill(&mut self, page: &[u8]) {
        // SAFETY: the memory is ours and initialised.
        let all = unsafe {
            std::slice::from_raw_parts_mut(self.ptr, self.n * PAGE_SIZE)
        };
        all.as_chunks_mut::<PAGE_SIZE>()
            .0
            .iter_mut()
            .for_each(|f| f.copy_from_slice(page));
    }

    fn get(&self, i: usize) -> &[u8] {
        assert!(i < self.n);
        // SAFETY: frame `i` is inside the memory, which is initialised.
        unsafe {
            std::slice::from_raw_parts(self.ptr.add(i * PAGE_SIZE), PAGE_SIZE)
        }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { dealloc(self.ptr, Self::layout(self.n)) }
    }
}

/// A page with the arrays, and the keys to search for.
struct Case {
    name: String,
    index: IndexDef,
    page: Vec<u8>,
    searches: Vec<(DTuple, TupleKey)>,
}

/// `n` records with a payload that fills the page, or as many as fit if
/// `n` is `None`: then it is an inner page, with a payload of 4 bytes.
fn case(
    shape: &str,
    keys: &[Key],
    n: Option<usize>,
    shuffle: bool,
    rng: &mut ChaCha8Rng,
) -> Case {
    // An inner page has the first key of every 20th page below it.
    let step = if n.is_some() { 1 } else { 20 };
    let at = rng.random_range(0..keys.len() - 20_000);
    let mut count = n.unwrap_or(900);
    let (index, page) = loop {
        let on_page: Vec<_> =
            keys[at..].iter().step_by(step).take(count).cloned().collect();
        // What the header, the arrays and a directory of 2 bytes per 4
        // records leave.
        let room = PAGE_SIZE - 128 - 2 * SHARED - 40;
        let key_size = rec_size(&index_of(shape, 4), &on_page, 0);
        let payload = match n {
            Some(n) => (room / n).saturating_sub(key_size + 10).clamp(4, 4000),
            None => 4,
        };
        let index = index_of(shape, payload);
        let page =
            build_page(&index, &on_page, payload, shuffle.then_some(rng));
        if let Some(mut page) = page
            && write_arrays(&mut page, &index, SHARED - 2)
        {
            break (index, page);
        }
        assert!(n.is_none(), "{shape}: {count} records don't fit");
        count -= 10;
    };
    // A leaf search finds its key; one in an inner page seldom does.
    let searches = keys[at..at + count * step]
        .iter()
        .map(|key| {
            let t = tuple(&index, key);
            let key = TupleKey::new(&index, &t).unwrap().unwrap();
            (t, key)
        })
        .collect();
    let kind = match n {
        Some(n) => format!("leaf_{n}"),
        None => "inner".into(),
    };
    let order = if shuffle { "" } else { "_ascending" };
    Case { name: format!("{shape}/{kind}{order}"), index, page, searches }
}

fn times(c: &mut Criterion) {
    let mut cases = Vec::new();
    // A filter such as `cold/text/` needs no pages of other keys.
    let args: Vec<_> = std::env::args().collect();
    let named = |shape: &str| args.iter().any(|a| a.contains(shape));
    let all = !SHAPES.into_iter().any(named);
    for shape in ["int", "bigint", "text", "three_columns", "customer_order"] {
        if !all && !named(shape) {
            continue;
        }
        let mut rng = ChaCha8Rng::seed_from_u64(42);
        let keys = sorted_keys(shape, TABLE, &mut rng);
        for n in [Some(15), Some(150), Some(400), None] {
            cases.push(case(shape, &keys, n, true, &mut rng));
        }
        if shape == "bigint" {
            // The pages of YCSB.
            for n in [Some(15), None] {
                cases.push(case(shape, &keys, n, false, &mut rng));
            }
        }
    }

    for c in &cases {
        let (n, slots) =
            (page_get_n_recs(&c.page), page_dir_get_n_slots(&c.page));
        println!("{}: {n} records, {slots} slots", c.name);
    }

    for (place, n) in [("cached", 1), ("cold", COLD_PAGES)] {
        let mut frames = Frames::new(n);
        for case in &cases {
            frames.fill(&case.page);
            let mut g = c.benchmark_group(format!("{place}/{}", case.name));
            g.sample_size(20)
                .warm_up_time(Duration::from_millis(100))
                .measurement_time(Duration::from_millis(400));
            let index = &case.index;
            let mut run = |name: &str, f: &Find| {
                g.bench_function(BenchmarkId::from_parameter(name), |b| {
                    let mut x = 1u64;
                    b.iter(|| {
                        let r = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                        let r = r ^ r >> 32;
                        let frame = (r as u32 as u64 * n as u64) >> 32;
                        let r = r.wrapping_mul(0xD6E8_FEB8_6659_FD93) >> 32;
                        let key = (r * case.searches.len() as u64) >> 32;
                        let (tuple, key) = &case.searches[key as usize];
                        let mode = black_box(PAGE_CUR_LE);
                        let s = Search { index, tuple, key, mode };
                        let p = frames.get(frame as usize);
                        let (rec, m) = black_box(f(p, &s));
                        // The engine reads on behind the key: the page
                        // number of the child, or the row. The byte is a 7,
                        // and few fields match, so this adds 1.
                        let next = p[rec + s.key.bytes().len()];
                        x += 1
                            + (next >> 3) as u64
                            + (m.low_fields >> 14) as u64;
                    })
                });
            };
            for (name, f) in VARIANTS {
                run(name, f);
            }
            g.finish();
        }
    }
}

type Find = fn(&[u8], &Search) -> (usize, MatchCache);

const VARIANTS: [(&str, &Find); 6] = [
    ("today", &(today as Find)),
    ("slots_loop", &(slots_loop as Find)),
    ("slots_avx2", &(slots_avx2 as Find)),
    ("slots_halve", &(slots_halve as Find)),
    ("recs_avx2", &(recs_avx2 as Find)),
    ("recs_halve", &(recs_halve as Find)),
];

fn today(p: &[u8], s: &Search) -> (usize, MatchCache) {
    let mut m = MatchCache::default();
    let rec = page_cur_search_with_key(
        p,
        s.index,
        s.tuple,
        Some(s.key),
        s.mode,
        &mut m,
    );
    (rec.unwrap(), m)
}

fn slots_loop(p: &[u8], s: &Search) -> (usize, MatchCache) {
    s.slots::<Loop>(p, slot_prefixes(p), || ())
}

fn slots_avx2(p: &[u8], s: &Search) -> (usize, MatchCache) {
    s.slots::<Avx2>(p, slot_prefixes(p), || ())
}

fn slots_halve(p: &[u8], s: &Search) -> (usize, MatchCache) {
    s.slots::<Halve>(p, slot_prefixes(p), || ())
}

fn recs_avx2(p: &[u8], s: &Search) -> (usize, MatchCache) {
    let (pointers, prefixes) = rec_prefixes(p);
    s.recs::<Avx2>(p, pointers, prefixes, || ())
}

fn recs_halve(p: &[u8], s: &Search) -> (usize, MatchCache) {
    let (pointers, prefixes) = rec_prefixes(p);
    s.recs::<Halve>(p, pointers, prefixes, || ())
}

/// What the prefixes leave to compare, on pages that random inserts have
/// filled to about 70 %. Averages of searches for every key of 100 pages.
fn table() {
    println!(
        "| Key | Page | Records | Slots | Shared bytes | Keys compared today \
         | Slots left, first 4 bytes | after shared | Keys compared \
         | after shared | Records left, first 4 bytes | after shared |"
    );
    println!("|---|---|{}", "---:|".repeat(10));
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    for shape in SHAPES {
        let keys = sorted_keys(shape, TABLE, &mut rng);
        for (kind, payload, step) in [("leaf", 80, 1), ("inner", 4, 100)] {
            let index = index_of(shape, payload);
            let size = rec_size(&index, &keys, payload);
            let n = (PAGE_SIZE - 128) * 7 / 10 / size;
            let step = step.min(keys.len() / n / 2);
            let mut sum = [0usize; 10];
            let mut n_searches = 0;
            const PAGES: usize = 100;
            for _ in 0..PAGES {
                let at = rng.random_range(0..keys.len() - n * step);
                let chunk = &keys[at..at + n * step];
                let on_page: Vec<_> =
                    chunk.iter().step_by(step).cloned().collect();
                let p = build_page(&index, &on_page, payload, Some(&mut rng))
                    .unwrap();
                let recs = page_get_user_recs(&p).unwrap();
                let with =
                    |recs: &[usize], max| make_prefixes(&p, &index, recs, max);
                let slot_recs = slot_recs(&p);
                let slots = [0, SHARED - 2].map(|max| with(&slot_recs, max));
                let recs = [0, SHARED - 2].map(|max| with(&recs, max));
                // As many searches per page for both kinds.
                for key in chunk.iter().step_by(step.div_ceil(5)) {
                    let t = tuple(&index, key);
                    let key = TupleKey::new(&index, &t).unwrap().unwrap();
                    let s = Search {
                        index: &index,
                        tuple: &t,
                        key: &key,
                        mode: PAGE_CUR_LE,
                    };
                    n_searches += 1;
                    let all = Range {
                        below: 0,
                        not_above: slot_recs.len(),
                        low: None,
                        up: None,
                    };
                    s.in_slots(&p, all, || sum[3] += 1);
                    for i in 0..2 {
                        let (shared, array) = &slots[i];
                        let prefixes = Prefixes { shared, array };
                        let r = prefix_range::<Loop>(key.bytes(), prefixes);
                        sum[4 + i] += r.not_above - r.below;
                        s.in_slots(&p, r, || sum[6 + i] += 1);
                        let (shared, array) = &recs[i];
                        let prefixes = Prefixes { shared, array };
                        let r = prefix_range::<Loop>(key.bytes(), prefixes);
                        sum[8 + i] += r.not_above - r.below;
                    }
                }
                sum[0] += page_get_n_recs(&p);
                sum[1] += page_dir_get_n_slots(&p);
                sum[2] += slots[1].0.len();
            }
            print!("| {shape} | {kind} |");
            for (i, x) in sum.into_iter().enumerate() {
                let of = if i < 3 { PAGES } else { n_searches };
                print!(" {:.1} |", x as f64 / of as f64);
            }
            println!();
        }
    }
}

fn main() {
    if std::env::args().any(|a| a == "table") {
        return table();
    }
    let mut c = Criterion::default().configure_from_args();
    times(&mut c);
    c.final_summary();
}
