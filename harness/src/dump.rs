//! [`Dump`]: the logical contents of a database, to compare databases
//! whose pages have different layouts.
//!
//! A dump has one line per table, column and index, and one per row of
//! every index, in index order, as a consistent read sees them: rows that
//! are delete-marked or belong to an open transaction are not in it. It
//! holds no ids, page numbers or stored bytes. [`crate::InnodbEngine::dump`]
//! and [`crate::COracleEngine::dump`] make one through the public API of
//! the engine, [`Dump::of`] makes one of a bare [`ib::Engine`].

use std::{fmt, ops::ControlFlow};

use innodb::api::{self as ib, SchemaVisitor, SchemaVisitorVersion};

use crate::{
    engine::{
        ColAttr, ColSpec, ColType, Direction, IndexDef, Row, ScanSpec,
        SchemaSpec, TblFmt, TrxLevel, Value,
    },
    innodb_engine::read_rows,
    truncate,
};

/// See the module docs. The text form ([`fmt::Display`], [`Dump::parse`])
/// takes a dump from one process to another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dump(Vec<String>);

impl Dump {
    /// Dumps every user table of `engine`, in name order.
    pub async fn of(engine: &ib::Engine) -> Dump {
        let mut dump = Dump::default();
        let schemas = schemas(engine).await;
        // One read view for all the tables.
        let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
        for spec in schemas {
            // The format does not matter for reading rows.
            let schema = spec.build_as(TblFmt::Compact, 0).unwrap();
            dump.add_schema(&spec);
            let scan = async |index, direction, clust| {
                let s = ScanSpec { direction, ..ScanSpec::full(index) };
                read_rows(engine, &trx, &schema, &s, clust, &|_| false)
                    .await
                    .unwrap_or_else(|e| panic!("{} {s:?}: {e:?}", spec.name))
            };
            for index in index_names(&spec) {
                let rows = scan(index, Direction::Forward, true).await;
                let back = scan(index, Direction::Backward, true).await;
                dump.add_rows(&spec.name, index, &rows, back);
                if let Some(i) = index {
                    // The index entries themselves.
                    let entries = scan(index, Direction::Forward, false).await;
                    check_entries(&spec, i, &entries, &rows);
                }
            }
        }
        trx.commit().await.unwrap();
        dump
    }

    /// The dump whose text form is `text`.
    pub fn parse(text: &str) -> Dump {
        Dump(text.lines().map(str::to_owned).collect())
    }

    /// Adds the lines of a table definition.
    pub(crate) fn add_schema(&mut self, s: &SchemaSpec) {
        let t = &s.name;
        self.0.push(format!("{t} {:?} page_size={}", s.format, s.page_size));
        for c in &s.cols {
            self.0.push(format!(
                "{t} column {} {:?}({}) {:?}",
                c.name, c.col_type, c.len, c.attr
            ));
        }
        for i in &s.indexes {
            self.0.push(format!(
                "{t} index {} clustered={} unique={} {:?}",
                i.name, i.clustered, i.unique, i.cols
            ));
        }
    }

    /// Adds the rows of one index, read forwards; `back`, read backwards,
    /// must be the same rows.
    pub(crate) fn add_rows(
        &mut self,
        table: &str,
        index: Option<&str>,
        rows: &[Row],
        mut back: Vec<Row>,
    ) {
        back.reverse();
        let index = index.unwrap_or("(clustered)");
        let lines = |rows: &[Row]| {
            let line = |(n, r): (usize, &Row)| {
                format!("{table} {index} row {n}: {}", show(r))
            };
            Dump(rows.iter().enumerate().map(line).collect())
        };
        let (rows, back) = (lines(rows), lines(&back));
        assert_same(("read forwards", &rows), ("read backwards", &back));
        self.0.extend(rows.0);
    }

    /// Whether the dump has no table.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The first line where the dumps differ, with the line before it.
    pub fn first_difference(&self, other: &Dump) -> Option<Difference> {
        let n = (0..self.0.len().max(other.0.len()))
            .find(|&n| self.0.get(n) != other.0.get(n))?;
        let line = |d: &Dump| d.0.get(n).cloned();
        Some(Difference {
            line: n + 1,
            before: n.checked_sub(1).map(|p| self.0[p].clone()),
            a: line(self),
            b: line(other),
        })
    }
}

impl fmt::Display for Dump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|l| writeln!(f, "{l}"))
    }
}

/// Where two dumps first differ; `None` is the end of a dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub line: usize,
    pub before: Option<String>,
    pub a: Option<String>,
    pub b: Option<String>,
}

/// Panics with the first difference of two named dumps.
#[track_caller]
pub fn assert_same(a: (&str, &Dump), b: (&str, &Dump)) {
    let Some(d) = a.1.first_difference(b.1) else { return };
    let show = |l: &Option<String>| l.clone().unwrap_or("(the end)".into());
    panic!(
        "the contents differ at line {}\n  after: {}\n  {}: {}\n  {}: {}",
        d.line,
        d.before.as_deref().unwrap_or("(the start)"),
        a.0,
        show(&d.a),
        b.0,
        show(&d.b)
    );
}

