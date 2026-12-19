//! Dictionary helpers used by the conformance ports: table listing,
//! truncate. (`Trx::release`, for a transaction InnoDB rolled back
//! itself, is exercised by the `ib_deadlock` port in harness/tests.)

use innodb_oracle::{ColAttr, ColType, IbErr, Oracle, TableFormat, TrxLevel};

fn create_k(o: &Oracle, table: &str) {
    let mut sch = o.table_schema(table, TableFormat::Compact, 0).unwrap();
    sch.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    {
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered().unwrap();
    }
    o.create_table(&sch).unwrap();
}

#[test]
fn tables_lists_the_dictionary_in_name_order() {
    let o = Oracle::acquire();
    for t in ["b", "a", "c"] {
        create_k(&o, &o.table_name(t));
    }
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    let prefix = format!("{}/", o.db());
    let mine: Vec<String> = trx
        .tables()
        .unwrap()
        .into_iter()
        .filter(|t| t.starts_with(&prefix))
        .collect();
    assert_eq!(mine, ["a", "b", "c"].map(|t| o.table_name(t)));
    trx.commit().unwrap();
}

#[test]
fn truncate_removes_rows_and_keeps_the_table() {
    let o = Oracle::acquire();
    let t = o.table_name("t");
    create_k(&o, &t);
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&t).unwrap();
    let mut tpl = crsr.clust_read_tuple();
    tpl.write_u32(0, 7).unwrap();
    crsr.insert_row(&tpl).unwrap();
    drop(tpl);
    drop(crsr);
    trx.commit().unwrap();
    let old = o.table_id(&t).unwrap();
    let new = o.truncate_table(&t).unwrap();
    assert_ne!(old, new);
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&t).unwrap();
    assert_eq!(crsr.first(), Err(IbErr::EndOfIndex));
}
