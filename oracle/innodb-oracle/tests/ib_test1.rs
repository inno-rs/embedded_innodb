//! Port of upstream `tests/ib_test1.c` to the oracle wrapper:
//!
//! ```sql
//! CREATE TABLE t(c1 VARCHAR(31), c2 VARCHAR(31), c3 INT UNSIGNED,
//!                PRIMARY KEY(c1, c2));
//! INSERT ...;  SELECT *;
//! UPDATE t SET c3 = c3 + 100 WHERE c1 = 'a';  SELECT *;
//! DELETE FROM t WHERE c1 = 'b' AND c2 = 'z';  SELECT *;
//! DROP TABLE t;
//! ```

use innodb_oracle::{
    ColAttr, ColType, Cursor, IbErr, LockMode, Oracle, SearchMode,
    TableFormat, TrxLevel,
};

const IN_ROWS: &[(&str, &str, u32)] = &[
    ("a", "t", 1),
    ("b", "u", 2),
    ("c", "b", 3),
    ("d", "n", 4),
    ("e", "s", 5),
    ("e", "j", 6),
    ("d", "f", 7),
    ("c", "n", 8),
    ("b", "z", 9),
    ("a", "i", 10),
];

type Row = (String, String, u32);

fn create_table(o: &Oracle, name: &str) {
    let mut sch =
        o.table_schema(name, TableFormat::Compact, 0).expect("table schema");
    sch.add_col("c1", ColType::Varchar, ColAttr::NONE, 31).unwrap();
    sch.add_col("c2", ColType::Varchar, ColAttr::NONE, 31).unwrap();
    sch.add_col("c3", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    {
        let mut idx = sch.add_index("c1_c2").unwrap();
        idx.add_col("c1", 0).unwrap();
        idx.add_col("c2", 0).unwrap();
        idx.set_clustered().unwrap();
    }
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    trx.create_table(&sch).expect("create table");
    trx.commit().unwrap();
}

fn insert_rows(crsr: &Cursor<'_>) {
    let mut tpl = crsr.clust_read_tuple();
    for &(c1, c2, c3) in IN_ROWS {
        tpl.set_str(0, c1).unwrap();
        tpl.set_str(1, c2).unwrap();
        tpl.set_bytes(2, &c3.to_ne_bytes()).unwrap();
        crsr.insert_row(&tpl).unwrap();
        tpl.clear();
    }
}

/// `SELECT * FROM t`, in clustered-index order.
fn do_query(crsr: &Cursor<'_>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut tpl = crsr.clust_read_tuple();
    crsr.first().unwrap();
    loop {
        match crsr.read_row(&mut tpl) {
            Ok(()) => {}
            Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
            Err(e) => panic!("read_row: {e}"),
        }
        rows.push((
            tpl.get_string(0).unwrap(),
            tpl.get_string(1).unwrap(),
            tpl.read_u32(2).unwrap(),
        ));
        match crsr.next() {
            Ok(()) => {}
            Err(IbErr::RecordNotFound | IbErr::EndOfIndex) => break,
            Err(e) => panic!("next: {e}"),
        }
        tpl.clear();
    }
    rows
}

/// `UPDATE t SET c3 = c3 + 100 WHERE c1 = 'a'`.
fn update_a_row(crsr: &Cursor<'_>) {
    let mut key = crsr.sec_search_tuple();
    key.set_str(0, "a").unwrap();
    let res = crsr.moveto(&key, SearchMode::Ge).unwrap();
    // Positioned on a record greater than the (prefix) search key.
    assert_eq!(res, -1);
    drop(key);

    let mut old = crsr.clust_read_tuple();
    let mut new = crsr.clust_read_tuple();
    loop {
        crsr.read_row(&mut old).unwrap();
        if old.get_bytes(0).unwrap() != b"a" {
            break;
        }
        new.copy_from(&old).unwrap();
        let meta = old.col_meta(2);
        assert_ne!(meta.data_len, innodb_oracle::SQL_NULL);
        let c3 = old.read_u32(2).unwrap();
        new.write_u32(2, c3 + 100).unwrap();
        crsr.update_row(&old, &new).unwrap();
        // Since we are searching for "a" it must always succeed.
        crsr.next().unwrap();
        old.clear();
        new.clear();
    }
}

/// `DELETE FROM t WHERE c1 = 'b' AND c2 = 'z'`.
fn delete_a_row(crsr: &Cursor<'_>) {
    let mut key = crsr.sec_search_tuple();
    key.set_str(0, "b").unwrap();
    key.set_str(1, "z").unwrap();
    let res = crsr.moveto(&key, SearchMode::Ge).unwrap();
    assert_eq!(res, 0, "must be positioned on the exact row");
    drop(key);
    crsr.delete_row().unwrap();
}

fn sorted_input() -> Vec<Row> {
    let mut rows: Vec<Row> = IN_ROWS
        .iter()
        .map(|&(a, b, c)| (a.to_owned(), b.to_owned(), c))
        .collect();
    rows.sort();
    rows
}

#[test]
fn ib_test1() {
    let version = innodb_oracle::api_version();
    assert_eq!(version >> 32, 3, "API current version");

    let o = Oracle::acquire();
    let table = o.table_name("t");
    create_table(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    crsr.lock(LockMode::IntentionExclusive).unwrap();

    insert_rows(&crsr);
    let mut expected = sorted_input();
    assert_eq!(do_query(&crsr), expected);

    update_a_row(&crsr);
    for row in expected.iter_mut().filter(|r| r.0 == "a") {
        row.2 += 100;
    }
    assert_eq!(do_query(&crsr), expected);

    delete_a_row(&crsr);
    expected.retain(|r| !(r.0 == "b" && r.1 == "z"));
    assert_eq!(do_query(&crsr), expected);
    assert_eq!(expected.len(), 9);

    crsr.close().unwrap();
    trx.commit().unwrap();

    // The committed state is visible to a new transaction.
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    assert_eq!(do_query(&crsr), expected);
    drop(crsr);
    trx.commit().unwrap();

    o.drop_table(&table).unwrap();
}

#[test]
fn rollback_discards_inserts() {
    let o = Oracle::acquire();
    let table = o.table_name("t");
    create_table(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    insert_rows(&crsr);
    assert_eq!(do_query(&crsr).len(), IN_ROWS.len());
    drop(crsr);
    trx.rollback().unwrap();

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    assert_eq!(crsr.first(), Err(IbErr::EndOfIndex));
    drop(crsr);
    trx.commit().unwrap();
}

#[test]
fn reverse_scan_with_prev() {
    let o = Oracle::acquire();
    let table = o.table_name("t");
    create_table(&o, &table);

    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&table).unwrap();
    insert_rows(&crsr);

    let mut tpl = crsr.clust_read_tuple();
    let mut rows = Vec::new();
    crsr.last().unwrap();
    loop {
        crsr.read_row(&mut tpl).unwrap();
        rows.push((
            tpl.get_string(0).unwrap(),
            tpl.get_string(1).unwrap(),
            tpl.read_u32(2).unwrap(),
        ));
        tpl.clear();
        match crsr.prev() {
            Ok(()) => {}
            Err(IbErr::EndOfIndex | IbErr::RecordNotFound) => break,
            Err(e) => panic!("prev: {e}"),
        }
    }
    let mut expected = sorted_input();
    expected.reverse();
    assert_eq!(rows, expected);
}
