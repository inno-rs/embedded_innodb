//! Test fixtures of the row layer: a transaction system and a B-tree
//! tablespace sharing one lock system, either in memory (the undo pages in
//! [`MemSpaces`], the trees in a separate [`MemBtr`]) or in one buffer pool
//! ([`PoolFixture`]: real files, redo log and `MtrEnv`), and tables with
//! real index trees.

use std::{collections::BTreeSet, sync::Arc};

use crate::{
    btr::{
        btr0blob::{
            BTR_EXTERN_PAGE_NO, btr_blob_page_get_next,
            btr_rec_field_ref_offset,
        },
        btr0btr::{
            btr_create, btr_create_index, btr_get_size, btr_validate_index,
        },
        btr0io::{BtrIo, MemBtr, PageLatch},
        btr0pcur::BtrPcur,
        btr0types::BTR_SEARCH_LEAF,
    },
    buf::pool::PoolImpl,
    data::data0types::{
        DATA_BLOB, DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED, DATA_VARCHAR,
        DField, DTuple,
    },
    dict::dict0mem::{
        DICT_CLUSTERED, DICT_TF_COMPACT, DICT_UNIQUE, DictIndex, DictTable,
    },
    fil::fil0types::FILL_NULL,
    fsp::{
        fsp0fsp::{fsp_header_init, fsp_validate},
        fsp0io::MemSpaces,
        fsp0sys::create_system_tablespace,
    },
    fut::fut0fut::FilePages,
    innodb::innodb0types::{DbErr, PageId},
    lock::lock0lock::LockSys,
    mtr::mtr0env::PageEnv,
    rem::rem0types::DICT_NORMALIZED,
    row::{
        row0env::RowEnv,
        row0row::RowIdAlloc,
        row0types::{
            RecCopy, RowIndex, RowTable, col_dtype, data_field, null_field,
        },
        row0vers::pcur_user_rec,
    },
    srv::{KeyFormat, PageFormat, PageSplit},
    tests::test0pool::{PoolFixture, PoolOpts, zip_space_flags},
    trx::{trx0sys::TrxSys, trx0trx::Trx},
};

/// The tablespace of the test tables.
pub const SPACE: u32 = 5;

/// Pages of the system tablespace.
const SYS_PAGES: u32 = 640;

/// Pages of [`SPACE`].
const SPACE_PAGES: u32 = 2048;

/// An index: name, type flags and `(column, prefix length)` fields.
pub type IndexSpec<'a> = (&'a str, u32, &'a [(&'a str, usize)]);

/// The key format and the page format of the indexes of a test.
pub type Formats = (KeyFormat, PageFormat);
/// Today's pages with the column values of 1.0.6.
pub const TYPED: Formats = (KeyFormat::Typed, PageFormat::Plain);
/// Today's pages with normalised keys.
pub const NORMALIZED: Formats = (KeyFormat::Normalized, PageFormat::Plain);
/// The prefix page format.
pub const PREFIX: Formats = (KeyFormat::Normalized, PageFormat::Prefix);
/// The prefix format with both limits, which leaves out common beginnings.
pub const TRUNCATED: Formats = (KeyFormat::Normalized, PageFormat::Truncated);

/// A transaction system and a B-tree tablespace.
pub struct Env {
    /// The transaction system (undo logs in space 0).
    pub sys: TrxSys,
    /// The lock system (shared with `sys` and the trees).
    pub lock_sys: LockSys,
    /// The B-tree pages.
    pub io: PageEnv,
    /// Row ids.
    pub row_ids: Arc<RowIdAlloc>,
    /// The buffer pool, files and redo log of a pool-backed environment.
    pub pool: Option<PoolFixture>,
    next_index_id: u64,
    /// The key format of the indexes of new tables.
    pub key_format: KeyFormat,
    /// The page format of those indexes that can have it.
    pub page_format: PageFormat,
}

impl Env {
    /// A fresh in-memory environment.
    pub async fn new(key_format: KeyFormat) -> Self {
        let mut sp = MemSpaces::new();
        sp.create_space(0, SYS_PAGES);
        create_system_tablespace(&mut sp, SYS_PAGES).await.unwrap();
        sp.commit().await.unwrap();
        let lock_sys = LockSys::new();
        let (sys, _) =
            TrxSys::open(PageEnv::from(sp), lock_sys.clone()).await.unwrap();
        let mut io = MemBtr::new();
        io.spaces.create_space(SPACE, SPACE_PAGES);
        fsp_header_init(&mut io, SPACE, SPACE_PAGES, 0).await.unwrap();
        io.commit().await.unwrap();
        io.set_lock_sys(Some(lock_sys.clone()));
        Env {
            sys,
            lock_sys,
            io: PageEnv::mem(io),
            row_ids: Arc::new(RowIdAlloc::new(512, None)),
            pool: None,
            next_index_id: 100,
            key_format,
            page_format: PageFormat::from_env(),
        }
    }

