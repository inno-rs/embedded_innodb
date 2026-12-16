//! The oracle reports the exact upstream `ib_err_t` codes for common errors.

use innodb_oracle::{ColAttr, ColType, IbErr, Oracle, TableFormat, TrxLevel};

fn create_kv(o: &Oracle, table: &str) {
    let mut sch = o.table_schema(table, TableFormat::Compact, 0).unwrap();
    sch.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    sch.add_col("v", ColType::Varchar, ColAttr::NONE, 16).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered().unwrap();
    }
    o.create_table(&sch).unwrap();
}

#[test]
fn duplicate_primary_key() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    create_kv(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    let mut tpl = crsr.clust_read_tuple();
    tpl.write_u32(0, 1).unwrap();
    tpl.set_str(1, "one").unwrap();
    crsr.insert_row(&tpl).unwrap();
    assert_eq!(crsr.insert_row(&tpl), Err(IbErr::DuplicateKey));
    assert_eq!(IbErr::DuplicateKey.raw(), 18);
}

#[test]
fn duplicate_unique_secondary_key() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    create_kv(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    let mut idx = trx.index_schema("v_uniq", &table).unwrap();
    idx.add_col("v", 0).unwrap();
    idx.set_unique().unwrap();
    idx.create().unwrap();
    drop(idx);
    trx.commit().unwrap();

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    let mut tpl = crsr.clust_read_tuple();
    tpl.write_u32(0, 1).unwrap();
    tpl.set_str(1, "same").unwrap();
    crsr.insert_row(&tpl).unwrap();
    tpl.clear();
    tpl.write_u32(0, 2).unwrap();
    tpl.set_str(1, "same").unwrap();
    assert_eq!(crsr.insert_row(&tpl), Err(IbErr::DuplicateKey));
}

#[test]
fn missing_table() {
    let o = Oracle::acquire();
    let table = o.table_name("does_not_exist");

    let trx = o.begin(TrxLevel::RepeatableRead);
    assert_eq!(trx.open_table(&table).err(), Some(IbErr::TableNotFound));
    assert_eq!(o.table_id(&table), Err(IbErr::TableNotFound));
    trx.commit().unwrap();

    assert_eq!(o.drop_table(&table), Err(IbErr::TableNotFound));
}

#[test]
fn create_existing_table() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    create_kv(&o, &table);

    let mut sch = o.table_schema(&table, TableFormat::Compact, 0).unwrap();
    sch.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    assert_eq!(o.create_table(&sch), Err(IbErr::TableIsBeingUsed));
}

#[test]
fn ddl_without_schema_lock() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    let mut sch = o.table_schema(&table, TableFormat::Compact, 0).unwrap();
    sch.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();

    let trx = o.begin(TrxLevel::RepeatableRead);
    assert_eq!(trx.create_table(&sch), Err(IbErr::SchemaNotLocked));
    assert_eq!(trx.drop_table(&table), Err(IbErr::SchemaNotLocked));
    trx.rollback().unwrap();
}

#[test]
fn invalid_schema_definitions() {
    let o = Oracle::acquire();
    let table = o.table_name("bad");
    let mut sch = o.table_schema(&table, TableFormat::Compact, 0).unwrap();
    // VARCHAR of length 0 is rejected (with the generic DB_ERROR).
    assert_eq!(
        sch.add_col("c", ColType::Varchar, ColAttr::NONE, 0),
        Err(IbErr::Error)
    );
    // INT must be 1, 2, 4 or 8 bytes.
    assert_eq!(
        sch.add_col("i", ColType::Int, ColAttr::NONE, 3),
        Err(IbErr::Error)
    );
    sch.add_col("ok", ColType::Int, ColAttr::NONE, 4).unwrap();
    // Duplicate column name.
    assert_eq!(
        sch.add_col("ok", ColType::Int, ColAttr::NONE, 4),
        Err(IbErr::DuplicateKey)
    );
    // Index on a column that does not exist.
    let mut idx = sch.add_index("PRIMARY").unwrap();
    assert_eq!(idx.add_col("nope", 0), Err(IbErr::NotFound));
    idx.add_col("ok", 0).unwrap();
    assert_eq!(idx.add_col("ok", 0), Err(IbErr::ColAppearsTwiceInIndex));
    drop(idx);

    // Table names must be "db/table" (upstream reports DB_DATA_MISMATCH).
    assert_eq!(
        o.table_schema("no_db_part", TableFormat::Compact, 0).err(),
        Some(IbErr::DataMismatch)
    );
}

#[test]
fn scan_empty_table_and_unpositioned_cursor() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    create_kv(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    assert!(!crsr.is_positioned());
    assert_eq!(crsr.first(), Err(IbErr::EndOfIndex));
    assert_eq!(crsr.last(), Err(IbErr::EndOfIndex));
    let mut tpl = crsr.clust_read_tuple();
    assert_eq!(crsr.read_row(&mut tpl), Err(IbErr::RecordNotFound));
}

#[test]
fn savepoints() {
    let o = Oracle::acquire();
    let table = o.table_name("kv");
    create_kv(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    assert_eq!(trx.savepoint_rollback(b"nope"), Err(IbErr::NoSavepoint));
    assert_eq!(trx.savepoint_release(b"nope"), Err(IbErr::NoSavepoint));
    {
        let crsr = trx.open_table(&table).unwrap();
        let mut tpl = crsr.clust_read_tuple();
        tpl.write_u32(0, 1).unwrap();
        tpl.set_str(1, "keep").unwrap();
        crsr.insert_row(&tpl).unwrap();
    }
    trx.savepoint_take(b"sp1");
    {
        let crsr = trx.open_table(&table).unwrap();
        let mut tpl = crsr.clust_read_tuple();
        tpl.write_u32(0, 2).unwrap();
        tpl.set_str(1, "undo").unwrap();
        crsr.insert_row(&tpl).unwrap();
    }
    trx.savepoint_rollback(b"sp1").unwrap();
    {
        let crsr = trx.open_table(&table).unwrap();
        let mut tpl = crsr.clust_read_tuple();
        crsr.first().unwrap();
        crsr.read_row(&mut tpl).unwrap();
        assert_eq!(tpl.read_u32(0), Ok(1));
        assert_eq!(crsr.next(), Err(IbErr::EndOfIndex));
    }
    trx.commit().unwrap();
}
