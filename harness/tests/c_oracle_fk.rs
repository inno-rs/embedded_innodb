//! Foreign key constraints against the 1.0.6 C library.
//!
//! 1.0.6 embedded has one way to create a constraint: rows written to
//! `SYS_FOREIGN` / `SYS_FOREIGN_COLS` with the internal SQL parser
//! (`ib_exec_ddl_sql`), loaded into the cache by `dict_load_foreigns`
//! (here through `ib_table_rename`, which renames the constraint rows of
//! the child and then loads them).
//!
//! The C engine runs the scenario of `row0fk_tests::c_oracle_scenario`
//! (RESTRICT, CASCADE and SET NULL children of one parent). Its results
//! must match the ones that test expects from the Rust row layer (the
//! Rust engine does not run over C files yet). Then it
//! shuts down. The Rust dictionary loader reads the constraints from the C
//! files and must build the same cache. The constraint rows that
//! `DictDdl::add_foreign_constraints` would write (`SysForeignRow`,
//! `SysForeignColsRow`) must be the C records byte for byte.
//!
//! Key format: typed ([`TYPED`]) only, because records are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_fk
//! ```
#![cfg(feature = "c-oracle")]

use harness::formats::{TYPED, rerun_in};
use innodb::dict::{
    dict0boot::{
        DictHeader, SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN, SYS_FOREIGN_COLS,
        SYS_INDEXES, SYS_TABLES, dict_boot,
    },
    dict0dict::DictSys,
    dict0load::{AssumeSpacesExist, DictLoader},
    dict0mem::{
        DICT_FOREIGN_ON_DELETE_CASCADE, DICT_FOREIGN_ON_DELETE_SET_NULL,
        DICT_FOREIGN_ON_UPDATE_CASCADE, DICT_FOREIGN_ON_UPDATE_SET_NULL,
    },
    dict0rec::{
        SysCols, SysForeignColsRow, SysForeignRow, rec_decode_redundant,
        rec_encode_redundant,
    },
    dict0sysmem::PageSysTableReader,
};
use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, LockMode, Oracle, SQL_NULL, SearchMode,
    TableFormat, TrxLevel, build_database_files,
};

const PAGE: usize = 16384;

/// A row of two `INT UNSIGNED` columns; `None` is NULL.
type Row = (u32, Option<u32>);

/// The children: `(table suffix, constraint type)`.
const CHILDREN: [(&str, u32); 3] = [
    ("r", 0),
    ("c", DICT_FOREIGN_ON_DELETE_CASCADE | DICT_FOREIGN_ON_UPDATE_CASCADE),
    ("n", DICT_FOREIGN_ON_DELETE_SET_NULL | DICT_FOREIGN_ON_UPDATE_SET_NULL),
];

/// Creates `name(k NOT NULL, v)` with `PRIMARY(k)` and `iv(v)`.
fn create(o: &Oracle, name: &str) {
    create_with(o, name, &["iv"]);
}

/// The same with an index on `v` for each of `on_v`.
fn create_with(o: &Oracle, name: &str, on_v: &[&str]) {
    let mut s = o.table_schema(name, TableFormat::Compact, 0).unwrap();
    s.add_col("k", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 4)
        .unwrap();
    s.add_col("v", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    {
        let mut i = s.add_index("PRIMARY").unwrap();
        i.add_col("k", 0).unwrap();
        i.set_clustered().unwrap();
        i.set_unique().unwrap();
    }
    for index in on_v {
        s.add_index(index).unwrap().add_col("v", 0).unwrap();
    }
    o.create_table(&s).unwrap();
}

fn seek(cur: &Cursor<'_>, k: u32) {
    let mut key = cur.clust_search_tuple();
    key.write_u32(0, k).unwrap();
    assert_eq!(cur.moveto(&key, SearchMode::Ge).unwrap(), 0, "row {k}");
}

fn rows(o: &Oracle, name: &str) -> Vec<Row> {
    let trx = o.begin(TrxLevel::RepeatableRead);
    let cur = trx.open_table(name).unwrap();
    let mut out = Vec::new();
    let mut r = cur.first();
    while r.is_ok() {
        let mut t = cur.clust_read_tuple();
        cur.read_row(&mut t).unwrap();
        let v = (t.col_len(1) != SQL_NULL).then(|| t.read_u32(1).unwrap());
        out.push((t.read_u32(0).unwrap(), v));
        drop(t);
        r = cur.next();
    }
    assert_eq!(r, Err(IbErr::EndOfIndex));
    cur.close().unwrap();
    trx.commit().unwrap();
    out
}

/// The outcome of one statement, as a `DB_*` name.
fn outcome(r: Result<(), IbErr>) -> &'static str {
    match r {
        Ok(()) => "DB_SUCCESS",
        Err(e) => e.name(),
    }
}

