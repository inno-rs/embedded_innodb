//! Tests of the log free-space margins, checkpoint scheduling and the
//! background task.
#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::Arc,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use parking_lot::Mutex;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use tokio::time::timeout;

    use crate::{
        buf::buf0checksum::buf_flush_init_for_writing,
        innodb::innodb0types::{DbErr, Lsn},
        log::{
            log0apply::recv_apply_log_rec_body,
            log0group::LogGroupGeometry,
            log0log::{
                Log, LogAges, LogBackgroundTask, Preflush, PreflushFuture,
                log_calc_max_ages,
            },
            log0recovery::{
                LogFiles, RecoveryConfig, recv_recovery_from_checkpoint_start,
            },
            log0recv::{MlogBody, MlogRecord, encode_mtr_group},
            log0room::LOG_ROOM_PER_TASK,
            log0room::LogRoom,
            log0store::{MemPageStore, PageBuf, PageStore, page_buf_zeroed},
        },
        mtr::mtr0types::MlogType,
        os::{os0io::default_backend, with_own_thread},
    };

    #[test]
    fn max_ages_match_the_reference() {
        // Two 5 MB files, computed with log_calc_max_ages' arithmetic.
        let ages =
            log_calc_max_ages(&LogGroupGeometry::new(2, 5 << 20)).unwrap();
        assert_eq!(
            ages,
            LogAges {
                log_group_capacity: 9_433_498,
                max_modified_age_async: 6_809_565,
                max_modified_age_sync: 7_295_963,
                max_checkpoint_age_async: 7_539_162,
                max_checkpoint_age: 7_782_360,
            }
        );
        // Too small: the free space reserved for threads is more than
        // half of the capacity.
        assert!(
            log_calc_max_ages(&LogGroupGeometry::new(2, 512 << 10)).is_none()
        );
    }

    /// A frame, its oldest unflushed modification and its newest one.
    type Frame = (PageBuf, Option<Lsn>, Lsn);

    /// A buffer pool of a few pages over a [`MemPageStore`].
    struct Pool {
        log: Arc<Log>,
        store: MemPageStore,
        /// page -> (frame, oldest unflushed modification, newest)
        pages: Mutex<BTreeMap<u32, Frame>>,
        n_batches: Mutex<usize>,
        /// The next calls of `sync_data_files` that fail.
        n_failures: Mutex<usize>,
    }

    impl Preflush for Pool {
        fn oldest_modification(&self) -> Option<Lsn> {
            self.pages.lock().values().filter_map(|p| p.1).min()
        }

        fn flush_list(
            &self,
            lsn_limit: Lsn,
            _sync: bool,
        ) -> PreflushFuture<'_, bool> {
            Box::pin(async move {
                *self.n_batches.lock() += 1;
                let batch: Vec<_> = self
                    .pages
                    .lock()
                    .iter_mut()
                    .filter(|(_, p)| p.1.is_some_and(|o| o < lsn_limit))
                    .map(|(&n, p)| {
                        p.1 = None;
                        let mut frame = p.0.clone();
                        buf_flush_init_for_writing(&mut frame, p.2, true);
                        (n, frame, p.2)
                    })
                    .collect();
                for (n, frame, newest) in batch {
                    self.log.flush_up_to(newest).await?;
                    self.store.write_page(0, n, &frame).await?;
                }
                self.store.flush().await?;
                Ok(true)
            })
        }

        fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
            Box::pin(async move {
                {
                    let mut n = self.n_failures.lock();
                    if *n > 0 {
                        *n -= 1;
                        return Err(DbErr::IoError);
                    }
                }
                self.store.flush().await
            })
        }
    }

    impl Pool {
        async fn mtr(&self, rng: &mut ChaCha8Rng) -> Result<Lsn, DbErr> {
            self.log.free_check(self).await?;
            let page_no = rng.random_range(0..8);
            let len = rng.random_range(100..2000);
            let offset = rng.random_range(38..16000 - len) as u16;
            let rec = MlogRecord::new(
                MlogType::MLogWriteString,
                0,
                page_no,
                MlogBody::WriteString {
                    offset,
                    data: (0..len).map(|_| rng.random()).collect(),
                },
            );
            let bytes = encode_mtr_group(std::slice::from_ref(&rec));
            // As Mtr::commit: the page joins the flush list under the
            // log mutex.
            let r = self.log.append_with(&bytes, |r| {
                let mut pages = self.pages.lock();
                let p = pages.get_mut(&page_no).unwrap();
                recv_apply_log_rec_body(&rec, &mut p.0[..]).unwrap();
                p.1.get_or_insert(r.start_lsn);
                p.2 = r.end_lsn;
                r
            });
            Ok(r.end_lsn)
        }
    }

    async fn pool(
        dir: &std::path::Path,
        geometry: LogGroupGeometry,
    ) -> Arc<Pool> {
        let store = MemPageStore::new();
        store.create_space(0, 8);
        let log = Arc::new(
            Log::create(&*default_backend(), dir, geometry, 256 * 1024)
                .await
                .unwrap(),
        );
        let pages =
            (0..8).map(|n| (n, (page_buf_zeroed(), None, 0))).collect();
        let pool = Arc::new(Pool {
            log,
            store,
            pages: Mutex::new(pages),
            n_batches: Mutex::new(0),
            n_failures: Mutex::new(0),
        });
        pool.log.make_checkpoint_at(&*pool, None, true).await.unwrap();
        pool
    }

    /// The rooms of many tasks fit into the log together. Who finds none
    /// waits for one that is given back, and nobody overtakes it.
    #[tokio::test]
    async fn rooms_never_add_up_to_more_than_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 1 << 20);
        let pool = pool(dir.path(), geometry).await;
        let log = &pool.log;
        let first = log.room(&*pool, LOG_ROOM_PER_TASK).await.unwrap();
        let mut rooms = vec![first];
        while let Some(room) = log.try_room(LOG_ROOM_PER_TASK) {
            rooms.push(room);
            assert!(rooms.len() < 100, "there is always room");
        }
        let n = log.max_room() / LOG_ROOM_PER_TASK;
        assert!((n - 1..=n).contains(&(rooms.len() as u64)));

        let large = 3 * LOG_ROOM_PER_TASK;
        let mut wait = Box::pin(log.room(&*pool, large));
        let soon = Duration::from_millis(20);
        for _ in 0..2 {
            assert!(timeout(soon, &mut wait).await.is_err());
            drop(rooms.pop());
        }
        assert!(timeout(soon, &mut wait).await.is_err());
        // There is room for a small one, but it isn't its turn.
        assert!(log.try_room(LOG_ROOM_PER_TASK).is_none());
        drop(rooms.pop());
        drop(rooms.pop());
        let _large = timeout(Duration::from_secs(10), wait).await.unwrap();
    }

    /// [`Log::try_room`], again and again while the buffer is too full. The
    /// write that repairs that was started in the background.
    async fn room_beside_writes(log: &Log) -> Option<LogRoom> {
        loop {
            let room = log.try_room(LOG_ROOM_PER_TASK);
            if room.is_some() || log.overfull().is_none() {
                return room;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Who never waits gets room while the log buffer is being written, as
    /// often as that is necessary. It gets none as soon as pages may have to
    /// be flushed. If there are none, it goes on until a checkpoint is due.
    #[tokio::test]
    async fn room_without_waiting_ends_when_a_checkpoint_is_due() {
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 1 << 20);
        let ages = log_calc_max_ages(&geometry).unwrap();
        let pool = pool(dir.path(), geometry).await;
        let log = &pool.log;
        let group = [1; 1000];
        // The buffer has 256 KB.
        assert!(ages.max_modified_age_async > 3 * (256 << 10));
        let end = std::time::Instant::now() + Duration::from_secs(60);
        for _ in 0..3 {
            let start = log.last_checkpoint_lsn();
            for limit in
                [ages.max_modified_age_async, ages.max_checkpoint_age_async]
            {
                while let Some(_room) = room_beside_writes(log).await {
                    assert!(std::time::Instant::now() < end, "no write");
                    log.append(&group);
                }
                let age = log.get_lsn() - start;
                assert!(age > limit && age < limit + 1100, "{age} {ages:?}");
                assert_eq!(log.last_checkpoint_lsn(), start);
                drop(log.room(&*pool, LOG_ROOM_PER_TASK).await.unwrap());
            }
            assert!(log.last_checkpoint_lsn() > start);
        }
    }

    /// The log remembers how old the pages in the pool are. After the oldest
    /// one is flushed, the next one says when there is no more room without
    /// waiting.
    #[tokio::test]
    async fn room_without_waiting_ends_when_the_next_page_is_old() {
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 1 << 20);
        let limit =
            log_calc_max_ages(&geometry).unwrap().max_modified_age_async;
        let pool = pool(dir.path(), geometry).await;
        let log = &pool.log;
        let fill = async |bytes| {
            let end = log.get_lsn() + bytes;
            while log.get_lsn() < end
                && room_beside_writes(log).await.is_some()
            {
                log.append(&[1; 1000]);
            }
            log.get_lsn()
        };
        let mut oldest = Vec::new();
        for page_no in 0..3 {
            let lsn = log.get_lsn();
            pool.pages.lock().get_mut(&page_no).unwrap().1 = Some(lsn);
            oldest.push(lsn);
            fill(20_000).await;
        }
        for lsn in oldest {
            let age = fill(u64::MAX / 2).await - lsn;
            assert!(age > limit && age < limit + 1100, "{age} {limit}");
            // This flushes the page. The next append sees only the old age.
            drop(log.room(&*pool, LOG_ROOM_PER_TASK).await.unwrap());
            let next = fill(u64::MAX / 2).await - lsn;
            assert!(next < age + 1100, "{next} {age}");
            drop(log.room(&*pool, LOG_ROOM_PER_TASK).await.unwrap());
        }
    }

    /// A write of the log buffer can't begin outside of the runtime. Then
    /// there is no room without waiting, until somebody else has begun it.
    #[tokio::test]
    async fn a_thread_without_a_runtime_starts_no_write() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(dir.path(), LogGroupGeometry::new(2, 1 << 20)).await;
        let log = &pool.log;
        let has_room = || {
            std::thread::scope(|s| {
                let room = s.spawn(|| log.try_room(LOG_ROOM_PER_TASK));
                room.join().unwrap().is_some()
            })
        };
        drop(log.try_room(LOG_ROOM_PER_TASK).unwrap());
        assert!(has_room());
        while !log.check_flush_or_checkpoint() {
            log.append(&[1; 1000]);
        }
        assert!(!has_room());
        // One task is enough.
        for _ in 0..3 {
            assert!(log.try_room(LOG_ROOM_PER_TASK).is_some());
            assert!(has_room());
            log.append(&[1; 1000]);
        }
        let tasks = tokio::runtime::Handle::current().metrics();
        assert_eq!(tasks.num_alive_tasks(), 1);
    }

    /// A caller writes the log itself before the task that was started for that
    /// runs. When the buffer is half full again, the next task starts.
    #[tokio::test]
    async fn a_caller_that_writes_itself_makes_way_for_the_next_task() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(dir.path(), LogGroupGeometry::new(2, 1 << 20)).await;
        let log = &pool.log;
        drop(log.try_room(LOG_ROOM_PER_TASK).unwrap());
        let tasks = tokio::runtime::Handle::current().metrics();
        for n_tasks in 1..=2 {
            while !log.check_flush_or_checkpoint() {
                log.append(&[1; 1000]);
            }
            // No task runs before this one waits.
            assert!(log.try_room(LOG_ROOM_PER_TASK).is_some());
            assert_eq!(tasks.num_alive_tasks(), n_tasks);
            let mut write = Box::pin(log.write_to(log.get_lsn(), false));
            let mut cx = Context::from_waker(Waker::noop());
            let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
            assert_eq!(r, Poll::Ready(Ok(())));
        }
        while tasks.num_alive_tasks() > 0 {
            tokio::task::yield_now().await;
        }
        log.append(&[1; 1000]);
        log.flush_up_to(log.get_lsn()).await.unwrap();
    }

    /// Somebody writes log without room for it. The log fails before it
    /// overwrites what recovery needs.
    #[tokio::test]
    async fn needed_log_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 1 << 20);
        let pool = pool(dir.path(), geometry).await;
        let log = &pool.log;
        let start = log.last_checkpoint_lsn();
        let mut durable = start;
        let error = loop {
            let r = async {
                let lsn = log.append(&[1; 10_000]);
                log.flush_up_to(lsn).await?;
                Ok::<_, DbErr>(lsn)
            };
            match r.await {
                Ok(lsn) => durable = lsn,
                Err(e) => break e,
            }
            assert!(durable < start + geometry.capacity());
        };
        assert_eq!(error, DbErr::IoError);
        assert!(durable > start + geometry.capacity() - 20_000);
        assert!(log.flush_up_to(durable + 1).await.is_err());
    }

    /// Writing several times the log capacity with `free_check` before
    /// every mtr keeps the checkpoint within the capacity, so recovery
    /// after a crash still finds every page.
    #[tokio::test]
    async fn free_check_keeps_the_log_from_overwriting_itself() {
        let dir = tempfile::tempdir().unwrap();
        let geometry = LogGroupGeometry::new(2, 1 << 20);
        let ages = log_calc_max_ages(&geometry).unwrap();
        let pool = pool(dir.path(), geometry).await;
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let mut max_age = 0;
        while pool.log.get_lsn() < 5 * geometry.capacity() {
            pool.mtr(&mut rng).await.unwrap();
            max_age = max_age
                .max(pool.log.get_lsn() - pool.log.last_checkpoint_lsn());
        }
        assert!(
            max_age <= ages.max_checkpoint_age + 4096,
            "{max_age} {ages:?}"
        );
        assert!(*pool.n_batches.lock() > 1);
        let lsn = pool.log.get_lsn();
        pool.log.flush_up_to(lsn).await.unwrap();

        // Crash: the store has what was flushed; recovery redoes the rest.
        let files =
            LogFiles::open(&*default_backend(), dir.path(), 2).await.unwrap();
        let store = pool.store.clone();
        let recovery = recv_recovery_from_checkpoint_start(
            files,
            &store,
            &RecoveryConfig::new(256 * 1024, 0),
        )
        .await
        .unwrap();
        let (_log, report) = recovery.finish(&store).await.unwrap();
        assert_eq!(report.recovered_lsn, lsn);
        for (&n, p) in pool.pages.lock().iter() {
            let mut want = p.0.clone();
            if p.2 > 0 {
                buf_flush_init_for_writing(&mut want, p.2, true);
            }
            assert!(store.page(0, n).unwrap() == want, "page {n}");
        }
    }

    /// The background task syncs the log and checkpoints, also after a few
    /// checkpoints that fail.
    #[tokio::test]
    async fn background_task_syncs_and_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(dir.path(), LogGroupGeometry::new(2, 1 << 20)).await;
        let mut rng = ChaCha8Rng::seed_from_u64(2);
        *pool.n_failures.lock() = 2;
        let task = LogBackgroundTask::spawn(
            pool.log.clone(),
            pool.clone(),
            Duration::from_millis(5),
            Duration::from_millis(20),
        );
        let mut end = 0;
        for _ in 0..20 {
            end = pool.mtr(&mut rng).await.unwrap();
        }
        // Make the pages clean so that the checkpoint can advance.
        pool.flush_list(Lsn::MAX, true).await.unwrap();
        let mut flushed = pool.log.subscribe_flushed();
        tokio::time::timeout(
            Duration::from_secs(5),
            flushed.wait_for(|&l| l >= end),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.log.last_checkpoint_lsn() < end {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        task.stop().await.unwrap();
    }

    #[tokio::test]
    async fn checkpoint_at_oldest_follows_the_pool() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(dir.path(), LogGroupGeometry::new(2, 1 << 20)).await;
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        pool.mtr(&mut rng).await.unwrap();
        let oldest = pool.oldest_modification().unwrap();
        for _ in 0..10 {
            pool.mtr(&mut rng).await.unwrap();
        }
        assert!(
            pool.log.checkpoint_at_oldest(&*pool, true, false).await.unwrap()
        );
        assert_eq!(pool.log.last_checkpoint_lsn(), oldest);
        assert!(pool.log.flushed_to_disk_lsn() >= oldest);
        // Nothing newer to checkpoint: no write, still a success.
        assert!(
            pool.log.checkpoint_at_oldest(&*pool, true, false).await.unwrap()
        );
        assert_eq!(pool.log.last_checkpoint_lsn(), oldest);
        // make_checkpoint_at flushes everything first.
        pool.log.make_checkpoint_at(&*pool, None, false).await.unwrap();
        let newest = pool.log.last_checkpoint_lsn();
        assert_eq!(newest, pool.log.get_lsn());
        assert!(pool.oldest_modification().is_none());
        // A checkpoint that waited for a newer one does not go back.
        assert!(pool.log.checkpoint(Some(oldest), true).await.unwrap());
        assert_eq!(pool.log.last_checkpoint_lsn(), newest);
    }

    /// A clean pool; as soon as it was asked, another thread appends.
    struct AppendsWhenAsked(Arc<Log>);

    impl Preflush for AppendsWhenAsked {
        fn oldest_modification(&self) -> Option<Lsn> {
            let (log, (tx, rx)) = (self.0.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || {
                let _ = tx.send(log.append(&[0; 100]));
            });
            // Times out if the caller holds the log mutex, as it should.
            let _ = rx.recv_timeout(Duration::from_millis(200));
            None
        }

        fn flush_list(&self, _: Lsn, _: bool) -> PreflushFuture<'_, bool> {
            Box::pin(async { Ok(true) })
        }

        fn sync_data_files(&self) -> PreflushFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    /// A group appended while the checkpoint LSN is determined must lie
    /// after the checkpoint: its pages are not written yet.
    #[tokio::test]
    async fn checkpoint_does_not_pass_a_concurrent_append() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(dir.path(), LogGroupGeometry::new(2, 1 << 20)).await;
        let log = pool.log.clone();
        let before = log.get_lsn();
        let p = AppendsWhenAsked(log.clone());
        log.checkpoint_at_oldest(&p, true, true).await.unwrap();
        assert_eq!(log.last_checkpoint_lsn(), before);
    }
}
