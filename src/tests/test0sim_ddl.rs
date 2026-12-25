//! Random transactions with several DDL statements on the simulated machine,
//! a kind of run of [`super::test0sim_engine`] ([`Options::ddl`](super::test0sim::Options)).
//!
//! One task runs transactions that create, rename and drop tables and indexes
//! and change rows in between. Some tables refer to others, so that a change of
//! a row can be refused or change rows of other tables. A transaction ends with
//! a commit or a rollback, its handle is dropped, or the call that ends it is
//! dropped, or the power fails. It can go back to a savepoint, and a DDL call
//! can be dropped, too. Another task reads the same tables and keeps cursors
//! open.
//!
//! What must hold ([`Model::check`], [`look`] and [`nothing_left`]):
//!
//! * After a restart, the definitions and the rows of all tables are those
//!   after one of the commits: the last one that is certainly durable, or a
//!   later one.
//! * Every index has the rows of its table.
//! * Both tables of a constraint know it, and it uses an index of each.
//! * Every table with a file has it under its name. Without a power failure
//!   there are no other files.
//! * After a purge there is no dropped index any more, no row in the system
//!   tables without its table, and no page or segment that no tree uses.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;

use super::{
    test0cancel::{Cut, drop_at},
    test0sim::{Disk, Rng},
    test0sim_engine::{
        Op, Row, Setup, b_of, begin, create_table, dml, hash_row, v_of,
    },
};
use crate::{
    api::{
        CfgValue, DbErr, Engine, Error, IndexId, ShutdownMode, TblFmt, Trx,
        TrxLevel,
    },
    btr::{
        btr0blob::FIL_PAGE_TYPE_BLOB,
        btr0btr::{btr_get_size, btr_validate_index},
        btr0io::BtrIo,
        btr0pcur::BtrPcur,
        btr0types::BTR_SEARCH_LEAF,
    },
    dict::{
        dict0boot::{
            SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN, SYS_FOREIGN_COLS,
            SYS_INDEXES, SYS_TABLES,
        },
        dict0crea::{FkAction, ForeignKeySpec},
        dict0load::{SysKey, SysTableReader},
        dict0mem::{
            DICT_FOREIGN_ON_DELETE_CASCADE, DICT_FOREIGN_ON_UPDATE_CASCADE,
            DictName,
        },
        dict0rec::{SysForeignRow, SysRec},
    },
    fil::fil0types::FIL_PAGE_TYPE,
    fsp::fsp0fsp::{
        FSEG_ARR_OFFSET, FSEG_INODE_SIZE, FsegHeader, FspList, InodePage,
        fsp_validate,
    },
    fut::{
        fut0fut::{FilePages, PageLatch},
        fut0lst::flst_collect,
    },
    innodb::innodb0types::{Lsn, PageId, SpaceId},
    log::log0log::Log,
    page::page0page::{PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP, PAGE_HEADER},
    row::{
        row0test::validate_extern_pages,
        row0types::{RowIndex, RowTable},
    },
    srv::{srv0dict::SrvDdl, srv0engine::Srv},
};

/// Whether DROP TABLE, DROP DATABASE and TRUNCATE can be undone, and don't
/// commit by themselves. Until steps 6 to 8 of #366 are done, each of them has
/// a transaction of its own that is committed. TRUNCATE, and a DROP DATABASE
/// with several tables, only come where the power doesn't fail.
const DROPS_ARE_UNDONE: bool = false;

/// The databases. The second one is dropped and created again.
const DATABASES: [&str; 2] = ["db", "d2"];
/// The type of the pages of a tree.
const FIL_PAGE_INDEX: u16 = 17855;
/// So many names of tables are in use in each database.
const NAMES: usize = 4;
/// The secondary indexes, each with the length of its prefix of `v` (0: all).
const INDEXES: [(&str, u32); 3] = [("by_v", 0), ("by_v10", 10), ("by_v2", 0)];

/// A table, with the rows as `R`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Table<R> {
    indexes: BTreeSet<&'static str>,
    rows: BTreeMap<u32, R>,
    /// Whether it has a file of its own.
    file: bool,
    foreign: Option<Foreign>,
}

/// The only constraint of a table, `<table>_ibfk_1`. Its columns have the same
/// names in both tables. No table is its own ancestor.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Foreign {
    parent: String,
    cols: &'static [&'static str],
    /// `CASCADE`, otherwise `RESTRICT`.
    on_delete: bool,
    on_update: bool,
}

/// The columns of the constraints. An index on `v` will do for the second,
/// because the primary key follows in it.
const COLS: [&[&str]; 3] = [&["v"], &["v", "id"], &["id"]];

impl Foreign {
    fn has(&self, col: &str) -> bool {
        self.cols.contains(&col)
    }

    /// Whether a row of one table belongs to a row of the other one.
    fn agree(&self, a: (u32, u64), b: (u32, u64)) -> bool {
        (!self.has("id") || a.0 == b.0) && (!self.has("v") || a.1 == b.1)
    }
}

/// The tables whose constraint refers to `parent`.
fn children(t: &Tables, parent: &str) -> Vec<(String, Foreign)> {
    let of = |f: &&Foreign| f.parent == parent;
    let one = |(n, t): (&String, &Table<_>)| {
        t.foreign.as_ref().filter(of).map(|f| (n.clone(), f.clone()))
    };
    t.iter().filter_map(one).collect()
}

/// Whether `parent` is `table` or refers to it, directly or not.
fn is_below<'a>(t: &'a Tables, mut parent: &'a str, table: &str) -> bool {
    while parent != table {
        let Some(f) = &t[parent].foreign else { return false };
        parent = &f.parent;
    }
    true
}