/// Runs the scenario; returns the statement outcomes and the final
/// contents of `p`, `c_r`, `c_c`, `c_n`.
fn scenario(o: &Oracle) -> (Vec<&'static str>, Vec<Vec<Row>>) {
    let p = o.table_name("p");
    create(o, &p);
    let db = o.db().to_owned();
    for (suffix, type_) in CHILDREN {
        // Created under a temporary name; the rename loads the
        // constraint into the C cache.
        let tmp = o.table_name(&format!("c_{suffix}0"));
        create(o, &tmp);
        let id = format!("{db}/fk_{suffix}");
        o.exec_ddl_sql(&format!(
            "PROCEDURE P () IS\nBEGIN\n\
             INSERT INTO SYS_FOREIGN VALUES('{id}', '{tmp}', '{p}', {});\n\
             INSERT INTO SYS_FOREIGN_COLS VALUES('{id}', 0, 'v', 'k');\n\
             END;\n",
            1 + (type_ << 24)
        ))
        .unwrap();
        o.rename_table(&tmp, &o.table_name(&format!("c_{suffix}"))).unwrap();
    }
    let t = |s: &str| o.table_name(s);

    let mut outcomes = Vec::new();
    let trx = o.begin(TrxLevel::RepeatableRead);
    let insert = |table: &str, row: Row| {
        let cur = trx.open_table(table).unwrap();
        let mut tu = cur.clust_read_tuple();
        tu.write_u32(0, row.0).unwrap();
        match row.1 {
            Some(v) => tu.write_u32(1, v).unwrap(),
            None => tu.set_null(1).unwrap(),
        }
        let r = cur.insert_row(&tu);
        drop(tu);
        cur.close().unwrap();
        outcome(r)
    };
    for k in [1, 2, 3] {
        outcomes.push(insert(&p, (k, Some(k * 10))));
    }
    outcomes.push(insert(&t("c_r"), (10, Some(1))));
    outcomes.push(insert(&t("c_r"), (11, Some(9))));
    outcomes.push(insert(&t("c_r"), (12, None)));
    outcomes.push(insert(&t("c_c"), (20, Some(1))));
    outcomes.push(insert(&t("c_c"), (21, Some(2))));
    outcomes.push(insert(&t("c_n"), (30, Some(1))));
    outcomes.push(insert(&t("c_n"), (31, Some(3))));
    let delete = |table: &str, k: u32| {
        let cur = trx.open_table(table).unwrap();
        cur.set_lock_mode(LockMode::Exclusive).unwrap();
        seek(&cur, k);
        let r = cur.delete_row();
        cur.close().unwrap();
        outcome(r)
    };
    let update = |table: &str, k: u32, new_k: u32| {
        let cur = trx.open_table(table).unwrap();
        cur.set_lock_mode(LockMode::Exclusive).unwrap();
        seek(&cur, k);
        let mut old = cur.clust_read_tuple();
        cur.read_row(&mut old).unwrap();
        let mut new = cur.clust_read_tuple();
        new.write_u32(0, new_k).unwrap();
        new.write_u32(1, old.read_u32(1).unwrap()).unwrap();
        let r = cur.update_row(&old, &new);
        drop((old, new));
        cur.close().unwrap();
        outcome(r)
    };
    outcomes.push(delete(&p, 1));
    outcomes.push(update(&p, 1, 5));
    outcomes.push(delete(&t("c_r"), 10));
    outcomes.push(delete(&p, 1));
    outcomes.push(update(&p, 2, 7));
    outcomes.push(update(&p, 3, 8));
    trx.commit().unwrap();

    let contents =
        ["p", "c_r", "c_c", "c_n"].iter().map(|s| rows(o, &t(s))).collect();
    (outcomes, contents)
}

/// What `row0fk_tests::c_oracle_scenario` expects of the Rust row layer.
fn expected() -> (Vec<&'static str>, Vec<Vec<Row>>) {
    let ok = "DB_SUCCESS";
    (
        vec![
            ok,
            ok,
            ok,
            ok,
            "DB_NO_REFERENCED_ROW",
            ok,
            ok,
            ok,
            ok,
            ok,
            "DB_ROW_IS_REFERENCED",
            "DB_ROW_IS_REFERENCED",
            ok,
            ok,
            ok,
            ok,
        ],
        vec![
            vec![(7, Some(20)), (8, Some(30))],
            vec![(12, None)],
            vec![(21, Some(7))],
            vec![(30, None), (31, None)],
        ],
    )
}

