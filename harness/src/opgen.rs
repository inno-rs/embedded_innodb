//! Proptest strategies: random table schemas and operation sequences that
//! fit them.
//!
//! Value domains are deliberately tiny (a handful of integers, strings over
//! `{a, b, c}`) so that sequences hit existing keys, duplicate keys and
//! empty ranges often. Strings use only lowercase letters, never spaces,
//! so byte order equals InnoDB's latin1 collation order (see
//! [`crate::model`]).

use std::fmt;

use innodb::api::{ColAttr, ColType, TableSchema, TblFmt};
use proptest::{collection::vec, prelude::*, sample::select};

use crate::engine::{Direction, Key, Row, ScanSpec, SrchMode, Value};

/// Name of the table every generated case uses.
pub const TABLE: &str = "test/t";

/// Type of a generated column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColGen {
    /// INT of `len` bytes.
    Int { len: u32, unsigned: bool },
    /// VARCHAR(`len`).
    Varchar { len: u32 },
}

/// A generated schema plus what the op generator needs to know about it.
#[derive(Clone)]
pub struct SchemaGen {
    /// The schema handed to the engines.
    pub schema: TableSchema,
    /// Column types, in table order.
    pub cols: Vec<ColGen>,
    /// Column numbers of the clustered key.
    pub pk: Vec<usize>,
    /// Secondary indexes: name and column numbers.
    pub secondary: Vec<(String, Vec<usize>)>,
}

impl fmt::Debug for SchemaGen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(", self.schema.name())?;
        for (i, (c, g)) in
            self.schema.columns().iter().zip(&self.cols).enumerate()
        {
            if i > 0 {
                f.write_str(", ")?;
            }
            match g {
                ColGen::Int { len, unsigned } => write!(
                    f,
                    "{} INT{}{}",
                    c.name,
                    len * 8,
                    if *unsigned { " UNSIGNED" } else { "" }
                )?,
                ColGen::Varchar { len } => {
                    write!(f, "{} VARCHAR({len})", c.name)?
                }
            }
            if c.is_not_null() {
                f.write_str(" NOT NULL")?;
            }
        }
        for idx in self.schema.indexes() {
            let kind = if idx.is_clustered() {
                "PRIMARY KEY"
            } else if idx.is_unique() {
                "UNIQUE"
            } else {
                "INDEX"
            };
            let cols: Vec<String> = idx
                .columns()
                .iter()
                .map(|c| {
                    if c.prefix_len > 0 {
                        format!("{}({})", c.name, c.prefix_len)
                    } else {
                        c.name.clone()
                    }
                })
                .collect();
            write!(f, ", {kind} {}({})", idx.name(), cols.join(", "))?;
        }
        f.write_str(")")
    }
}

/// One step of a generated case.
#[derive(Clone, PartialEq, Eq)]
pub enum Op {
    /// [`crate::Engine::insert`]
    Insert(Row),
    /// [`crate::Engine::update`]
    Update(Key, Row),
    /// [`crate::Engine::delete`]
    Delete(Key),
    /// [`crate::Engine::get`]
    Get(Option<String>, Key),
    /// [`crate::Engine::scan`]
    Scan(ScanSpec),
    /// [`crate::Engine::commit`]
    Commit,
    /// [`crate::Engine::rollback`]
    Rollback,
    /// [`crate::Engine::savepoint`]
    Savepoint(u8),
    /// [`crate::Engine::rollback_to_savepoint`]
    RollbackToSavepoint(u8),
}

impl fmt::Debug for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let idx =
            |i: &Option<String>| i.clone().unwrap_or_else(|| "PRIMARY".into());
        match self {
            Op::Insert(r) => write!(f, "insert {r:?}"),
            Op::Update(k, r) => write!(f, "update pk={k:?} -> {r:?}"),
            Op::Delete(k) => write!(f, "delete pk={k:?}"),
            Op::Get(i, k) => write!(f, "get {}={k:?}", idx(i)),
            Op::Scan(s) => {
                write!(f, "scan {}", idx(&s.index))?;
                match &s.start {
                    Some((k, m)) => write!(f, " from {m:?} {k:?}")?,
                    None => f.write_str(" from end")?,
                }
                write!(f, " {:?}", s.direction)?;
                if let Some(l) = s.limit {
                    write!(f, " limit {l}")?;
                }
                Ok(())
            }
            Op::Commit => f.write_str("commit"),
            Op::Rollback => f.write_str("rollback"),
            Op::Savepoint(n) => write!(f, "savepoint sp{n}"),
            Op::RollbackToSavepoint(n) => write!(f, "rollback to sp{n}"),
        }
    }
}

