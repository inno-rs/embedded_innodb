//! The same random operations on a database with typed keys and on one
//! with normalised keys: every status, search result and row must be the
//! same.
//!
//! Some BLOBs are long and stored off-page: after every round, each page of
//! them must belong to exactly one row.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    ops::Bound,
};

use rand::{Rng, SeedableRng, seq::IndexedRandom};
use rand_chacha::ChaCha8Rng;

use super::*;
use crate::{
    btr::btr0btr::btr_validate_index, row::row0test::validate_extern_pages,
    srv::KeyFormat, tests::test0utils::full_tests,
};

type Value = Option<Vec<u8>>;

const MODES: [SrchMode; 4] =
    [SrchMode::G, SrchMode::Ge, SrchMode::L, SrchMode::Le];
const MATCHES: [MatchMode; 3] =
    [MatchMode::Closest, MatchMode::Exact, MatchMode::ExactPrefix];

/// A table of random columns and indexes.
#[derive(Clone, Debug)]
struct Table {
    format: TblFmt,
    cols: Vec<(ColType, ColAttr, u32)>,
    /// Name, unique, and `(column, prefix length)` fields. The first is
    /// the clustered index unless it is `GEN_CLUST_INDEX`.
    indexes: Vec<Index>,
}

#[derive(Clone, Debug)]
struct Index {
    name: String,
    unique: bool,
    fields: Vec<(usize, u32)>,
}

/// A search on index `index`, then `steps` moves.
#[derive(Clone, Debug)]
struct Search {
    index: usize,
    key: Vec<Value>,
    mode: SrchMode,
    match_mode: MatchMode,
    clust: bool,
    locking: bool,
    forward: bool,
    steps: usize,
}

#[derive(Clone, Debug)]
enum Op {
    Insert(Vec<Value>),
    /// Sets columns of the row a search finds.
    Update(Search, Vec<(usize, Value)>),
    Delete(Search),
    Search(Search),
    Savepoint,
    RollbackToSavepoint,
}

/// Transactions that run while an older read view is open.
#[derive(Clone, Debug)]
struct Round {
    txns: Vec<(Vec<Op>, bool)>,
}

struct Gen {
    rng: ChaCha8Rng,
}

impl Gen {
    fn column(&mut self) -> (ColType, ColAttr, u32) {
        let (t, len) = *[
            (ColType::Int, 4),
            (ColType::Int, 8),
            (ColType::Varchar, 12),
            (ColType::Varchar, 12),
            (ColType::Varchar, 400),
            (ColType::Char, 5),
            (ColType::Char, 300),
            (ColType::Binary, 4),
            (ColType::Varbinary, 12),
            (ColType::Blob, 0),
            (ColType::Float, 4),
            (ColType::Double, 8),
            (ColType::Decimal, 10),
            (ColType::VarcharAnycharset, 9),
            (ColType::CharAnycharset, 5),
        ]
        .choose(&mut self.rng)
        .unwrap();
        let mut attr = ColAttr::NONE;
        if self.rng.random_bool(0.4) {
            attr |= ColAttr::NOT_NULL;
        }
        if t == ColType::Int && self.rng.random_bool(0.5) {
            attr |= ColAttr::UNSIGNED;
        }
        (t, attr, len)
    }

    fn index(
        &mut self,
        name: String,
        unique: bool,
        cols: &[(ColType, ColAttr, u32)],
    ) -> Index {
        let n = self.rng.random_range(1..=3);
        let mut fields = Vec::new();
        for i in rand::seq::index::sample(&mut self.rng, cols.len(), n) {
            let blob = cols[i].0 == ColType::Blob;
            let prefix = if cols[i].0.allows_prefix()
                && (blob || self.rng.random_bool(0.3))
            {
                self.rng.random_range(1..=4)
            } else {
                0
            };
            fields.push((i, prefix));
        }
        Index { name, unique, fields }
    }

