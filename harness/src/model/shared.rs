//! [`ModelShared`]: several connections to one model, with the read views
//! of the four isolation levels.
//!
//! `latest` holds the rows with the changes of the open transactions, as
//! the pages of the engine do. A view is made from it by taking back what
//! the reader must not see. As in 1.0.6, a transaction keeps the view of
//! its first statement until it ends, also with READ COMMITTED; only READ
//! UNCOMMITTED is different. There are no locks: a statement that touches a
//! row another open transaction has changed fails with `DB_LOCK_WAIT` and
//! does nothing. Gap locks are not noticed at all.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use super::{ModelEngine, Table};
use crate::engine::{
    DbErr, Engine, Key, OpResult, Row, ScanSpec, SharedEngine, TableSchema,
    TrxLevel, Value,
};

/// One changed row: `old` is `None` for an insert, `new` for a delete.
struct Change {
    table: String,
    old: Option<Row>,
    new: Option<Row>,
}

struct Trx {
    level: TrxLevel,
    changes: Vec<Change>,
    /// Name, and how many changes came before.
    savepoints: Vec<(Vec<u8>, usize)>,
    /// What was committed at the first statement.
    snapshot: Option<ModelEngine>,
}

#[derive(Default)]
struct State {
    latest: ModelEngine,
    /// The open transactions, by connection.
    trxs: BTreeMap<usize, Trx>,
    connections: usize,
}

/// See the module docs.
#[derive(Default)]
pub struct ModelShared(Mutex<State>);

struct ModelConn<'a> {
    shared: &'a ModelShared,
    id: usize,
}

impl ModelEngine {
    /// Puts `new` in the place of `old`, whatever is there now.
    fn replace(&mut self, table: &str, old: &Option<Row>, new: &Option<Row>) {
        let t = self.tables.get_mut(table).expect("a table with changes");
        for row in [old, new].into_iter().flatten() {
            let pk = t.pk(row);
            if t.rows.contains_key(&pk) {
                t.remove(&pk);
            }
        }
        if let Some(row) = new {
            t.put(row.clone());
        }
    }

    fn undo(&mut self, changes: &[Change]) {
        for c in changes.iter().rev() {
            self.replace(&c.table, &c.new, &c.old);
        }
    }
}

/// Whether two rows have the same key in a unique index.
fn same_key(t: &Table, a: &Row, b: &Row) -> bool {
    (0..t.indexes.len()).filter(|i| t.indexes[*i].unique).any(|i| {
        let key = t.index_key(i, a);
        !key.contains(&Value::Null) && key == t.index_key(i, b)
    })
}

impl State {
    fn trx(&mut self, id: usize) -> OpResult<&mut Trx> {
        self.trxs.get_mut(&id).ok_or(DbErr::Error)
    }

    /// Whether another open transaction has changed the row with the
    /// clustered key `pk`, or one with a unique key of `row`.
    fn is_locked(
        &self,
        id: usize,
        table: &str,
        pk: Option<&Key>,
        row: Option<&Row>,
    ) -> bool {
        let Some(t) = self.latest.tables.get(table) else { return false };
        let pk = pk.map(|k| t.search_key(0, k));
        let row = row.and_then(|r| t.normalize(r).ok());
        let others = self.trxs.iter().filter(|(other, _)| **other != id);
        others
            .flat_map(|(_, trx)| &trx.changes)
            .filter(|c| c.table == table)
            .flat_map(|c| c.old.iter().chain(&c.new))
            .any(|r| {
                pk.as_ref().is_some_and(|k| *k == t.pk(r))
                    || row.as_ref().is_some_and(|new| same_key(t, new, r))
            })
    }

    /// Runs one statement on the latest rows and notes its changes.
    fn write(
        &mut self,
        id: usize,
        statement: impl FnOnce(&mut ModelEngine) -> OpResult<()>,
    ) -> OpResult<()> {
        self.take_snapshot(id)?;
        self.latest.begin(TrxLevel::RepeatableRead)?;
        let result = statement(&mut self.latest);
        let undo = self.latest.trx.take().expect("begun above").undo;
        for u in undo {
            let rows = &self.latest.tables[&u.table].rows;
            let new = u.added.map(|pk| rows[&pk].clone());
            let change = Change { table: u.table, old: u.removed, new };
            self.trx(id)?.changes.push(change);
        }
        result
    }

    /// Takes the snapshot of a transaction at its first statement.
    fn take_snapshot(&mut self, id: usize) -> OpResult<()> {
        if self.trx(id)?.snapshot.is_none() {
            let mut committed = self.latest.clone();
            for trx in self.trxs.values() {
                committed.undo(&trx.changes);
            }
            self.trx(id)?.snapshot = Some(committed);
        }
        Ok(())
    }