/// A generated case: a schema and the operations to run on it.
#[derive(Clone)]
pub struct Case {
    /// The table definition.
    pub schema: SchemaGen,
    /// Operations, in order.
    pub ops: Vec<Op>,
}

impl fmt::Debug for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "schema: {:?}", self.schema)?;
        for (i, op) in self.ops.iter().enumerate() {
            writeln!(f, "  {i:>3}: {op:?}")?;
        }
        Ok(())
    }
}

fn col_gen() -> impl Strategy<Value = ColGen> {
    prop_oneof![
        (select(vec![1u32, 2, 4, 8]), any::<bool>())
            .prop_map(|(len, unsigned)| ColGen::Int { len, unsigned }),
        (1u32..=4).prop_map(|len| ColGen::Varchar { len }),
    ]
}

/// Schemas: a 1-2 column clustered key, 1-2 more columns, and up to two
/// secondary indexes (unique or not, possibly with a VARCHAR prefix).
pub fn schema() -> impl Strategy<Value = SchemaGen> {
    (
        vec(col_gen(), 1..=2),
        vec((col_gen(), any::<bool>()), 1..=2),
        vec(
            (
                any::<prop::sample::Index>(),
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
            ),
            0..=2,
        ),
    )
        .prop_map(|(pk_cols, other_cols, secs)| {
            let mut s = TableSchema::new(TABLE, TblFmt::Compact, 0)
                .expect("valid name");
            let mut cols = Vec::new();
            let mut add = |s: &mut TableSchema, g: ColGen, not_null: bool| {
                let name = format!("c{}", cols.len());
                let mut attr =
                    if not_null { ColAttr::NOT_NULL } else { ColAttr::NONE };
                let (t, len) = match g {
                    ColGen::Int { len, unsigned } => {
                        if unsigned {
                            attr |= ColAttr::UNSIGNED;
                        }
                        (ColType::Int, len)
                    }
                    ColGen::Varchar { len } => (ColType::Varchar, len),
                };
                s.add_col(&name, t, attr, 0, len).expect("valid column");
                cols.push(g);
            };
            for g in &pk_cols {
                add(&mut s, *g, true);
            }
            for (g, not_null) in &other_cols {
                add(&mut s, *g, *not_null);
            }
            let pk: Vec<usize> = (0..pk_cols.len()).collect();
            {
                let mut idx = s.add_index("PRIMARY").expect("valid index");
                for c in &pk {
                    idx.add_col(&format!("c{c}"), 0).expect("column exists");
                }
                idx.set_clustered();
            }
            let mut secondary = Vec::new();
            for (n, (col, unique, with_pk_col, prefix)) in
                secs.into_iter().enumerate()
            {
                let first = pk.len() + col.index(other_cols.len());
                let mut idx_cols = vec![first];
                if with_pk_col && !pk.is_empty() {
                    idx_cols.push(pk[pk.len() - 1]);
                }
                let name = format!("s{n}");
                let mut idx = s.add_index(&name).expect("valid index");
                for c in &idx_cols {
                    let p = match cols[*c] {
                        ColGen::Varchar { len }
                            if prefix && len > 1 && *c == first =>
                        {
                            len - 1
                        }
                        _ => 0,
                    };
                    idx.add_col(&format!("c{c}"), p).expect("column exists");
                }
                if unique {
                    idx.set_unique();
                }
                secondary.push((name, idx_cols));
            }
            SchemaGen { schema: s, cols, pk, secondary }
        })
}