    fn table(&mut self) -> Table {
        let n = self.rng.random_range(4..=7);
        let mut cols: Vec<_> = (0..n).map(|_| self.column()).collect();
        let mut indexes = Vec::new();
        if self.rng.random_bool(0.9) {
            let clust = self.index("PRIMARY".into(), true, &cols);
            for (i, _) in &clust.fields {
                cols[*i].1 |= ColAttr::NOT_NULL;
            }
            indexes.push(clust);
        } else {
            indexes.push(Index {
                name: "GEN_CLUST_INDEX".into(),
                unique: false,
                fields: Vec::new(),
            });
        }
        for i in 0..self.rng.random_range(1..=3) {
            let unique = self.rng.random_bool(0.3);
            indexes.push(self.index(format!("s{i}"), unique, &cols));
        }
        let format = *[TblFmt::Redundant, TblFmt::Compact, TblFmt::Dynamic]
            .choose(&mut self.rng)
            .unwrap();
        Table { format, cols, indexes }
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let alphabet = b"aab  \0\x01\x1f\x21\xff";
        let n = self.rng.random_range(0..=max.min(6));
        let mut v: Vec<u8> =
            (0..n).map(|_| *alphabet.choose(&mut self.rng).unwrap()).collect();
        if max > 100 && self.rng.random_bool(0.2) {
            let n = self.rng.random_range(100..=max);
            v.resize(n, *alphabet.choose(&mut self.rng).unwrap());
        }
        v
    }

    fn value(&mut self, (t, attr, len): (ColType, ColAttr, u32)) -> Value {
        if !attr.contains(ColAttr::NOT_NULL) && self.rng.random_bool(0.15) {
            return None;
        }
        let float = *[0.0, -0.0, 1.5, -1.5, 1e30, -1e30, f64::INFINITY, 3.0]
            .choose(&mut self.rng)
            .unwrap();
        Some(match t {
            ColType::Int => {
                let v = self.rng.random_range(-4i64..=4);
                v.to_ne_bytes()[..len as usize].to_vec()
            }
            ColType::Float => (float as f32).to_ne_bytes().to_vec(),
            ColType::Double => float.to_ne_bytes().to_vec(),
            ColType::Decimal => {
                let r = &mut self.rng;
                let sign = *["", "-", " ", " -"].choose(r).unwrap();
                let zeros = *["", "", "0", "+"].choose(r).unwrap();
                let n = *["0", "1", "7", "12", "345"].choose(r).unwrap();
                format!("{sign}{zeros}{n}").into_bytes()
            }
            _ => {
                let max = if len == 0 { 12 } else { len as usize };
                let mut v = self.bytes(max);
                if t == ColType::Blob && self.rng.random_bool(0.3) {
                    // Short ones go off-page if there are several.
                    let max =
                        *[1_000, 5_000, 40_000].choose(&mut self.rng).unwrap();
                    let n = self.rng.random_range(100..max);
                    v.resize(n, *b"a \xff".choose(&mut self.rng).unwrap());
                }
                // Normalised keys compare binary strings as exact bytes,
                // typed ones as if padded with spaces (see
                // `binary_keys_are_exact_bytes`): no difference without
                // bytes up to 0x20.
                if matches!(t, ColType::Binary | ColType::Varbinary) {
                    v.retain(|&b| b > b' ');
                }
                if t == ColType::Binary {
                    v.resize(max, b'b');
                }
                v
            }
        })
    }

    fn row(&mut self, t: &Table) -> Vec<Value> {
        t.cols.iter().map(|c| self.value(*c)).collect()
    }

