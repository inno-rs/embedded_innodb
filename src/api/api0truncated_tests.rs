//! Whole tables in the truncated format (docs/design/prefix-compression.md),
//! compared with a model: rows and orders of all indexes, row locks while
//! pages are split, merged and rebuilt, and a database with all formats. The
//! same tests run with the prefix format, which has to give the same rows.

use std::{
    cmp::Ordering, collections::BTreeMap, future::Future, path::Path,
    time::Duration,
};

use rand::{Rng, SeedableRng, seq::IteratorRandom};
use rand_chacha::ChaCha8Rng;
use rstest::rstest;

use super::{
    api0prefix_tests::{create, create_index, start_cfg, types},
    *,
};
use crate::{
    btr::btr0btr::btr_page_get_next,
    fil::fil0types::FILL_NULL,
    fut::fut0fut::FilePages,
    innodb::innodb0types::TrxId,
    lock::lock0types::LockMode,
    page::page0page::{
        PAGE_HEAP_NO_SUPREMUM, page_get_infimum_rec, page_get_level,
        page_get_n_left_out, page_rec_get_heap_no, page_rec_get_next,
        page_rec_is_supremum,
    },
    rem::rem0types::{
        DICT_PREFIX_PAGES, DICT_TRUNCATED_PAGES, IndexDef,
        PREFIX_MAX_NODE_PTR_SIZE, PREFIX_MAX_REC_SIZE,
    },
    row::row0types::RecCopy,
    srv::{KeyFormat, PageFormat, PageSplit},
    tests::test0rules::{Plant, finds},
};

pub(super) async fn start(
    dir: &Path,
    format: PageFormat,
    split: PageSplit,
) -> Engine {
    start_cfg(dir, |cfg| {
        cfg.page_format = format;
        cfg.key_format = KeyFormat::Normalized;
        cfg.page_split = split;
    })
    .await
}

// ---------------------------------------------------------------------
// The model.

/// With `TRUNCATED_SEED` in the environment, the tests do other changes.
fn rng() -> ChaCha8Rng {
    let seed = std::env::var("TRUNCATED_SEED");
    ChaCha8Rng::seed_from_u64(seed.map_or(1, |s| s.parse().unwrap()))
}

/// Which keys the indexes of a table have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keys {
    /// PRIMARY (id), by_t (t, n), by_k (k(500)).
    Secondary,
    /// PRIMARY (k, id), by_n (n, t).
    Columns,
    /// PRIMARY (k), with keys up to the longest that a page can have.
    Long,
}

/// The longest value of a key that is one binary column: a node pointer has
/// 5 bytes of header, 1 for the NULL bits, 2 for the length, 2 at the end of
/// the value, and 4 for the page number.
const LONGEST: usize = PREFIX_MAX_NODE_PTR_SIZE - 5 - 1 - 2 - 2 - 4;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    /// `VARCHAR(600)`.
    t: Option<Vec<u8>>,
    /// `INT`.
    n: Option<i32>,
    /// `VARBINARY NOT NULL`, another value in each row.
    k: Vec<u8>,
    /// The length of `b`, a `BLOB`.
    b: usize,
}

type Model = BTreeMap<u32, Row>;

fn schema(name: &str, keys: Keys) -> TableSchema {
    let not_null = ColAttr::NOT_NULL;
    let mut s = TableSchema::new(name, TblFmt::Dynamic, 0).unwrap();
    s.add_col("id", ColType::Int, ColAttr::UNSIGNED | not_null, 0, 4).unwrap();
    s.add_varchar_col("t", 600).unwrap();
    s.add_col("n", ColType::Int, ColAttr::NONE, 0, 4).unwrap();
    let len = if keys == Keys::Long { LONGEST } else { 700 } as u32;
    s.add_col("k", ColType::Varbinary, not_null, 0, len).unwrap();
    s.add_blob_col("b").unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    for col in primary(keys) {
        pk.add_col(col, 0).unwrap();
    }
    pk.set_clustered();
    for (name, cols) in secondary(keys) {
        let mut index = s.add_index(name).unwrap();
        for (col, prefix) in *cols {
            index.add_col(col, *prefix).unwrap();
        }
    }
    s
}

fn primary(keys: Keys) -> &'static [&'static str] {
    match keys {
        Keys::Secondary => &["id"],
        Keys::Columns => &["k", "id"],
        Keys::Long => &["k"],
    }
}

/// The columns of an index, each with the length of its prefix.
type Cols = &'static [(&'static str, u32)];

fn secondary(keys: Keys) -> &'static [(&'static str, Cols)] {
    match keys {
        Keys::Secondary => {
            &[("by_t", &[("t", 0), ("n", 0)]), ("by_k", &[("k", 500)])]
        }
        Keys::Columns => &[("by_n", &[("n", 0), ("t", 0)])],
        Keys::Long => &[],
    }
}

