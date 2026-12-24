//! Table definitions, and rows and keys from plain Rust values.

use std::fmt::Display;

use crate::{
    dump::show,
    engine::{
        ColAttr, ColType, IndexDef, Key, Row, SchemaSpec, TableSchema, TblFmt,
        Value,
    },
};

/// The type of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    /// A signed integer of 8 bytes. As in 1.0.6, negative keys sort after
    /// the positive ones.
    Int,
    /// Text of up to so many bytes.
    Text(u32),
    /// Text or bytes of any length.
    Blob,
}

/// A table definition with the rows it starts with. Made by [`table`].
#[derive(Clone, Debug)]
#[must_use = "a table does nothing until it is given to a scenario"]
pub struct Table {
    pub(super) name: String,
    row_format: TblFmt,
    columns: Vec<(String, Type)>,
    primary_key: Vec<String>,
    indexes: Vec<IndexDef>,
    pub(super) rows: Vec<Row>,
}

/// Starts the definition of a table.
pub fn table(name: &str) -> Table {
    Table {
        name: name.to_owned(),
        row_format: TblFmt::Compact,
        columns: Vec::new(),
        primary_key: Vec::new(),
        indexes: Vec::new(),
        rows: Vec::new(),
    }
}

impl Table {
    /// The row format, which is `Compact` otherwise.
    pub fn row_format(mut self, row_format: TblFmt) -> Table {
        self.row_format = row_format;
        self
    }

    /// Adds a column. It may be NULL unless it is in the primary key.
    pub fn column(mut self, name: &str, column_type: Type) -> Table {
        self.columns.push((name.to_owned(), column_type));
        self
    }

    /// The columns of the primary key. Every table needs one.
    pub fn primary_key<const N: usize>(mut self, columns: [&str; N]) -> Table {
        self.primary_key = columns.map(str::to_owned).to_vec();
        self
    }

    /// Adds a secondary index.
    pub fn index<const N: usize>(
        mut self,
        name: &str,
        columns: [&str; N],
    ) -> Table {
        self.indexes.push(IndexDef::secondary(name, &columns));
        self
    }

    /// Adds a secondary index on the first `len` bytes of a column.
    pub fn prefix_index(
        mut self,
        name: &str,
        column: &str,
        len: u32,
    ) -> Table {
        let mut index = IndexDef::secondary(name, &[column]);
        index.cols[0].1 = len;
        self.indexes.push(index);
        self
    }

    /// Adds a secondary index that allows no value twice, except NULL.
    pub fn unique_index<const N: usize>(
        mut self,
        name: &str,
        columns: [&str; N],
    ) -> Table {
        let index = IndexDef::secondary(name, &columns);
        self.indexes.push(IndexDef { unique: true, ..index });
        self
    }

    /// Adds rows, which are committed before the next step.
    pub fn rows(
        mut self,
        rows: impl IntoIterator<Item = impl Values>,
    ) -> Table {
        self.rows.extend(rows.into_iter().map(Values::values));
        self
    }

    /// The name that the engine knows the table by.
    pub(super) fn full_name(&self) -> String {
        format!("test/{}", self.name)
    }

    pub(super) fn index_names(&self) -> impl Iterator<Item = &str> {
        self.indexes.iter().map(|i| i.name.as_str())
    }

    pub(super) fn schema(&self) -> Result<TableSchema, String> {
        let mut spec = SchemaSpec {
            format: self.row_format,
            ..SchemaSpec::new(&self.full_name())
        };
        for (name, column_type) in &self.columns {
            let (col_type, len) = match column_type {
                Type::Int => (ColType::Int, 8),
                Type::Text(len) => (ColType::Varchar, *len),
                Type::Blob => (ColType::Blob, 0),
            };
            let attr = if self.primary_key.contains(name) {
                ColAttr::NOT_NULL
            } else {
                ColAttr::NONE
            };
            spec = spec.col(name, col_type, attr, len);
        }
        if self.primary_key.is_empty() {
            return Err(format!("{} has no primary key", self.name));
        }
        let columns: Vec<&str> =
            self.primary_key.iter().map(String::as_str).collect();
        spec = spec.index(IndexDef::primary(&columns));
        for index in &self.indexes {
            spec = spec.index(index.clone());
        }
        spec.build().map_err(|e| format!("{}: {}", self.name, e.name()))
    }

    /// Checks that `row` has the columns of this table.
    pub(super) fn check_row(&self, row: &Row) -> Result<(), String> {
        self.check("columns", self.columns.iter(), row)
    }