    fn search(&mut self, t: &Table, rows: &[Vec<Value>]) -> Search {
        let index = self.rng.random_range(0..t.indexes.len());
        let fields = &t.indexes[index].fields;
        let n = self.rng.random_range(0..=fields.len());
        let known = rows.choose(&mut self.rng);
        let mut key = Vec::new();
        for (c, _) in &fields[..n] {
            let mut v = match known {
                Some(r) if self.rng.random_bool(0.7) => r[*c].clone(),
                _ => self.value(t.cols[*c]),
            };
            if self.rng.random_bool(0.05) {
                v = None;
            }
            let fixed = matches!(
                t.cols[*c].0,
                ColType::Int | ColType::Float | ColType::Double
            );
            if let Some(v) = &mut v
                && !fixed
            {
                let binary = matches!(
                    t.cols[*c].0,
                    ColType::Binary | ColType::Varbinary
                );
                match self.rng.random_range(0..6) {
                    0 => v.truncate(self.rng.random_range(0..=v.len())),
                    _ if binary => {}
                    1 => v.push(b' '),
                    2 => v.push(0),
                    _ => {}
                }
            }
            key.push(v);
        }
        Search {
            index,
            key,
            mode: *MODES.choose(&mut self.rng).unwrap(),
            match_mode: *MATCHES.choose(&mut self.rng).unwrap(),
            clust: self.rng.random_bool(0.5),
            locking: self.rng.random_bool(0.3),
            forward: self.rng.random_bool(0.5),
            steps: self.rng.random_range(0..4),
        }
    }

    fn op(&mut self, t: &Table, rows: &mut Vec<Vec<Value>>) -> Op {
        match self.rng.random_range(0..20) {
            0..7 => {
                let r = self.row(t);
                rows.push(r.clone());
                Op::Insert(r)
            }
            7..11 => {
                let mut set = Vec::new();
                for _ in 0..self.rng.random_range(1..=2) {
                    let c = self.rng.random_range(0..t.cols.len());
                    let known = rows.choose(&mut self.rng);
                    // Half of the time equal to a value but for trailing
                    // spaces, the sign of a zero or leading zeros.
                    let v = match known.and_then(|r| r[c].clone()) {
                        Some(v) if self.rng.random_bool(0.5) => {
                            Some(coll_equal(t.cols[c], v))
                        }
                        _ => self.value(t.cols[c]),
                    };
                    set.push((c, v));
                }
                Op::Update(self.search(t, rows), set)
            }
            11..14 => Op::Delete(self.search(t, rows)),
            14..18 => Op::Search(self.search(t, rows)),
            18 => Op::Savepoint,
            _ => Op::RollbackToSavepoint,
        }
    }

    fn round(&mut self, t: &Table, rows: &mut Vec<Vec<Value>>) -> Round {
        let txns = (0..self.rng.random_range(1..=4))
            .map(|_| {
                let n = self.rng.random_range(1..25);
                let ops = (0..n).map(|_| self.op(t, rows)).collect();
                (ops, self.rng.random_bool(0.7))
            })
            .collect();
        Round { txns }
    }
}

/// Another value that may compare equal to `v`.
fn coll_equal(
    (t, _, len): (ColType, ColAttr, u32),
    mut v: Vec<u8>,
) -> Vec<u8> {
    match t {
        ColType::Varchar => {
            if v.len() < len as usize {
                v.push(b' ');
            } else if v.last() == Some(&b' ') {
                v.pop();
            }
        }
        ColType::Float | ColType::Double
            if v.iter().all(|&b| b == 0 || b == 0x80) =>
        {
            let last = v.len() - 1;
            v[last] ^= 0x80;
        }
        ColType::Decimal if v.first() != Some(&b' ') => v.insert(0, b' '),
        _ => {}
    }
    v
}

struct Db {
    engine: Engine,
    dir: tempfile::TempDir,
}

fn config(dir: &std::path::Path) -> Config {
    let mut c = Config::new();
    let home = format!("{}/", dir.display());
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:10M:autoextend").unwrap();
    c.set_int("log_file_size", 4 << 20).unwrap();
    c
}

async fn start(dir: &std::path::Path, format: KeyFormat) -> Engine {
    let c = config(dir);
    Engine::startup_with_key_format(c, Some("Barracuda"), None, format)
        .await
        .unwrap()
}

fn status(r: Result<()>) -> String {
    r.map_or_else(|e| format!("{:?}", e.code()), |()| "ok".into())
}