    /// A fresh environment in one buffer pool of kind `imp` (undo logs
    /// and trees share it), with the redo log and the commit-time redo
    /// self-check.
    pub async fn new_pool(imp: PoolImpl, key_format: KeyFormat) -> Self {
        Self::new_pool_with(PoolOpts::new(imp, 512), key_format).await
    }

    /// [`new_pool`](Self::new_pool) with the pool, log and I/O backend of
    /// `opts` (its lock system is replaced).
    pub async fn new_pool_with(
        mut opts: PoolOpts,
        key_format: KeyFormat,
    ) -> Self {
        let lock_sys = LockSys::new();
        opts.lock_sys = Some(lock_sys.clone());
        let fx = PoolFixture::create_zip(
            &opts,
            &[(0, SYS_PAGES, 0), (SPACE, SPACE_PAGES, opts.zip_size)],
        )
        .await;
        let io = fx.env();
        {
            let mut m = io.mtr().await.unwrap();
            create_system_tablespace(&mut m, SYS_PAGES).await.unwrap();
            m.commit().await.unwrap();
            let flags = zip_space_flags(opts.zip_size) as u32;
            fsp_header_init(&mut m, SPACE, SPACE_PAGES, flags).await.unwrap();
            m.commit().await.unwrap();
        }
        let (sys, _) =
            TrxSys::open(io.clone(), lock_sys.clone()).await.unwrap();
        Env {
            sys,
            lock_sys,
            io,
            row_ids: Arc::new(RowIdAlloc::new(512, None)),
            pool: Some(fx),
            next_index_id: 100,
            key_format,
            page_format: PageFormat::from_env(),
        }
    }

    /// An environment on the system pages in `sys` and the trees in `io`.
    #[cfg(innodb_shuttle)]
    pub async fn over(sys: PageEnv, io: PageEnv, lock_sys: LockSys) -> Self {
        let (sys, _) = TrxSys::open(sys, lock_sys.clone()).await.unwrap();
        Env {
            sys,
            lock_sys,
            io,
            row_ids: Arc::new(RowIdAlloc::new(512, None)),
            pool: None,
            next_index_id: 1000,
            key_format: KeyFormat::default(),
            page_format: PageFormat::from_env(),
        }
    }

    /// Shut the pool-backed environment down normally
    /// ([`PoolFixture::shutdown`]); returns the directory of its files.
    pub async fn shutdown(self) -> tempfile::TempDir {
        let Env { sys, io, pool, .. } = self;
        drop(sys);
        drop(io);
        pool.expect("a pool-backed environment").shutdown().await.0
    }

    /// Simulate a crash: drop everything without writing anything back.
    /// Returns the directory of the files.
    pub fn crash(self) -> tempfile::TempDir {
        let Env { sys, io, pool, .. } = self;
        drop(sys);
        drop(io);
        let fx = pool.expect("a pool-backed environment");
        let PoolFixture { dir, stack, .. } = fx;
        drop(stack);
        dir
    }

    /// Open the files in `dir` after a [`shutdown`](Self::shutdown) or a
    /// [`crash`](Self::crash): crash recovery ([`PoolFixture::open`]),
    /// then the transaction system. Returns the environment, the
    /// recovery report and the transactions recovered from the undo logs
    /// (to roll back or clean up).
    pub async fn open(
        dir: tempfile::TempDir,
        mut opts: PoolOpts,
    ) -> Result<
        (Self, crate::log::log0recovery::RecoveryReport, Vec<Arc<Trx>>),
        DbErr,
    > {
        let lock_sys = LockSys::new();
        opts.lock_sys = Some(lock_sys.clone());
        let (fx, report) = PoolFixture::open_zip(
            dir,
            &[(0, 0), (SPACE, opts.zip_size)],
            &opts,
        )
        .await?;
        let io = fx.env();
        let (sys, recovered) =
            TrxSys::open(io.clone(), lock_sys.clone()).await?;
        Ok((
            Env {
                sys,
                lock_sys,
                io,
                row_ids: Arc::new(RowIdAlloc::new(512, None)),
                pool: Some(fx),
                next_index_id: 1000,
                key_format: KeyFormat::default(),
                page_format: PageFormat::from_env(),
            },
            report,
            recovered,
        ))
    }