/// A value for a column; NULL only if `nullable`. `narrow` shrinks the
/// domain (used for clustered key columns, so that updates and deletes
/// usually hit an existing row).
pub fn value(g: ColGen, nullable: bool, narrow: bool) -> BoxedStrategy<Value> {
    let v: BoxedStrategy<Value> = match g {
        ColGen::Int { len, unsigned: true } => {
            let max =
                if len == 8 { u64::MAX } else { (1u64 << (len * 8)) - 1 };
            let hi = if narrow { 3 } else { 6 };
            prop_oneof![8 => 0u64..hi, 1 => Just(max)]
                .prop_map(Value::UInt)
                .boxed()
        }
        ColGen::Int { len, unsigned: false } => {
            let min = i64::MIN >> (64 - len * 8);
            let max = i64::MAX >> (64 - len * 8);
            let (lo, hi): (i64, i64) = if narrow { (-1, 2) } else { (-3, 4) };
            prop_oneof![8 => lo..hi, 1 => Just(min), 1 => Just(max)]
                .prop_map(Value::Int)
                .boxed()
        }
        ColGen::Varchar { len } => {
            // Up to one byte longer than the column, to exercise truncation.
            let (alphabet, max) = if narrow {
                (vec![b'a', b'b'], (len as usize).min(2))
            } else {
                (vec![b'a', b'b', b'c'], len as usize + 1)
            };
            vec(select(alphabet), 0..=max).prop_map(Value::Bytes).boxed()
        }
    };
    if nullable {
        prop_oneof![1 => Just(Value::Null), 6 => v].boxed()
    } else {
        v
    }
}

fn row(s: &SchemaGen) -> BoxedStrategy<Row> {
    let nullable: Vec<bool> =
        s.schema.columns().iter().map(|c| !c.is_not_null()).collect();
    // Mostly valid rows; now and then a NULL in a NOT NULL column.
    let cols: Vec<BoxedStrategy<Value>> = s
        .cols
        .iter()
        .zip(nullable)
        .enumerate()
        .map(|(i, (g, n))| {
            let narrow = s.pk.contains(&i);
            prop_oneof![30 => value(*g, n, narrow), 1 => value(*g, true, narrow)].boxed()
        })
        .collect();
    cols.prop_map(|v| v).boxed()
}

fn key(s: &SchemaGen, cols: &[usize], full: bool) -> BoxedStrategy<Key> {
    let parts: Vec<BoxedStrategy<Value>> = cols
        .iter()
        .map(|c| value(s.cols[*c], !s.pk.contains(c), s.pk.contains(c)))
        .collect();
    let n = cols.len();
    let min = if full { n } else { 1 };
    (parts, min..=n).prop_map(|(k, len)| k[..len].to_vec()).boxed()
}

fn index_choice(s: &SchemaGen) -> BoxedStrategy<(Option<String>, Vec<usize>)> {
    let mut choices = vec![(None, s.pk.clone())];
    choices
        .extend(s.secondary.iter().map(|(n, c)| (Some(n.clone()), c.clone())));
    select(choices).boxed()
}

fn scan(s: &SchemaGen) -> BoxedStrategy<Op> {
    let s2 = s.clone();
    index_choice(s)
        .prop_flat_map(move |(index, cols)| {
            let mode = select(vec![
                SrchMode::G,
                SrchMode::Ge,
                SrchMode::L,
                SrchMode::Le,
            ]);
            let start = proptest::option::of((key(&s2, &cols, false), mode));
            let dir = select(vec![Direction::Forward, Direction::Backward]);
            let limit = proptest::option::of(1usize..4);
            (Just(index), start, dir, limit)
        })
        .prop_map(|(index, start, direction, limit)| {
            Op::Scan(ScanSpec { index, start, direction, limit })
        })
        .boxed()
}

fn get(s: &SchemaGen) -> BoxedStrategy<Op> {
    let s2 = s.clone();
    index_choice(s)
        .prop_flat_map(move |(index, cols)| {
            (Just(index), key(&s2, &cols, false))
        })
        .prop_map(|(i, k)| Op::Get(i, k))
        .boxed()
}

/// One operation that fits the schema.
pub fn op(s: &SchemaGen) -> BoxedStrategy<Op> {
    prop_oneof![
        30 => row(s).prop_map(Op::Insert),
        12 => (key(s, &s.pk, true), row(s)).prop_map(|(k, r)| Op::Update(k, r)),
        10 => key(s, &s.pk, true).prop_map(Op::Delete),
        10 => get(s),
        12 => scan(s),
        6 => Just(Op::Commit),
        4 => Just(Op::Rollback),
        3 => (0u8..2).prop_map(Op::Savepoint),
        3 => (0u8..2).prop_map(Op::RollbackToSavepoint),
    ]
    .boxed()
}

/// A schema and up to `max_ops` operations on it.
pub fn case(max_ops: usize) -> impl Strategy<Value = Case> {
    schema()
        .prop_flat_map(move |s| {
            let ops = vec(op(&s), 1..=max_ops);
            (Just(s), ops)
        })
        .prop_map(|(schema, ops)| Case { schema, ops })
}