fn read(t: &Tuple) -> Vec<Value> {
    (0..t.n_cols())
        .map(|i| t.col_get_value(i).unwrap().map(<[u8]>::to_vec))
        .collect()
}

impl Db {
    async fn new(format: KeyFormat) -> Db {
        let dir = tempfile::tempdir().unwrap();
        let engine = start(dir.path(), format).await;
        engine.database_create("db").await.unwrap();
        Db { engine, dir }
    }

    async fn restart(self, mode: ShutdownMode, format: KeyFormat) -> Db {
        let Db { engine, dir } = self;
        engine.shutdown(mode).await.unwrap();
        let engine = start(dir.path(), format).await;
        Db { engine, dir }
    }

    async fn create(&self, t: &Table) -> String {
        let trx = self.engine.trx_begin(TrxLevel::RepeatableRead).await;
        let trx = trx.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = TableSchema::new("db/t", t.format, 0).unwrap();
        for (i, (ty, attr, len)) in t.cols.iter().enumerate() {
            s.add_col(&format!("c{i}"), *ty, *attr, 0, *len).unwrap();
        }
        for (i, x) in t.indexes.iter().enumerate() {
            if x.fields.is_empty() {
                continue;
            }
            let mut b = s.add_index(&x.name).unwrap();
            for (c, prefix) in &x.fields {
                b.add_col(&format!("c{c}"), *prefix).unwrap();
            }
            if i == 0 {
                b.set_clustered();
            } else if x.unique {
                b.set_unique();
            }
        }
        let r = trx.table_create(&s).await.map(|_| ());
        trx.commit().await.unwrap();
        status(r)
    }

    async fn create_index(&self, x: &Index) -> String {
        let trx = self.engine.trx_begin(TrxLevel::RepeatableRead).await;
        let trx = trx.unwrap();
        trx.schema_lock_exclusive().await.unwrap();
        let mut s = trx.index_schema_create(&x.name, "db/t").await.unwrap();
        for (c, prefix) in &x.fields {
            s.add_col(&format!("c{c}"), *prefix).unwrap();
        }
        let r = trx.index_create(&s).await.map(|_| ());
        trx.commit().await.unwrap();
        status(r)
    }

    /// The statuses and rows of `s`, and with `set` the update (or, if it
    /// is empty, the deletion) of the row found.
    async fn search(
        &self,
        trx: &Trx,
        t: &Table,
        s: &Search,
        set: Option<&[(usize, Value)]>,
    ) -> Vec<String> {
        let clust = self.engine.open_table("db/t", Some(trx)).await.unwrap();
        let mut c = if s.index == 0 {
            clust
        } else {
            clust
                .open_index_using_name(&t.indexes[s.index].name)
                .await
                .unwrap()
        };
        let fetch = s.index != 0 && (s.clust || set.is_some());
        if fetch {
            c.set_cluster_access();
        }
        if set.is_some() {
            c.lock(LckMode::Ix).await.unwrap();
            c.set_lock_mode(LckMode::X).await.unwrap();
        } else if s.locking {
            c.lock(LckMode::Is).await.unwrap();
            c.set_lock_mode(LckMode::S).await.unwrap();
        }
        c.set_match_mode(s.match_mode);
        let mut out = Vec::new();
        let mut ok = if s.key.is_empty() {
            let r = if s.forward { c.first().await } else { c.last().await };
            out.push(status(r));
            out[0] == "ok"
        } else {
            let mut key = if s.index == 0 {
                c.clust_search_tuple_create()
            } else {
                c.sec_search_tuple_create()
            };
            for (i, v) in s.key.iter().enumerate() {
                key.col_set_value(i, v.as_deref()).unwrap();
            }
            let r = c.moveto(&key, s.mode).await;
            let ok = r.status.is_ok();
            // If the search looks at the clustered row, the result compares
            // the key with that row's first fields, as in 1.0.6. Those may
            // be text with bytes below 0x20: for a binary key the formats
            // differ.
            let binary = t.indexes[s.index].fields.iter().any(|(c, _)| {
                matches!(t.cols[*c].0, ColType::Binary | ColType::Varbinary)
            });
            let result = if s.index != 0 && binary { 0 } else { r.result };
            out.push(format!("{} {result}", status(r.status)));
            ok
        };
        let mut row = if s.index == 0 || fetch {
            c.clust_read_tuple_create()
        } else {
            // A key tuple gets all fields of the index.
            c.sec_search_tuple_create()
        };
        let mut steps = 0;
        while ok {
            row.clear();
            let r = c.read_row(&mut row).await;
            let mut v = read(&row);
            // Without the system columns.
            v.truncate(if s.index == 0 || fetch { t.cols.len() } else { 99 });
            out.push(format!("{} {v:?}", status(r)));
            if set.is_some() || steps == s.steps {
                break;
            }
            steps += 1;
            let r = if s.forward { c.next().await } else { c.prev().await };
            out.push(status(r));
            ok = out.last().unwrap() == "ok";
        }
        match set {
            Some([]) if ok => out.push(status(c.delete_row().await)),
            Some(set) if ok => {
                let mut new = c.clust_read_tuple_create();
                new.copy_from(&row).unwrap();
                for (col, v) in set {
                    new.col_set_value(*col, v.as_deref()).unwrap();
                }
                out.push(status(c.update_row(&row, &new).await));
            }
            _ => {}
        }
        out
    }