/// The indexes of a table to read: the clustered index, then the others.
pub(crate) fn index_names(
    s: &SchemaSpec,
) -> impl Iterator<Item = Option<&str>> {
    let secondary = s.indexes.iter().filter(|i| !i.clustered);
    std::iter::once(None).chain(secondary.map(|i| Some(i.name.as_str())))
}

/// A row on one line. Long values are shown by length, hash and start.
pub(crate) fn show(row: &[Value]) -> String {
    let value = |v: &Value| match v {
        Value::Bytes(b) if b.len() > 64 => {
            let hash = b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
            });
            let start = b[..32].escape_ascii();
            format!("\"{start}\"... ({} bytes, {hash:016x})", b.len())
        }
        Value::Bytes(b) => format!("\"{}\"", b.escape_ascii()),
        v => format!("{v:?}"),
    };
    row.iter().map(value).collect::<Vec<_>>().join(", ")
}

/// Checks that the entries of a secondary index, read without the
/// clustered index, have the values (or prefixes) of the rows.
fn check_entries(s: &SchemaSpec, index: &str, entries: &[Row], rows: &[Row]) {
    assert_eq!(entries.len(), rows.len(), "{} {index}: entries", s.name);
    let def = s.indexes.iter().find(|i| i.name == index).unwrap();
    for (n, (entry, row)) in entries.iter().zip(rows).enumerate() {
        if entry.is_empty() {
            continue; // Delete-marked since, see `read_rows`.
        }
        for (name, prefix) in &def.cols {
            let c = s.cols.iter().position(|c| c.name == *name).unwrap();
            // The whole value, if the clustered key adds the column.
            assert!(
                entry[c] == truncate(&row[c], *prefix) || entry[c] == row[c],
                "{} {index} entry {n}: {name} is {:?} in the index and {:?} \
                 in the row",
                s.name,
                entry[c],
                row[c]
            );
        }
    }
}

/// The definitions of the user tables, in name order.
async fn schemas(engine: &ib::Engine) -> Vec<SchemaSpec> {
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut names = Vec::new();
    trx.schema_tables_iterate(&mut |n| {
        // The system tables have no database.
        if n.contains('/') {
            names.push(n.to_owned());
        }
        ControlFlow::Continue(())
    })
    .await
    .unwrap();
    names.sort();
    let mut out = Vec::new();
    for n in names {
        let mut s = SchemaSpec::new(&n);
        trx.table_schema_visit(&n, &mut s)
            .await
            .unwrap_or_else(|e| panic!("{n}: {e:?}"));
        out.push(s);
    }
    trx.commit().await.unwrap();
    out
}

impl SchemaVisitor for SchemaSpec {
    fn version(&self) -> SchemaVisitorVersion {
        SchemaVisitorVersion::TableAndIndexCol
    }

    fn table(
        &mut self,
        _name: &str,
        format: TblFmt,
        page_size: u32,
        _n_cols: usize,
        _n_indexes: usize,
    ) -> ControlFlow<()> {
        self.format = format;
        self.page_size = page_size;
        ControlFlow::Continue(())
    }

    fn table_col(
        &mut self,
        name: &str,
        col_type: ColType,
        len: u32,
        attr: ColAttr,
    ) -> ControlFlow<()> {
        // DB_ROW_ID, DB_TRX_ID and DB_ROLL_PTR are not contents.
        if col_type != ColType::Sys {
            self.cols.push(ColSpec::new(name, col_type, attr, len));
        }
        ControlFlow::Continue(())
    }

    /// 1.0.6 passes the two flags swapped.
    fn index(
        &mut self,
        name: &str,
        unique: bool,
        clustered: bool,
        _n_cols: usize,
    ) -> ControlFlow<()> {
        self.indexes.push(IndexDef {
            clustered,
            unique,
            ..IndexDef::secondary(name, &[])
        });
        ControlFlow::Continue(())
    }

    fn index_col(&mut self, name: &str, prefix_len: u32) -> ControlFlow<()> {
        let index = self.indexes.last_mut().expect("index() came first");
        index.cols.push((name.to_owned(), prefix_len));
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_difference_is_readable() {
        let dump = |rows: &[Row]| {
            let mut d = Dump::default();
            d.add_schema(&SchemaSpec::new("db/t"));
            let back = rows.iter().rev().cloned().collect();
            d.add_rows("db/t", Some("by_v"), rows, back);
            d
        };
        let row = |s: &str| vec![Value::from(s), Value::Null];
        let a = dump(&[row("a"), row("b\n")]);
        assert_eq!(a.first_difference(&a), None);
        assert_eq!(Dump::parse(&a.to_string()), a);
        let b = dump(&[row("a")]);
        assert_eq!(
            a.first_difference(&b),
            Some(Difference {
                line: 3,
                before: Some("db/t by_v row 0: \"a\", NULL".into()),
                a: Some("db/t by_v row 1: \"b\\n\", NULL".into()),
                b: None,
            })
        );
    }

    #[test]
    #[should_panic(expected = "read backwards: t by_v row 0")]
    fn directions_must_agree() {
        let rows = [vec![Value::Int(1)], vec![Value::Int(2)]];
        Dump::default().add_rows("t", Some("by_v"), &rows, rows.to_vec());
    }
}