    /// The type `type_` of an index of `table` with the bits of the
    /// environment's formats.
    pub fn index_type(&self, table: &DictTable, type_: u32) -> u32 {
        let type_ = match self.key_format {
            KeyFormat::Normalized => type_ | DICT_NORMALIZED,
            KeyFormat::Typed => type_,
        };
        if table.can_have_prefix_pages(type_) {
            type_ | self.page_format.index_type()
        } else {
            type_
        }
    }

    /// Creates `table` with indexes `(name, type, [(column, prefix)])`
    /// (the first clustered) and their trees.
    pub async fn create_table(
        &mut self,
        mut table: DictTable,
        indexes: &[IndexSpec<'_>],
    ) -> RowTable {
        table.add_system_columns();
        for (name, type_, fields) in indexes {
            let type_ = self.index_type(&table, *type_);
            let mut p = DictIndex::new_proto(
                table.name.clone(),
                *name,
                SPACE,
                type_,
                fields.len(),
            );
            for (f, pre) in fields.iter() {
                p.add_field(*f, *pre);
            }
            self.next_index_id += 1;
            p.id = self.next_index_id;
            let mut io = self.io.mtr().await.unwrap();
            let root = if table.zip_size() == 0 {
                btr_create(&mut io, type_, SPACE, p.id, table.is_comp()).await
            } else {
                // The root page of a compressed tree depends on the fields.
                let mut t = table.clone();
                t.add_index(p.clone(), 0, false).unwrap();
                let t = RowTable::new(Arc::new(t));
                let def = &t.indexes.last().unwrap().def;
                btr_create_index(&mut io, type_, SPACE, def).await
            }
            .unwrap()
            .unwrap();
            io.commit().await.unwrap();
            table.add_index(p, root, false).unwrap();
        }
        RowTable::new(Arc::new(table))
    }

    /// `t(c1 INT UNSIGNED NOT NULL PRIMARY KEY, c2 VARCHAR(20),
    /// c3 BLOB)` with `UNIQUE (c2)` and `INDEX (c3(10))`.
    pub async fn t1(&mut self, comp: bool) -> RowTable {
        self.t1_with(if comp { DICT_TF_COMPACT } else { 0 }).await
    }

    /// [`t1`](Self::t1) with the table flags `flags`.
    pub async fn t1_with(&mut self, flags: u32) -> RowTable {
        self.t1_with_indexes(flags, 3).await
    }

    /// The first `n_indexes` indexes of [`t1_with`](Self::t1_with).
    pub async fn t1_with_indexes(
        &mut self,
        flags: u32,
        n_indexes: usize,
    ) -> RowTable {
        let mut t = DictTable::new("db/t1", SPACE, 3, flags);
        t.id = 21;
        t.add_col(
            "c1",
            DATA_INT as u32,
            (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
            4,
        );
        t.add_col("c2", DATA_VARCHAR as u32, 0, 20);
        t.add_col("c3", DATA_BLOB as u32, 0, 0);
        let indexes: [IndexSpec<'_>; 3] = [
            ("PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, &[("c1", 0)]),
            ("c2", DICT_UNIQUE, &[("c2", 0)]),
            ("c3", 0, &[("c3", 10)]),
        ];
        self.create_table(t, &indexes[..n_indexes]).await
    }
}

impl Env {
    /// The row environment over these trees, with `tables` registered.
    pub fn row_env(&self, tables: &[&Arc<RowTable>]) -> RowEnv {
        let mut env = RowEnv::new(
            self.io.clone(),
            self.sys.clone(),
            self.row_ids.clone(),
        );
        env.page_split = PageSplit::from_env();
        for t in tables {
            env.add_table((*t).clone());
        }
        env
    }

    /// [`keys`] in a mini-transaction of its own.
    pub async fn keys(
        &self,
        index: &RowIndex,
    ) -> Vec<(Option<Vec<u8>>, bool)> {
        let mut io = self.io.mtr().await.unwrap();
        keys(&mut io, index).await
    }

    /// [`scan`] in a mini-transaction of its own.
    pub async fn scan(&self, index: &RowIndex) -> Vec<RecCopy> {
        let mut io = self.io.mtr().await.unwrap();
        scan(&mut io, index).await
    }

    /// [`validate`]s the trees of `t` and the B-tree and system
    /// tablespaces (`fsp_validate`).
    pub async fn validate(&self, t: &RowTable) {
        let mut io = self.io.mtr().await.unwrap();
        validate(&mut io, t).await;
        fsp_validate(&mut io, SPACE).await.unwrap();
        io.commit().await.unwrap();
        let mut m = self.sys.io().mtr().await.unwrap();
        fsp_validate(&mut m, 0).await.unwrap();
        m.commit().await.unwrap();
    }
}

/// A row of [`Env::t1`] (system columns NULL).
pub fn t1_row(
    table: &RowTable,
    c1: u32,
    c2: Option<&[u8]>,
    c3: Option<&[u8]>,
) -> DTuple {
    let mut row = table.row_template();
    let ty = |i: usize| col_dtype(&table.dict.cols[i]);
    row.fields[0] = data_field(ty(0), &c1.to_be_bytes());
    row.fields[1] =
        c2.map_or_else(|| null_field(ty(1)), |d| data_field(ty(1), d));
    row.fields[2] =
        c3.map_or_else(|| null_field(ty(2)), |d| data_field(ty(2), d));
    row
}

/// A key tuple of one field typed like column `col` of `table`.
pub fn key1(table: &RowTable, col: usize, data: Option<&[u8]>) -> DTuple {
    let ty = col_dtype(&table.dict.cols[col]);
    let f: DField = data
        .map_or_else(|| null_field(ty.clone()), |d| data_field(ty.clone(), d));
    crate::row::row0types::tuple_of(vec![f])
}

/// All records of `index` in order.
pub async fn scan<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
) -> Vec<RecCopy> {
    let mut pcur = BtrPcur::new(&index.def);
    pcur.open_at_index_side(io, true, &index.def, BTR_SEARCH_LEAF)
        .await
        .unwrap();
    let mut out = Vec::new();
    while pcur.move_to_next(io).await.unwrap() {
        if let Some(r) = pcur_user_rec(io, index, &pcur).await.unwrap() {
            out.push(r);
        }
    }
    io.commit().await.unwrap();
    out
}

/// `(first column value, deleted)` of the records of `index`.
pub async fn keys<IO: BtrIo + ?Sized>(
    io: &mut IO,
    index: &RowIndex,
) -> Vec<(Option<Vec<u8>>, bool)> {
    scan(io, index)
        .await
        .iter()
        .map(|r| {
            let v = index.values(r).unwrap();
            (v.get(0).unwrap().map(<[u8]>::to_vec), r.is_deleted())
        })
        .collect()
}

/// Validates all trees of `t`.
pub async fn validate<IO: BtrIo + ?Sized>(io: &mut IO, t: &RowTable) {
    for i in &t.indexes {
        btr_validate_index(io, &i.def).await.unwrap();
        io.commit().await.unwrap();
    }
}

/// Checks that the leaf segment of the clustered index of `t` holds its
/// leaves and the pages of the off-page columns, each once, and nothing
/// else: no page was leaked or freed twice. Purge must have removed all
/// delete-marked records.
pub async fn validate_extern_pages<IO: BtrIo + ?Sized>(
    io: &mut IO,
    t: &RowTable,
) {
    let def = &t.clust().def;
    let root = def.root_page_id();
    let zip_size = io.space_zip_size(root.space_id).unwrap();
    let mut pages = BTreeSet::new();
    let mut chains = Vec::new();
    let mut pcur = BtrPcur::new(def);
    pcur.open_at_index_side(io, true, def, BTR_SEARCH_LEAF).await.unwrap();
    while pcur.move_to_next(io).await.unwrap() {
        let r = pcur_user_rec(io, t.clust(), &pcur).await.unwrap();
        let Some(r) = r else { continue };
        assert!(!r.is_deleted());
        pages.insert(pcur.page().page_no);
        for i in (0..r.n_fields()).filter(|i| r.is_ext(*i)) {
            let at = btr_rec_field_ref_offset(r.origin, &r.offsets, i);
            let at = at.unwrap() + BTR_EXTERN_PAGE_NO;
            let no = r.buf[at..at + 4].try_into().unwrap();
            chains.push(u32::from_be_bytes(no));
        }
    }
    io.commit().await.unwrap();
    // The root is in the other segment.
    pages.remove(&root.page_no);
    for mut no in chains {
        while no != FILL_NULL {
            assert!(pages.insert(no), "page {no} is used twice");
            let id = PageId { page_no: no, ..root };
            io.latch_page(id, PageLatch::S).await.unwrap();
            let p = io.page(id.space_id, no).await.unwrap();
            no = btr_blob_page_get_next(p, zip_size, id.space_id, no, def)
                .unwrap();
            io.commit().await.unwrap();
        }
    }
    let used = btr_get_size(io, def, true).await.unwrap();
    assert_eq!(used, pages.len(), "pages of the leaf segment");
}