    async fn insert(&self, trx: &Trx, row: &[Value]) -> String {
        let mut c = self.engine.open_table("db/t", Some(trx)).await.unwrap();
        c.lock(LckMode::Ix).await.unwrap();
        let mut t = c.clust_read_tuple_create();
        for (i, v) in row.iter().enumerate() {
            t.col_set_value(i, v.as_deref()).unwrap();
        }
        status(c.insert_row(&t).await)
    }

    /// Scans of all indexes both ways, with and without the clustered
    /// rows. With them, each index must give the same rows.
    async fn scan(&self, trx: &Trx, t: &Table) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        let mut all: Option<Vec<String>> = None;
        for index in 0..t.indexes.len() {
            for (forward, clust) in
                [(true, false), (false, false), (true, true), (false, true)]
            {
                let s = Search {
                    index,
                    key: Vec::new(),
                    mode: SrchMode::Ge,
                    match_mode: MatchMode::Closest,
                    clust,
                    locking: false,
                    forward,
                    steps: usize::MAX,
                };
                let found = self.search(trx, t, &s, None).await;
                if clust {
                    let found = found.iter().filter(|r| r.contains('['));
                    let mut rows: Vec<_> = found.cloned().collect();
                    rows.sort();
                    let index = &t.indexes[index].name;
                    let all = all.get_or_insert_with(|| rows.clone());
                    assert!(rows == *all, "index {index} of {t:?}");
                }
                out.push(found);
            }
        }
        out
    }

    async fn round(&self, t: &Table, r: &Round) -> Vec<Vec<String>> {
        let e = &self.engine;
        let old = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        let mut out = self.scan(&old, t).await;
        for (ops, commit) in &r.txns {
            let trx = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
            for op in ops {
                out.push(match op {
                    Op::Insert(row) => vec![self.insert(&trx, row).await],
                    Op::Update(s, set) => {
                        self.search(&trx, t, s, Some(set)).await
                    }
                    Op::Delete(s) => self.search(&trx, t, s, Some(&[])).await,
                    Op::Search(s) => self.search(&trx, t, s, None).await,
                    Op::Savepoint => {
                        vec![status(trx.savepoint_take(b"s").await)]
                    }
                    Op::RollbackToSavepoint => {
                        vec![status(trx.savepoint_rollback(Some(b"s")).await)]
                    }
                });
            }
            if *commit {
                trx.commit().await.unwrap();
            } else {
                trx.rollback().await.unwrap();
            }
        }
        out.push(vec!["old view".into()]);
        out.extend(self.scan(&old, t).await);
        old.commit().await.unwrap();
        out.push(vec!["new view".into()]);
        let new = e.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        out.extend(self.scan(&new, t).await);
        new.commit().await.unwrap();
        out
    }

    async fn validate(&self) {
        let srv = self.engine.srv().unwrap();
        let id = self.engine.table_get_id("db/t").await.unwrap();
        let env = srv.adapters.row_env();
        let rt = env.table(id.0).unwrap();
        srv.purge.run_until_idle(&mut env.purger()).await.unwrap();
        let mut io = srv.io.mtr().await.unwrap();
        validate_extern_pages(&mut io, &rt).await;
        for index in &rt.indexes {
            btr_validate_index(&mut io, &index.def).await.unwrap();
            io.commit().await.unwrap();
        }
    }
}