/// The order of two rows in the clustered index or in `index`. As in 1.0.6, a
/// negative `n` comes after all others.
fn order(
    keys: Keys,
    index: Option<&str>,
    a: (&u32, &Row),
    b: (&u32, &Row),
) -> Ordering {
    let k = |r: (&u32, &Row)| {
        let id = if keys == Keys::Secondary { &[][..] } else { &r.1.k };
        (id.to_vec(), *r.0)
    };
    let cut = |r: &Row| r.k[..r.k.len().min(500)].to_vec();
    let (x, y) = (a.1, b.1);
    let n = |r: &Row| r.n.map(|n| n as u32);
    let first = match index {
        None => Ordering::Equal,
        Some("by_t") => (&x.t, n(x)).cmp(&(&y.t, n(y))),
        Some("by_k") => cut(x).cmp(&cut(y)),
        Some("by_n") => (n(x), &x.t).cmp(&(n(y), &y.t)),
        Some(other) => panic!("{other}"),
    };
    first.then_with(|| k(a).cmp(&k(b)))
}

/// A text or a binary value. Many of them begin with the same bytes, some in
/// groups and groups of groups.
fn value(rng: &mut impl Rng, end: &str) -> Vec<u8> {
    let mut v = b"https://www.example.com/".to_vec();
    for level in [6u8, 5] {
        if rng.random_bool(0.9) {
            let c = b'a' + rng.random_range(0..level);
            v.extend(vec![c; 40 + usize::from(c % 7) * 20]);
            v.push(b'/');
        }
    }
    v.extend(end.as_bytes());
    v
}

fn random_row(rng: &mut impl Rng, keys: Keys, id: u32) -> Row {
    let n = rng.random_range(0..500).to_string();
    let t = rng.random_bool(0.9).then(|| value(rng, &n));
    let mut k = value(rng, "");
    if keys == Keys::Long && rng.random_bool(0.8) {
        let c = b'x' + rng.random_range(0..3);
        k = vec![c; LONGEST - 6 - rng.random_range(0..3) * 50];
    } else if rng.random_bool(0.2) {
        // The encoding needs two bytes for a zero.
        k.extend([0, 0, 255, 0]);
    }
    k.extend(format!("{id:06}").as_bytes());
    let b = match rng.random_range(0..20) {
        0 => 9000,
        1..4 => rng.random_range(1000..3000),
        _ => rng.random_range(0..300),
    };
    let n = rng.random_bool(0.8).then(|| rng.random_range(-300..300));
    Row { t, n, k, b }
}

fn fill(tuple: &mut Tuple, id: u32, row: &Row) {
    tuple.write_u32(0, id).unwrap();
    tuple.col_set_value(1, row.t.as_deref()).unwrap();
    match row.n {
        Some(n) => tuple.write_i32(2, n).unwrap(),
        None => tuple.col_set_value(2, None).unwrap(),
    }
    tuple.col_set_value(3, Some(&row.k)).unwrap();
    tuple.col_set_value(4, Some(&vec![id as u8; row.b])).unwrap();
}

fn read(tuple: &Tuple) -> (u32, Row) {
    let id = tuple.read_u32(0).unwrap().unwrap();
    let get = |i| tuple.col_get_value(i).unwrap().map(<[u8]>::to_vec);
    let b = get(4).unwrap();
    assert!(b.iter().all(|x| *x == id as u8));
    let n = tuple.read_i32(2).unwrap();
    (id, Row { t: get(1), n, k: get(3).unwrap(), b: b.len() })
}

/// The key of a row of the clustered index.
fn key_of(c: &Cursor<'_>, keys: Keys, id: u32, row: &Row) -> Tuple {
    let mut key = c.clust_search_tuple_create();
    for (i, col) in primary(keys).iter().enumerate() {
        match *col {
            "id" => key.write_u32(i, id).unwrap(),
            _ => key.col_set_value(i, Some(&row.k)).unwrap(),
        }
    }
    key
}

#[derive(Debug)]
enum Op {
    Put(u32, Row),
    Delete(u32),
}

/// Does `op` in the table, and in `model`, which has its rows.
async fn change(c: &mut Cursor<'_>, keys: Keys, model: &mut Model, op: Op) {
    let (Op::Put(id, _) | Op::Delete(id)) = op;
    let old = model.get(&id);
    if let Some(row) = old {
        c.set_lock_mode(LckMode::X).await.unwrap();
        let key = key_of(c, keys, id, row);
        let r = c.moveto(&key, SrchMode::Ge).await.into_result();
        assert_eq!(r.unwrap(), 0, "{id}");
    } else {
        c.lock(LckMode::Ix).await.unwrap();
    }
    let Op::Put(id, row) = op else {
        c.delete_row().await.unwrap();
        model.remove(&id).unwrap();
        return;
    };
    let mut new = c.clust_read_tuple_create();
    fill(&mut new, id, &row);
    match old {
        Some(old) if keys == Keys::Secondary || old.k == row.k => {
            let mut before = c.clust_read_tuple_create();
            c.read_row(&mut before).await.unwrap();
            assert_eq!(read(&before), (id, old.clone()));
            c.update_row(&before, &new).await.unwrap();
        }
        // Another primary key.
        Some(_) => {
            c.delete_row().await.unwrap();
            c.insert_row(&new).await.unwrap();
        }
        None => c.insert_row(&new).await.unwrap(),
    }
    model.insert(id, row);
}

