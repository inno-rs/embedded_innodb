//! Long values that are stored and freed one page at a time, with nothing
//! latched in between: what readers find there.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use parking_lot::Mutex;
use rstest::rstest;

use super::{
    api0ahead_tests::table,
    api0lsn_tests::config_in,
    api0meet_tests::{begin, create, delete, find},
    *,
};
use crate::{
    btr::{btr0pcur::BtrPcur, btr0types::BTR_SEARCH_LEAF},
    mtr::mtr0env::EnvMtr,
    row::row0vers::{held_user_rec, newest_whole_version},
    tests::test0event::{Recorder, in_read_hook},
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
    /// Held while a reader reads. Everybody else, also the purge, waits then at
    /// the end of a step, so the row doesn't change under the reader.
    turn: tokio::sync::Mutex<()>,
}

tokio::task_local! {
    /// The reader's own steps don't wait for it.
    static READS: ();
}

impl Reads {
    /// Says what readers may find from now on. No reader is under way.
    async fn expect(&self, f: impl FnOnce(&mut Versions)) {
        let _turn = self.turn.lock().await;
        f(&mut self.versions.lock());
    }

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
            self.expect(|v| v.dirty = vec![before, version]).await;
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
            self.expect(|v| v.commits = true).await;
            trx.commit().await.unwrap();
            self.expect(|v| (v.committed, v.commits) = (before, false)).await;
        } else {
            let mut all = versions.to_vec();
            all.push(committed);
            self.expect(|v| (v.dirty, v.is_undone) = (all, true)).await;
            trx.rollback().await.unwrap();
        }
        self.expect(|v| (v.dirty, v.is_undone) = (vec![v.committed], false))
            .await;
    }
}

/// Readers come after each step of the statements, the rollbacks and the
/// purge. A consistent read finds the whole committed value, also when it
/// has to build the older version. A dirty read finds the newest whole version,
/// and never a part or a mixture. It misses the row only if there is none.
/// With a value that is larger than the log, they come after some of the steps.
#[rstest]
// Four pages.
#[case(60_000, 1)]
#[case(5 << 19, 37)]
#[tokio::test]
async fn readers_between_any_two_pages(
    #[values(TblFmt::Compact, TblFmt::Dynamic)] format: TblFmt,
    #[case] len: usize,
    #[case] every: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    // Two files.
    config.set_int("log_file_size", 1 << 20).unwrap();
    let e = Engine::startup(config, Some("Barracuda")).await.unwrap();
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

    let versions = Versions { dirty: vec![None], ..Versions::default() };
    let versions = Mutex::new(versions);
    let turn = tokio::sync::Mutex::default();
    let reads = Arc::new(Reads { e: e.clone(), len, versions, turn });
    let events = Recorder::default();
    let _listening = events.listen();
    let all = reads.clone();
    let n_steps = AtomicUsize::new(0);
    events.between_steps(move || {
        // The reader may wait for a page that another task reads.
        if READS.try_with(|_| ()).is_ok() || in_read_hook() {
            return None;
        }
        let n = n_steps.fetch_add(1, Ordering::Relaxed);
        let all = all.clone();
        Some(Box::pin(async move {
            let _turn = all.turn.lock().await;
            if n.is_multiple_of(every) {
                READS.scope((), all.read_all()).await;
            }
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
    // A task of the engine may still have a reader.
    drop(reads.turn.lock().await);
    {
        let v = reads.versions.lock();
        println!("{} reads, {} of an older version", v.n_reads, v.n_older);
        assert!(v.n_reads >= 60, "only {} reads", v.n_reads);
        // With four pages, between any two of them in the five updates.
        assert!(v.n_older >= 15, "only {}", v.n_older);
    }
    drop((reads, srv));
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}

/// Several threads store, change and undo values that are larger than the log,
/// at the same time. None of them waits for ever, and each value is whole, also
/// after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn threads_store_values_larger_than_the_log() {
    const LEN: usize = 5 << 19;
    let dir = tempfile::tempdir().unwrap();
    let start = async || {
        let mut config = config_in(dir.path());
        // Two files.
        config.set_int("log_file_size", 1 << 20).unwrap();
        Engine::startup(config, Some("Barracuda")).await.unwrap()
    };
    let e = start().await;
    create(&e, "db/t", false, 0).await;
    let first_lsn = e.current_lsn().unwrap();
    let tasks: Vec<_> = (0..8)
        .map(|id: u32| {
            let e = e.clone();
            tokio::spawn(async move {
                for (version, commit) in [(1, true), (2, false), (3, true)] {
                    let trx = begin(&e).await;
                    let mut c =
                        e.open_table("db/t", Some(&trx)).await.unwrap();
                    let mut new = c.clust_read_tuple_create();
                    new.write_u32(0, id).unwrap();
                    new.write_u32(1, version).unwrap();
                    let v = value(10 * id as u8 + version as u8, LEN);
                    new.col_set_value(2, Some(&v)).unwrap();
                    if version == 1 {
                        c.insert_row(&new).await.unwrap();
                    } else {
                        find(&mut c, id).await.unwrap();
                        let mut old = c.clust_read_tuple_create();
                        c.read_row(&mut old).await.unwrap();
                        c.update_row(&old, &new).await.unwrap();
                    }
                    drop(c);
                    match commit {
                        true => trx.commit().await.unwrap(),
                        false => trx.rollback().await.unwrap(),
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let written = e.current_lsn().unwrap() - first_lsn;
    assert!(written > 8 * 3 * LEN as u64, "only {written} bytes of log");
    let check = async |e: &Engine| {
        let trx = begin(e).await;
        for id in 0..8 {
            let mut c = e.open_table("db/t", Some(&trx)).await.unwrap();
            find(&mut c, id).await.unwrap();
            let mut row = c.clust_read_tuple_create();
            c.read_row(&mut row).await.unwrap();
            assert_eq!(row.read_u32(1).unwrap(), Some(3));
            let v = row.col_get_value(2).unwrap().unwrap();
            assert!(v == value(10 * id as u8 + 3, LEN), "row {id}");
        }
        trx.commit().await.unwrap();
    };
    check(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
    let e = start().await;
    check(&e).await;
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
