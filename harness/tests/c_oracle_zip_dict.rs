//! Compressed tables created by the 1.0.6 C library, loaded by this
//! engine through `innodb::api`: the C engine creates `IB_TBL_COMPRESSED`
//! tables of every page size (1..16 KiB, and an empty 1 KiB one), fills them with rows (some with
//! off-page BLOBs) and shuts down; this engine starts on the files and
//!
//! - reports every table as `ib_table_schema_visit` does in C (format
//!   `IB_TBL_COMPRESSED`, the page size in bytes, columns, indexes);
//! - reads every row through the clustered and the secondary index
//!   (decompressed pages, compressed BLOB pages);
//! - checks `ib_table_schema_create` against the C library for every
//!   compressed page size (valid: 0, 1, 2, 4, 8, 16).
//!
//! Key format: every one ([`FORMATS`]). Our engine opens files of the C
//! engine, whose indexes are typed.
//!
//! Needs `--features c-oracle`; a test binary of its own because the C
//! engine can be started once per process.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_zip_dict
//! ```
#![cfg(feature = "c-oracle")]

use std::{ops::ControlFlow, path::Path};

use harness::formats::{FORMATS, rerun_in};
use innodb::api::{
    ColAttr as RColAttr, ColType as RColType, Config, DbErr, Engine,
    SchemaVisitor, SchemaVisitorVersion, ShutdownMode, TableSchema, TblFmt,
    TrxLevel as RTrxLevel,
};
use innodb_oracle::{
    ColAttr, ColType, LockMode, Oracle, TableFormat, TrxLevel, VisitedTable,
};

const DATA_FILE_PATH: &str = "ibdata1:16M:autoextend";
/// `ib_table_schema_create` page sizes (KiB).
const KIB: [u32; 5] = [1, 2, 4, 8, 16];
const ROWS: u32 = 400;

/// A deterministic, poorly compressible string.
fn noise(seed: u32, len: usize) -> String {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            char::from(b'!' + (x % 90) as u8)
        })
        .collect()
}

/// The row `id`: (k, v, b).
fn row(id: u32) -> (u32, String, String) {
    // Every 40th row has an off-page (ZBLOB) column.
    let b = if id % 40 == 0 { noise(!id, 7000) } else { noise(id, 12) };
    (id.wrapping_mul(7919) % 1000, noise(id, 100), b)
}

fn table(kib: u32) -> String {
    format!("oracle/z{kib}")
}

const EMPTY: &str = "oracle/z1_empty";

// ---------------------------------------------------------------------
// The C side.

