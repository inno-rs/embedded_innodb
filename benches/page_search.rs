//! One search in a full 16 KiB leaf page: the field-by-field comparison of
//! a typed index against `memcmp` in a normalised index with the same rows
//! (docs/design/normalized-keys.md).
//!
//! Every search looks for a key of the page, in random order, with
//! `PAGE_CUR_LE`. The page and the search tuples are in the CPU cache. Prints the allocations per
//! search first.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use innodb::{
    buf::pool::vm_bench::UNIV_PAGE_SIZE,
    data::data0types::{
        DATA_BINARY, DATA_INT, DATA_NOT_NULL, DATA_VARCHAR, DTuple,
    },
    page::{
        page0cur::{
            PAGE_CUR_LE, page_cur_search, page_cur_tuple_insert_logged,
        },
        page0page::{page_create, page_get_n_recs},
        page0types::NoLog,
    },
    rem::{
        rem0key::KeyCol,
        rem0types::{
            DICT_CLUSTERED, DICT_NORMALIZED, DICT_UNIQUE, FieldDef, IndexDef,
        },
    },
};
use rand::Rng;
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};

/// The system allocator, counting while `COUNTING` is set.
struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
        }
        unsafe { System.alloc(l) }
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

type Row = Vec<Option<Vec<u8>>>;

/// The bytes of a record that are not key: transaction id, roll pointer
/// and some columns.
const PAYLOAD: usize = 40;

fn typed_index(cols: &[FieldDef], comp: bool) -> IndexDef {
    let payload = FieldDef::new(DATA_BINARY as u16, 256, 200, comp);
    let mut fields = cols.to_vec();
    fields.push(payload);
    let type_ = DICT_CLUSTERED | DICT_UNIQUE;
    IndexDef::new(1, 0, 3, comp, type_, cols.len(), fields)
}

fn normalized_index(cols: &[FieldDef], comp: bool) -> IndexDef {
    let mut index = typed_index(cols, comp);
    index.type_ |= DICT_NORMALIZED;
    for (f, col) in index.fields.iter_mut().zip(cols) {
        let fixed_len = KeyCol::of(col).fixed_len();
        *f = FieldDef::new(DATA_BINARY as u16, 256, col.col_len, comp);
        f.fixed_len = fixed_len;
    }
    index.n_nullable = 0;
    index
}

fn encode(cols: &[FieldDef], row: &Row) -> Row {
    cols.iter()
        .zip(row)
        .map(|(f, v)| {
            let mut key = Vec::new();
            KeyCol::of(f)
                .encode(v.as_deref(), &mut key, &mut Vec::new())
                .unwrap();
            Some(key)
        })
        .collect()
}

fn tuple(index: &IndexDef, row: &Row) -> DTuple {
    let mut t = DTuple::new(row.len());
    for ((f, v), def) in t.fields.iter_mut().zip(row).zip(&index.fields) {
        f.dtype = def.dtype();
        match v {
            Some(v) => f.dfield_set_data(v.clone(), v.len()),
            None => f.dfield_set_null(),
        }
    }
    t.n_fields_cmp = index.n_uniq;
    t
}

/// Inserts `row` at its place; returns whether it fits.
fn insert(p: &mut [u8], index: &IndexDef, row: &Row) -> bool {
    let mut row = row.clone();
    row.push(Some(vec![7; PAYLOAD]));
    let t = tuple(index, &row);
    let at = page_cur_search(p, index, &t, PAGE_CUR_LE).unwrap();
    page_cur_tuple_insert_logged(p, at, index, &t, 0, &mut NoLog)
        .unwrap()
        .is_some()
}

fn row(shape: &str, rng: &mut ChaCha8Rng) -> Row {
    let mut text = |n: usize| -> Vec<u8> {
        (0..n).map(|_| rng.random_range(b'a'..=b'z')).collect()
    };
    match shape {
        "int8" => vec![Some(rng.random::<u64>().to_be_bytes().to_vec())],
        "text20" => {
            // As e-mail addresses and paths, keys start alike.
            let n = 14 + text(1)[0] as usize % 5;
            vec![Some([b"user".to_vec(), text(n)].concat())]
        }
        _ => {
            // Few different values in the first two columns.
            let name = text(1).repeat(8);
            let a = rng.random_range(0u32..4).to_be_bytes().to_vec();
            let b = rng.random_bool(0.9).then_some(name);
            vec![Some(a), b, Some(rng.random::<u64>().to_be_bytes().to_vec())]
        }
    }
}

fn columns(shape: &str, comp: bool) -> Vec<FieldDef> {
    let not_null = DATA_NOT_NULL as u32;
    let int = |n| FieldDef::new(DATA_INT as u16, not_null, n, comp);
    let text = |null| FieldDef::new(DATA_VARCHAR as u16, null, 40, comp);
    match shape {
        "int8" => vec![int(8)],
        "text20" => vec![text(not_null)],
        _ => vec![int(4), text(0), int(8)],
    }
}

fn page_search(c: &mut Criterion) {
    let mut g = c.benchmark_group("page_search");
    for comp in [true, false] {
        for shape in ["int8", "text20", "three_columns"] {
            let mut rng = ChaCha8Rng::seed_from_u64(42);
            let cols = columns(shape, comp);
            let indexes =
                [typed_index(&cols, comp), normalized_index(&cols, comp)];
            let mut pages = [(); 2].map(|_| vec![0u8; UNIV_PAGE_SIZE]);
            for p in &mut pages {
                page_create(p, comp).unwrap();
            }
            // The same rows on both pages, until one is full.
            let mut rows = Vec::new();
            loop {
                let r = row(shape, &mut rng);
                let enc = encode(&cols, &r);
                let saved = pages[0].clone();
                if !insert(&mut pages[0], &indexes[0], &r) {
                    break;
                }
                if !insert(&mut pages[1], &indexes[1], &enc) {
                    pages[0] = saved;
                    break;
                }
                rows.push([r, enc]);
            }
            assert_eq!(page_get_n_recs(&pages[0]), rows.len());
            assert_eq!(page_get_n_recs(&pages[1]), rows.len());
            let picks: Vec<_> =
                (0..4096).map(|_| rng.random_range(0..rows.len())).collect();
            let format = if comp { "compact" } else { "redundant" };
            for (i, name) in ["typed", "memcmp"].into_iter().enumerate() {
                let (p, index) = (&pages[i], &indexes[i]);
                let keys: Vec<_> =
                    rows.iter().map(|r| tuple(index, &r[i])).collect();
                let search = |t: &DTuple| {
                    page_cur_search(black_box(p), index, t, PAGE_CUR_LE)
                        .unwrap()
                };
                ALLOCATIONS.store(0, Relaxed);
                COUNTING.store(true, Relaxed);
                for &n in &picks {
                    black_box(search(&keys[n]));
                }
                COUNTING.store(false, Relaxed);
                println!(
                    "{format}/{shape}/{name}: {} records, {:.2} allocations per search",
                    rows.len(),
                    ALLOCATIONS.load(Relaxed) as f64 / picks.len() as f64,
                );
                let id = BenchmarkId::new(format!("{format}/{shape}"), name);
                let mut next = picks.iter().cycle();
                g.bench_function(id, |b| {
                    b.iter(|| search(&keys[*next.next().expect("endless")]))
                });
            }
        }
    }
    g.finish();
}

criterion_group!(benches, page_search);
criterion_main!(benches);
