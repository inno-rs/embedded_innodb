//! The names of table files: a file gets the name of its table after the
//! commit.

use std::path::Path;

use rstest::rstest;
use tracing::Level;

use super::{
    api0lsn_tests::config_in,
    api0meet_tests::{begin, create, ddl, insert, rows, start},
    *,
};
use crate::{innodb::innodb0types::SpaceId, tests::test0logged::Logged};

/// The files of database `db`.
fn files(dir: &Path) -> Vec<String> {
    let files = std::fs::read_dir(dir.join("db")).unwrap();
    let name = |f: std::io::Result<std::fs::DirEntry>| {
        f.unwrap().file_name().into_string().unwrap()
    };
    let mut files: Vec<_> = files.map(name).collect();
    files.sort();
    files
}

fn space(e: &Engine, trx: &Trx, id: TableId) -> SpaceId {
    assert!(trx.schema_lock_is_exclusive());
    e.srv().unwrap().dict.table_get_on_id_in_cache(id.0).unwrap().space
}

/// `CREATE TABLE db/n (a INT UNSIGNED PRIMARY KEY)`.
async fn create_n(trx: &Trx) -> Result<TableId> {
    let mut s = TableSchema::new("db/n", TblFmt::Dynamic, 0)?;
    s.add_u32_col("a")?;
    let mut pk = s.add_index("PRIMARY")?;
    pk.add_col("a", 0)?;
    pk.set_clustered();
    trx.table_create(&s).await
}