/// Compares the table with the model: the trees, both directions of each
/// index, and searches for keys that are there and that aren't.
async fn check(
    e: &Engine,
    table: &str,
    keys: Keys,
    model: &Model,
    rng: &mut ChaCha8Rng,
) {
    types(e, table).await;
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    check_view(e, &trx, table, keys, model, rng).await;
    trx.commit().await.unwrap();
}

/// Whether `trx` sees the rows of `model`.
async fn check_view(
    e: &Engine,
    trx: &Trx,
    table: &str,
    keys: Keys,
    model: &Model,
    rng: &mut ChaCha8Rng,
) {
    let mut clust = e.open_table(table, Some(trx)).await.unwrap();
    let mut tuple = clust.clust_read_tuple_create();
    let names = secondary(keys).iter().map(|(name, _)| Some(*name));
    for index in [None].into_iter().chain(names) {
        let mut rows: Vec<_> = model.iter().collect();
        rows.sort_by(|a, b| order(keys, index, *a, *b));
        let name = index.unwrap_or("PRIMARY");
        let mut c = clust.open_index_using_name(name).await.unwrap();
        if index.is_some() {
            c.set_cluster_access();
        }
        for forwards in [true, false] {
            let mut found = vec![];
            let mut r =
                if forwards { c.first().await } else { c.last().await };
            while r.is_ok() {
                c.read_row(&mut tuple).await.unwrap();
                found.push(read(&tuple));
                r = if forwards { c.next().await } else { c.prev().await };
            }
            assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
            if !forwards {
                found.reverse();
            }
            let ids: Vec<u32> = found.iter().map(|(id, _)| *id).collect();
            let want: Vec<u32> = rows.iter().map(|(id, _)| **id).collect();
            assert_eq!(ids, want, "{table}.{name}, forwards: {forwards}");
            assert!(found.iter().zip(&rows).all(|(a, b)| a.1 == *b.1));
        }
    }
    for i in 0..30 {
        let (id, row) = match model.iter().choose(rng) {
            Some((id, row)) if i % 2 == 0 => (*id, row.clone()),
            _ => {
                let id = rng.random_range(0..2000);
                (id, random_row(rng, keys, id))
            }
        };
        let key = key_of(&clust, keys, id, &row);
        let rows = model.iter();
        let next = rows
            .filter(|r| order(keys, None, *r, (&id, &row)).is_ge())
            .min_by(|a, b| order(keys, None, *a, *b));
        let r = clust.moveto(&key, SrchMode::Ge).await.into_result();
        let Some((next, _)) = next else {
            assert_eq!(r.unwrap_err(), DbErr::EndOfIndex);
            continue;
        };
        r.unwrap();
        clust.read_row(&mut tuple).await.unwrap();
        assert_eq!(read(&tuple).0, *next, "after {id} {row:?}");
    }
}

pub(super) async fn purge(e: &Engine) {
    let srv = e.srv().unwrap();
    let mut purger = srv.adapters.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
}

/// How large the first tables are. Most of the model's time goes into the
/// checks.
const IDS: u32 = 900;

/// Transactions with a few changes, one in five of which is rolled back. If
/// `grow` is false, most of them delete rows.
async fn transactions(
    e: &Engine,
    table: &str,
    keys: Keys,
    model: &mut Model,
    rng: &mut ChaCha8Rng,
    n: usize,
    grow: bool,
) {
    for _ in 0..n {
        let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut c = e.open_table(table, Some(&trx)).await.unwrap();
        let mut after = model.clone();
        for _ in 0..rng.random_range(1..12) {
            let is_delete = rng.random_bool(if grow { 0.15 } else { 0.85 });
            let there = after.keys().choose(rng).copied();
            let op = match there {
                Some(id) if is_delete => Op::Delete(id),
                // Only the length changes.
                Some(id) if rng.random_bool(0.2) => {
                    let b = random_row(rng, keys, id).b;
                    Op::Put(id, Row { b, ..after[&id].clone() })
                }
                _ => {
                    let id = rng.random_range(0..IDS);
                    Op::Put(id, random_row(rng, keys, id))
                }
            };
            change(&mut c, keys, &mut after, op).await;
        }
        drop(c);
        if rng.random_bool(0.2) {
            trx.rollback().await.unwrap();
        } else {
            trx.commit().await.unwrap();
            *model = after;
        }
    }
}

