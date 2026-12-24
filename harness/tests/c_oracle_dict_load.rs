//! The dictionary loader against a database created by the 1.0.6 C
//! library: the C engine creates tables of several formats, column types
//! and indexes and shuts down; the Rust loader then reads SYS_TABLES,
//! SYS_COLUMNS, SYS_INDEXES and SYS_FIELDS from the index pages in
//! `ibdata1` and must describe every table exactly as the C API does
//! (`ib_table_get_id`, `ib_table_schema_visit`, `ib_index_get_id`). The
//! system table records are also re-encoded and compared byte for byte.
//!
//! Key format: typed ([`TYPED`]) only, because records are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_dict_load
//! ```
#![cfg(feature = "c-oracle")]

use harness::formats::{TYPED, rerun_in};
use innodb::dict::{
    dict0boot::{
        DictHdrRoot, DictHeader, SYS_COLUMNS, SYS_FIELDS, SYS_FOREIGN,
        SYS_FOREIGN_COLS, SYS_INDEXES, SYS_TABLES, dict_boot,
    },
    dict0dict::DictSys,
    dict0load::{AssumeSpacesExist, DictLoader},
    dict0mem::{
        DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT, DICT_TF_FORMAT_ZIP, DictIndex,
        DictTable,
    },
    dict0rec::{
        SysCols, SysColumnsRow, SysFieldsRow, SysIndexesRow, SysRec,
        SysTablesRow, rec_encode_redundant,
    },
    dict0sysmem::PageSysTableReader,
};
use innodb_oracle::{
    ColAttr, ColType, Oracle, TableFormat, TrxLevel, VisitedTable,
    build_database_files,
};

const PAGE: usize = 16384;

/// What the C API reports for one table.
#[derive(Debug)]
struct Expected {
    name: String,
    id: u64,
    visit: VisitedTable,
    /// `(index name, ib_index_get_id)`.
    index_ids: Vec<(String, u64)>,
}

type Col<'a> = (&'a str, ColType, ColAttr, u64);
/// `(name, clustered, unique, [(column, prefix_len)])`.
type Idx<'a> = (&'a str, bool, bool, &'a [(&'a str, u64)]);