/// A transaction creates a table and renames another one (tables C1, C2, C6).
/// The files get their names after the commit. If the process dies before
/// that, the start does it. If the transaction is undone, its file is deleted.
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_get_their_names_after_the_commit(
    #[values("commit", "rollback", "savepoint", "crash", "late crash")]
    end: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 0).await;
    assert_eq!(files(dir.path()), ["t.ibd", "u.ibd"]);
    let d = ddl(&e).await;
    d.savepoint_take(b"s").await.unwrap();
    let id = create_n(&d).await.unwrap();
    let new = format!("#ddl-{}.ibd", space(&e, &d, id));
    d.table_rename("db/t", "db/m").await.unwrap();
    assert_eq!(files(dir.path()), [&*new, "t.ibd", "u.ibd"]);
    match end {
        "commit" => d.commit().await.unwrap(),
        "rollback" => d.rollback().await.unwrap(),
        "savepoint" => {
            d.savepoint_rollback(Some(b"s")).await.unwrap();
            d.commit().await.unwrap();
        }
        "crash" => {
            // The commit of another one writes the log, and with it what `d`
            // did.
            d.schema_unlock().await.unwrap();
            let other = begin(&e).await;
            insert(&e, &other, "db/u", (1, 1, 0)).await.unwrap();
            other.commit().await.unwrap();
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            drop(d);
            assert_eq!(files(dir.path()), [&*new, "t.ibd", "u.ibd"]);
            e = start(dir.path()).await;
        }
        _ => {
            d.commit().await.unwrap();
            e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
            let db = dir.path().join("db");
            std::fs::rename(db.join("n.ibd"), db.join(&new)).unwrap();
            std::fs::rename(db.join("m.ibd"), db.join("t.ibd")).unwrap();
            e = start(dir.path()).await;
        }
    }
    let committed = matches!(end, "commit" | "late crash");
    if committed {
        assert_eq!(files(dir.path()), ["m.ibd", "n.ibd", "u.ibd"]);
        assert_eq!(rows(&e, "db/m").await.len(), 10);
        assert!(e.table_get_id("db/n").await.is_ok());
    } else {
        assert_eq!(files(dir.path()), ["t.ibd", "u.ibd"]);
        assert_eq!(rows(&e, "db/t").await.len(), 10);
        let d = ddl(&e).await;
        create_n(&d).await.unwrap();
        d.commit().await.unwrap();
        assert_eq!(files(dir.path()), ["n.ibd", "t.ibd", "u.ibd"]);
    }
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The undo of a single statement leaves the names of the files alone if the
/// table was created or renamed before it in the same transaction. After a
/// crash no file is left that has the name of the new table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undone_statement_names_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    create(&e, "db/u", false, 0).await;
    let d = ddl(&e).await;
    let id = create_n(&d).await.unwrap();
    let new = format!("#ddl-{}.ibd", space(&e, &d, id));
    d.table_rename("db/t", "db/m").await.unwrap();
    d.savepoint_take(b"s").await.unwrap();
    for name in ["db/n", "db/m"] {
        let mut i = d.index_schema_create("again", name).await.unwrap();
        i.add_col("a", 0).unwrap();
        d.index_create(&i).await.unwrap();
    }
    d.savepoint_rollback(Some(b"s")).await.unwrap();
    assert_eq!(files(dir.path()), [&*new, "t.ibd", "u.ibd"]);
    // The commit of another one writes the log.
    d.schema_unlock().await.unwrap();
    let other = begin(&e).await;
    insert(&e, &other, "db/u", (1, 1, 0)).await.unwrap();
    other.commit().await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    drop(d);
    let e = start(dir.path()).await;
    assert_eq!(files(dir.path()), ["t.ibd", "u.ibd"]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// The start deletes a file whose name says that its table was never
/// committed, unless a table has its space, for which the first page counts and
/// not the name. Not with `force_recovery`, and no other files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_deletes_files_without_a_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let db = dir.path().join("db");
    // Page 0 of the last one says 902.
    let mut other = std::fs::read(db.join("t.ibd")).unwrap();
    for at in [34, 38] {
        other[at..at + 4].copy_from_slice(&902u32.to_be_bytes());
    }
    let left: [(&str, &[u8]); 3] = [
        ("#ddl-900.ibd", b""),
        ("#ddl-901.ibd", &[0; 65536]),
        ("#ddl-902.ibd", &other),
    ];
    for (name, bytes) in left {
        std::fs::write(db.join(name), bytes).unwrap();
    }
    let foreign = ["#ddl-.ibd", "#ddl-07.ibd", "#ddl-7", "#ddl-x.ibd"];
    for name in foreign {
        std::fs::write(db.join(name), b"of the user").unwrap();
    }
    // The file of the table, with the number of another space.
    std::fs::rename(db.join("t.ibd"), db.join("#ddl-903.ibd")).unwrap();
    let all = files(dir.path());
    assert_eq!(all.len(), 8);

    let mut c = config_in(dir.path());
    c.set("force_recovery", CfgValue::Ulint(1)).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert_eq!(files(dir.path()), all);

    // The name of the table is taken, so its file keeps the wrong one.
    std::fs::write(db.join("t.ibd"), b"of the user").unwrap();
    let e = start(dir.path()).await;
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    assert!(db.join("#ddl-903.ibd").exists());
    std::fs::remove_file(db.join("t.ibd")).unwrap();

    let e = start(dir.path()).await;
    let mut want = foreign.to_vec();
    want.push("t.ibd");
    assert_eq!(files(dir.path()), want);
    assert_eq!(rows(&e, "db/t").await.len(), 10);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Files that belong to no table have the names of a new and of a renamed one
/// (tables C3, H23). They stay as they are, and the tables work. Once they are
/// gone, the next start gives the names to the files of the tables. The log
/// says so.
#[test]
fn a_table_whose_file_name_is_taken() {
    let log = Logged::of(Level::WARN, || {
        let mut rt = tokio::runtime::Builder::new_current_thread();
        rt.enable_all()
            .build()
            .unwrap()
            .block_on(files_whose_names_are_taken());
    });
    for name in ["db/m", "db/n"] {
        let warning = format!("the file of table {name} (space");
        assert!(log.contains(&warning), "{log}");
    }
}

async fn files_whose_names_are_taken() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let db = dir.path().join("db");
    let taken = ["m.ibd", "n.ibd"];
    for name in taken {
        std::fs::write(db.join(name), b"of the user").unwrap();
    }
    create(&e, "db/n", false, 20).await;
    let d = ddl(&e).await;
    d.table_rename("db/t", "db/m").await.unwrap();
    d.commit().await.unwrap();
    e.shutdown(ShutdownMode::NoBufpoolFlush).await.unwrap();
    for removed in [false, true] {
        let e = start(dir.path()).await;
        assert_eq!(rows(&e, "db/m").await.len(), 10);
        assert_eq!(rows(&e, "db/n").await.len(), 20);
        e.shutdown(ShutdownMode::Normal).await.unwrap();
        for name in taken {
            let file = db.join(name);
            if !removed {
                assert_eq!(std::fs::read(&file).unwrap(), b"of the user");
                std::fs::remove_file(file).unwrap();
            }
        }
    }
    assert_eq!(files(dir.path()), taken);
}

/// The names of tables that the engine refuses, and a database that is not
/// there. The transaction goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_that_no_file_can_have() {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    create(&e, "db/t", false, 10).await;
    let r = TableSchema::new("db/#ddl-7", TblFmt::Dynamic, 0).map(drop);
    assert_eq!(r.unwrap_err().code(), DbErr::DataMismatch);
    let d = ddl(&e).await;
    for (name, code) in
        [("db/#ddl-7", DbErr::DataMismatch), ("nodb/t", DbErr::Error)]
    {
        let r = d.table_rename("db/t", name).await;
        assert_eq!(r.unwrap_err().code(), code, "{name}");
    }
    d.table_rename("db/t", "db/ddl-7").await.unwrap();
    d.commit().await.unwrap();
    assert_eq!(rows(&e, "db/ddl-7").await.len(), 10);
    assert_eq!(files(dir.path()), ["ddl-7.ibd"]);
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