/// A table grows, shrinks and grows again, with purge and crashes. Now and
/// then, an old view keeps the deleted rows in their pages.
async fn grows_and_shrinks(format: PageFormat, split: PageSplit, keys: Keys) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path(), format, split).await;
    create(&e, &schema("db/t", keys)).await.unwrap();
    let mut rng = rng();
    let mut model = Model::new();
    for step in 0..12 {
        let grow = !(5..9).contains(&step);
        let old = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let before = model.clone();
        if step % 3 == 0 {
            check_view(&e, &old, "db/t", keys, &before, &mut rng).await;
        }
        transactions(&e, "db/t", keys, &mut model, &mut rng, 25, grow).await;
        if step % 3 == 0 {
            check_view(&e, &old, "db/t", keys, &before, &mut rng).await;
        }
        old.commit().await.unwrap();
        if step % 2 == 1 {
            purge(&e).await;
        }
        if step % 4 == 2 {
            // What isn't flushed comes back from the log.
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            e = start(dir.path(), format, split).await;
        }
        check(&e, "db/t", keys, &model, &mut rng).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn rows_come_and_go(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] format: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
    #[values(Keys::Secondary, Keys::Columns, Keys::Long)] keys: Keys,
) {
    grows_and_shrinks(format, split, keys).await;
}

// ---------------------------------------------------------------------
// The pages.

/// Calls `f` for each leaf of each index of `table`, from left to right.
async fn for_each_leaf(
    e: &Engine,
    table: &str,
    mut f: impl FnMut(&IndexDef, u32, &[u8]),
) {
    let srv = e.srv().unwrap();
    let id = e.table_get_id(table).await.unwrap();
    let rt = srv.adapters.row_env().table(id.0).unwrap();
    let mut io = srv.io.mtr().await.unwrap();
    for index in &rt.indexes {
        let def = &index.def;
        let mut page_no = def.page;
        loop {
            let p = io.page(def.space, page_no).await.unwrap();
            if page_get_level(p) == 0 {
                break;
            }
            // The child is the last field, whatever is left out.
            let rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
            let rec = RecCopy::from_buf(p, rec, def).unwrap();
            let child = rec.field(def.n_unique_in_tree()).unwrap();
            page_no = u32::from_be_bytes(child.try_into().unwrap());
        }
        while page_no != FILL_NULL {
            let p = io.page(def.space, page_no).await.unwrap();
            f(def, page_no, p);
            page_no = btr_page_get_next(p);
        }
        io.commit().await.unwrap();
    }
}

/// The number of leaves of `table`, and how many bytes the one that leaves
/// out most leaves out of each record.
async fn leaves(e: &Engine, table: &str) -> (usize, usize) {
    let (mut n, mut most) = (0, 0);
    for_each_leaf(e, table, |_, _, p| {
        n += 1;
        most = most.max(page_get_n_left_out(p));
    })
    .await;
    (n, most)
}

/// The key of the row `i` of the group `g`, which has `common` bytes in
/// common with the others of the group.
fn grouped(g: u32, i: u32, common: usize) -> Vec<u8> {
    let mut k = vec![b'a' + g as u8; common];
    k.extend(format!("{i:06}").as_bytes());
    k
}

/// The tests would pass if no page left anything out.
#[rstest]
#[tokio::test]
async fn pages_leave_bytes_out(
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), PageFormat::Truncated, split).await;
    create(&e, &schema("db/t", Keys::Columns)).await.unwrap();
    let ids = (0..900).map(|i| i * 677 % 900);
    put_groups(&e, 3, 200, ids, 50).await;
    let (n, most) = leaves(&e, "db/t").await;
    assert!(n > 10 && most >= 200, "{n} leaves, {most} bytes");
    // The whole group fits on one page now.
    delete_groups(&e, 3, 200, (0..900).filter(|i| i % 40 != 0)).await;
    purge(&e).await;
    let after = leaves(&e, "db/t").await;
    assert!(after.0 < n && after.1 < 200, "{after:?}");
    types(&e, "db/t").await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Inserts rows into `db/t` with [`Keys::Columns`]: the row `id` is in the
/// group `id % groups`.
async fn put_groups(
    e: &Engine,
    groups: u32,
    common: usize,
    ids: impl Iterator<Item = u32>,
    b: usize,
) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for id in ids {
        let row = group_row(id, groups, common, b);
        let op = Op::Put(id, row);
        change(&mut c, Keys::Columns, &mut Model::new(), op).await;
    }
    drop(c);
    trx.commit().await.unwrap();
}

fn group_row(id: u32, groups: u32, common: usize, b: usize) -> Row {
    let k = grouped(id % groups, id, common);
    Row { t: Some(k[..5].to_vec()), n: Some(id as i32), k, b }
}