/// Changes row `id` of `table` to `new` (`None`: deletes it), with what the
/// constraints do. `cascaded`: by the constraint of `table`. On an error, which
/// can be any of those in it, `t` is worthless.
fn change(
    t: &mut Tables,
    table: &str,
    id: u32,
    new: Option<Row>,
    cascaded: bool,
) -> Result<(), Vec<DbErr>> {
    let old = t[table].rows.get(&id).copied();
    let mut refused = Vec::new();
    if let (Some(f), Some(new), false) = (&t[table].foreign, new, cascaded) {
        let changed = old.is_none_or(|o| f.has("v") && o.0 != new.0);
        let mut parents = t[&f.parent].rows.iter();
        if changed && !parents.any(|(i, r)| f.agree((id, new.0), (*i, r.0))) {
            refused.push(DbErr::NoReferencedRow);
        }
    }
    let rows = &mut t.get_mut(table).unwrap().rows;
    match new {
        Some(new) => rows.insert(id, new),
        None => rows.remove(&id),
    };
    for (child, f) in children(t, table) {
        let Some(old) = old else { break };
        if new.is_some_and(|n| !f.has("v") || n.0 == old.0) {
            continue;
        }
        let ours = |(i, r): &(&u32, &Row)| f.agree((**i, r.0), (id, old.0));
        let rows = t[&child].rows.iter().filter(ours);
        let rows: Vec<_> = rows.map(|(i, r)| (*i, *r)).collect();
        for (i, row) in rows {
            let cascade =
                if new.is_some() { f.on_update } else { f.on_delete };
            let r = match cascade {
                true => {
                    let new = new.map(|n| (n.0, row.1));
                    change(t, &child, i, new, true)
                }
                false => Err(vec![DbErr::RowIsReferenced]),
            };
            refused.extend(r.err().unwrap_or_default());
        }
    }
    if refused.is_empty() { Ok(()) } else { Err(refused) }
}

/// The error of `ddl`, if a constraint needs what it takes away.
fn refusal_for(t: &Tables, ddl: &Ddl) -> Option<DbErr> {
    match ddl {
        Ddl::DropIndex(name, index) => {
            let whole =
                |i: &&str| **i != **index && INDEXES.contains(&(*i, 0));
            let left = t[name].indexes.iter().any(whole);
            let needs = |f: &Foreign| f.has("v");
            let needed = t[name].foreign.as_ref().is_some_and(needs)
                || children(t, name).iter().any(|c| needs(&c.1));
            (needed && !left && INDEXES.contains(&(*index, 0)))
                .then_some(DbErr::CannotDropConstraint)
        }
        Ddl::Drop(name) if !children(t, name).is_empty() => {
            Some(DbErr::CannotDropConstraint)
        }
        Ddl::Truncate(name) if !children(t, name).is_empty() => {
            Some(DbErr::Error)
        }
        _ => None,
    }
}

type Tables = BTreeMap<String, Table<Row>>;
/// What was read back, the contents hashed.
type Found = BTreeMap<String, Table<u64>>;

fn as_found(t: &Tables) -> Found {
    let hash = |r: &Row| hash_row(&v_of(r.0), b_of(r.1).as_deref());
    t.iter()
        .map(|(name, t)| {
            let rows = t.rows.iter().map(|(id, r)| (*id, hash(r))).collect();
            let Table { indexes, file, foreign, .. } = t.clone();
            (name.clone(), Table { indexes, rows, file, foreign })
        })
        .collect()
}

fn difference(want: &Found, got: &Found) -> String {
    let names: BTreeSet<_> = want.keys().chain(got.keys()).collect();
    let differs = names.into_iter().filter_map(|n| {
        Some(match (want.get(n), got.get(n)) {
            (Some(_), None) => format!("{n} is missing"),
            (None, Some(_)) => format!("{n} is there"),
            (Some(w), Some(g)) if w.rows != g.rows => {
                let ids: BTreeSet<_> =
                    w.rows.keys().chain(g.rows.keys()).collect();
                let differs = |i: &&u32| w.rows.get(i) != g.rows.get(i);
                let ids: Vec<_> = ids.into_iter().filter(differs).collect();
                format!("{n} differs in the rows {ids:?}")
            }
            (Some(w), Some(g)) if w != g => format!(
                "{n} has the indexes {:?} and not {:?}, file {} and {}, the \
                 constraint {:?} and not {:?}",
                g.indexes, w.indexes, g.file, w.file, g.foreign, w.foreign
            ),
            _ => return None,
        })
    });
    differs.collect::<Vec<_>>().join("; ")
}