async fn same_results(seed: u64) {
    let mut g = Gen { rng: ChaCha8Rng::seed_from_u64(seed) };
    let mut t = g.table();
    let mut typed = Db::new(KeyFormat::Typed).await;
    // Some start with a typed table that gets normalised indexes later.
    let format =
        if seed % 4 == 3 { KeyFormat::Typed } else { KeyFormat::Normalized };
    let mut norm = Db::new(format).await;
    let r = typed.create(&t).await;
    assert_eq!(r, norm.create(&t).await, "seed {seed}");
    if r != "ok" {
        assert_eq!(r, "TooBigRecord");
        return;
    }
    let mut rows = Vec::new();
    for n in 0..8 {
        let r = g.round(&t, &mut rows);
        let (a, b) = (typed.round(&t, &r).await, norm.round(&t, &r).await);
        for (i, (a, b)) in a.iter().zip(&b).enumerate() {
            let first = 4 * t.indexes.len();
            let op = i
                .checked_sub(first)
                .and_then(|i| r.txns.iter().flat_map(|(ops, _)| ops).nth(i));
            let what = format!("seed {seed} round {n} item {i} {op:?}\n{t:?}");
            assert_eq!(a.len(), b.len(), "{what}\n{a:?}\n{b:?}");
            for (a, b) in a.iter().zip(b) {
                assert_eq!(a, b, "{what}");
            }
        }
        typed.validate().await;
        norm.validate().await;
        if g.rng.random_bool(0.4) {
            let mode = *[
                ShutdownMode::Normal,
                ShutdownMode::NoIbufmergePurge,
                ShutdownMode::NoBufpoolFlush,
            ]
            .choose(&mut g.rng)
            .unwrap();
            // The tables may end up with indexes of both formats.
            let format = *[KeyFormat::Typed, KeyFormat::Normalized]
                .choose(&mut g.rng)
                .unwrap();
            typed = typed.restart(mode, KeyFormat::Typed).await;
            norm = norm.restart(mode, format).await;
        }
        if g.rng.random_bool(0.2) {
            let x = g.index(format!("x{n}"), false, &t.cols);
            let r = typed.create_index(&x).await;
            assert_eq!(r, norm.create_index(&x).await, "seed {seed}");
            assert_eq!(r, "ok");
            t.indexes.push(x);
        }
    }
    typed.engine.shutdown(ShutdownMode::Normal).await.unwrap();
    norm.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Runs `INNODB_KEY_SEEDS` (default 16, or 32 in a full run) random tables
/// from `INNODB_KEY_SEED` (default 0) on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_and_normalized_databases_agree() {
    let var = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |v| v.parse().unwrap())
    };
    let first = var("INNODB_KEY_SEED", 0);
    let mut set = tokio::task::JoinSet::new();
    let n = var("INNODB_KEY_SEEDS", if full_tests() { 32 } else { 16 });
    for seed in first..first + n {
        if set.len() == 8 {
            set.join_next().await.unwrap().unwrap();
        }
        set.spawn(same_results(seed));
    }
    while let Some(r) = set.join_next().await {
        r.unwrap();
    }
}

