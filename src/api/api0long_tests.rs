//! Long values that are stored and freed one page at a time, with nothing
//! latched in between: what readers find there.

use std::sync::Arc;

use parking_lot::Mutex;
use rstest::rstest;

use super::{
    api0ahead_tests::table,
    api0meet_tests::{begin, delete, find, start},
    *,
};
use crate::{
    btr::{btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    mtr::mtr0env::EnvMtr,
    row::row0vers::{held_user_rec, newest_whole_version},
    tests::test0event::Recorder,
};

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
    /// What a dirty read may find. The last one is the newest.
    dirty: Vec<Option<u8>>,
    /// Whether the open transaction is about to commit.
    commits: bool,
    /// Whether the open transaction is rolled back.
    is_undone: bool,
    /// How often a dirty read has found the version before the newest one.
    n_older: usize,
    n_reads: usize,
}

struct Reads {
    e: Engine,
    len: usize,
    versions: Mutex<Versions>,
}

impl Reads {
    /// The version that a new transaction of `level` finds, by the primary key
    /// or by the index of `b`, the number of the version.
    async fn read(&self, level: TrxLevel, by_b: bool) -> Option<u8> {
        let trx = self.e.trx_begin(level).await.unwrap();
        let mut c = self.e.open_table("db/t", Some(&trx)).await.unwrap();
        let mut row = c.clust_read_tuple_create();
        let mut found = if by_b {
            c = c.open_index_using_name("by_b").await.unwrap();
            c.set_cluster_access();
            c.first().await
        } else {
            let mut key = c.clust_search_tuple_create();
            key.write_u32(0, 1).unwrap();
            c.set_match_mode(MatchMode::Exact);
            c.moveto(&key, SrchMode::Ge).await.into_result().map(drop)
        };
        if found.is_ok() {
            found = c.read_row(&mut row).await;
        }
        drop(c);
        trx.commit().await.unwrap();
        if let Err(e) = found {
            let none = [DbErr::RecordNotFound, DbErr::EndOfIndex];
            assert!(none.contains(&e.code()), "{level:?}: {e}");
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
            for by_b in [false, true] {
                let found = self.read(level, by_b).await;
                let v = self.versions.lock();
                let is_right = found == v.committed
                    || v.commits && found == *v.dirty.last().unwrap();
                assert!(is_right, "{level:?}, {by_b}: {found:?}");
            }
        }
        let level = TrxLevel::ReadUncommitted;
        let found = self.read(level, false).await;
        let by_b = self.read(level, true).await;
        {
            let mut v = self.versions.lock();
            assert!(
                v.dirty.contains(&found),
                "{found:?}, not of {:?}",
                v.dirty
            );
            let is_older =
                found.is_some() && found != *v.dirty.last().unwrap();
            if is_older && !v.is_undone {
                // The entry of the version before is still there.
                assert_eq!(by_b, found);
                v.n_older += 1;
            } else {
                // A statement changes the row first, and then the entry in the
                // other index, so in between the entry leads to no row.
                let is_right = by_b.is_none() || v.dirty.contains(&by_b);
                assert!(is_right, "{by_b:?}, not of {:?}", v.dirty);
            }
            v.n_reads += 1;
        }
        // What a dirty read gets that has found the row before it was deleted.
        // Purge has perhaps removed the undo record and a part of the value.
        let (srv, t) = (self.e.srv().unwrap(), table(&self.e, "db/t").await);
        let def = &t.clust().def;
        let step = |io: &mut EnvMtr<'_>| {
            let mut pcur = BtrPcur::new(def);
            pcur.try_open_at_index_side(io, true, def, BTR_SEARCH_LEAF)?;
            pcur.try_move_to_next(io)?;
            let Some(rec) = held_user_rec(io, t.clust(), &pcur)? else {
                return Ok(());
            };
            newest_whole_version(&srv.trx_sys, &t, rec).map(drop)
        };
        srv.io.read_step(step).await.unwrap();
    }

    /// Changes the row to one of `versions` after the other in a transaction.
    async fn change(&self, versions: &[Option<u8>], commit: bool) {
        let committed = self.versions.lock().committed;
        let trx = begin(&self.e).await;
        let mut before = committed;
        for &version in versions {
            self.versions.lock().dirty = vec![before, version];
            if let Some(version) = version {
                let mut c =
                    self.e.open_table("db/t", Some(&trx)).await.unwrap();
                let mut new = c.clust_read_tuple_create();
                new.write_u32(0, 1).unwrap();
                new.write_u32(1, version.into()).unwrap();
                let v = value(version, self.len);
                new.col_set_value(2, Some(&v)).unwrap();
                if before.is_none() {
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
            before = version;
        }
        if commit {
            self.versions.lock().commits = true;
            trx.commit().await.unwrap();
            let mut v = self.versions.lock();
            (v.committed, v.commits) = (before, false);
        } else {
            let mut all = versions.to_vec();
            all.push(committed);
            {
                let mut v = self.versions.lock();
                (v.dirty, v.is_undone) = (all, true);
            }
            trx.rollback().await.unwrap();
        }
        let mut v = self.versions.lock();
        (v.dirty, v.is_undone) = (vec![v.committed], false);
    }
}

/// Readers come after each step of the statements, the rollbacks and the
/// purge. A consistent read finds the whole committed value, also when it
/// has to build the older version. A dirty read finds the newest whole version,
/// and never a part or a mixture. It misses the row only if there is none.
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
    s.add_index("by_b").unwrap().add_col("b", 0).unwrap();
    let trx = begin(&e).await;
    trx.schema_lock_exclusive().await.unwrap();
    trx.table_create(&s).await.unwrap();
    trx.commit().await.unwrap();
    drop(s);

    // Four pages.
    let len = 60_000;
    let versions = Versions { dirty: vec![None], ..Versions::default() };
    let versions = Mutex::new(versions);
    let reads = Arc::new(Reads { e: e.clone(), len, versions });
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
    reads.change(&[Some(1)], false).await;
    reads.change(&[Some(2)], true).await;
    reads.change(&[Some(3)], false).await;
    reads.change(&[Some(4)], true).await;
    // Two versions that aren't committed, and a row that comes back.
    reads.change(&[Some(5), Some(6)], false).await;
    reads.change(&[Some(7), Some(8)], true).await;
    reads.change(&[None, Some(9), Some(10)], false).await;
    reads.change(&[None, Some(11)], true).await;
    let srv = e.srv().unwrap();
    let purged = async || {
        // A reader that panics ends the purge.
        for _ in 0..10_000 {
            if srv.trx_sys.history_len() == 0 {
                return;
            }
            srv.wake_purge();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the purge doesn't end");
    };
    purged().await;
    reads.change(&[None], false).await;
    reads.change(&[None], true).await;
    purged().await;
    events.end_life();
    {
        let v = reads.versions.lock();
        println!("{} reads, {} of an older version", v.n_reads, v.n_older);
        assert!(v.n_reads >= 60, "only {} reads", v.n_reads);
        // Between any two of the four pages of the five updates.
        assert!(v.n_older >= 15, "only {}", v.n_older);
    }
    drop((reads, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