    /// Checks that `key` has the columns of the primary key, or some of
    /// the first columns of `index`.
    pub(super) fn check_key(
        &self,
        index: Option<&str>,
        key: &Key,
    ) -> Result<(), String> {
        let columns: Vec<&String> = match index {
            None => self.primary_key.iter().collect(),
            Some(name) => {
                let index = self.indexes.iter().find(|i| i.name == name);
                let Some(index) = index else {
                    return Err(format!("{} has no index {name}", self.name));
                };
                index.cols.iter().take(key.len()).map(|(c, _)| c).collect()
            }
        };
        let columns = columns.into_iter().map(|name| {
            self.columns.iter().find(|(n, _)| n == name).expect("in schema")
        });
        self.check("key columns", columns, key)
    }

    fn check<'a>(
        &self,
        what: &str,
        columns: impl ExactSizeIterator<Item = &'a (String, Type)>,
        values: &[Value],
    ) -> Result<(), String> {
        if columns.len() != values.len() {
            return Err(format!(
                "{} has {} {what}, but {} has {}",
                self.name,
                columns.len(),
                show_row(values),
                values.len()
            ));
        }
        for ((name, column_type), value) in columns.zip(values) {
            let fits = match value {
                Value::Null => true,
                Value::Int(_) => *column_type == Type::Int,
                Value::Bytes(_) => *column_type != Type::Int,
                Value::UInt(_) => false,
            };
            if !fits {
                return Err(format!(
                    "{}.{name} is {column_type:?}, which {} is not",
                    self.name,
                    show_row(std::slice::from_ref(value))
                ));
            }
        }
        Ok(())
    }
}

/// SQL NULL.
#[derive(Clone, Copy, Debug)]
pub struct NULL;

/// No rows, where some could be expected.
pub const NO_ROWS: [NULL; 0] = [];

/// One value, a tuple of values, or a [`row!`](crate::row).
pub trait Values {
    fn values(self) -> Vec<Value>;
}

impl Values for Vec<Value> {
    fn values(self) -> Vec<Value> {
        self
    }
}

/// A row whose rows beside it have other types in the same column, such as
/// NULL: `[row![1, "Ada"], row![2, NULL]]`. Otherwise a tuple is enough.
#[macro_export]
macro_rules! row {
    ($($value:expr),+ $(,)?) => {{
        let mut row = ::std::vec::Vec::new();
        $(row.extend($crate::scenario::Values::values($value));)+
        row
    }};
}

macro_rules! values_from {
    ($($from:ty, $v:ident => $value:expr;)+) => {
        $(impl Values for $from {
            fn values(self) -> Vec<Value> {
                let $v = self;
                vec![$value]
            }
        })+
    };
}

values_from! {
    NULL, _v => Value::Null;
    i32, v => Value::Int(v.into());
    i64, v => Value::Int(v);
    u32, v => Value::Int(v.into());
    &str, v => Value::from(v);
    String, v => Value::Bytes(v.into_bytes());
    &[u8], v => Value::Bytes(v.to_vec());
    Vec<u8>, v => Value::Bytes(v);
}

impl<const N: usize> Values for &[u8; N] {
    fn values(self) -> Vec<Value> {
        self.as_slice().values()
    }
}

/// `None` is NULL.
impl<T: Values> Values for Option<T> {
    fn values(self) -> Vec<Value> {
        self.map_or(vec![Value::Null], Values::values)
    }
}

macro_rules! values_from_tuples {
    ($($($t:ident)+;)+) => {
        $(impl<$($t: Values),+> Values for ($($t,)+) {
            #[allow(non_snake_case)]
            fn values(self) -> Vec<Value> {
                let ($($t,)+) = self;
                [$($t.values()),+].concat()
            }
        })+
    };
}

values_from_tuples! {
    A;
    A B;
    A B C;
    A B C D;
    A B C D E;
    A B C D E F;
    A B C D E F G;
    A B C D E F G H;
}

/// A row as a tuple. Long values are shown by their start and length.
pub(super) fn show_row(row: &[Value]) -> String {
    format!("({})", show(row))
}

/// A key without brackets, as it is in a sentence.
pub(super) fn show_key(key: &Key) -> String {
    if key.len() == 1 { show(key) } else { show_row(key) }
}

/// `1 row`, `2 rows`.
pub(super) fn count(n: impl Display) -> String {
    let n = n.to_string();
    if n == "1" { "1 row".into() } else { format!("{n} rows") }
}