    /// The rows that connection `id` sees.
    fn view(&mut self, id: usize) -> OpResult<ModelEngine> {
        self.take_snapshot(id)?;
        let trx = &self.trxs[&id];
        if trx.level == TrxLevel::ReadUncommitted {
            return Ok(self.latest.clone());
        }
        let mut view = trx.snapshot.clone().expect("taken above");
        for c in &trx.changes {
            view.replace(&c.table, &c.old, &c.new);
        }
        Ok(view)
    }

    /// Undoes the changes of `id` from number `from` on.
    fn undo_from(&mut self, id: usize, from: usize) -> OpResult<()> {
        let changes = self.trx(id)?.changes.split_off(from);
        self.latest.undo(&changes);
        Ok(())
    }
}

impl ModelShared {
    /// What a crash and a restart do: the open transactions are undone.
    pub fn crash(&self) {
        let mut state = self.0.lock().unwrap();
        for (_, trx) in std::mem::take(&mut state.trxs) {
            state.latest.undo(&trx.changes);
        }
    }
}

impl SharedEngine for ModelShared {
    fn name(&self) -> String {
        "model".into()
    }

    fn connect(&self) -> Box<dyn Engine + '_> {
        let mut state = self.0.lock().unwrap();
        state.connections += 1;
        Box::new(ModelConn { shared: self, id: state.connections })
    }
}

impl ModelConn<'_> {
    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.0.lock().unwrap()
    }

    fn read(
        &self,
        read: impl FnOnce(&mut ModelEngine) -> OpResult<Vec<Row>>,
    ) -> OpResult<Vec<Row>> {
        let mut view = self.state().view(self.id)?;
        view.begin(TrxLevel::RepeatableRead)?;
        read(&mut view)
    }
}

impl Drop for ModelConn<'_> {
    fn drop(&mut self) {
        let _ = self.rollback();
    }
}

impl Engine for ModelConn<'_> {
    fn name(&self) -> String {
        "model".into()
    }

    fn create_table(&mut self, schema: &TableSchema) -> OpResult<()> {
        self.state().latest.create_table(schema)
    }

    fn begin(&mut self, level: TrxLevel) -> OpResult<()> {
        let mut state = self.state();
        if state.trxs.contains_key(&self.id) {
            return Err(DbErr::Error);
        }
        let trx = Trx {
            level,
            changes: Vec::new(),
            savepoints: Vec::new(),
            snapshot: None,
        };
        state.trxs.insert(self.id, trx);
        Ok(())
    }

    fn commit(&mut self) -> OpResult<()> {
        let trx = self.state().trxs.remove(&self.id);
        trx.map(drop).ok_or(DbErr::Error)
    }

    fn rollback(&mut self) -> OpResult<()> {
        let mut state = self.state();
        state.undo_from(self.id, 0)?;
        state.trxs.remove(&self.id);
        Ok(())
    }

    fn savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        let mut state = self.state();
        let trx = state.trx(self.id)?;
        trx.savepoints.retain(|(n, _)| n != name);
        trx.savepoints.push((name.to_vec(), trx.changes.len()));
        Ok(())
    }

    fn rollback_to_savepoint(&mut self, name: &[u8]) -> OpResult<()> {
        let mut state = self.state();
        let trx = state.trx(self.id)?;
        let pos = trx
            .savepoints
            .iter()
            .position(|(n, _)| n == name)
            .ok_or(DbErr::NoSavepoint)?;
        trx.savepoints.truncate(pos + 1);
        let from = trx.savepoints[pos].1;
        state.undo_from(self.id, from)
    }

    fn insert(&mut self, table: &str, row: &Row) -> OpResult<()> {
        let mut state = self.state();
        if state.is_locked(self.id, table, None, Some(row)) {
            return Err(DbErr::LockWait);
        }
        state.write(self.id, |e| e.insert(table, row))
    }

    fn update(&mut self, table: &str, pk: &Key, row: &Row) -> OpResult<()> {
        let mut state = self.state();
        if state.is_locked(self.id, table, Some(pk), Some(row)) {
            return Err(DbErr::LockWait);
        }
        state.write(self.id, |e| e.update(table, pk, row))
    }

    fn delete(&mut self, table: &str, pk: &Key) -> OpResult<()> {
        let mut state = self.state();
        if state.is_locked(self.id, table, Some(pk), None) {
            return Err(DbErr::LockWait);
        }
        state.write(self.id, |e| e.delete(table, pk))
    }

    fn get(
        &mut self,
        table: &str,
        index: Option<&str>,
        key: &Key,
    ) -> OpResult<Vec<Row>> {
        self.read(|e| e.get(table, index, key))
    }

    fn scan(&mut self, table: &str, spec: &ScanSpec) -> OpResult<Vec<Row>> {
        self.read(|e| e.scan(table, spec))
    }
}