async fn delete_groups(
    e: &Engine,
    groups: u32,
    common: usize,
    ids: impl Iterator<Item = u32>,
) {
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for id in ids {
        let row = group_row(id, groups, common, 0);
        let mut there = Model::from([(id, row)]);
        change(&mut c, Keys::Columns, &mut there, Op::Delete(id)).await;
    }
    drop(c);
    trx.commit().await.unwrap();
}

/// Two pages of different groups have nothing in common. Together, their
/// rows need much more room than on their own pages, so many merges that
/// look possible aren't.
async fn merges_count_the_new_length(format: PageFormat, split: PageSplit) {
    const COMMON: usize = 600;
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), format, split).await;
    create(&e, &schema("db/t", Keys::Columns)).await.unwrap();
    let ids = |step: u32| (0..1200).map(move |i| i * step % 1200);
    put_groups(&e, 4, COMMON, ids(677), 10).await;
    let mut rng = rng();
    let mut model: Model =
        ids(1).map(|id| (id, group_row(id, 4, COMMON, 10))).collect();
    // Only a few rows of each group stay in the end.
    for part in 0..6 {
        let gone = ids(271).skip(part * 195).take(195);
        for id in gone.clone() {
            model.remove(&id);
        }
        delete_groups(&e, 4, COMMON, gone).await;
        purge(&e).await;
        check(&e, "db/t", Keys::Columns, &model, &mut rng).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn pages_of_different_groups_merge(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] format: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    merges_count_the_new_length(format, split).await;
}

/// Rows of 4,000 bytes beside limits of the longest length, and then rows of
/// 6,500 bytes between them. A page has no room for its low key then.
#[rstest]
#[tokio::test]
async fn longest_rows_between_the_longest_limits(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] format: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), format, split).await;
    create(&e, &schema("db/t", Keys::Long)).await.unwrap();
    // The header, the NULL bits, the length and the end of `k`, the system
    // columns, `id`, `n`, and the lengths of `t` and `b`.
    let others = 5 + 1 + 2 + LONGEST + 2 + 13 + 4 + 5 + 3;
    let row = |id: u32, size: usize| {
        // Only the first and the last rows differ early.
        let c = if (20..180).contains(&id) { b'm' } else { b'a' };
        let k = if id < 180 { c } else { b'x' };
        let mut k = vec![k; LONGEST - 6];
        k.extend(format!("{id:06}").as_bytes());
        Row { t: None, n: Some(1), k, b: size - others }
    };
    let mut model = Model::new();
    let mut rng = rng();
    for (first, size) in [(0, 4000), (1, PREFIX_MAX_REC_SIZE)] {
        for i in 0..100 {
            let id = first + 2 * (i * 37 % 100);
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            let op = Op::Put(id, row(id, size));
            change(&mut c, Keys::Long, &mut model, op).await;
            drop(c);
            trx.commit().await.unwrap();
        }
        check(&e, "db/t", Keys::Long, &model, &mut rng).await;
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

// ---------------------------------------------------------------------
// Row locks.

/// What a transaction has locked in an index, or waits for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Locked {
    trx: u64,
    exclusive: bool,
    waits: bool,
    index: u64,
    /// The key of the record, or `None` for the end of the index.
    key: Option<Vec<u8>>,
    /// Whether the record is locked, and the gap before it.
    rec: bool,
    gap: bool,
}

/// The locks of `trxs` in `table`, by keys instead of places, and the keys of
/// each index, delete-marked ones too. Nothing may change meanwhile.
async fn locks(
    e: &Engine,
    table: &str,
    trxs: &[u64],
) -> (Vec<Locked>, BTreeMap<u64, Vec<Vec<u8>>>) {
    // The key of each record, by page and heap number. The supremum has the
    // key of the first record behind it.
    let mut keys = BTreeMap::<u64, Vec<Vec<u8>>>::new();
    let mut at = BTreeMap::new();
    let mut ends = vec![];
    let mut last_index = None;
    for_each_leaf(e, table, |def, page_no, p| {
        if last_index.replace(def.id) != Some(def.id) {
            ends.clear();
        }
        let mut rec = page_rec_get_next(p, page_get_infimum_rec(p)).unwrap();
        while !page_rec_is_supremum(rec) {
            let copy = RecCopy::from_buf(p, rec, def).unwrap();
            let fields = 0..def.n_unique_in_tree();
            let key: Vec<u8> =
                fields.flat_map(|i| copy.field(i).unwrap().to_vec()).collect();
            for page_no in ends.drain(..) {
                let end = (def.space, page_no, PAGE_HEAP_NO_SUPREMUM);
                at.insert(end, key.clone());
            }
            let heap_no = page_rec_get_heap_no(p, rec);
            at.insert((def.space, page_no, heap_no), key.clone());
            keys.entry(def.id).or_default().push(key);
            rec = page_rec_get_next(p, rec).unwrap();
        }
        ends.push(page_no);
    })
    .await;
    let lock_sys = &e.srv().unwrap().lock_sys;
    let mut locked = vec![];
    for trx in trxs {
        for lock in lock_sys.trx_locks(TrxId(*trx)) {
            let Some(page) = lock.page_id else { continue };
            for heap_no in &lock.heap_nos {
                let is_end = *heap_no == PAGE_HEAP_NO_SUPREMUM;
                let place = (page.space_id, page.page_no, *heap_no);
                let key = at.get(&place).cloned();
                assert!(key.is_some() || is_end, "no record: {lock:?}");
                locked.push(Locked {
                    trx: *trx,
                    exclusive: lock.mode() == LockMode::X,
                    waits: lock.is_waiting(),
                    index: lock.index.unwrap().index_id,
                    key,
                    rec: !is_end && !lock.is_gap(),
                    gap: is_end || !lock.is_rec_not_gap(),
                });
            }
        }
    }
    (locked, keys)
}