/// Finds the user records of the leaf pages of `index` in `img` and
/// returns them with their bytes (page bits cleared).
fn raw_records(
    img: &[u8],
    index: &innodb::dict::dict0mem::DictIndex,
    reader: &PageSysTableReader,
) -> Vec<(innodb::dict::dict0rec::SysRec, Vec<u8>)> {
    let mut out = Vec::new();
    for page_no in reader.leaf_pages(index).unwrap() {
        let page_no = page_no as usize;
        let p = &img[page_no * PAGE..(page_no + 1) * PAGE];
        let mut rec = u16::from_be_bytes([p[99], p[100]]) as usize;
        while rec != 116 {
            let r = rec_decode_redundant(p, rec).unwrap();
            let (enc, origin) = rec_encode_redundant(&r).unwrap();
            let mut b = p[rec - origin..rec + enc.len() - origin].to_vec();
            // The next pointer, heap number and owned count.
            b[origin - 2] = 0;
            b[origin - 1] = 0;
            b[origin - 5] = 0;
            b[origin - 4] &= 0x07;
            b[origin - 6] &= 0xF0;
            assert_eq!(b, enc);
            out.push((r, b));
            rec = u16::from_be_bytes([p[rec - 2], p[rec - 1]]) as usize;
        }
    }
    out
}

#[test]
fn foreign_keys_match_c() {
    if rerun_in(&[TYPED], "foreign_keys_match_c") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (outcomes, contents) =
        build_database_files(dir.path(), "ibdata1:16M:autoextend", scenario);
    assert_eq!((outcomes, contents), expected());

    let img = std::fs::read(dir.path().join("ibdata1")).unwrap();
    let hdr =
        DictHeader::new_checked(&img[7 * PAGE..8 * PAGE]).unwrap().snapshot();
    let mut reader = PageSysTableReader::new();
    reader.add_space(0, img.clone());
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(async {
        // Loading a child loads its constraint, but not the referenced
        // table (1.0.6 `dict_load_foreign` loads the foreign table only):
        // the constraint is linked on the child side alone.
        let sys = DictSys::new();
        dict_boot(&sys, &hdr).await.unwrap();
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
        for t in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
            l.load_sys_table(&g, t).await.unwrap();
        }
        let child = l.load_table(&g, b"oracle/c_r").await.unwrap().unwrap();
        assert!(sys.table_check_if_in_cache(b"oracle/p").is_none());
        let (foreign, referenced) = sys.table_foreigns(&child);
        assert!(referenced.is_empty());
        assert_eq!(foreign.len(), 1);
        assert!(foreign[0].foreign_index.is_some());
        assert!(foreign[0].referenced_index.is_none());
        drop(g);

        // Loading the parent loads every child through REF_IND.
        let sys = DictSys::new();
        dict_boot(&sys, &hdr).await.unwrap();
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
        for t in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
            l.load_sys_table(&g, t).await.unwrap();
        }
        let sf = l
            .table_get_low(&g, SYS_FOREIGN.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let sfc = l
            .table_get_low(&g, SYS_FOREIGN_COLS.as_bytes())
            .await
            .unwrap()
            .unwrap();

        let p = l.load_table(&g, b"oracle/p").await.unwrap().unwrap();
        for (suffix, type_) in CHILDREN {
            let name = format!("oracle/c_{suffix}");
            let child = sys.table_check_if_in_cache(name.as_bytes()).unwrap();
            let (foreign, referenced) = sys.table_foreigns(&child);
            assert!(referenced.is_empty());
            assert_eq!(foreign.len(), 1, "{name}");
            let f = &foreign[0];
            assert_eq!(f.id.to_string(), format!("oracle/fk_{suffix}"));
            assert_eq!(f.type_, type_);
            assert_eq!(f.foreign_table_name.to_string(), name);
            assert_eq!(f.referenced_table_name.to_string(), "oracle/p");
            assert_eq!(f.n_fields, 1);
            assert_eq!(f.foreign_col_names[0].to_string(), "v");
            assert_eq!(f.referenced_col_names[0].to_string(), "k");
            let fi = f.foreign_index.as_ref().unwrap();
            let ri = f.referenced_index.as_ref().unwrap();
            assert_eq!(fi.to_string(), "iv");
            assert_eq!(ri.to_string(), "PRIMARY");

            // The records dict0crea writes for it are the C records.
            // DB_TRX_ID and DB_ROLL_PTR follow the key: field 1 of
            // SYS_FOREIGN (ID), field 2 of SYS_FOREIGN_COLS (ID, POS).
            let sc = |r: &innodb::dict::dict0rec::SysRec, n| {
                SysCols::read(r, n).unwrap()
            };
            let recs = raw_records(&img, &sf.indexes[0], &reader);
            let (rec, bytes) = recs
                .iter()
                .find(|(r, _)| r.fields[0].as_deref() == Some(f.id.as_bytes()))
                .unwrap();
            let mine = SysForeignRow::from_foreign(f).to_rec(sc(rec, 1));
            assert_eq!(&mine, rec);
            assert_eq!(&rec_encode_redundant(&mine).unwrap().0, bytes);
            let for_recs = reader.index_records(&sf.indexes[1]).unwrap();
            assert!(
                for_recs
                    .contains(&SysForeignRow::from_foreign(f).to_for_rec())
            );
            let ref_recs = reader.index_records(&sf.indexes[2]).unwrap();
            assert!(
                ref_recs
                    .contains(&SysForeignRow::from_foreign(f).to_ref_rec())
            );
            let recs = raw_records(&img, &sfc.indexes[0], &reader);
            let (rec, bytes) = recs
                .iter()
                .find(|(r, _)| r.fields[0].as_deref() == Some(f.id.as_bytes()))
                .unwrap();
            let mine = SysForeignColsRow {
                id: f.id.clone(),
                pos: 0,
                for_col_name: f.foreign_col_names[0].clone(),
                ref_col_name: f.referenced_col_names[0].clone(),
            }
            .to_rec(sc(rec, 2));
            assert_eq!(&mine, rec);
            assert_eq!(&rec_encode_redundant(&mine).unwrap().0, bytes);
        }
        let (foreign, referenced) = sys.table_foreigns(&p);
        assert!(foreign.is_empty());
        let mut ids: Vec<_> =
            referenced.iter().map(|f| f.id.to_string()).collect();
        ids.sort();
        assert_eq!(ids, ["oracle/fk_c", "oracle/fk_n", "oracle/fk_r"]);
        assert_eq!(sys.table_get_highest_foreign_id(&p), 0);
    });
}

