//! Long values that are stored and freed one page at a time, with nothing
//! latched in between: what readers find there.

use std::sync::Arc;

use parking_lot::Mutex;
use rstest::rstest;

use super::{
    api0meet_tests::{begin, delete, find, start},
    *,
};
use crate::tests::test0event::Recorder;

/// Other bytes for each `version`, which can't be compressed.
fn value(version: u8, len: usize) -> Vec<u8> {
    let mut x = u64::from(version) + 1;
    let next = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    };
    (0..len).map(next).collect()
}

/// The versions of the row that a reader may find; `None` is no row.
#[derive(Default)]
struct Versions {
    committed: Option<u8>,
    /// Of the open transaction, or the same.
    newest: Option<u8>,
    /// Whether that transaction is about to commit.
    commits: bool,
    /// How often a dirty read has found no whole value.
    n_parts: usize,
    n_reads: usize,
}

struct Reads {
    e: Engine,
    len: usize,
    versions: Mutex<Versions>,
}

impl Reads {
    /// The version that a new transaction of `level` finds.
    async fn read(&self, level: TrxLevel) -> Option<u8> {
        let trx = self.e.trx_begin(level).await.unwrap();
        let mut c = self.e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut key = c.clust_search_tuple_create();
        key.write_u32(0, 1).unwrap();
        c.set_match_mode(MatchMode::Exact);
        let mut row = c.clust_read_tuple_create();
        let mut found =
            c.moveto(&key, SrchMode::Ge).await.into_result().map(drop);
        if found.is_ok() {
            found = c.read_row(&mut row).await;
        }
        drop(c);
        trx.commit().await.unwrap();
        if let Err(e) = found {
            assert_eq!(e.code(), DbErr::RecordNotFound, "{level:?}");
            return None;
        }
        let version = row.read_u32(1).unwrap().unwrap() as u8;
        let v = row.col_get_value(2).unwrap().unwrap_or_default();
        assert_eq!(v.len(), self.len, "{level:?}: length of {version}");
        assert!(v == value(version, self.len), "{level:?}: {version}");
        Some(version)
    }

    /// All kinds of readers, between two steps of the others.
    async fn read_all(&self) {
        for level in [TrxLevel::ReadCommitted, TrxLevel::RepeatableRead] {
            let found = self.read(level).await;
            let v = self.versions.lock();
            let is_right =
                found == v.committed || v.commits && found == v.newest;
            assert!(is_right, "{level:?}: {found:?}");
        }
        let found = self.read(TrxLevel::ReadUncommitted).await;
        let mut v = self.versions.lock();
        assert!(
            found.is_none() || found == v.committed || found == v.newest,
            "{found:?}"
        );
        v.n_reads += 1;
        if found.is_none() && v.committed.is_some() {
            v.n_parts += 1;
        }
    }

    /// Changes the row to `version` in a transaction.
    async fn change(&self, version: Option<u8>, commit: bool) {
        self.versions.lock().newest = version;
        let trx = begin(&self.e).await;
        if let Some(version) = version {
            let mut c = self.e.open_table("db/t", Some(&trx)).await.unwrap();
            let mut new = c.clust_read_tuple_create();
            new.write_u32(0, 1).unwrap();
            new.write_u32(1, version.into()).unwrap();
            let v = value(version, self.len);
            new.col_set_value(2, Some(&v)).unwrap();
            if self.versions.lock().committed.is_none() {
                c.insert_row(&new).await.unwrap();
            } else {
                find(&mut c, 1).await.unwrap();
                let mut old = c.clust_read_tuple_create();
                c.read_row(&mut old).await.unwrap();
                c.update_row(&old, &new).await.unwrap();
            }
        } else {
            delete(&self.e, &trx, "db/t", 1).await.unwrap();
        }
        if commit {
            self.versions.lock().commits = true;
            trx.commit().await.unwrap();
            let mut v = self.versions.lock();
            (v.committed, v.commits) = (version, false);
        } else {
            trx.rollback().await.unwrap();
            let mut v = self.versions.lock();
            v.newest = v.committed;
        }
    }
}

/// Readers come after each step of the statements, the rollbacks and the
/// purge. A consistent read finds the whole committed value, also when it
/// has to build the older version. A dirty read finds a whole value or none,
/// and never a part or a mixture.
#[rstest]
#[tokio::test]
async fn readers_between_any_two_pages(
    #[values(TblFmt::Compact, TblFmt::Dynamic)] format: TblFmt,
) {
    let dir = tempfile::tempdir().unwrap();
    let e = start(dir.path()).await;
    e.database_create("db").await.unwrap();
    let mut s = TableSchema::new("db/t", format, 0).unwrap();
    s.add_u32_col("a").unwrap();
    s.add_u32_col("b").unwrap();
    s.add_blob_col("v").unwrap();
    {
        let mut pk = s.add_index("PRIMARY").unwrap();
        pk.add_col("a", 0).unwrap();
        pk.set_clustered();
    }
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    drop(s);

    // Four pages.
    let len = 60_000;
    let reads =
        Arc::new(Reads { e: e.clone(), len, versions: Mutex::default() });
    let events = Recorder::default();
    let _listening = events.listen();
    let all = reads.clone();
    // One reader at a time; its own steps need none.
    let busy = Arc::new(tokio::sync::Mutex::new(()));
    events.between_steps(move || {
        let busy = busy.clone().try_lock_owned().ok()?;
        let all = all.clone();
        Some(Box::pin(async move {
            all.read_all().await;
            drop(busy);
        }))
    });
    reads.change(Some(1), false).await;
    reads.change(Some(2), true).await;
    reads.change(Some(3), false).await;
    reads.change(Some(4), true).await;
    let srv = e.srv().unwrap();
    let purged = async || {
        while srv.trx_sys.history_len() > 0 {
            srv.wake_purge();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    purged().await;
    reads.change(None, false).await;
    reads.change(None, true).await;
    purged().await;
    events.end_life();
    {
        let v = reads.versions.lock();
        println!("{} reads, {} of a part", v.n_reads, v.n_parts);
        assert!(v.n_reads >= 30, "only {} reads", v.n_reads);
        // Between any two of the four pages, when two updates store their value
        // and a rollback frees the one of the first.
        assert!(v.n_parts >= 9, "only {} reads of a part", v.n_parts);
    }
    drop((reads, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