/// Whether `after` protects what `before` has protected. A gap can have got
/// new rows, and a record can be gone, whose lock then is one of the gap.
fn protects(
    before: &(Vec<Locked>, BTreeMap<u64, Vec<Vec<u8>>>),
    after: &(Vec<Locked>, BTreeMap<u64, Vec<Vec<u8>>>),
) {
    let covered = |l: &Locked, key: Option<&Vec<u8>>, rec: bool| {
        after.0.iter().any(|a| {
            (a.trx, a.index, a.exclusive) == (l.trx, l.index, l.exclusive)
                && (a.waits, a.key.as_ref()) == (l.waits, key)
                && if rec { a.rec } else { a.gap }
        })
    };
    for l in &before.0 {
        let (old, now) = (&before.1[&l.index], &after.1[&l.index]);
        let next = |key: &Vec<u8>| now.iter().find(|k| *k >= key);
        let stays = l.key.as_ref().is_some_and(|k| now.contains(k));
        if l.rec && stays {
            assert!(covered(l, l.key.as_ref(), true), "record lost: {l:?}");
        }
        if l.waits || !l.gap && stays {
            continue;
        }
        // The gap is that between the record before and this one.
        let at = l.key.as_ref().map_or(old.len(), |key| {
            old.iter().position(|k| k == key).unwrap()
        });
        let low = at.checked_sub(1).map(|i| &old[i]).filter(|_| l.gap);
        let inside = |k: &&Vec<u8>| {
            low.is_none_or(|low| *k > low)
                && l.key.as_ref().is_none_or(|high| *k < high)
        };
        let end = l.key.as_ref().and_then(next);
        let new = now.iter().filter(inside).filter(|_| l.gap).map(Some);
        for key in new.chain([end]) {
            assert!(covered(l, key, false), "gap lost: {l:?} before {key:?}");
        }
    }
    // Nobody has locked another record instead.
    for a in after.0.iter().filter(|a| a.rec && !a.waits) {
        let had = |l: &Locked| {
            (l.trx, l.index, &l.key) == (a.trx, a.index, &a.key) && l.rec
        };
        assert!(before.0.iter().any(had), "a new lock: {a:?}");
    }
}

/// The rows of [`locks_stay`]: 5 groups of 200 numbers. The even ones are
/// there first.
const GROUP: u32 = 200;

fn lock_row(id: u32, b: usize) -> Row {
    let mut k = vec![b'c'; 80];
    k.extend(grouped(id / GROUP, id, 100));
    Row { t: Some(k.clone()), n: Some(id as i32), k, b }
}

/// The numbers whose rows and gaps somebody has locked, or that somebody
/// waits for. The others change.
fn is_locked(id: u32) -> bool {
    [48..=72, 150..=152, 240..=242, 300..=302, 380..=430, 700..=740]
        .iter()
        .any(|r| r.contains(&id))
        || id == 998
        || id == 999
}

/// Moves `c` to the row `id`, or behind the place where it would be. In
/// `by_n`, `t` is NULL.
async fn find(c: &mut Cursor<'_>, id: u32) -> i32 {
    let key = if c.is_clustered() {
        key_of(c, Keys::Columns, id, &lock_row(id, 0))
    } else {
        let mut key = c.sec_search_tuple_create();
        key.write_i32(0, id as i32).unwrap();
        key
    };
    c.moveto(&key, SrchMode::Ge).await.into_result().unwrap()
}

/// Locks the rows from `from` to `to`, and with REPEATABLE READ their gaps.
async fn lock_rows(c: &mut Cursor<'_>, from: u32, to: u32) {
    find(c, from).await;
    for _ in (from + 2..=to).step_by(2) {
        c.next().await.unwrap();
    }
}

