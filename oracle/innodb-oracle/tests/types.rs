//! INT / VARCHAR / BLOB / NULL round trips through the oracle.

use innodb_oracle::{
    ColAttr, ColType, IbErr, Oracle, SearchMode, TableFormat, TrxLevel,
};

#[test]
fn int_varchar_blob_and_null_round_trip() {
    let o = Oracle::acquire();
    let table = o.table_name("types");
    let mut sch = o.table_schema(&table, TableFormat::Compact, 0).unwrap();
    sch.add_col("id", ColType::Int, ColAttr::NOT_NULL, 8).unwrap();
    sch.add_col("i32", ColType::Int, ColAttr::NONE, 4).unwrap();
    sch.add_col("name", ColType::Varchar, ColAttr::NONE, 64).unwrap();
    sch.add_col("data", ColType::Blob, ColAttr::NONE, 0).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("id", 0).unwrap();
        pk.set_clustered().unwrap();
    }
    o.create_table(&sch).unwrap();

    let big_blob: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    let mut tpl = crsr.clust_read_tuple();
    for id in 0..3i64 {
        tpl.write_i64(0, id).unwrap();
        if id == 1 {
            tpl.set_null(1).unwrap();
            tpl.set_null(2).unwrap();
            tpl.set_null(3).unwrap();
        } else {
            tpl.write_i32(1, -7 * (id as i32 + 1)).unwrap();
            tpl.set_str(2, &format!("row-{id}")).unwrap();
            if id == 2 {
                tpl.set_bytes(3, &big_blob).unwrap();
            } else {
                tpl.set_bytes(3, b"\x00\x01small").unwrap();
            }
        }
        crsr.insert_row(&tpl).unwrap();
        tpl.clear();
    }
    drop(tpl);
    drop(crsr);
    trx.commit().unwrap();

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    let mut key = crsr.clust_search_tuple();
    let mut row = crsr.clust_read_tuple();

    key.write_i64(0, 1).unwrap();
    assert_eq!(crsr.moveto(&key, SearchMode::Ge), Ok(0));
    crsr.read_row(&mut row).unwrap();
    assert_eq!(row.read_i64(0), Ok(1));
    assert_eq!(row.col_len(1), innodb_oracle::SQL_NULL);
    assert_eq!(row.get_bytes(2), None);
    assert_eq!(row.get_bytes(3), None);

    key.clear();
    row.clear();
    key.write_i64(0, 2).unwrap();
    assert_eq!(crsr.moveto(&key, SearchMode::Ge), Ok(0));
    crsr.read_row(&mut row).unwrap();
    assert_eq!(row.read_i32(1), Ok(-21));
    assert_eq!(row.get_string(2).as_deref(), Some("row-2"));
    assert_eq!(row.get_bytes(3).as_deref(), Some(&big_blob[..]));
    let meta = row.col_meta(3);
    assert_eq!(meta.col_type, Some(ColType::Blob));
    assert_eq!(meta.data_len, big_blob.len() as u64);

    // Reading an INT column with the wrong width is a type mismatch.
    assert_eq!(row.read_u8(0), Err(IbErr::DataMismatch));

    // Past the last key.
    key.clear();
    key.write_i64(0, 99).unwrap();
    let (err, _res) = crsr.moveto_raw(&key, SearchMode::Ge);
    assert_eq!(err, Err(IbErr::EndOfIndex));
}