fn c_create(o: &Oracle, name: &str, kib: u32) {
    let mut s = o
        .table_schema(name, TableFormat::Compressed, u64::from(kib))
        .expect("table schema");
    s.add_col("id", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    s.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    s.add_col("v", ColType::Varchar, ColAttr::NONE, 200).unwrap();
    s.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
    {
        let mut i = s.add_index("PRIMARY").unwrap();
        i.add_col("id", 0).unwrap();
        i.set_clustered().unwrap();
    }
    {
        let mut i = s.add_index("k").unwrap();
        i.add_col("k", 0).unwrap();
    }
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    trx.create_table(&s).expect("create compressed table");
    trx.commit().unwrap();
}

fn c_fill(o: &Oracle, name: &str) {
    let trx = o.begin(TrxLevel::RepeatableRead);
    let c = trx.open_table(name).unwrap();
    c.lock(LockMode::IntentionExclusive).unwrap();
    let mut t = c.clust_read_tuple();
    for id in 0..ROWS {
        let (k, v, b) = row(id);
        t.write_u32(0, id).unwrap();
        t.write_u32(1, k).unwrap();
        t.set_str(2, &v).unwrap();
        t.set_bytes(3, b.as_bytes()).unwrap();
        c.insert_row(&t).unwrap();
        t.clear();
    }
    drop(t);
    drop(c);
    trx.commit().unwrap();
}

fn c_visit(o: &Oracle, name: &str) -> VisitedTable {
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    let v = trx.table_schema_visit(name).unwrap();
    trx.commit().unwrap();
    v
}

/// `ib_table_schema_create(IB_TBL_COMPRESSED, page_size)` succeeds.
fn c_schema_ok(o: &Oracle, page_size: u64) -> bool {
    o.table_schema("oracle/probe", TableFormat::Compressed, page_size).is_ok()
}

/// `ib_cfg_set(name, text)` on the running C engine.
fn c_cfg_text(name: &std::ffi::CStr, value: &'static std::ffi::CStr) {
    // SAFETY: the engine is started; text variables are read with
    // va_arg(ap, const char*) and the string is static.
    let r = unsafe {
        innodb_oracle::sys::ib_cfg_set(name.as_ptr(), value.as_ptr())
    };
    assert_eq!(r, innodb_oracle::sys::DB_SUCCESS);
}

/// With an Antelope `file_format` (and then without `file_per_table`):
/// whether a COMPRESSED and a DYNAMIC schema can be created, and whether
/// a DYNAMIC table can (`ib_table_create`).
fn c_antelope_rules(o: &Oracle) -> Vec<bool> {
    c_cfg_text(c"file_format", c"Antelope");
    let mut out = vec![
        c_schema_ok(o, 4),
        o.table_schema("oracle/probe", TableFormat::Dynamic, 0).is_ok(),
    ];
    let mut s = o
        .table_schema("oracle/dyn_antelope", TableFormat::Dynamic, 0)
        .unwrap();
    s.add_col("id", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    out.push(o.create_table(&s).is_ok());
    drop(s);
    c_cfg_text(c"file_format", c"Barracuda");
    o.cfg_set_int("file_per_table", 0).unwrap();
    out.push(c_schema_ok(o, 4));
    o.cfg_set_int("file_per_table", 1).unwrap();
    out
}

// ---------------------------------------------------------------------
// This engine.

async fn start(dir: &Path) -> Engine {
    let mut cfg = Config::new();
    let home = format!("{}/", dir.display());
    cfg.set_text("data_home_dir", &home).unwrap();
    cfg.set_text("log_group_home_dir", &home).unwrap();
    cfg.set_text("data_file_path", DATA_FILE_PATH).unwrap();
    cfg.set_int("log_files_in_group", 2).unwrap();
    cfg.set_int("log_file_size", 4 << 20).unwrap();
    cfg.set_int("log_buffer_size", 384 << 10).unwrap();
    cfg.set_bool_on("file_per_table").unwrap();
    Engine::startup(cfg, Some("barracuda")).await.unwrap()
}

/// The table header, columns and indexes as `ib_table_schema_visit`
/// reports them, in the oracle's form.
#[derive(Default)]
struct Visit(VisitedTable);

impl SchemaVisitor for Visit {
    fn version(&self) -> SchemaVisitorVersion {
        SchemaVisitorVersion::TableAndIndexCol
    }

    fn table(
        &mut self,
        name: &str,
        format: TblFmt,
        page_size: u32,
        n_cols: usize,
        n_indexes: usize,
    ) -> ControlFlow<()> {
        self.0.name = name.into();
        self.0.format = format.as_u32();
        self.0.page_size = u64::from(page_size);
        self.0.n_cols = n_cols as i32;
        self.0.n_indexes = n_indexes as i32;
        ControlFlow::Continue(())
    }

    fn table_col(
        &mut self,
        name: &str,
        col_type: RColType,
        len: u32,
        attr: RColAttr,
    ) -> ControlFlow<()> {
        self.0.cols.push(innodb_oracle::VisitedCol {
            name: name.into(),
            mtype: col_type.as_u32(),
            len: u64::from(len),
            attr: ColAttr(attr.bits()),
        });
        ControlFlow::Continue(())
    }
}

async fn r_visit(e: &Engine, name: &str) -> VisitedTable {
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    trx.schema_lock_exclusive().await.unwrap();
    let mut v = Visit::default();
    trx.table_schema_visit(name, &mut v).await.unwrap();
    trx.commit().await.unwrap();
    v.0
}

/// Every row of `name` through `index` (`None`: the clustered index),
/// as (id, k, v, b), in index order.
async fn r_scan(
    e: &Engine,
    name: &str,
    index: Option<&str>,
) -> Vec<(u32, u32, String, String)> {
    let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
    let mut out = Vec::new();
    {
        let cur = e.open_table(name, Some(&trx)).await.unwrap();
        let mut c = match index {
            Some(i) => {
                let mut s = cur.open_index_using_name(i).await.unwrap();
                s.set_cluster_access();
                s
            }
            None => cur.open_index_using_name(cur.index_name()).await.unwrap(),
        };
        let mut t = cur.clust_read_tuple_create();
        let mut r = c.first().await;
        while r.is_ok() {
            c.read_row(&mut t).await.unwrap();
            let s = |i| {
                String::from_utf8(
                    t.col_get_value(i).unwrap().unwrap_or_default().to_vec(),
                )
                .unwrap()
            };
            out.push((
                t.read_u32(0).unwrap().unwrap(),
                t.read_u32(1).unwrap().unwrap(),
                s(2),
                s(3),
            ));
            t.clear();
            r = c.next().await;
        }
        let err = r.unwrap_err().code();
        assert!(
            matches!(err, DbErr::EndOfIndex | DbErr::RecordNotFound),
            "{name}: {err:?}"
        );
    }
    trx.commit().await.unwrap();
    out
}

#[test]
fn c_compressed_tables_load_and_read() {
    if rerun_in(FORMATS, "c_compressed_tables_load_and_read") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (visits, (c_schema, c_antelope)) =
        innodb_oracle::build_database_files(dir, DATA_FILE_PATH, |o| {
            let mut visits = Vec::new();
            for kib in KIB {
                let name = table(kib);
                c_create(o, &name, kib);
                c_fill(o, &name);
                visits.push(c_visit(o, &name));
            }
            c_create(o, EMPTY, 1);
            visits.push(c_visit(o, EMPTY));
            let sizes: Vec<(u64, bool)> = (0..=40)
                .chain([64, 128, 301, 1 << 20])
                .map(|p| (p, c_schema_ok(o, p)))
                .collect();
            let antelope = c_antelope_rules(o);
            (visits, (sizes, antelope))
        });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let e = start(dir).await;
        // ib_table_schema_create: the same page sizes are accepted.
        for &(p, ok) in &c_schema {
            let r = e.table_schema_create(
                "oracle/probe",
                TblFmt::Compressed,
                u32::try_from(p).unwrap(),
            );
            assert_eq!(r.is_ok(), ok, "page size {p}: {r:?}");
            if let Err(err) = r {
                assert_eq!(err.code(), DbErr::Unsupported);
            }
        }
        // Compressed tables need file_per_table.
        e.cfg_set("file_per_table", innodb::api::CfgValue::Bool(false))
            .unwrap();
        let r = e.table_schema_create("oracle/probe", TblFmt::Compressed, 4);
        assert_eq!(r.unwrap_err().code(), DbErr::Unsupported);
        assert!(
            e.table_schema_create("oracle/probe", TblFmt::Compact, 4).is_ok()
        );
        e.cfg_set("file_per_table", innodb::api::CfgValue::Bool(true))
            .unwrap();
        // The same with an Antelope file_format: only COMPRESSED is
        // refused (at ib_table_schema_create); DYNAMIC is created.
        let text = |v: &str| innodb::api::CfgValue::Text(v.into());
        e.cfg_set("file_format", text("Antelope")).unwrap();
        let mut r_antelope = vec![
            e.table_schema_create("oracle/probe", TblFmt::Compressed, 4)
                .is_ok(),
            e.table_schema_create("oracle/probe", TblFmt::Dynamic, 0).is_ok(),
        ];
        {
            let mut s = e
                .table_schema_create(
                    "oracle/dyn_antelope2",
                    TblFmt::Dynamic,
                    0,
                )
                .unwrap();
            s.add_u32_col("id").unwrap();
            let trx = e.trx_begin(RTrxLevel::RepeatableRead).await.unwrap();
            trx.schema_lock_exclusive().await.unwrap();
            r_antelope.push(trx.table_create(&s).await.is_ok());
            trx.commit().await.unwrap();
        }
        e.cfg_set("file_format", text("Barracuda")).unwrap();
        e.cfg_set("file_per_table", innodb::api::CfgValue::Bool(false))
            .unwrap();
        r_antelope.push(
            e.table_schema_create("oracle/probe", TblFmt::Compressed, 4)
                .is_ok(),
        );
        e.cfg_set("file_per_table", innodb::api::CfgValue::Bool(true))
            .unwrap();
        assert_eq!(r_antelope, c_antelope);
        assert_eq!(c_antelope, [false, true, true, false]);
        assert_eq!(
            TableSchema::new("oracle/probe", TblFmt::Compressed, 0)
                .unwrap()
                .page_size(),
            8
        );

        for c in &visits {
            let r = r_visit(&e, &c.name).await;
            assert_eq!(r.format, TblFmt::Compressed.as_u32(), "{}", c.name);
            assert_eq!(
                (&r.name, r.format, r.page_size, r.n_cols, r.n_indexes),
                (&c.name, c.format, c.page_size, c.n_cols, c.n_indexes),
                "ib_table_schema_visit of {}",
                c.name
            );
            assert_eq!(r.cols, c.cols, "columns of {}", c.name);
        }
        let expected: Vec<_> = (0..ROWS)
            .map(|id| {
                let (k, v, b) = row(id);
                (id, k, v, b)
            })
            .collect();
        for kib in KIB {
            let name = table(kib);
            let rows = r_scan(&e, &name, None).await;
            assert!(rows == expected, "{name}: rows differ");
            let mut by_k = r_scan(&e, &name, Some("k")).await;
            assert!(
                by_k.windows(2).all(|w| (w[0].1, w[0].0) < (w[1].1, w[1].0))
            );
            by_k.sort_by_key(|r| r.0);
            assert!(by_k == expected, "{name}: secondary index rows differ");
        }
        assert!(r_scan(&e, EMPTY, None).await.is_empty());
        e.shutdown(ShutdownMode::Normal).await.unwrap();
    });
}
