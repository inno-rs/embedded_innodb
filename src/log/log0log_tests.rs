#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        fil::fil0fil::Fil,
        innodb::innodb0types::{DbErr, Lsn},
        log::{
            log0block::{
                log_block_get_checkpoint_no, log_block_get_data_len,
                log_block_get_first_rec_group, log_block_get_hdr_no,
            },
            log0group::{
                LogFileHeader, LogGroupGeometry, recv_find_max_checkpoint,
            },
            log0log::{Log, LogState, N_SPINS, NoPreflush},
            log0recv::{
                MlogBody, MlogRecord, ScannedLog, encode_mtr_group,
                recv_calc_lsn_on_data_add, recv_scan_log,
            },
            log0types::{
                LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_FILE_HDR_SIZE,
                LOG_START_LSN,
            },
        },
        mtr::mtr0types::MlogType,
        os::{os0io::default_backend, with_own_thread},
        srv::FlushMethod,
        tests::{
            test0cancel::{Cut, drop_at},
            test0fsync::FsyncCounter,
            test0utils::on_own_thread,
        },
    };

    /// An mtr group of `n` records writing `len` bytes each.
    fn group(seed: u32, n: usize, len: usize) -> Vec<u8> {
        let recs: Vec<_> = (0..n)
            .map(|i| {
                MlogRecord::new(
                    MlogType::MLogWriteString,
                    seed % 7,
                    seed.wrapping_mul(31) % 1000 + i as u32,
                    MlogBody::WriteString {
                        offset: 38,
                        data: (0..len)
                            .map(|b| (b as u32 + seed) as u8)
                            .collect(),
                    },
                )
            })
            .collect();
        encode_mtr_group(&recs)
    }

    fn geometry(file_size: u64) -> LogGroupGeometry {
        LogGroupGeometry::new(2, file_size)
    }

    async fn read_files(dir: &std::path::Path, n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| {
                std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap()
            })
            .collect()
    }

    fn scan_from_start(files: &[Vec<u8>], g: &LogGroupGeometry) -> ScannedLog {
        let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
        recv_scan_log(
            &f,
            g,
            LOG_START_LSN,
            LOG_FILE_HDR_SIZE as u64,
            LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn,
        )
        .unwrap()
    }

    proptest! {
        /// The LSN advances by the record bytes plus 16 bytes per block
        /// boundary crossed (ref: recv_calc_lsn_on_data_add), whichever
        /// append path is taken.
        #[test]
        fn lsn_accounting(sizes in proptest::collection::vec((1usize..4, 0usize..700), 1..60)) {
            let mut st = LogState::new(1 << 20, geometry(1 << 22));
            let mut lsn = LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn;
            prop_assert_eq!(st.lsn, lsn);
            for (i, (n, len)) in sizes.into_iter().enumerate() {
                let g = group(i as u32, n, len);
                let r = st.append(&g);
                prop_assert_eq!(r.start_lsn, lsn);
                lsn = recv_calc_lsn_on_data_add(lsn, g.len() as u64);
                prop_assert_eq!(r.end_lsn, lsn);
                prop_assert_eq!(st.lsn % LOG_BLOCK_SIZE as Lsn >= LOG_BLOCK_HDR_SIZE as Lsn, true);
            }
        }
    }

    /// Appended groups come back from the files byte for byte, with block
    /// numbers, checksums, data lengths and first-record-group offsets as
    /// the reference writes them.
    #[tokio::test]
    async fn written_log_scans_back() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(256 * 1024);
        let log = Log::create(&*default_backend(), dir.path(), g, 64 * 1024)
            .await
            .unwrap();
        let mut appended = Vec::new();
        for i in 0..300u32 {
            let bytes =
                group(i, 1 + (i as usize % 3), (i as usize * 37) % 900);
            let start = log.get_lsn();
            let end = log.append(&bytes);
            appended.push((start, end, bytes));
            if i % 17 == 0 {
                log.flush_up_to(end).await.unwrap();
                assert!(log.flushed_to_disk_lsn() >= end);
            }
        }
        let end = log.get_lsn();
        log.flush_up_to(end).await.unwrap();

        let files = read_files(dir.path(), 2).await;
        let hdr = LogFileHeader::parse(&files[0]);
        assert_eq!((hdr.group_id, hdr.start_lsn), (0, LOG_START_LSN));
        assert_eq!(&hdr.created_by[..4], b"    ");

        let scanned = scan_from_start(&files, &g);
        assert_eq!(scanned.recovered_lsn, end);
        assert_eq!(scanned.groups.len(), appended.len());
        for (s, (start, end, bytes)) in scanned.groups.iter().zip(&appended) {
            assert_eq!((s.start_lsn, s.end_lsn), (*start, *end));
            assert_eq!(&s.bytes, bytes);
        }

        // Every FIRST_REC_GROUP points at a group start in its block.
        let starts: std::collections::HashSet<Lsn> =
            appended.iter().map(|a| a.0).chain([end]).collect();
        let mut block_lsn = LOG_START_LSN;
        while block_lsn < end {
            let off = g.calc_lsn_offset(block_lsn, LOG_START_LSN, 2048);
            let (f, o) = g.file_and_offset(off);
            let b = &files[f as usize][o as usize..o as usize + 512];
            assert_eq!(
                log_block_get_hdr_no(b),
                crate::log::log0block::log_block_convert_lsn_to_no(block_lsn)
            );
            let frg = log_block_get_first_rec_group(b);
            if frg != 0 {
                assert!(
                    starts.contains(&(block_lsn + frg as Lsn)),
                    "block {block_lsn}"
                );
            }
            if block_lsn + 512 <= end {
                assert_eq!(log_block_get_data_len(b), 512);
            }
            block_lsn += 512;
        }
    }

    /// Writing past the end of file 0 writes file 1's header with the LSN
    /// of its first data byte; wrapping around reuses file 0. A checkpoint
    /// lets a scan start mid-log.
    #[tokio::test]
    async fn wraps_across_files_and_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let file_size = (LOG_FILE_HDR_SIZE + 16 * LOG_BLOCK_SIZE) as u64;
        let g = geometry(file_size);
        let log = Log::create(&*default_backend(), dir.path(), g, 16 * 1024)
            .await
            .unwrap();
        let mut appended = Vec::new();
        for i in 0..100u32 {
            let bytes = group(i, 1, 200);
            let start = log.get_lsn();
            let end = log.append(&bytes);
            appended.push((start, end, bytes));
            log.flush_up_to(end).await.unwrap();
            if i == 70 {
                assert!(log.checkpoint(None, true).await.unwrap());
            }
        }
        assert!(log.get_lsn() - LOG_START_LSN > g.capacity());
        let files = read_files(dir.path(), 2).await;

        let h1 = LogFileHeader::parse(&files[1]);
        let data_per_file = file_size - LOG_FILE_HDR_SIZE as u64;
        assert_eq!((h1.start_lsn - LOG_START_LSN) % data_per_file, 0);
        assert_eq!(((h1.start_lsn - LOG_START_LSN) / data_per_file) % 2, 1);

        let (cp, slot) = recv_find_max_checkpoint(&files[0]).unwrap();
        assert_eq!(cp.no, 0);
        assert_eq!(slot, 512);
        assert_eq!(cp.lsn, appended[70].1);
        assert_eq!(log.last_checkpoint_lsn(), cp.lsn);
        assert_eq!(cp.archived_lsn, u64::MAX);
        let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
        let scanned =
            recv_scan_log(&f, &g, cp.lsn, cp.offset as u64, cp.lsn).unwrap();
        let tail = &appended[71..];
        assert_eq!(scanned.groups.len(), tail.len());
        for (s, (start, _, bytes)) in scanned.groups.iter().zip(tail) {
            assert_eq!((s.start_lsn, &s.bytes), (*start, bytes));
        }
        // The block checkpoint number of blocks written after the
        // checkpoint is 1.
        let off = g.calc_lsn_offset(appended[99].0, cp.lsn, cp.offset as u64);
        let (fi, o) = g.file_and_offset(off - off % 512);
        assert_eq!(
            log_block_get_checkpoint_no(&files[fi as usize][o as usize..]),
            1
        );

        // A second checkpoint goes to the other slot; an unneeded one is
        // skipped.
        assert!(log.checkpoint(None, false).await.unwrap());
        assert!(!log.checkpoint(None, false).await.unwrap());
        let files = read_files(dir.path(), 1).await;
        let (cp2, slot2) = recv_find_max_checkpoint(&files[0]).unwrap();
        assert_eq!((cp2.no, slot2, cp2.lsn), (1, 1536, log.get_lsn()));
    }

    /// Many concurrent committers: every flush_up_to returns with the log
    /// durable past its own LSN, and all groups are in the files.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn group_commit() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let log = Arc::new(
            Log::create(&*default_backend(), dir.path(), g, 64 * 1024)
                .await
                .unwrap(),
        );
        let mut rx = log.subscribe_flushed();
        let tasks: Vec<_> = (0..64u32)
            .map(|i| {
                let log = log.clone();
                tokio::spawn(async move {
                    let end = log.append(&group(i, 2, 50));
                    log.flush_up_to(end).await.unwrap();
                    assert!(log.flushed_to_disk_lsn() >= end);
                    end
                })
            })
            .collect();
        let mut max_end = 0;
        for t in tasks {
            max_end = max_end.max(t.await.unwrap());
        }
        rx.wait_for(|&l| l >= max_end).await.unwrap();
        let files = read_files(dir.path(), 2).await;
        assert_eq!(scan_from_start(&files, &g).groups.len(), 64);
    }

    /// Whoever waits for the flushed LSN hears of each flush, also of one that
    /// has nothing left to write, and not of a write without a flush.
    #[rstest]
    #[tokio::test]
    async fn each_flush_is_announced(#[values(false, true)] is_own: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (io, g) = (default_backend(), geometry(1 << 20));
        let log = Log::create(&*io, dir.path(), g, 64 * 1024).await.unwrap();
        let mut flushed = log.subscribe_flushed();
        for seed in 0..4 {
            let end = log.append(&group(seed, 2, 50));
            if seed % 2 == 0 {
                let before = log.flushed_to_disk_lsn();
                let write = log.write_to(end, false);
                on_own_thread(is_own, write).await.unwrap();
                assert!(!flushed.has_changed().unwrap());
                assert_eq!(log.flushed_to_disk_lsn(), before);
            }
            on_own_thread(is_own, log.flush_up_to(end)).await.unwrap();
            assert!(flushed.has_changed().unwrap());
            assert_eq!(*flushed.borrow_and_update(), end);
            assert_eq!(log.flushed_to_disk_lsn(), end);
        }
    }

    /// If nobody else writes, a thread that may wait for the disk does the
    /// write and the fsync itself: no task runs here, and no thread for
    /// blocking calls is free. Without the mark, the call has to wait for them.
    #[test]
    fn a_free_log_is_written_on_an_own_thread() {
        let mut rt = tokio::runtime::Builder::new_current_thread();
        let rt = rt.enable_all().max_blocking_threads(1).build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let log = Log::create(&io, dir.path(), geometry(1 << 20), 64 * 1024);
        let log = rt.block_on(log).unwrap();
        let (release, busy) = std::sync::mpsc::channel::<()>();
        rt.spawn_blocking(move || busy.recv());
        let append = |seed| log.append(&group(seed, 2, 50));
        let mut cx = Context::from_waker(Waker::noop());
        for (seed, flush) in [(0, false), (1, true), (2, false)] {
            let end = append(seed);
            let before = io.log_fsyncs();
            let _context = rt.enter();
            let mut write = pin!(log.write_to(end, flush));
            let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
            assert_eq!(r, Poll::Ready(Ok(())), "flush: {flush}");
            assert_eq!(io.log_fsyncs() - before, usize::from(flush));
            assert_eq!(log.flushed_to_disk_lsn() >= end, flush);
            log.with_state_locked(|st| assert!(st.written_to_all_lsn >= end));
        }
        let end = append(3);
        let mut write = Box::pin(log.write_to(end, true));
        let _context = rt.enter();
        assert_eq!(write.as_mut().poll(&mut cx), Poll::Pending);
        assert!(log.flushed_to_disk_lsn() < end);
        release.send(()).unwrap();
        rt.block_on(write).unwrap();
        assert!(log.flushed_to_disk_lsn() >= end);
        let files = rt.block_on(read_files(dir.path(), 2));
        let g = geometry(1 << 20);
        assert_eq!(scan_from_start(&files, &g).groups.len(), 4);
    }

    /// If there are several callers, a task writes, so that it serves more of
    /// them. The one after a write for a single caller writes itself again.
    #[tokio::test]
    async fn one_of_several_callers_does_not_write_itself() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let io = default_backend();
        let log = Log::create(&*io, dir.path(), g, 64 * 1024).await.unwrap();
        // Whether the first poll is enough. No task runs meanwhile.
        let at_once = async |seed| {
            let end = log.append(&group(seed, 2, 50));
            let mut write = Box::pin(log.write_to(end, true));
            let mut cx = Context::from_waker(Waker::noop());
            let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
            (r.is_ready(), write)
        };
        assert!(at_once(0).await.0);
        let end = log.append(&group(1, 2, 50));
        let (a, b) = tokio::join!(log.flush_up_to(end), log.flush_up_to(end));
        a.and(b).unwrap();
        // The last write was for two callers, and this one is for one.
        let (is_ready, write) = at_once(2).await;
        assert!(!is_ready);
        write.await.unwrap();
        // Somebody else has asked before.
        let end = log.append(&group(6, 2, 50));
        let mut other = Box::pin(log.flush_up_to(end));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(other.as_mut().poll(&mut cx).is_pending());
        let (is_ready, write) = at_once(3).await;
        assert!(!is_ready, "another one waits");
        other.await.unwrap();
        write.await.unwrap();
        let (is_ready, write) = at_once(4).await;
        assert!(!is_ready);
        write.await.unwrap();
        assert!(at_once(5).await.0);
    }

    /// If no fsync is needed, a caller writes itself, although others have asked
    /// before. Not with `O_DSYNC`: then each write waits for the disk.
    #[rstest]
    #[tokio::test]
    async fn each_caller_does_a_short_write_itself(
        #[values(FlushMethod::Fsync, FlushMethod::ODsync)] method: FlushMethod,
        #[values(false, true)] flush: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let io = default_backend();
        let log = Log::create(&*io, dir.path(), g, 64 * 1024).await.unwrap();
        log.set_flush_method(method);
        let end = log.append(&group(0, 2, 50));
        let mut cx = Context::from_waker(Waker::noop());
        // The task of this one hasn't begun when the next one asks.
        let mut other = Box::pin(log.write_to(end, flush));
        assert!(other.as_mut().poll(&mut cx).is_pending());
        let end = log.append(&group(1, 2, 50));
        let mut write = Box::pin(log.write_to(end, flush));
        let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
        let is_short = !flush && method == FlushMethod::Fsync;
        assert_eq!(r.is_ready(), is_short);
        let is_written =
            log.with_state_locked(|st| st.written_to_all_lsn >= end);
        assert_eq!(is_written, is_short);
        if !is_short {
            write.await.unwrap();
        }
        other.await.unwrap();
    }

    /// Somebody else is writing, but not for long. A caller without an fsync
    /// waits for that without sleeping, and then writes itself, or finds that
    /// its log is written. A caller for whom that takes too long, or who needs an
    /// fsync, waits in a task.
    #[tokio::test]
    async fn a_caller_spins_for_a_short_write() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let io = default_backend();
        let log = Log::create(&*io, dir.path(), g, 64 * 1024).await.unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        // Whether the caller had to sleep. The other one keeps the file until
        // the caller has tried once, and then for `held` more, or if that is
        // `None`, until the caller gives up.
        let mut sleeps = async |flush, held: Option<_>, is_written: bool| {
            let (writer, written) = log.writer().await;
            let end = log.append(&group(0, 2, 50));
            let mut write = Box::pin(log.write_to(end, flush));
            let n_spins = N_SPINS.with(Arc::clone);
            let before = n_spins.load(Ordering::Acquire);
            let (is_ready, is_over) =
                (AtomicBool::new(false), AtomicBool::new(false));
            let sleeps = std::thread::scope(|s| {
                s.spawn(|| {
                    let _writer = writer;
                    is_ready.store(true, Ordering::Release);
                    let is_over = || is_over.load(Ordering::Acquire);
                    let n_spins = || n_spins.load(Ordering::Acquire);
                    while n_spins() == before && !is_over() {
                        std::hint::spin_loop();
                    }
                    let since = std::time::Instant::now();
                    while held.is_none_or(|t| since.elapsed() < t)
                        && !is_over()
                    {
                        std::hint::spin_loop();
                    }
                    if is_written {
                        written.store(end, Ordering::Release);
                        // It has to see that, because it can't write.
                        while !is_over() {
                            std::hint::spin_loop();
                        }
                    }
                });
                // To start a thread takes longer than the caller tries.
                while !is_ready.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
                is_over.store(true, Ordering::Release);
                r.is_pending()
            });
            if sleeps {
                write.await.unwrap();
            }
            sleeps
        };
        let short = Some(Duration::from_micros(2));
        for is_written in [false, true] {
            // The other thread may lose its processor.
            let mut n = 0;
            while sleeps(false, short, is_written).await {
                n += 1;
                assert!(n < 1000, "never without sleeping");
            }
        }
        assert!(sleeps(false, None, false).await);
        assert!(sleeps(true, None, false).await);
    }

    /// Nobody gets the right to write in a queue if the write is short: then it
    /// would belong to one that still sleeps, and nobody could write. And all
    /// who wait go on afterwards, also if one of them is gone.
    #[tokio::test]
    async fn who_waits_for_a_short_write_does_not_hold_up_others() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let io = default_backend();
        let log = Log::create(&*io, dir.path(), g, 64 * 1024).await.unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let (writer, _) = log.writer().await;
        let end = log.append(&group(0, 2, 50));
        let mut writes = Vec::new();
        for _ in 0..3 {
            let mut write = Box::pin(log.write_to(end, false));
            assert!(write.as_mut().poll(&mut cx).is_pending());
            writes.push(write);
        }
        // This test has one thread, so the tasks run now, and not below.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        drop(writes.remove(0));
        drop(writer);
        let end = log.append(&group(1, 2, 50));
        let mut write = Box::pin(log.write_to(end, false));
        let r = with_own_thread(true, || write.as_mut().poll(&mut cx));
        assert_eq!(r, Poll::Ready(Ok(())), "the file belongs to a sleeper");
        let all = async {
            for write in writes {
                write.await.unwrap();
            }
        };
        let r = tokio::time::timeout(Duration::from_secs(20), all).await;
        assert!(r.is_ok(), "one was not woken");
    }

    /// Two callers are dropped after their first poll. One waits for the disk
    /// then, and the other one for the first. Both writes go on, and so does
    /// the log.
    #[rstest]
    #[tokio::test]
    async fn a_write_goes_on_without_its_caller(
        #[values(("write", true), ("fsync", true), ("write", false))]
        (held, flush): (&'static str, bool),
        #[values(false, true)] is_own: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let g = geometry(1 << 20);
        let log = Log::create(&io, dir.path(), g, 64 * 1024).await.unwrap();
        io.hold(Some(held));
        let mut end = 0;
        for seed in 0..2 {
            end = log.append(&group(seed, 2, 50));
            let write = drop_at(log.write_to(end, flush), 1);
            let r = on_own_thread(is_own, write).await;
            assert_eq!(r, Cut::Dropped);
            while io.n_held() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let is_done = || match flush {
            true => log.flushed_to_disk_lsn() >= end,
            false => log.with_state_locked(|st| st.written_to_all_lsn >= end),
        };
        assert!(!is_done());
        io.hold(None);
        let all = async {
            while !is_done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let r = tokio::time::timeout(Duration::from_secs(20), all).await;
        assert!(r.is_ok(), "a write was abandoned");
        end = log.append(&group(2, 2, 50));
        on_own_thread(is_own, log.flush_up_to(end)).await.unwrap();
        let files = read_files(dir.path(), 2).await;
        assert_eq!(scan_from_start(&files, &g).groups.len(), 3);
    }

    /// After a write or an fsync that fails, or that panics, nothing is
    /// written any more, whoever has done it.
    #[rstest]
    #[tokio::test]
    async fn a_failed_write_ends_the_log(
        #[values(("write", true), ("fsync", true), ("write", false))]
        (what, flush): (&'static str, bool),
        #[values(false, true)] panics: bool,
        #[values(false, true)] is_own: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let g = geometry(1 << 20);
        let log = Log::create(&io, dir.path(), g, 64 * 1024).await.unwrap();
        let end = log.append(&group(0, 2, 50));
        let write = || on_own_thread(is_own, log.write_to(end, flush));
        let first = match panics {
            true => {
                io.panic(Some(what));
                DbErr::Panic
            }
            false => {
                io.fail(Some(what));
                DbErr::IoError
            }
        };
        assert_eq!(write().await, Err(first));
        io.panic(None);
        io.fail(None);
        assert_eq!(write().await, Err(DbErr::IoError));
        assert_eq!(log.check_not_failed(), Err(DbErr::IoError));
        assert!(log.flushed_to_disk_lsn() < end);
    }

    /// A write without an fsync fails while others wait for it. All of them get
    /// an error.
    #[rstest]
    #[tokio::test]
    async fn a_failed_write_reaches_those_who_wait(
        #[values(false, true)] is_own: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let g = geometry(1 << 20);
        let log = Log::create(&io, dir.path(), g, 64 * 1024).await.unwrap();
        io.hold(Some("write"));
        let end = log.append(&group(0, 2, 50));
        let mut cx = Context::from_waker(Waker::noop());
        let mut writes = Vec::new();
        for _ in 0..3 {
            let write = log.write_to(end, false);
            let mut write = Box::pin(on_own_thread(is_own, write));
            assert!(write.as_mut().poll(&mut cx).is_pending());
            writes.push(write);
        }
        while io.n_held() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        io.panic(Some("write"));
        io.hold(None);
        let mut errors = Vec::new();
        for write in writes {
            errors.push(write.await.unwrap_err());
        }
        // One of them has done it.
        errors.sort_by_key(|e| *e == DbErr::Panic);
        assert_eq!(errors, [DbErr::IoError, DbErr::IoError, DbErr::Panic]);
        assert_eq!(log.check_not_failed(), Err(DbErr::IoError));
        log.with_state_locked(|st| assert!(st.written_to_all_lsn < end));
    }

    /// Who begins a mini-transaction waits until a full buffer is written.
    #[tokio::test]
    async fn full_buffer_is_written_out() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let log = Log::create(&*default_backend(), dir.path(), g, 8 * 1024)
            .await
            .unwrap();
        let mut n = 0;
        for waits in 0..20 {
            // Nobody knows before how much it will be.
            let _room = log.room(&NoPreflush, 1000).await.unwrap();
            log.with_state_locked(|st| assert!(st.buf_free <= st.buf_size));
            assert_eq!(log.stats().waits.load(Relaxed), waits);
            for _ in 0..10 {
                log.append(&group(n, 1, 1000));
                n += 1;
            }
            assert!(log.try_room(1000).is_none());
        }
        let end = log.get_lsn();
        log.flush_up_to(end).await.unwrap();
        let files = read_files(dir.path(), 2).await;
        let s = scan_from_start(&files, &g);
        assert_eq!((s.groups.len(), s.recovered_lsn), (n as usize, end));
    }

    /// The buffer grows for what doesn't fit: many small groups, one that is
    /// larger than the whole buffer, and groups of all sizes up to its end.
    #[tokio::test]
    async fn the_buffer_grows() {
        let dir = tempfile::tempdir().unwrap();
        let g = geometry(1 << 20);
        let size = 4 * LOG_BLOCK_SIZE;
        let io = default_backend();
        let log = Log::create(&*io, dir.path(), g, size).await.unwrap();
        let mut n = 0;
        for (count, recs, len) in [(30, 1, 200), (1, 10, size), (3, 1, size)] {
            for _ in 0..count {
                log.append(&group(n, recs, len));
                n += 1;
            }
        }
        for len in 0..2 * LOG_BLOCK_SIZE {
            log.append(&group(n, 1, len));
            n += 1;
            if len % 100 == 0 {
                log.write_to(log.get_lsn(), false).await.unwrap();
            }
        }
        let end = log.get_lsn();
        log.flush_up_to(end).await.unwrap();
        let files = read_files(dir.path(), 2).await;
        let s = scan_from_start(&files, &g);
        assert_eq!((s.groups.len(), s.recovered_lsn), (n as usize, end));
    }

    /// A detached log (no files): appends and writes are bookkeeping only.
    #[tokio::test]
    async fn detached_log_bookkeeping() {
        let log =
            Log::new(16 * 1024, Arc::new(Fil::new(1)), Default::default());
        assert_eq!(log.get_lsn(), LOG_START_LSN + 12);
        let r = log.append_with(&group(1, 2, 10), |r| r);
        assert_eq!(r.start_lsn, LOG_START_LSN + 12);
        log.write_to(r.end_lsn, true).await.unwrap();
        assert_eq!(log.flushed_to_disk_lsn(), r.end_lsn);
        log.with_state_locked(|st| {
            assert_eq!(st.written_to_all_lsn, r.end_lsn)
        });
    }

    /// A [`Preflush`] of a clean pool that counts `sync_data_files`.
    #[derive(Default)]
    struct CountingPreflush(std::sync::atomic::AtomicUsize);

    impl crate::log::log0log::Preflush for CountingPreflush {
        fn oldest_modification(&self) -> Option<Lsn> {
            None
        }

        fn flush_list(
            &self,
            _lsn_limit: Lsn,
            _sync: bool,
        ) -> crate::log::log0log::PreflushFuture<'_, bool> {
            Box::pin(async { Ok(true) })
        }

        fn sync_data_files(
            &self,
        ) -> crate::log::log0log::PreflushFuture<'_, ()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    /// `innodb_flush_method` in the log: which writes are fsynced, and
    /// how the log files are opened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_method_controls_log_fsyncs() {
        use crate::{
            os::os0io::FlaggedBackend, tests::test0fsync::FsyncCounter,
        };
        // (method, commit fsyncs, flushed by the commit, checkpoint
        // fsyncs, data files synced by a checkpoint)
        let cases = [
            (FlushMethod::Fsync, 1, true, 1, 1),
            (FlushMethod::LittleSync, 1, true, 1, 1),
            (FlushMethod::ODirect, 1, true, 1, 1),
            (FlushMethod::ODsync, 0, true, 0, 1),
            (FlushMethod::NoSync, 0, false, 0, 0),
        ];
        for (method, commit, flushed, checkpoint, data) in cases {
            let dir = tempfile::tempdir().unwrap();
            let io = FsyncCounter::default();
            let backend =
                FlaggedBackend::wrap(io.backend(), method.log_open_flags());
            let log = Log::create(
                &*backend,
                dir.path(),
                geometry(256 * 1024),
                16384,
            )
            .await
            .unwrap();
            assert_eq!(
                io.flags("ib_logfile0").unwrap().sync,
                method == FlushMethod::ODsync,
                "{method:?}"
            );
            log.set_flush_method(method);
            let created = io.log_fsyncs();
            let end = log.append(&group(1, 2, 100));
            log.commit_flush_up_to(end).await.unwrap();
            assert_eq!(io.log_fsyncs() - created, commit, "{method:?} commit");
            assert_eq!(
                log.flushed_to_disk_lsn() >= end,
                flushed,
                "{method:?}"
            );
            log.with_state_locked(|st| assert!(st.written_to_all_lsn >= end));
            // The write-ahead flush syncs whatever the method (but O_DSYNC
            // writes need no fsync).
            log.flush_up_to(end).await.unwrap();
            assert!(log.flushed_to_disk_lsn() >= end);
            let before = io.log_fsyncs();
            let pool = CountingPreflush::default();
            log.checkpoint_at_oldest(&pool, true, true).await.unwrap();
            assert_eq!(
                io.log_fsyncs() - before,
                checkpoint,
                "{method:?} checkpoint"
            );
            assert_eq!(
                pool.0.load(std::sync::atomic::Ordering::SeqCst),
                data,
                "{method:?} data sync"
            );
        }
    }

    /// A flush also fsyncs a file that only an earlier write without an
    /// fsync was to, and a checkpoint's fsync does not count for the log.
    /// The runtime ends during the write or the fsync of a checkpoint (log
    /// A14). An fsync that nobody waits for any more can have had the error
    /// that says that log is lost, so no commit is acknowledged after it.
    #[rstest]
    fn the_runtime_ends_in_a_checkpoint(
        #[values("write", "fsync")] held: &'static str,
    ) {
        let new_rt = || tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let first = new_rt();
        let log = first.block_on(async {
            let g = geometry(1 << 20);
            let log = Log::create(&io, dir.path(), g, 64 * 1024).await;
            let log = Arc::new(log.unwrap());
            let end = log.append(&group(0, 1, 200));
            log.flush_up_to(end).await.unwrap();
            io.hold(Some(held));
            let checkpoint = log.clone();
            tokio::spawn(
                async move { checkpoint.checkpoint(None, true).await },
            );
            while io.n_held() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            log
        });
        // The call that is held never goes on.
        first.shutdown_timeout(Duration::from_secs(60));
        io.hold(None);
        new_rt().block_on(async {
            let end = log.append(&group(1, 1, 200));
            assert_eq!(log.flush_up_to(end).await, Err(DbErr::IoError));
            let r = log.checkpoint(None, true).await;
            assert_eq!(r, Err(DbErr::IoError));
        });
    }

    #[tokio::test]
    async fn a_flush_covers_every_file_written_before() {
        let dir = tempfile::tempdir().unwrap();
        let io = FsyncCounter::default();
        let g = geometry((LOG_FILE_HDR_SIZE + 16 * LOG_BLOCK_SIZE) as u64);
        let log = Log::create(&io, dir.path(), g, 16 * 1024).await.unwrap();
        // (One fsync of each file was when it was created.)
        let fsyncs = |n: u32| io.fsyncs(|f| f == format!("ib_logfile{n}")) - 1;
        let in_file_1 = |lsn: Lsn| {
            let offset = LOG_FILE_HDR_SIZE as u64;
            let at = g.calc_lsn_offset(lsn, LOG_START_LSN, offset);
            g.file_and_offset(at).0 == 1
        };
        // File 0 has log that the fsync of a checkpoint does not cover.
        let mut end = log.append(&group(0, 1, 200));
        log.flush_up_to(end).await.unwrap();
        end = log.append(&group(0, 1, 200));
        log.write_to(end, false).await.unwrap();
        log.checkpoint(Some(LOG_START_LSN), true).await.unwrap();
        assert_eq!((fsyncs(0), fsyncs(1)), (2, 0));
        log.flush_up_to(end).await.unwrap();
        assert_eq!((fsyncs(0), fsyncs(1)), (3, 0));

        let mut seed = 1;
        while !in_file_1(end) {
            end = log.append(&group(seed, 1, 200));
            log.write_to(end, false).await.unwrap();
            seed += 1;
        }
        let before = (fsyncs(0), fsyncs(1));
        // Nothing but the last block, in file 1, is left to write.
        log.flush_up_to(end).await.unwrap();
        assert_eq!((fsyncs(0), fsyncs(1)), (before.0 + 1, before.1 + 1));
        // Now only file 1 has something new.
        end = log.append(&group(seed, 1, 10));
        log.flush_up_to(end).await.unwrap();
        assert_eq!((fsyncs(0), fsyncs(1)), (before.0 + 1, before.1 + 2));
    }
}