/// How often something happened, for the report of the run.
#[derive(Default)]
struct Counts(BTreeMap<&'static str, usize>);

impl Counts {
    fn add(&mut self, what: &'static str) {
        *self.0.entry(what).or_default() += 1;
    }
}

/// What must have happened in some of the runs.
const CASES: [&str; 19] = [
    "created",
    "renamed",
    "index created",
    "index dropped",
    "dropped",
    "truncated",
    "database dropped",
    "committed",
    "rolled back",
    "handle dropped",
    "savepoint",
    "call dropped",
    "refused",
    "constraint added",
    "row refused",
    "cascade",
    "index needed",
    "index replaced",
    "parent needed",
];

#[derive(Default)]
pub(super) struct Model {
    /// The tables after the last check.
    base: Tables,
    /// The tables after each commit since then, with its LSN if it has
    /// returned.
    commits: Vec<(Tables, Option<Lsn>)>,
    /// The tables that are being dropped. Recovery finishes that.
    dropping: BTreeSet<String>,
    /// Tables that somebody began to drop. After two crashes one can be left
    /// that can't be opened, see `Reveal::HalfDrops`.
    drops: BTreeSet<String>,
    /// The names of `drops` whose files are left. They can't be used any more.
    blocked: BTreeSet<String>,
    log: Option<Arc<Log>>,
    counts: Counts,
}

pub(super) type Shared = Arc<Mutex<Model>>;

impl Model {
    /// The report of a run.
    pub(super) fn report(&self) -> String {
        let n = |case| self.counts.0.get(case).copied().unwrap_or_default();
        CASES.map(|c| format!("; {} {c}", n(c))).concat()
    }

    fn now(&self) -> &Tables {
        self.commits.last().map_or(&self.base, |c| &c.0)
    }

    /// Checks what a restart has `found`, and `files`, the names of the files
    /// of tables.
    fn check(&mut self, found: Found, files: &BTreeSet<String>, mode: u64) {
        let flushed = self.log.as_ref().map_or(0, |l| l.flushed_to_disk_lsn());
        let durable = |lsn: Option<Lsn>| {
            lsn.is_some_and(|lsn| mode == 1 || lsn <= flushed)
        };
        let first = self.commits.iter().rposition(|c| durable(c.1));
        let mut allowed: Vec<_> =
            self.commits.iter().map(|c| c.0.clone()).collect();
        allowed.insert(0, self.base.clone());
        allowed.drain(..first.map_or(0, |i| i + 1));
        let mut dropped = allowed.last().unwrap().clone();
        dropped.retain(|name, _| !self.dropping.contains(name));
        note(format_args!(
            "restart: {:?}, files {files:?}, blocked {:?}",
            found.keys(),
            self.blocked
        ));
        allowed.push(dropped);
        let Some(now) = allowed.iter().rfind(|t| as_found(t) == found) else {
            let why: Vec<_> = allowed
                .iter()
                .map(|t| difference(&as_found(t), &found))
                .collect();
            panic!("no commit explains the tables: {why:#?}");
        };
        self.base = now.clone();
        self.commits.clear();
        self.dropping.clear();
        let extra = self.check_files(files);
        for name in &extra {
            let known =
                self.drops.contains(name) || self.blocked.contains(name);
            assert!(known, "the file of {name} is left");
        }
        self.blocked.extend(extra);
    }

    /// Every table with a file has it. Returns the names of the other files.
    fn check_files(&self, files: &BTreeSet<String>) -> BTreeSet<String> {
        let now = self.now().iter().filter(|(_, t)| t.file);
        let want: BTreeSet<_> = now.map(|(name, _)| name.clone()).collect();
        let missing: Vec<_> = want.difference(files).collect();
        assert!(missing.is_empty(), "the files of {missing:?} are missing");
        files.difference(&want).cloned().collect()
    }

    /// The same while the engine runs, when no transaction is open.
    fn check_live(&self, files: &BTreeSet<String>) {
        for name in self.check_files(files) {
            let known = self.blocked.contains(&name);
            assert!(known, "the file of {name} is left without a crash");
        }
    }
}

/// The names of the tables that have a file, those of the shared ones left
/// out.
fn files(disk: &Disk) -> BTreeSet<String> {
    let names = disk.file_names().into_iter().filter_map(|path| {
        let name = path.strip_prefix(super::test0sim_engine::HOME).ok()?;
        Some(name.to_str()?.strip_suffix(".ibd")?.to_owned())
    });
    names.filter(|n| is_ours(n)).collect()
}

fn is_ours(name: &str) -> bool {
    ["db/d", "db/#", "d2/"].iter().any(|n| name.starts_with(n))
}

// ---------------------------------------------------------------------
// Reading.

/// The rows of `table` through `index` (`None`: the clustered one).
async fn rows(
    e: &Engine,
    trx: &Trx,
    table: &str,
    index: Option<&str>,
) -> Result<BTreeMap<u32, u64>, Error> {
    let cur = e.open_table(table, Some(trx)).await?;
    let mut c = match index {
        Some(name) => cur.open_index_using_name(name).await?,
        None => e.open_table(table, Some(trx)).await?,
    };
    if index.is_some() {
        c.set_cluster_access();
    }
    let mut rows = BTreeMap::new();
    let mut t = cur.clust_read_tuple_create();
    let mut r = c.first().await;
    while r.is_ok() {
        c.read_row(&mut t).await?;
        let id = t.read_u32(0)?.unwrap();
        let v = t.col_get_value(1)?.unwrap();
        let row = hash_row(v, t.col_get_value(2)?);
        let again = rows.insert(id, row).is_some();
        assert!(!again, "{table} {index:?} has row {id} twice");
        t.clear();
        r = c.next().await;
    }
    match r.unwrap_err() {
        e if e == DbErr::EndOfIndex || e == DbErr::RecordNotFound => Ok(rows),
        e => Err(e),
    }
}

/// Reads all tables while nobody changes them.
async fn look(e: &Engine, m: &Shared) -> Found {
    let srv = e.srv().unwrap();
    let mut names = Vec::new();
    let trx = begin(e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.schema_tables_iterate(&mut |n| {
        if is_ours(n) {
            names.push(n.to_owned());
        }
        std::ops::ControlFlow::Continue(())
    })
    .await
    .unwrap();
    trx.commit().await.unwrap();
    let mut found = Found::new();
    let trx = begin(e).await;
    for name in names {
        match e.open_table(&name, Some(&trx)).await.map(drop) {
            Err(x)
                if x == DbErr::Corruption
                    && !DROPS_ARE_UNDONE
                    && m.lock().drops.contains(&name) =>
            {
                m.lock().blocked.insert(name);
                continue;
            }
            r => r.unwrap_or_else(|x| panic!("open {name}: {x:?}")),
        }
        let id = e.table_get_id(&name).await.unwrap();
        let rt = srv.adapters.row_env().table(id.0).unwrap();
        let want = rows(e, &trx, &name, None).await.unwrap();
        let mut indexes = BTreeSet::new();
        let there = |i: &&RowIndex| !i.dict.is_clust() && !i.is_dropped();
        for i in rt.indexes.iter().filter(there) {
            let index = i.dict.name.to_string();
            let got = rows(e, &trx, &name, Some(&index)).await;
            let got = got.unwrap_or_else(|x| panic!("{name}.{index}: {x:?}"));
            assert!(got == want, "{name}.{index} differs from the rows");
            let known = INDEXES.iter().find(|(n, _)| *n == index).unwrap().0;
            assert!(indexes.insert(known), "{name} has {index} twice");
        }
        let file = rt.dict.space != 0;
        let foreign = None;
        found.insert(name, Table { indexes, rows: want, file, foreign });
    }
    trx.commit().await.unwrap();
    let names: Vec<_> = found.keys().cloned().collect();
    for name in names {
        let foreign = constraint(srv, &name);
        found.get_mut(&name).unwrap().foreign = foreign;
    }
    found
}

/// The constraint of the cached table `name`. Both tables know it, and it uses
/// indexes that are there.
fn constraint(srv: &Srv, name: &str) -> Option<Foreign> {
    let cached = |name: &DictName| {
        let t = srv.dict.table_check_if_in_cache(name.as_bytes());
        t.unwrap_or_else(|| panic!("{name} is not cached"))
    };
    let name = DictName::from(name);
    let (own, of_children) = srv.dict.table_foreigns(&cached(&name));
    for f in &of_children {
        assert_eq!(f.referenced_table_name, name);
        let child = cached(&f.foreign_table_name);
        let there = child.foreign_list.contains(&f.id);
        assert!(there, "{} doesn't know its {}", child.name, f.id);
    }
    assert!(own.len() < 2, "{name} has {} constraints", own.len());
    let f = own.first()?;
    assert_eq!(f.id.to_string(), format!("{name}_ibfk_1"));
    assert_eq!(f.foreign_table_name, name);
    let parent = cached(&f.referenced_table_name);
    let there = parent.referenced_list.contains(&f.id);
    assert!(there, "{} doesn't know {}", parent.name, f.id);
    for (t, index, cols) in [
        (cached(&name), &f.foreign_index, &f.foreign_col_names),
        (parent.clone(), &f.referenced_index, &f.referenced_col_names),
    ] {
        let index = index.as_ref().expect("a constraint without an index");
        let mut all = t.indexes.iter().filter(|i| !i.to_be_dropped);
        let index = all.find(|i| i.name == *index);
        let index = index.unwrap_or_else(|| {
            panic!("{} uses an index that {} doesn't have", f.id, t.name)
        });
        let has = index.fields.iter().zip(cols);
        let same = has.filter(|(i, c)| i.prefix_len == 0 && i.name == **c);
        assert_eq!(same.count(), cols.len(), "{} of {}", index.name, f.id);
    }
    assert_eq!(f.foreign_col_names, f.referenced_col_names);
    let cols = COLS.into_iter().find(|cols| {
        let of_f = f.foreign_col_names.iter();
        of_f.map(|c| c.as_bytes()).eq(cols.iter().map(|c| c.as_bytes()))
    });
    Some(Foreign {
        parent: parent.name.to_string(),
        cols: cols.expect("other columns"),
        on_delete: f.type_ & DICT_FOREIGN_ON_DELETE_CASCADE != 0,
        on_update: f.type_ & DICT_FOREIGN_ON_UPDATE_CASCADE != 0,
    })
}

/// Whether a purge, and the trees of the dropped indexes, leave nothing that
/// belongs to no table. Nothing else may run.
async fn nothing_left(e: &Engine) {
    let srv = e.srv().unwrap();
    let mut purger = srv.row_env().purger();
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    let freed = async {
        // Those that the engine is freeing just now are in no queue.
        while ids_in(srv, SYS_INDEXES, 0).await.contains(&0) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let freed = tokio::time::timeout(Duration::from_secs(60), freed).await;
    freed.expect("the trees of dropped indexes are never freed");
    srv.purge.run_until_idle(&mut purger).await.unwrap();
    system_tables_agree(srv).await;

    let mut trees: BTreeMap<SpaceId, Vec<Arc<RowTable>>> = BTreeMap::new();
    for t in srv.dict.tables_lru() {
        let rt = srv.row_table(t.id).unwrap();
        trees.entry(t.space).or_default().push(rt);
    }
    for (space, tables) in &trees {
        let mut io = srv.io.mtr().await.unwrap();
        for t in tables {
            for i in &t.indexes {
                let r = btr_validate_index(&mut io, &i.def).await;
                r.unwrap_or_else(|x| panic!("{}: {x}", t.dict.name));
                io.commit().await.unwrap();
            }
            if is_ours(&t.dict.name.to_string()) {
                validate_extern_pages(&mut io, t).await;
                leaves_are_all(&mut io, t).await;
            }
        }
        let r = fsp_validate(&mut io, *space).await;
        r.unwrap_or_else(|x| panic!("space {space}: {x:?}"));
        io.commit().await.unwrap();
        segments_have_trees(srv, *space, tables).await;
    }
}

/// The numbers in a field of all rows of a system table.
async fn ids_in(srv: &Srv, name: &str, field: usize) -> BTreeSet<u64> {
    let recs = recs_in(srv, name).await;
    recs.iter().map(|r| r.u64(field).unwrap()).collect()
}

async fn recs_in(srv: &Srv, name: &str) -> Vec<SysRec> {
    let t = srv.dict.table_check_if_in_cache(name.as_bytes()).unwrap();
    let all = SysKey::Prefix(Vec::new());
    let recs = srv.adapters.scan(&t, t.first_index().unwrap(), &all).await;
    recs.unwrap().into_iter().filter(|r| !r.deleted).collect()
}

/// Every row of the system tables belongs to a table.
async fn system_tables_agree(srv: &Srv) {
    let tables = ids_in(srv, SYS_TABLES, 3).await;
    for name in [SYS_COLUMNS, SYS_INDEXES] {
        let ids = ids_in(srv, name, 0).await;
        let left: Vec<_> = ids.difference(&tables).collect();
        assert!(left.is_empty(), "{name} has rows of the tables {left:?}");
    }
    let indexes = ids_in(srv, SYS_INDEXES, 1).await;
    let ids = ids_in(srv, SYS_FIELDS, 0).await;
    let left: Vec<_> = ids.difference(&indexes).collect();
    assert!(left.is_empty(), "SYS_FIELDS has rows of the indexes {left:?}");
    // The constraints by their names, and those of tables and constraints.
    let names = async |table, field| {
        let recs = recs_in(srv, table).await;
        let name = |r: &SysRec| r.field(field).unwrap().to_vec();
        recs.iter().map(name).collect::<BTreeSet<_>>()
    };
    let tables = names(SYS_TABLES, 0).await;
    for r in recs_in(srv, SYS_FOREIGN).await {
        let f = SysForeignRow::from_rec(&r).unwrap();
        for t in [&f.for_name, &f.ref_name] {
            let there = tables.contains(t.as_bytes());
            assert!(there, "{} of the table {t} is left", f.id);
        }
    }
    let ids = names(SYS_FOREIGN, 0).await;
    let of_cols = names(SYS_FOREIGN_COLS, 0).await;
    assert_eq!(of_cols, ids, "SYS_FOREIGN_COLS and SYS_FOREIGN");
}

/// The leaf segments of the secondary indexes of `t` have their leaves and
/// no other pages.
async fn leaves_are_all(io: &mut impl BtrIo, t: &RowTable) {
    for i in t.indexes.iter().filter(|i| !i.dict.is_clust()) {
        let mut leaves = BTreeSet::new();
        let mut pcur = BtrPcur::new(&i.def);
        let open = pcur.open_at_index_side(io, true, &i.def, BTR_SEARCH_LEAF);
        open.await.unwrap();
        while pcur.move_to_next(io).await.unwrap() {
            leaves.insert(pcur.page().page_no);
        }
        io.commit().await.unwrap();
        // The root is in the other segment.
        leaves.remove(&i.def.page);
        let n = btr_get_size(io, &i.def, true);
        let n = n.await.unwrap();
        let name = format!("{}.{}", t.dict.name, i.dict.name);
        assert_eq!(n, leaves.len(), "leaf pages of {name}");
    }
}

/// Every segment in `space` with pages of a tree belongs to one of `tables`,
/// or to the insert buffer.
async fn segments_have_trees(
    srv: &Srv,
    space: SpaceId,
    tables: &[Arc<RowTable>],
) {
    /// The header page and the root of the insert buffer.
    const IBUF: [u32; 2] = [3, 4];
    let mut io = srv.io.mtr().await.unwrap();
    let mut known = BTreeSet::new();
    for i in tables.iter().flat_map(|t| &t.indexes) {
        known.extend(segments_of(&mut io, space, i.def.page).await);
    }
    for (inode, pages) in used_segments(&mut io, space).await {
        if known.remove(&inode) {
            continue;
        }
        let ibuf = space == 0 && pages.iter().any(|p| IBUF.contains(p));
        let Some(&page) = pages.first() else {
            panic!("space {space}: a segment without pages is left");
        };
        let id = PageId { space_id: space, page_no: page };
        io.latch_page(id, PageLatch::S).await.unwrap();
        let p = io.page(space, page).await.unwrap();
        let ty = u16::from_be_bytes([p[FIL_PAGE_TYPE], p[FIL_PAGE_TYPE + 1]]);
        let of_tree = [FIL_PAGE_INDEX, FIL_PAGE_TYPE_BLOB].contains(&ty);
        assert!(
            ibuf || !of_tree,
            "space {space}: the pages {pages:?} belong to no index"
        );
    }
    io.commit().await.unwrap();
    assert!(known.is_empty(), "space {space}: no segments {known:?}");
}

/// The inodes of the two segments of the tree with this root.
async fn segments_of(
    io: &mut impl BtrIo,
    space: SpaceId,
    root: u32,
) -> [(u32, usize); 2] {
    let id = PageId { space_id: space, page_no: root };
    io.latch_page(id, PageLatch::S).await.unwrap();
    let p = io.page(space, root).await.unwrap();
    [PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP].map(|off| {
        let hdr = FsegHeader::new_checked(&p[PAGE_HEADER + off..]).unwrap();
        let i = hdr.inode_addr();
        (i.page_no, i.off)
    })
}

/// Every used inode of `space`, with the single pages of its segment.
async fn used_segments(
    io: &mut impl BtrIo,
    space: SpaceId,
) -> Vec<((u32, usize), Vec<u32>)> {
    let mut used = Vec::new();
    for l in [FspList::SegInodesFull, FspList::SegInodesFree] {
        for node in flst_collect(io, space, l.base()).await.unwrap() {
            let p = io.page(space, node.page_no).await.unwrap();
            let p = InodePage::new_checked(p).unwrap();
            for i in 0..p.n_inodes() {
                let inode = p.inode(i).unwrap();
                if inode.id() != 0 {
                    let off = FSEG_ARR_OFFSET + i * FSEG_INODE_SIZE;
                    used.push(((node.page_no, off), inode.frag_pages()));
                }
            }
        }
    }
    used
}

// ---------------------------------------------------------------------
// The work.

/// A DDL statement.
#[derive(Debug, Clone)]
enum Ddl {
    Create(String, TblFmt),
    Rename(String, String),
    Index(String, &'static str),
    DropIndex(String, &'static str),
    Drop(String),
    Truncate(String),
}

/// What `ddl` does to `t`.
fn apply(t: &mut Tables, ddl: &Ddl, file: bool) {
    match ddl {
        Ddl::Create(name, _) => {
            let indexes = BTreeSet::from(["by_v"]);
            let rows = BTreeMap::new();
            let new = Table { indexes, rows, file, foreign: None };
            t.insert(name.clone(), new);
        }
        Ddl::Rename(from, to) => {
            let x = t.remove(from).unwrap();
            t.insert(to.clone(), x);
            for f in t.values_mut().filter_map(|t| t.foreign.as_mut()) {
                if f.parent == *from {
                    f.parent.clone_from(to);
                }
            }
        }
        Ddl::Index(name, i) => {
            t.get_mut(name).unwrap().indexes.insert(i);
        }
        Ddl::DropIndex(name, i) => {
            t.get_mut(name).unwrap().indexes.remove(i);
        }
        Ddl::Drop(name) => {
            t.remove(name);
        }
        Ddl::Truncate(name) => t.get_mut(name).unwrap().rows.clear(),
    }
}

async fn run(e: &Engine, trx: &Trx, ddl: &Ddl) -> Result<(), Error> {
    let r = run_low(e, trx, ddl).await;
    note(format_args!("{ddl:?}: {r:?}"));
    r
}

/// Prints what the work does, with `TURMOIL_TRACE`.
fn note(what: std::fmt::Arguments<'_>) {
    if std::env::var_os("TURMOIL_TRACE").is_some() {
        println!("    {what}");
    }
}

async fn run_low(e: &Engine, trx: &Trx, ddl: &Ddl) -> Result<(), Error> {
    note(format_args!("{ddl:?}"));
    if !trx.schema_lock_is_exclusive() {
        trx.schema_lock_exclusive().await?;
    }
    match ddl {
        Ddl::Create(name, fmt) => create_table(trx, name, *fmt).await,
        Ddl::Rename(from, to) => trx.table_rename(from, to).await,
        Ddl::Index(name, index) => {
            let len = INDEXES.iter().find(|i| i.0 == *index).unwrap().1;
            let mut i = trx.index_schema_create(index, name).await?;
            i.add_col("v", len)?;
            trx.index_create(&i).await.map(drop)
        }
        Ddl::DropIndex(name, index) => {
            // Others don't find an index of this transaction by its name.
            let srv = e.srv().unwrap();
            let t = srv.dict.table_check_if_in_cache(name.as_bytes());
            let t = t.ok_or(DbErr::TableNotFound)?;
            let mut there = t.indexes.iter().filter(|i| !i.to_be_dropped);
            let i =
                there.find(|i| i.name.as_bytes() == index.as_bytes()).unwrap();
            let id = t.id << 32 | i.id;
            trx.index_drop(IndexId(id)).await
        }
        Ddl::Drop(name) => trx.table_drop(name).await,
        Ddl::Truncate(name) => {
            let c = e.open_table(name, Some(trx)).await?;
            c.truncate().await.map(drop)
        }
    }
}

/// Whether `trx` sees what `ddl` does.
async fn is_done(e: &Engine, trx: &Trx, ddl: &Ddl) -> bool {
    let has = async |name: &str, index: Option<&str>| {
        let t = match e.open_table(name, Some(trx)).await {
            Ok(t) => t,
            Err(x) if x == DbErr::TableNotFound => return false,
            Err(x) => panic!("open {name}: {x:?}"),
        };
        match index {
            None => true,
            Some(i) => t.open_index_using_name(i).await.is_ok(),
        }
    };
    match ddl {
        Ddl::Create(name, _) | Ddl::Rename(_, name) => has(name, None).await,
        Ddl::Index(name, i) => has(name, Some(i)).await,
        Ddl::DropIndex(name, i) => !has(name, Some(i)).await,
        Ddl::Drop(name) => !has(name, None).await,
        Ddl::Truncate(_) => unreachable!(),
    }
}

fn pick<T: Clone>(
    rng: &mut Rng,
    of: impl IntoIterator<Item = T>,
) -> Option<T> {
    let of: Vec<T> = of.into_iter().collect();
    let n = of.len() as u64;
    (n > 0).then(|| of[rng.below(n) as usize].clone())
}

/// A name that no table has, and no file that a crash has left.
fn new_name(rng: &mut Rng, m: &Model, now: &Tables) -> String {
    let db = pick(rng, DATABASES).unwrap();
    let names = (0..).map(|i| format!("{db}/d{i}"));
    let mut free = names
        .filter(|n| !m.blocked.contains(n) && !now.contains_key(n))
        .take(NAMES);
    free.nth(rng.below(NAMES as u64) as usize).unwrap()
}

/// The next statement of a transaction, which has made `now`.
fn next_ddl(rng: &mut Rng, m: &Model, now: &Tables) -> Ddl {
    let new = new_name(rng, m, now);
    let fmts = [TblFmt::Compact, TblFmt::Redundant, TblFmt::Dynamic];
    let create = Ddl::Create(new.clone(), pick(rng, fmts).unwrap());
    let Some(name) = pick(rng, now.keys().cloned()) else { return create };
    let full = now.len() >= 2 * NAMES;
    let create =
        if full { Ddl::Rename(name.clone(), new.clone()) } else { create };
    let has = &now[&name].indexes;
    let free = INDEXES.iter().map(|i| i.0).filter(|i| !has.contains(i));
    let kind = rng.below(if DROPS_ARE_UNDONE { 11 } else { 9 });
    match kind {
        0..=1 => create,
        2..=3 => Ddl::Rename(name, new),
        4..=6 => match pick(rng, free) {
            Some(i) => Ddl::Index(name, i),
            None => create,
        },
        7..=8 => match pick(rng, has.iter().copied()) {
            Some(i) => Ddl::DropIndex(name, i),
            None => Ddl::Rename(name, new),
        },
        9 => Ddl::Drop(name),
        _ => Ddl::Truncate(name),
    }
}

/// A run of transactions of one task.
struct Work {
    e: Engine,
    m: Shared,
    disk: Disk,
    rng: Rng,
    /// The power doesn't fail in this round.
    last: bool,
}

impl Work {
    fn count(&self, what: &'static str) {
        note(format_args!("{what}"));
        self.m.lock().counts.add(what);
    }

    /// Changes some rows of a table.
    async fn change_rows(
        &mut self,
        trx: &Trx,
        now: &mut Tables,
    ) -> Result<(), Error> {
        let Some(name) = pick(&mut self.rng, now.keys().cloned()) else {
            return Ok(());
        };
        for _ in 0..1 + self.rng.below(12) {
            let rows = &now[&name].rows;
            let old =
                pick(&mut self.rng, rows.iter().map(|(id, r)| (*id, *r)));
            // Rows of a parent, or values that others have, too.
            let parents = now[&name].foreign.iter();
            let parents = parents.flat_map(|f| &now[&f.parent].rows);
            let parents = parents.map(|(id, r)| (*id, r.0));
            let parent = pick(&mut self.rng, parents);
            let (id, v) = match (self.rng.below(4), parent) {
                (1.., Some(parent)) => parent,
                (0, _) => (self.rng.below(1000) as u32, self.rng.next()),
                _ => (self.rng.below(1000) as u32, self.rng.below(8)),
            };
            let new = (v, self.rng.next());
            let (op, exists) = match (self.rng.below(10), old) {
                (0..=5, _) | (_, None) => {
                    let exists = rows.contains_key(&id);
                    (Op::Put(name.clone(), id, new), exists)
                }
                (6..=7, Some((id, old))) => {
                    let row = pick(&mut self.rng, [(new.0, old.1), new]);
                    (Op::Put(name.clone(), id, row.unwrap()), true)
                }
                (_, Some((id, _))) => (Op::Del(name.clone(), id), true),
            };
            let (id, row) = match op {
                Op::Put(_, id, row) => (id, Some(row)),
                Op::Del(_, id) => (id, None),
                _ => unreachable!(),
            };
            let mut after = now.clone();
            let want = change(&mut after, &name, id, row, false);
            let r = dml(&self.e, trx, &op, exists).await;
            note(format_args!("{op:?}: {r:?}"));
            match want {
                Ok(()) => {
                    r?;
                    let others = |t: &Tables| {
                        let mut t = t.clone();
                        t.remove(&name);
                        t
                    };
                    if others(now) != others(&after) {
                        self.count("cascade");
                    }
                    *now = after;
                }
                Err(codes) => {
                    let r = r.map_err(|e| e.code());
                    let known = r.is_err_and(|c| codes.contains(&c));
                    assert!(known, "{op:?}: {r:?}, and not {codes:?}");
                    self.count("row refused");
                }
            }
        }
        Ok(())
    }

    /// Runs `ddl` in `trx`, and may drop the call.
    async fn run_ddl(
        &mut self,
        trx: &Trx,
        ddl: Ddl,
        now: &mut Tables,
    ) -> Result<(), Error> {
        let file = self.rng.below(3) > 0;
        let per_table = CfgValue::Bool(file);
        self.e.cfg_set("file_per_table", per_table).unwrap();
        let n = match self.rng.below(4) {
            0 => {
                let max = 1 << self.rng.below(8);
                1 + self.rng.below(max) as usize
            }
            _ => usize::MAX,
        };
        let refusal = refusal_for(now, &ddl);
        let done = match drop_at(run(&self.e, trx, &ddl), n).await {
            Cut::Done(r) if refusal.is_some() => {
                assert_eq!(r.err().map(|e| e.code()), refusal, "{ddl:?}");
                self.count("index needed");
                false
            }
            Cut::Done(r) => {
                r?;
                if let Ddl::DropIndex(name, i) = &ddl {
                    let mut without = now.clone();
                    let t = without.get_mut(name).unwrap();
                    t.indexes.retain(|other| other == i);
                    if refusal_for(&without, &ddl).is_some() {
                        self.count("index replaced");
                    }
                }
                self.count(match ddl {
                    Ddl::Create(..) => "created",
                    Ddl::Rename(..) => "renamed",
                    Ddl::Index(..) => "index created",
                    Ddl::DropIndex(..) => "index dropped",
                    Ddl::Drop(_) => "dropped",
                    Ddl::Truncate(_) => "truncated",
                });
                true
            }
            Cut::Dropped => {
                let done = is_done(&self.e, trx, &ddl).await;
                assert!(!done || refusal.is_none(), "{ddl:?} is done");
                self.count("call dropped");
                done
            }
            Cut::Panicked(why) => panic!("{ddl:?}: {why}"),
        };
        if done {
            apply(now, &ddl, file);
        }
        Ok(())
    }

    /// A statement that must fail, and leaves the transaction as it was.
    async fn refused(&mut self, trx: &Trx, now: &Tables) {
        let names: Vec<_> = now.keys().cloned().collect();
        let Some(name) = pick(&mut self.rng, names.clone()) else { return };
        let ddl = match pick(&mut self.rng, names) {
            Some(from) if from != name => Ddl::Rename(from, name),
            _ => Ddl::Create(name, TblFmt::Compact),
        };
        let r = run(&self.e, trx, &ddl).await;
        assert!(r.is_err(), "{ddl:?} of a name that is there");
        self.count("refused");
    }

    /// One transaction with several statements.
    async fn transaction(&mut self) -> Result<(), Error> {
        let before = self.m.lock().now().clone();
        let mut now = before.clone();
        let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await?;
        let mut saved = None;
        for _ in 0..1 + self.rng.below(6) {
            match self.rng.below(16) {
                0..=6 => self.change_rows(&trx, &mut now).await?,
                7..=12 => {
                    let ddl = next_ddl(&mut self.rng, &self.m.lock(), &now);
                    self.run_ddl(&trx, ddl, &mut now).await?;
                }
                13 => self.refused(&trx, &now).await,
                14 => {
                    trx.savepoint_take(b"s").await?;
                    saved = Some(now.clone());
                }
                _ => {
                    if let Some(saved) = &saved {
                        trx.savepoint_rollback(Some(b"s")).await?;
                        now.clone_from(saved);
                        self.count("savepoint");
                    }
                }
            }
            if trx.schema_lock_is_exclusive() && self.rng.below(2) == 0 {
                trx.schema_unlock().await?;
            }
            if self.rng.below(4) == 0 {
                let ms = self.rng.below(1500);
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
        self.end(trx, before, now).await
    }

    /// Ends `trx`, which has made `now` of `before`.
    async fn end(
        &mut self,
        trx: Trx,
        before: Tables,
        now: Tables,
    ) -> Result<(), Error> {
        let t = trx.itrx()?.clone();
        let n = 1 + self.rng.below(6) as usize;
        let mut unknown = false;
        match self.rng.below(10) {
            0..=4 => {
                self.m.lock().commits.push((now, None));
                let lsn = trx.commit_with_lsn().await?;
                self.committed(lsn);
            }
            5..=6 => {
                trx.rollback().await?;
                self.count("rolled back");
            }
            7 => {
                drop(trx);
                self.count("handle dropped");
            }
            8 => {
                self.m.lock().commits.push((now.clone(), None));
                match drop_at(trx.commit_with_lsn(), n).await {
                    Cut::Done(lsn) => self.committed(lsn?),
                    Cut::Dropped => unknown = true,
                    Cut::Panicked(why) => panic!("commit: {why}"),
                }
            }
            _ => match drop_at(trx.rollback(), n).await {
                Cut::Done(r) => r?,
                Cut::Dropped => {}
                Cut::Panicked(why) => panic!("rollback: {why}"),
            },
        }
        // The engine ends it, whoever waits for that.
        let ended = async {
            while t.state() != crate::trx::trx0types::TrxState::NotStarted {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(60), ended).await;
        ended.expect("the transaction never ends");
        if unknown {
            let found = look(&self.e, &self.m).await;
            let mut m = self.m.lock();
            if found == as_found(&before) {
                m.commits.pop();
            } else {
                let now = as_found(m.now());
                assert!(found == now, "{}", difference(&now, &found));
            }
        }
        self.ended().await;
        Ok(())
    }

    fn committed(&self, lsn: Option<Lsn>) {
        let lsn = lsn.unwrap_or_else(|| self.e.current_lsn().unwrap());
        self.m.lock().commits.last_mut().unwrap().1 = Some(lsn);
        self.count("committed");
    }

    /// Checks the files, and at times the tables, after a transaction.
    async fn ended(&mut self) {
        // The files get their names after the commit, which goes on alone if
        // nobody waits for it.
        for _ in 0..300 {
            let want = self.m.lock().now().clone();
            let has = files(&self.disk);
            if want.iter().all(|(n, t)| !t.file || has.contains(n)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let files = files(&self.disk);
        note(format_args!("it has ended, files: {files:?}"));
        self.m.lock().check_live(&files);
        if self.rng.below(5) == 0 {
            let found = look(&self.e, &self.m).await;
            let now = as_found(self.m.lock().now());
            assert!(found == now, "live: {}", difference(&now, &found));
        }
    }

    /// DROP TABLE, TRUNCATE or DROP DATABASE in a transaction of its own.
    async fn drop_something(&mut self) -> Result<(), Error> {
        let mut now = self.m.lock().now().clone();
        let Some(name) = pick(&mut self.rng, now.keys().cloned()) else {
            return Ok(());
        };
        let second = format!("{}/", DATABASES[1]);
        let of_second: BTreeSet<_> =
            now.keys().filter(|n| n.starts_with(&second)).cloned().collect();
        let crashes = !self.last && !DROPS_ARE_UNDONE;
        let kind = self.rng.below(4);
        note(format_args!("drop {name} or so: {kind}"));
        // The children in other databases would stop it halfway.
        let outside = now.iter().any(|(n, t)| {
            let parent = t.foreign.as_ref().map(|f| &f.parent);
            !n.starts_with(&second)
                && parent.is_some_and(|p| p.starts_with(&second))
        });
        let ddl = match kind {
            0 if !crashes => Ddl::Truncate(name.clone()),
            _ => Ddl::Drop(name.clone()),
        };
        if kind != 1
            && let Some(code) = refusal_for(&now, &ddl)
        {
            let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await?;
            let r = run(&self.e, &trx, &ddl).await;
            assert_eq!(r.err().map(|e| e.code()), Some(code), "{ddl:?}");
            trx.commit().await?;
            self.count("parent needed");
            return Ok(());
        }
        if kind == 0 && !crashes {
            apply(&mut now, &ddl, false);
            self.m.lock().commits.push((now, None));
            let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await?;
            run(&self.e, &trx, &ddl).await?;
            trx.commit().await?;
            self.count("truncated");
        } else if kind == 1 && !outside && (!crashes || of_second.len() <= 1) {
            now.retain(|n, _| !of_second.contains(n));
            self.dropping(&of_second, now);
            self.e.database_drop(DATABASES[1]).await?;
            self.e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
            // It is still there if a file was left in it.
            let _ = self.e.database_create(DATABASES[1]).await;
            self.count("database dropped");
        } else if children(&now, &name).is_empty() {
            now.remove(&name);
            self.dropping(&BTreeSet::from([name.clone()]), now);
            let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await?;
            run(&self.e, &trx, &Ddl::Drop(name.clone())).await?;
            trx.commit().await?;
            // A reader can have it open.
            while self.e.table_get_id(&name).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            self.count("dropped");
        } else {
            return Ok(());
        }
        let lsn = self.e.current_lsn()?;
        {
            let mut m = self.m.lock();
            m.commits.last_mut().unwrap().1 = Some(lsn);
            m.dropping.clear();
        }
        self.ended().await;
        Ok(())
    }

    /// Adds a constraint, for which the API has no call. It commits by itself.
    async fn add_constraint(&mut self) -> Result<(), Error> {
        let mut now = self.m.lock().now().clone();
        let names: Vec<_> = now.keys().cloned().collect();
        let (Some(child), Some(parent)) =
            (pick(&mut self.rng, names.clone()), pick(&mut self.rng, names))
        else {
            return Ok(());
        };
        let cols = pick(&mut self.rng, COLS).unwrap();
        let ready = |name: &String| {
            let mut has = now[name].indexes.iter();
            !cols.contains(&"v") || has.any(|i| INDEXES.contains(&(*i, 0)))
        };
        if now[&child].foreign.is_some()
            || is_below(&now, &parent, &child)
            || !ready(&child)
            || !ready(&parent)
        {
            return Ok(());
        }
        let on_delete = self.rng.below(3) > 0;
        let on_update = self.rng.below(3) > 0;
        let f = Foreign { parent, cols, on_delete, on_update };
        let action =
            |c| if c { FkAction::Cascade } else { FkAction::Restrict };
        let mut spec = ForeignKeySpec::new(cols, &f.parent, cols);
        spec.on_delete = action(on_delete);
        spec.on_update = action(on_update);
        note(format_args!("{child}: {f:?}"));
        now.get_mut(&child).unwrap().foreign = Some(f);
        self.m.lock().commits.push((now, None));
        let trx = self.e.trx_begin(TrxLevel::RepeatableRead).await?;
        trx.schema_lock_exclusive().await?;
        {
            let srv = self.e.srv().unwrap();
            let ops = SrvDdl::new(srv, trx.itrx()?).await.unwrap();
            let latch = trx.take_latch();
            let latch = latch.get().unwrap();
            let (child, specs) = (child.as_bytes(), &[spec]);
            let ddl = ops.ddl();
            ddl.add_foreign_constraints(latch, &ops.dtrx, child, specs)
                .await
                .unwrap();
        }
        trx.commit().await?;
        let lsn = self.e.current_lsn()?;
        self.m.lock().commits.last_mut().unwrap().1 = Some(lsn);
        self.count("constraint added");
        self.ended().await;
        Ok(())
    }

    fn dropping(&self, names: &BTreeSet<String>, now: Tables) {
        let mut m = self.m.lock();
        m.dropping.clone_from(names);
        m.drops.extend(names.iter().cloned());
        m.commits.push((now, None));
    }
}

/// Reads tables that the other task changes, and keeps cursors open.
async fn reader(e: Engine, m: Shared, mut rng: Rng) {
    let fine = |x: &Error| {
        [DbErr::TableNotFound, DbErr::MissingHistory].iter().any(|c| x == c)
    };
    loop {
        tokio::time::sleep(Duration::from_millis(rng.below(300))).await;
        let name = pick(&mut rng, m.lock().now().keys().cloned());
        let Some(name) = name else { continue };
        let Ok(trx) = e.trx_begin(TrxLevel::RepeatableRead).await else {
            return;
        };
        // The cursor keeps the table, but not its name.
        let cursor = e.open_table(&name, Some(&trx)).await;
        let mut seen = BTreeMap::new();
        for _ in 0..1 + rng.below(3) {
            let index = pick(&mut rng, INDEXES).unwrap().0;
            let index = (rng.below(3) > 0).then_some(index);
            // The name can move to another table, and TRUNCATE, which knows no
            // views, gives a table a new id.
            let id = e.table_get_id(&name).await.ok().map(|id| id.0);
            let r = rows(&e, &trx, &name, index).await;
            let same = e.table_get_id(&name).await.ok().map(|id| id.0) == id;
            match r {
                Ok(_) if !same || id.is_none() => {}
                Ok(rows) => {
                    let seen = seen.entry(id).or_insert_with(|| rows.clone());
                    assert!(*seen == rows, "{name} has changed in a view");
                }
                Err(x) if fine(&x) => {}
                Err(x) => panic!("reading {name}.{index:?}: {x:?}"),
            }
            let ms = rng.below(1000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        drop(cursor);
        let _ = trx.commit().await;
    }
}

/// One start of the engine, until the power fails, or (`last`) until its work
/// is done.
pub(super) async fn round(setup: Setup, m: Shared, mut rng: Rng, last: bool) {
    let e = setup.start().await;
    let wait = e.srv().unwrap().wait_for_recovered_rollback();
    wait.await.unwrap();
    check(&setup, &e, &m, setup.mode).await;
    if last || rng.below(2) == 0 {
        nothing_left(&e).await;
    }
    e.cfg_set("file_per_table", CfgValue::Bool(true)).unwrap();
    let _ = e.database_create(DATABASES[1]).await;
    m.lock().log = Some(e.srv().unwrap().log.clone());
    let read = reader(e.clone(), m.clone(), Rng::new(rng.next()));
    let reads = tokio::spawn(read);
    let mut w = Work {
        e: e.clone(),
        m: m.clone(),
        disk: setup.disk.clone(),
        rng,
        last,
    };
    let n = if last { 40 } else { u64::MAX };
    for _ in 0..n {
        match w.rng.below(12) {
            0..=1 => w.drop_something().await.unwrap(),
            2..=3 => w.add_constraint().await.unwrap(),
            _ => w.transaction().await.unwrap(),
        }
    }
    reads.abort();
    let _ = reads.await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = setup.start().await;
    // Nothing may be missing after a shutdown.
    check(&setup, &e, &m, 1).await;
    nothing_left(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

async fn check(setup: &Setup, e: &Engine, m: &Shared, mode: u64) {
    let found = look(e, m).await;
    m.lock().check(found, &files(&setup.disk), mode);
}

/// Fails if one of [`CASES`] came up in none of `runs`.
pub(super) fn check_runs(runs: &[String]) {
    for case in CASES {
        let some = runs.iter().any(|r| !r.contains(&format!("; 0 {case}")));
        assert!(some, "{case}: in none of {} runs", runs.len());
    }
}