/// What `row0fk_tests::self_reference_of_three_rows` expects: a table that
/// references itself, and three rows that belong together.
#[test]
fn self_references_match_c() {
    if rerun_in(&[TYPED], "self_references_match_c") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let set_null = DICT_FOREIGN_ON_DELETE_SET_NULL;
    let both = set_null | DICT_FOREIGN_ON_UPDATE_CASCADE;
    build_database_files(dir.path(), "ibdata1:16M:autoextend", |o| {
        let mut n = 0;
        for (column, type_) in [("v", set_null), ("v", both), ("k", both)] {
            for delete in [true, false] {
                n += 1;
                let same = column == "v";
                let (tmp, s) = (format!("s{n}_0"), format!("s{n}"));
                let (tmp, s) = (o.table_name(&tmp), o.table_name(&s));
                // A constraint needs two indexes.
                create_with(o, &tmp, &["iv", "iv2"]);
                let mut want: Vec<Row> = if same {
                    vec![(1, Some(5)), (2, Some(5)), (3, Some(5))]
                } else {
                    vec![(1, None), (2, Some(1)), (3, Some(2))]
                };
                let write = |t: &mut innodb_oracle::Tuple<'_>, row: Row| {
                    t.write_u32(0, row.0).unwrap();
                    match row.1 {
                        Some(v) => t.write_u32(1, v).unwrap(),
                        None => t.set_null(1).unwrap(),
                    }
                };
                let trx = o.begin(TrxLevel::RepeatableRead);
                let cur = trx.open_table(&tmp).unwrap();
                for &row in &want {
                    let mut t = cur.clust_read_tuple();
                    write(&mut t, row);
                    cur.insert_row(&t).unwrap();
                }
                cur.close().unwrap();
                trx.commit().unwrap();
                let id = format!("{}/fk_s{n}", o.db());
                o.exec_ddl_sql(&format!(
                    "PROCEDURE P () IS\nBEGIN\n\
                     INSERT INTO SYS_FOREIGN \
                     VALUES('{id}', '{tmp}', '{tmp}', {});\n\
                     INSERT INTO SYS_FOREIGN_COLS \
                     VALUES('{id}', 0, 'v', '{column}');\n\
                     END;\n",
                    1 + (type_ << 24)
                ))
                .unwrap();
                o.rename_table(&tmp, &s).unwrap();

                let trx = o.begin(TrxLevel::RepeatableRead);
                let cur = trx.open_table(&s).unwrap();
                cur.set_lock_mode(LockMode::Exclusive).unwrap();
                seek(&cur, 1);
                let r = if delete {
                    cur.delete_row()
                } else {
                    let mut old = cur.clust_read_tuple();
                    cur.read_row(&mut old).unwrap();
                    let mut new = cur.clust_read_tuple();
                    write(
                        &mut new,
                        if same { (1, Some(6)) } else { (9, None) },
                    );
                    cur.update_row(&old, &new)
                };
                cur.close().unwrap();
                trx.commit().unwrap();
                if delete {
                    want.remove(0);
                    want[0].1 = None;
                    if same {
                        want[1].1 = None;
                    }
                }
                let result =
                    if delete { "DB_SUCCESS" } else { "DB_ROW_IS_REFERENCED" };
                assert_eq!(outcome(r), result, "{column} {type_} {delete}");
                assert_eq!(rows(o, &s), want, "{column} {type_} {delete}");
            }
        }
    });
}