/// Normalised `VARBINARY` keys, unlike typed ones, differ if they differ in
/// any byte, trailing spaces and bytes below 0x20 included, and sort as
/// byte strings; before and after restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_keys_are_exact_bytes() {
    let mut g = Gen { rng: ChaCha8Rng::seed_from_u64(1) };
    let col = (ColType::Varbinary, ColAttr::NOT_NULL, 12);
    let t = Table {
        format: TblFmt::Compact,
        cols: vec![col, col],
        indexes: vec![
            Index {
                name: "PRIMARY".into(),
                unique: true,
                fields: vec![(0, 0)],
            },
            Index { name: "v".into(), unique: false, fields: vec![(1, 0)] },
        ],
    };
    let mut db = Db::new(KeyFormat::Normalized).await;
    assert_eq!(db.create(&t).await, "ok");
    let mut model = BTreeMap::<Vec<u8>, Vec<u8>>::new();
    let exact = |index, k: &[u8], mode, match_mode| Search {
        index,
        key: vec![Some(k.to_vec())],
        mode,
        match_mode,
        clust: true,
        locking: false,
        forward: true,
        steps: 0,
    };
    let row = |k: &[u8], v: &[u8]| {
        format!("ok {:?}", [Some(k.to_vec()), Some(v.to_vec())])
    };
    for round in 0..6 {
        let trx = db.engine.trx_begin(TrxLevel::RepeatableRead).await;
        let trx = trx.unwrap();
        for _ in 0..150 {
            let (k, v) = (g.bytes(4), g.bytes(4));
            let s = exact(0, &k, SrchMode::Ge, MatchMode::Exact);
            match g.rng.random_range(0..4) {
                0 | 1 => {
                    let r = db
                        .insert(&trx, &[Some(k.clone()), Some(v.clone())])
                        .await;
                    if let Entry::Vacant(e) = model.entry(k) {
                        assert_eq!(r, "ok", "{:?}", e.key());
                        e.insert(v);
                    } else {
                        assert_eq!(r, "DuplicateKey");
                    }
                }
                2 => {
                    // Also a key that only differs in trailing spaces.
                    let new = [&k[..], b" "].concat();
                    let set = [(0, Some(new.clone())), (1, Some(v.clone()))];
                    let r = db.search(&trx, &t, &s, Some(&set)).await;
                    if !model.contains_key(&k) {
                        assert_eq!(r, ["RecordNotFound -1"], "{k:?}");
                    } else if model.contains_key(&new) {
                        assert_eq!(r[2], "DuplicateKey", "{k:?}");
                    } else {
                        assert_eq!(r[2], "ok", "{k:?}");
                        model.remove(&k);
                        model.insert(new, v);
                    }
                }
                _ => {
                    let r = db.search(&trx, &t, &s, Some(&[])).await;
                    let found = model.remove(&k).is_some();
                    assert_eq!(r[0] == "ok 0", found, "{k:?}");
                }
            }
            // The next key, and the first entry for a secondary value.
            let k = g.bytes(4);
            let s = exact(0, &k, SrchMode::G, MatchMode::Closest);
            let r = db.search(&trx, &t, &s, None).await;
            let next = model
                .range((Bound::Excluded(k.clone()), Bound::Unbounded))
                .next();
            assert_eq!(r.get(1), next.map(|(k, v)| row(k, v)).as_ref());
            let s = exact(1, &k, SrchMode::Ge, MatchMode::Exact);
            let r = db.search(&trx, &t, &s, None).await;
            let first = model.iter().find(|(_, v)| **v == k);
            assert_eq!(r.get(1), first.map(|(k, v)| row(k, v)).as_ref());
        }
        trx.commit().await.unwrap();
        db.validate().await;
        let mode = *[ShutdownMode::Normal, ShutdownMode::NoBufpoolFlush]
            .choose(&mut g.rng)
            .unwrap();
        if round % 2 == 1 {
            db = db.restart(mode, KeyFormat::Normalized).await;
        }
    }
    db.engine.shutdown(ShutdownMode::Normal).await.unwrap();
}