/// Transactions have locked records, gaps and the ends of pages, and others
/// wait for them, while the rows between them come, grow and shrink. The pages
/// are split, merged and rebuilt, and the same rows and gaps stay locked.
async fn locks_stay(format: PageFormat, split: PageSplit) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path(), format, split).await;
    create(&e, &schema("db/t", Keys::Columns)).await.unwrap();
    let mut model = Model::new();
    let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
    for i in 0..500 {
        let id = i * 337 % 500 * 2;
        let op = Op::Put(id, lock_row(id, 20));
        change(&mut c, Keys::Columns, &mut model, op).await;
    }
    drop(c);
    trx.commit().await.unwrap();

    let begin = |level| e.trx_begin(level);
    // Rows with their gaps, across the ends of pages, and the last gap.
    let ranges = begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&ranges)).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    lock_rows(&mut c, 50, 70).await;
    lock_rows(&mut c, 382, 428).await;
    find(&mut c, 998).await;
    assert_eq!(c.next().await.unwrap_err(), DbErr::EndOfIndex);
    drop(c);
    // Only gaps.
    let gaps = begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c = e.open_table("db/t", Some(&gaps)).await.unwrap();
    c.set_lock_mode(LckMode::S).await.unwrap();
    assert_ne!(find(&mut c, 151).await, 0);
    drop(c);
    // Rows without their gaps.
    let single = begin(TrxLevel::ReadCommitted).await.unwrap();
    let mut c = e.open_table("db/t", Some(&single)).await.unwrap();
    c.set_lock_mode(LckMode::X).await.unwrap();
    assert_eq!(find(&mut c, 240).await, 0);
    assert_eq!(find(&mut c, 300).await, 0);
    // Entries of the secondary index with their gaps, and the rows.
    let entries = begin(TrxLevel::RepeatableRead).await.unwrap();
    let mut c2 = e.open_table("db/t", Some(&entries)).await.unwrap();
    let mut by_n = c2.open_index_using_name("by_n").await.unwrap();
    by_n.set_cluster_access();
    by_n.set_lock_mode(LckMode::S).await.unwrap();
    lock_rows(&mut by_n, 702, 738).await;
    drop((by_n, c));
    c2.reset().await.unwrap();
    drop(c2);

    // Two that wait for rows.
    let lock_sys = &e.srv().unwrap().lock_sys;
    let (tell, mut waiters) = tokio::sync::mpsc::unbounded_channel();
    let wait_for = |id: u32| {
        let (e, tell) = (e.clone(), tell.clone());
        tokio::spawn(async move {
            let level = TrxLevel::ReadCommitted;
            let trx = e.trx_begin(level).await.unwrap();
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            // The first lock gives it an id.
            c.set_lock_mode(LckMode::X).await.unwrap();
            tell.send(trx.itrx().unwrap().id()).unwrap();
            assert_eq!(find(&mut c, id).await, 0);
            let mut t = c.clust_read_tuple_create();
            c.read_row(&mut t).await.unwrap();
            drop(c);
            trx.commit().await.unwrap();
            read(&t).0
        })
    };
    let waits = [wait_for(60), wait_for(300)];
    let mut trxs: Vec<u64> = [&ranges, &gaps, &single, &entries]
        .map(|t| t.itrx().unwrap().id())
        .to_vec();
    for _ in &waits {
        trxs.push(waiters.recv().await.unwrap());
    }
    while lock_sys.n_suspended() < waits.len() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let mut before = locks(&e, "db/t", &trxs).await;
    assert_eq!(before.0.iter().filter(|l| l.waits).count(), 2);
    let mut n_leaves = vec![leaves(&e, "db/t").await.0];
    let free: Vec<u32> = (0..1000).filter(|id| !is_locked(*id)).collect();
    let n = free.len();
    // New rows.
    for part in 0..12 {
        let trx = begin(TrxLevel::ReadCommitted).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        for i in (part..n).step_by(12) {
            let id = free[i * 541 % n];
            if !model.contains_key(&id) {
                let op = Op::Put(id, lock_row(id, 20));
                change(&mut c, Keys::Columns, &mut model, op).await;
            }
        }
        drop(c);
        trx.commit().await.unwrap();
        // The owner of a gap inserts into it.
        if part == 6 {
            let mut c = e.open_table("db/t", Some(&ranges)).await.unwrap();
            for id in (383..428).step_by(2) {
                let op = Op::Put(id, lock_row(id, 300));
                change(&mut c, Keys::Columns, &mut model, op).await;
            }
        }
        let after = locks(&e, "db/t", &trxs).await;
        protects(&before, &after);
        before = after;
    }
    n_leaves.push(leaves(&e, "db/t").await.0);
    // Rows get longer, which splits the pages. The rollback merges them. (The
    // open transactions have views, so purge can't do anything.)
    for b in [400, 900] {
        let trx = begin(TrxLevel::ReadCommitted).await.unwrap();
        let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut longer = model.clone();
        for i in 0..n {
            let id = free[i * 541 % n];
            let op = Op::Put(id, lock_row(id, b));
            change(&mut c, Keys::Columns, &mut longer, op).await;
            if i % 100 == 0 {
                let after = locks(&e, "db/t", &trxs).await;
                protects(&before, &after);
                before = after;
            }
        }
        drop(c);
        n_leaves.push(leaves(&e, "db/t").await.0);
        trx.rollback().await.unwrap();
        let after = locks(&e, "db/t", &trxs).await;
        protects(&before, &after);
        before = after;
        n_leaves.push(leaves(&e, "db/t").await.0);
    }
    types(&e, "db/t").await;
    let [_, small, large, after, most, last] = n_leaves[..] else { panic!() };
    let grows = large > small + 10 && most > large + 10;
    let shrinks = after + 5 < large && last + 20 < most;
    assert!(grows && shrinks, "{n_leaves:?}");

    // They get the rows that they have waited for.
    ranges.commit().await.unwrap();
    single.commit().await.unwrap();
    let [first, second] = waits;
    assert_eq!((first.await.unwrap(), second.await.unwrap()), (60, 300));
    gaps.commit().await.unwrap();
    entries.commit().await.unwrap();
    let mut rng = rng();
    check(&e, "db/t", Keys::Columns, &model, &mut rng).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn the_same_rows_stay_locked(
    #[values(PageFormat::Prefix, PageFormat::Truncated)] format: PageFormat,
    #[values(PageSplit::Old, PageSplit::New)] split: PageSplit,
) {
    locks_stay(format, split).await;
}