fn create(
    o: &Oracle,
    table: &str,
    format: TableFormat,
    cols: &[Col<'_>],
    idx: &[Idx<'_>],
) -> String {
    let name = o.table_name(table);
    let mut s = o.table_schema(&name, format, 0).unwrap();
    for &(c, ty, attr, len) in cols {
        s.add_col(c, ty, attr, len).unwrap();
    }
    for &(i, clustered, unique, fields) in idx {
        let mut is = s.add_index(i).unwrap();
        for &(f, p) in fields {
            is.add_col(f, p).unwrap();
        }
        if clustered {
            is.set_clustered().unwrap();
        }
        if unique {
            is.set_unique().unwrap();
        }
    }
    o.create_table(&s).unwrap();
    name
}

fn expected(o: &Oracle, name: &str) -> Expected {
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    let visit = trx.table_schema_visit(name).unwrap();
    trx.commit().unwrap();
    let mut names: Vec<String> =
        visit.indexes.iter().map(|i| i.name.clone()).collect();
    if o.index_id(name, "GEN_CLUST_INDEX").is_ok() {
        names.push("GEN_CLUST_INDEX".into());
    }
    let index_ids = names
        .into_iter()
        .map(|i| (i.clone(), o.index_id(name, &i).unwrap()))
        .collect();
    Expected {
        name: name.into(),
        id: o.table_id(name).unwrap(),
        visit,
        index_ids,
    }
}

fn build(o: &Oracle) -> Vec<Expected> {
    use ColType::*;
    let nn = ColAttr::NOT_NULL;
    let none = ColAttr::NONE;
    let mut names = Vec::with_capacity(5);
    names.push(create(
        o,
        "t_compact",
        TableFormat::Compact,
        &[
            ("c1", Int, nn | ColAttr::UNSIGNED, 4),
            ("c2", Varchar, none, 32),
            ("c3", Char, nn, 10),
            ("c4", Blob, none, 0),
            ("c5", Varbinary, none, 16),
            ("c6", Binary, nn, 8),
            ("c7", Float, none, 4),
            ("c8", Double, none, 8),
            ("c9", Int, nn, 8),
            ("c10", Int, ColAttr::CUSTOM1, 2),
        ],
        &[
            ("PRIMARY", true, true, &[("c1", 0)]),
            ("idx_c2", false, false, &[("c2", 10)]),
            ("uniq_c3_c6", false, true, &[("c3", 0), ("c6", 0)]),
            ("idx_c9_c8", false, false, &[("c9", 0), ("c8", 0)]),
        ],
    ));
    names.push(create(
        o,
        "t_redundant",
        TableFormat::Redundant,
        &[("a", Varchar, nn, 64), ("b", Int, none, 4), ("c", Blob, none, 0)],
        &[
            ("idx_b", false, false, &[("b", 0)]),
            ("idx_c", false, false, &[("c", 12)]),
        ],
    ));
    names.push(create(
        o,
        "t_dynamic",
        TableFormat::Dynamic,
        &[("x", Int, nn, 4), ("y", Blob, none, 0), ("z", Varchar, nn, 100)],
        &[
            ("PK", true, true, &[("z", 0), ("x", 0)]),
            ("idx_y", false, false, &[("y", 20)]),
        ],
    ));
    names.push(create(
        o,
        "t_clust_nonunique",
        TableFormat::Compact,
        &[("k", Int, nn, 4), ("v", Varchar, none, 10)],
        &[("CK", true, false, &[("k", 0)])],
    ));
    let dropped = create(
        o,
        "t_dropped",
        TableFormat::Compact,
        &[("d", Int, nn, 4)],
        &[("PRIMARY", true, true, &[("d", 0)])],
    );
    o.drop_table(&dropped).unwrap();
    names.push(create(
        o,
        "t_after_drop",
        TableFormat::Redundant,
        &[("e", Char, none, 3)],
        &[],
    ));
    names.iter().map(|n| expected(o, n)).collect()
}

/// `ib_table_get_format`.
fn format_of(t: &DictTable) -> (u32, u64) {
    match t.flags {
        0 => (0, 0),
        DICT_TF_COMPACT => (1, 0),
        f if f
            == DICT_TF_COMPACT
                | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT) =>
        {
            (2, 0)
        }
        f => (3, (512 << ((f >> 1) & 15)) as u64),
    }
}

/// `ib_col_get_attr`.
fn attr_of(prtype: u32) -> ColAttr {
    let mut a = ColAttr::NONE;
    if prtype & 512 != 0 {
        a = a | ColAttr::UNSIGNED;
    }
    if prtype & 256 != 0 {
        a = a | ColAttr::NOT_NULL;
    }
    for (bit, c) in [
        (2048, ColAttr::CUSTOM1),
        (4096, ColAttr::CUSTOM2),
        (8192, ColAttr::CUSTOM3),
    ] {
        if prtype & bit != 0 {
            a = a | c;
        }
    }
    a
}

/// The REDUNDANT record whose origin is `rec` in `page`, with the bits
/// that belong to the page (next pointer, heap number, owned count)
/// cleared.
fn masked(page: &[u8], rec: usize, extra: usize, size: usize) -> Vec<u8> {
    let mut b = page[rec - extra..rec + size].to_vec();
    let o = extra;
    b[o - 2] = 0;
    b[o - 1] = 0;
    b[o - 5] = 0;
    b[o - 4] &= 0x07;
    b[o - 6] &= 0xF0;
    b
}

/// The prototype that dict0crea would have written for internal index
/// `i`: its user-defined fields.
fn proto_of(t: &DictTable, i: &DictIndex) -> DictIndex {
    let mut p = DictIndex::new_proto(
        t.name.clone(),
        i.name.clone(),
        i.space,
        i.type_,
        i.n_user_defined_cols,
    );
    p.id = i.id;
    for f in &i.fields[..i.n_user_defined_cols] {
        p.add_field(f.name.clone(), f.prefix_len);
    }
    p
}

/// Finds every user record of the leaf pages of `index` in `img` and
/// checks that decoding and re-encoding it gives the same bytes.
fn check_reencode(
    img: &[u8],
    index: &DictIndex,
    reader: &PageSysTableReader,
) -> usize {
    use innodb::dict::dict0rec::rec_decode_redundant;
    let recs = reader.index_records(index).unwrap();
    let mut n = 0;
    for page_no in reader.leaf_pages(index).unwrap() {
        let page_no = page_no as usize;
        let p = &img[page_no * PAGE..(page_no + 1) * PAGE];
        // Walk the records from the infimum (offset 101 in REDUNDANT).
        let mut rec = u16::from_be_bytes([p[99], p[100]]) as usize;
        while rec != 116 {
            let r = rec_decode_redundant(p, rec).unwrap();
            let (enc, origin) = rec_encode_redundant(&r).unwrap();
            let size = enc.len() - origin;
            assert_eq!(
                masked(p, rec, origin, size),
                enc,
                "record at {page_no}:{rec} of index {}",
                index.name
            );
            assert!(recs.contains(&r));
            n += 1;
            rec = u16::from_be_bytes([p[rec - 2], p[rec - 1]]) as usize;
        }
    }
    assert_eq!(n, recs.len(), "all records of {} found", index.name);
    n
}

#[test]
fn loader_matches_c_dictionary() {
    if rerun_in(&[TYPED], "loader_matches_c_dictionary") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let expected =
        build_database_files(dir.path(), "ibdata1:16M:autoextend", build);
    let img = std::fs::read(dir.path().join("ibdata1")).unwrap();

    let hdr =
        DictHeader::new_checked(&img[7 * PAGE..8 * PAGE]).unwrap().snapshot();
    assert_eq!(hdr.roots, [8, 9, 10, 11, 12]);
    assert_eq!(hdr.root(DictHdrRoot::Fields), 12);
    let max_table_id = expected.iter().map(|e| e.id).max().unwrap();
    // The dropped table took an id too.
    assert_eq!(hdr.table_id, max_table_id);

    let mut reader = PageSysTableReader::new();
    reader.add_space(0, img.clone());
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(async {
        let sys = DictSys::new();
        dict_boot(&sys, &hdr).await.unwrap();
        let g = sys.mutex_enter().await;
        let l = DictLoader::new(&sys, &reader, &AssumeSpacesExist);
        for t in [SYS_TABLES, SYS_COLUMNS, SYS_INDEXES, SYS_FIELDS] {
            l.load_sys_table(&g, t).await.unwrap();
        }

        // The constraint tables that database creation adds.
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
        assert_eq!((sf.id, sfc.id), (11, 12));
        assert!(!sf.is_comp() && sf.space == 0);
        let pages: Vec<_> = sf
            .indexes
            .iter()
            .chain(&sfc.indexes)
            .map(|i| (i.name.to_string(), i.id, i.page))
            .collect();
        assert_eq!(
            pages,
            [
                ("ID_IND".into(), 11, 46),
                ("FOR_IND".into(), 12, 47),
                ("REF_IND".into(), 13, 48),
                ("ID_IND".into(), 14, 49)
            ]
        );
        let cols: Vec<_> = (0..sf.n_user_cols())
            .map(|i| {
                (
                    sf.col_name(i).to_string(),
                    sf.col(i).mtype,
                    sf.col(i).prtype,
                    sf.col(i).len,
                )
            })
            .collect();
        assert_eq!(
            cols,
            [
                ("ID".into(), 1, 4, 0),
                ("FOR_NAME".into(), 1, 4, 0),
                ("REF_NAME".into(), 1, 4, 0),
                ("N_COLS".into(), 6, 0, 4)
            ]
        );

        for e in &expected {
            let t = l
                .load_table(&g, e.name.as_bytes())
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{} not loaded", e.name));
            let v = &e.visit;
            assert_eq!(t.id, e.id, "{}", e.name);
            assert_eq!(t.name.to_string(), v.name);
            assert_eq!(format_of(&t), (v.format, v.page_size), "{}", e.name);
            assert_eq!(t.n_cols() as i32, v.n_cols, "{}", e.name);
            assert_ne!(t.space, 0, "file per table: {}", e.name);
            let cols: Vec<_> = (0..t.n_cols())
                .map(|i| {
                    let c = t.col(i);
                    (
                        t.col_name(i).to_string(),
                        c.mtype,
                        c.len as u64,
                        attr_of(c.prtype),
                    )
                })
                .collect();
            let vcols: Vec<_> = v
                .cols
                .iter()
                .map(|c| (c.name.clone(), c.mtype, c.len, c.attr))
                .collect();
            assert_eq!(cols, vcols, "{}", e.name);
            let generated = t.indexes[0].n_user_defined_cols == 0;
            assert_eq!(
                (t.indexes.len() - usize::from(generated)) as i32,
                v.n_indexes
            );
            let idx: Vec<_> = t
                .indexes
                .iter()
                .filter(|i| i.n_user_defined_cols > 0)
                .map(|i| {
                    (
                        i.name.to_string(),
                        i.is_clust(),
                        i.is_unique(),
                        i.n_user_defined_cols as i32,
                        i.fields[..i.n_user_defined_cols]
                            .iter()
                            .map(|f| (f.name.to_string(), f.prefix_len as u64))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            let vidx: Vec<_> = v
                .indexes
                .iter()
                .map(|i| {
                    (
                        i.name.clone(),
                        i.clustered,
                        i.unique,
                        i.n_cols,
                        i.cols.clone(),
                    )
                })
                .collect();
            assert_eq!(idx, vidx, "{}", e.name);
            for (name, id) in &e.index_ids {
                let i = t.index_on_name(name.as_bytes()).unwrap();
                assert_eq!((t.id << 32) | i.id, *id, "{}.{name}", e.name);
                assert_eq!(i.space, t.space);
            }

            // dict0crea rows for the loaded definition are the C rows.
            let st =
                sys.table_check_if_in_cache(SYS_TABLES.as_bytes()).unwrap();
            let recs = reader.index_records(&st.indexes[0]).unwrap();
            let rec = recs
                .iter()
                .find(|r| r.fields[0].as_deref() == Some(e.name.as_bytes()))
                .unwrap();
            let sc = SysCols::read(rec, 1).unwrap();
            assert_eq!(
                SysTablesRow::from_table(&t).to_rec(sc),
                *rec,
                "{}",
                e.name
            );
            let id_rec = SysTablesRow::from_table(&t).to_id_rec();
            assert!(
                reader
                    .index_records(&st.indexes[1])
                    .unwrap()
                    .contains(&id_rec)
            );

            let scol =
                sys.table_check_if_in_cache(SYS_COLUMNS.as_bytes()).unwrap();
            let crecs: Vec<SysRec> = reader
                .index_records(&scol.indexes[0])
                .unwrap()
                .into_iter()
                .filter(|r| {
                    r.fields[0].as_deref() == Some(&t.id.to_be_bytes()[..])
                })
                .collect();
            assert_eq!(crecs.len(), t.n_user_cols());
            for (i, r) in crecs.iter().enumerate() {
                let c = SysColumnsRow::from_rec(r).unwrap();
                let mut mine = SysColumnsRow::from_table(&t, i);
                // The binary collation is added when loading.
                mine.prtype = c.prtype;
                assert_eq!(c.loaded_prtype(), t.col(i).prtype);
                assert_eq!(mine.to_rec(SysCols::read(r, 2).unwrap()), *r);
            }

            let sidx =
                sys.table_check_if_in_cache(SYS_INDEXES.as_bytes()).unwrap();
            let sfld =
                sys.table_check_if_in_cache(SYS_FIELDS.as_bytes()).unwrap();
            let irecs = reader.index_records(&sidx.indexes[0]).unwrap();
            let frecs = reader.index_records(&sfld.indexes[0]).unwrap();
            for i in &t.indexes {
                let p = proto_of(&t, i);
                let mut row = SysIndexesRow::from_index(t.id, &p);
                row.page_no = i.page;
                let r = irecs
                    .iter()
                    .find(|r| {
                        r.fields[1].as_deref() == Some(&i.id.to_be_bytes()[..])
                    })
                    .unwrap();
                assert_eq!(
                    row.to_rec(SysCols::read(r, 2).unwrap()),
                    *r,
                    "{}",
                    i.name
                );
                for k in 0..p.n_fields {
                    let row = SysFieldsRow::from_index(&p, k);
                    let r = frecs
                        .iter()
                        .find(|r| {
                            r.fields[0].as_deref()
                                == Some(&i.id.to_be_bytes()[..])
                                && r.fields[1].as_deref()
                                    == Some(&row.pos.to_be_bytes()[..])
                        })
                        .unwrap_or_else(|| panic!("field {k} of {}", i.name));
                    assert_eq!(row.to_rec(SysCols::read(r, 2).unwrap()), *r);
                }
            }
        }

        // The dropped table is gone (its records were purged or are
        // delete-marked).
        let dropped = format!("{}/t_dropped", "oracle");
        assert!(l.load_table(&g, dropped.as_bytes()).await.unwrap().is_none());

        let first =
            l.get_first_table_name_in_db(&g, b"oracle/").await.unwrap();
        assert_eq!(first.unwrap(), "oracle/t_after_drop");
        let names: Vec<String> = l
            .table_names(&g)
            .await
            .unwrap()
            .iter()
            .map(|n| n.to_string())
            .collect();
        let mut want: Vec<String> =
            expected.iter().map(|e| e.name.clone()).collect();
        want.extend([SYS_FOREIGN.into(), SYS_FOREIGN_COLS.into()]);
        want.sort();
        assert_eq!(names, want);

        // Every system table record re-encodes to the C bytes.
        let mut n = 0;
        for name in [
            SYS_TABLES,
            SYS_COLUMNS,
            SYS_INDEXES,
            SYS_FIELDS,
            SYS_FOREIGN,
            SYS_FOREIGN_COLS,
        ] {
            let t = sys.table_check_if_in_cache(name.as_bytes()).unwrap();
            for i in &t.indexes {
                n += check_reencode(&img, i, &reader);
            }
        }
        assert!(n > 60, "{n} records");
        eprintln!(
            "loaded {} tables; {n} system records re-encoded",
            expected.len()
        );
    });
}