// ---------------------------------------------------------------------
// All formats in one database.

/// Tables in all three formats, which change in turn. The setting is another
/// one after each start, and tables keep their format.
#[tokio::test]
async fn tables_in_all_formats() {
    const TRUNCATED: u32 = DICT_PREFIX_PAGES | DICT_TRUNCATED_PAGES;
    let dir = tempfile::tempdir().unwrap();
    let formats = [
        ("db/plain", PageFormat::Plain, 0),
        ("db/prefix", PageFormat::Prefix, DICT_PREFIX_PAGES),
        ("db/truncated", PageFormat::Truncated, TRUNCATED),
    ];
    let mut rng = rng();
    let mut models = [Model::new(), Model::new(), Model::new()];
    for start_no in 0..7 {
        let (name, format, _) = formats[start_no % 3];
        let split = [PageSplit::New, PageSplit::Old][start_no % 2];
        let e = start(dir.path(), format, split).await;
        if start_no < 3 {
            create(&e, &schema(name, Keys::Secondary)).await.unwrap();
        }
        let there = (start_no + 1).min(3);
        for ((name, _, bits), model) in
            formats.iter().zip(&mut models[..there])
        {
            let keys = Keys::Secondary;
            check(&e, name, keys, model, &mut rng).await;
            let grow = start_no != 5;
            transactions(&e, name, keys, model, &mut rng, 40, grow).await;
            check(&e, name, keys, model, &mut rng).await;
            // Without the index that is created below.
            for type_ in types(&e, name).await.into_iter().take(3) {
                assert_eq!(type_ & TRUNCATED, *bits, "{name}");
            }
        }
        if start_no == 3 {
            // A new index has the format of the setting.
            create_index(&e, "db/truncated", "plain", "k", 100).await.unwrap();
            let last = *types(&e, "db/truncated").await.last().unwrap();
            assert_eq!(last & TRUNCATED, 0);
        }
        e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    }
}

// ---------------------------------------------------------------------
// Mistakes.

/// Each mistake that the design warns of is found by one of the tests.
#[rstest]
#[case(Plant::LowKeyLost, model_test)]
#[case(Plant::SplitWithoutLowKey, model_test)]
#[case(Plant::RebuildForgetsDeleteMarks, model_test)]
#[case(Plant::LimitsReplayedWithoutRebuild, model_test)]
#[case(Plant::MergeCountsOldLength, group_test)]
#[case(Plant::LimitsLeaveLocks, lock_test)]
fn mistakes_are_found<F: Future<Output = ()>>(
    #[case] bug: Plant,
    #[case] test: fn() -> F,
) {
    finds(bug, test);
}

/// The same tests find mistakes that the prefix format can have.
#[rstest]
#[case(Plant::SeparatorIsLeftKey)]
#[case(Plant::MergeLeavesHighKey)]
fn mistakes_in_prefix_pages_are_found(#[case] bug: Plant) {
    let (format, split) = (PageFormat::Prefix, PageSplit::New);
    finds(bug, || grows_and_shrinks(format, split, Keys::Columns));
}

async fn model_test() {
    let (format, split) = (PageFormat::Truncated, PageSplit::New);
    grows_and_shrinks(format, split, Keys::Columns).await;
}

async fn group_test() {
    merges_count_the_new_length(PageFormat::Truncated, PageSplit::New).await;
}

async fn lock_test() {
    locks_stay(PageFormat::Truncated, PageSplit::New).await;
}
