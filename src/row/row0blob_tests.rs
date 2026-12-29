//! Values much larger than the log buffer, which are written and freed in
//! many mini-transactions: a crash between two of them, a rollback, and
//! the size of the log of freeing one.

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        collections::BTreeSet,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU32, Ordering},
        },
        time::Duration,
    };

    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use tokio::sync::oneshot;

    use crate::{
        btr::{
            btr0blob::{
                BTR_EXTERN_LEN, BTR_EXTERN_PAGE_NO, btr_rec_field_ref_offset,
            },
            btr0btr::btr_get_size,
            btr0io::PageLatch,
        },
        data::data0types::{
            DATA_BLOB, DATA_INT, DATA_NOT_NULL, DATA_UNSIGNED,
        },
        dict::dict0mem::{
            DICT_CLUSTERED, DICT_TF_COMPACT, DICT_TF_FORMAT_SHIFT,
            DICT_TF_FORMAT_ZIP, DICT_TF_ZSSIZE_SHIFT, DICT_UNIQUE, DictTable,
        },
        fil::fil0types::FILL_NULL,
        fut::fut0fut::FilePages,
        innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
        lock::lock0trx::IsolationLevel,
        row::{
            row0env::RowEnv,
            row0ext::BtrExtern,
            row0ins::{InsNode, row_ins_step, row_insert_for_client},
            row0sel::{
                CurOp, MatchMode, Prebuilt, SrchMode, row_search_for_client,
            },
            row0test::{Env, SPACE, key1, t1_row, validate_extern_pages},
            row0types::{RowTable, col_dtype, data_field},
            row0updn::{
                UpdNode, row_upd_calc_diff, row_upd_step,
                row_update_for_client,
            },
        },
        srv::KeyFormat,
        tests::{
            test0crash::CrashIo,
            test0event::{PageComesIn, Recorder},
            test0fsync::FsyncCounter,
            test0pool::{BIG_SPACE_POOL, PoolOpts, pool_from_env},
            test0rules::{Plant, finds, plant},
            test0stop::Stops,
        },
        trx::{trx0purge::TrxPurge, trx0trx::Trx},
    };

    /// The row format of the table: its page size, and whether a record
    /// holds no prefix of an off-page column.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Format {
        Compact,
        Dynamic,
        Compressed(usize),
    }

    impl Format {
        fn zip_size(self) -> usize {
            if let Format::Compressed(n) = self { n } else { 0 }
        }

        fn flags(self) -> u32 {
            let zip =
                DICT_TF_COMPACT | (DICT_TF_FORMAT_ZIP << DICT_TF_FORMAT_SHIFT);
            match self {
                Format::Compact => DICT_TF_COMPACT,
                Format::Dynamic => zip,
                Format::Compressed(n) => {
                    zip | ((n / 512).trailing_zeros() << DICT_TF_ZSSIZE_SHIFT)
                }
            }
        }
    }

    /// Where the crash happens.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Crash {
        /// While a new row's value is written.
        Insert,
        /// While the new value of a row with a short one is written.
        Update,
        /// While the rollback of an insert frees the value.
        UndoInsert,
        /// While the rollback of an update frees the new value.
        UndoUpdate,
        /// While purge frees the value of a deleted row.
        Purge,
    }

    /// `len` bytes that zlib can't compress.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect()
    }

    fn c2(c1: u32) -> Vec<u8> {
        format!("k{c1}").into_bytes()
    }

    async fn insert(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        c3: &[u8],
    ) {
        let mut node = InsNode::new(t.clone());
        node.row = t1_row(t, c1, Some(&c2(c1)), Some(c3));
        row_insert_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    async fn node_on(e: &Env, t: &Arc<RowTable>, c1: u32) -> UpdNode {
        let mut node = UpdNode::new(t.clone());
        let mut io = e.io.mtr().await.unwrap();
        let key = key1(t, 0, Some(&c1.to_be_bytes()));
        assert!(node.position_on_ref(&mut io, &key).await.unwrap());
        io.commit().await.unwrap();
        node
    }

    async fn delete(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
    ) {
        let mut node = node_on(e, t, c1).await;
        node.is_delete = true;
        row_update_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    /// Purges, and checks the trees and the pages of the values.
    async fn check_pages(e: &Env, env: &RowEnv, t: &RowTable) {
        TrxPurge::new(&e.sys).run_until_idle(&mut env.purger()).await.unwrap();
        e.validate(t).await;
        let mut io = e.io.mtr().await.unwrap();
        validate_extern_pages(&mut io, t).await;
    }

    async fn update(
        e: &Env,
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
        c1: u32,
        old: &[u8],
        new: &[u8],
    ) {
        let mut node = node_on(e, t, c1).await;
        // Takes the lock itself.
        node.has_clust_rec_x_lock = false;
        node.update = row_upd_calc_diff(
            t,
            &t1_row(t, c1, Some(&c2(c1)), Some(old)),
            &t1_row(t, c1, Some(&c2(c1)), Some(new)),
        );
        row_update_for_client(env, trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
    }

    /// `(c1, c3)` of the rows, and that `c3` has an index entry for each.
    async fn rows(e: &Env, t: &RowTable) -> Vec<(u32, Vec<u8>)> {
        let recs = e.scan(t.clust()).await;
        let mut io = e.io.mtr().await.unwrap();
        let mut out = vec![];
        let mut prefixes = vec![];
        for r in &recs {
            assert!(!r.is_deleted());
            let c1 =
                u32::from_be_bytes(r.field(0).unwrap().try_into().unwrap());
            let d = r.field(4).unwrap();
            let c3 = if r.is_ext(4) {
                BtrExtern { io: &mut io, index: &t.clust().def }
                    .ext_full(d)
                    .await
                    .unwrap()
            } else {
                d.to_vec()
            };
            prefixes.push((Some(c3[..c3.len().min(10)].to_vec()), false));
            out.push((c1, c3));
        }
        io.commit().await.unwrap();
        drop(io);
        prefixes.sort();
        assert_eq!(e.keys(&t.indexes[2]).await, prefixes);
        out
    }

    /// Fills a pool of 48 frames with other pages twice, so that those of the
    /// test leave it.
    async fn empty_pool(e: &Env) {
        let mut io = e.io.mtr().await.unwrap();
        for first in [1000, 1100] {
            for page_no in first..first + 44 {
                let page = PageId { space_id: SPACE, page_no };
                io.latch_page(page, PageLatch::S).await.unwrap();
            }
            io.commit().await.unwrap();
        }
    }

    /// Why a statement must not stop between the undo record and the row, and
    /// then write another undo record. Both have the reference to the old long
    /// value. A rollback skips the first one, because the row doesn't point
    /// to it. But purge doesn't look at the row, and frees the pages twice.
    #[rstest]
    #[tokio::test]
    async fn a_second_undo_record_frees_a_long_value_twice(
        #[values(false, true)] twice: bool,
        #[values(false, true)] commits: bool,
    ) {
        let mut e = Env::new(KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(Format::Dynamic.flags()).await);
        let env = e.row_env(&[&t]);
        let (a, b) = (noise(1, 60_000), noise(2, 50_000));
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let trx = begin().await.unwrap();
        insert(&env, &trx, &t, 1, &a).await;
        trx.commit().await.unwrap();

        let trx = begin().await.unwrap();
        plant(twice.then_some(Plant::UndoWrittenTwice));
        update(&e, &env, &trx, &t, 1, &a, &b).await;
        plant(None);
        assert_eq!(trx.get_undo_no(), if twice { 2 } else { 1 });
        if commits {
            trx.commit().await.unwrap();
        } else {
            trx.rollback(&mut env.undoer()).await.unwrap();
        }
        let purged =
            TrxPurge::new(&e.sys).run_until_idle(&mut env.purger()).await;
        if twice && commits {
            assert_eq!(purged.err(), Some(DbErr::Corruption));
            return;
        }
        purged.unwrap();
        let left = if commits { b } else { a };
        assert!(rows(&e, &t).await == [(1, left)]);
        check_pages(&e, &env, &t).await;
    }

    /// The page for the undo record isn't in the pool. Nobody has to wait for
    /// the leaf while it is read.
    #[rstest]
    #[tokio::test]
    async fn the_leaf_is_free_while_the_undo_page_is_read(
        #[values(false, true)] is_update: bool,
    ) {
        let events = Recorder::default();
        let _listening = events.listen();
        let mut opts = PoolOpts::new(pool_from_env(), 1024);
        let mut e =
            Env::new_pool_with(opts.clone(), KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(Format::Dynamic.flags()).await);
        let dir = e.shutdown().await;
        opts.frames = 48;
        let (e, ..) = Env::open(dir, opts).await.unwrap();
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 1, b"a").await;
        update(&e, &env, &trx, &t, 1, b"a", b"b").await;
        let page_no = {
            let logs = trx.undo_logs();
            let undo = [&logs.insert_undo, &logs.update_undo];
            undo[usize::from(is_update)].as_ref().unwrap().last_page_no
        };
        empty_pool(&e).await;
        let undo = PageId { space_id: 0, page_no };
        let read = events.pause_at(move |p: &PageComesIn| p.page == undo);
        let statement = async {
            if is_update {
                update(&e, &env, &trx, &t, 1, b"b", b"c").await;
            } else {
                insert(&env, &trx, &t, 2, b"a").await;
            }
        };
        let second = std::time::Duration::from_secs(1);
        let leaf_is_free = async {
            let reached = tokio::time::timeout(20 * second, read.reached());
            let _stopped = reached.await.expect("the page wasn't read");
            let mut io = e.io.mtr().await.unwrap();
            let leaf = t.clust().def.root_page_id();
            let latched = io.latch_page(leaf, PageLatch::X);
            let r = tokio::time::timeout(second, latched).await;
            io.commit().await.unwrap();
            r.is_ok()
        };
        let (is_free, ()) = tokio::join!(leaf_is_free, statement);
        assert!(is_free);
        trx.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
    }

    /// The first page and the length in the reference of row `c1`, if the
    /// row exists and its value is off-page.
    async fn reference(
        e: &Env,
        t: &RowTable,
        c1: u32,
    ) -> Option<(u32, usize)> {
        let recs = e.scan(t.clust()).await;
        let r = recs.iter().find(|r| {
            r.field(0).unwrap() == c1.to_be_bytes() && r.is_ext(4)
        })?;
        let at = btr_rec_field_ref_offset(r.origin, &r.offsets, 4).unwrap();
        let be32 =
            |o: usize| u32::from_be_bytes(r.buf[o..o + 4].try_into().unwrap());
        Some((
            be32(at + BTR_EXTERN_PAGE_NO),
            be32(at + BTR_EXTERN_LEN + 4) as usize,
        ))
    }

    /// Pages the trees of `t` use.
    async fn pages(e: &Env, t: &RowTable) -> Vec<usize> {
        let mut io = e.io.mtr().await.unwrap();
        let mut n = vec![];
        for i in &t.indexes {
            n.push(btr_get_size(&mut io, &i.def, true).await.unwrap());
        }
        n
    }

    /// Crashes at a random place of the log of `crash`, recovers and
    /// checks that the rows and the used pages are what they were before.
    /// Returns whether the value was incomplete after the redo.
    async fn crash_and_recover(
        format: Format,
        crash: Crash,
        seed: u64,
    ) -> bool {
        let io = CrashIo::new();
        // With the small pool, pages of the value are written to the
        // file, too, before it is complete.
        let small = seed.is_multiple_of(3);
        let mut opts = PoolOpts::new(pool_from_env(), 1024);
        opts.zip_size = format.zip_size();
        let mut e =
            Env::new_pool_with(opts.clone(), KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let before = vec![(1, b"short 1".to_vec()), (2, noise(2, 60_000))];
        {
            let env = e.row_env(&[&t]);
            let trx = e.sys.trx_begin(IsolationLevel::RepeatableRead).await;
            let trx = trx.unwrap();
            for (c1, c3) in &before {
                insert(&env, &trx, &t, *c1, c3).await;
            }
            trx.commit().await.unwrap();
        }
        let n_pages = pages(&e, &t).await;
        // Reopened, the engine writes through the doublewrite buffer.
        let dir = e.shutdown().await;
        opts.frames = if small { 48 } else { 1024 };
        opts.backend = Some(io.backend());
        let (e, ..) = Env::open(dir, opts.clone()).await.unwrap();
        let env = e.row_env(&[&t]);
        let log = &e.pool.as_ref().unwrap().log;

        let big = noise(seed, 600_000);
        let undo = matches!(crash, Crash::UndoInsert | Crash::UndoUpdate);
        let n_writes = if small && !undo { 60 } else { 3 };
        let crash_at = || {
            io.crash_after(1 + seed * 7 % n_writes, seed, false);
        };
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        if !undo {
            crash_at();
        }
        let c1 = match crash {
            Crash::Insert | Crash::UndoInsert => {
                insert(&env, &trx, &t, 3, &big).await;
                3
            }
            Crash::Update | Crash::UndoUpdate => {
                update(&e, &env, &trx, &t, 1, &before[0].1, &big).await;
                1
            }
            Crash::Purge => unreachable!("only between two pages"),
        };
        if undo {
            log.flush_up_to(log.get_lsn()).await.unwrap();
            io.crash_after(1, seed, false);
            trx.rollback(&mut env.undoer()).await.unwrap();
        } else {
            std::mem::forget(trx);
        }
        log.flush_up_to(log.get_lsn()).await.unwrap();
        io.crash_now();
        drop(env);
        let dir = e.crash();

        opts.backend = None;
        opts.frames = 1024;
        let what = format!("{format:?} {crash:?} {seed}");
        after_crash(dir, opts, &t, (before, n_pages), (c1, big), &what).await
    }

    /// Recovers from a crash in `dir`, and checks that the rows and the used
    /// pages are the ones of `before`. Returns whether the value `big` of the
    /// row `c1` was incomplete after the redo.
    async fn after_crash(
        dir: tempfile::TempDir,
        opts: PoolOpts,
        t: &Arc<RowTable>,
        (before, n_pages): (Vec<(u32, Vec<u8>)>, Vec<usize>),
        (c1, big): (u32, Vec<u8>),
        what: &str,
    ) -> bool {
        let (e, report, recovered) = Env::open(dir, opts).await.unwrap();
        assert!(!report.found_corrupt_log);
        let incomplete = match reference(&e, t, c1).await {
            // Not started, or the last page was freed.
            None | Some((0 | FILL_NULL, _)) => false,
            Some((_, len)) => len < big.len() * 5 / 6,
        };
        let env = e.row_env(&[t]);
        e.sys
            .rollback_or_clean_recovered(&recovered, &mut env.undoer())
            .await
            .unwrap();
        check_pages(&e, &env, t).await;
        assert!(rows(&e, t).await == before, "{what}: rows");
        assert_eq!(pages(&e, t).await, n_pages, "{what}: pages");

        // The pages of the value can be used again.
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, t, 3, &big).await;
        trx.commit().await.unwrap();
        check_pages(&e, &env, t).await;
        let mut after = before;
        after.push((3, big));
        assert!(rows(&e, t).await == after, "{what}: rows after an insert");
        incomplete
    }

    /// The task that does step `n` from now on stops after it for good, and
    /// says so.
    fn stop_after(events: &Recorder, n: usize) -> oneshot::Receiver<()> {
        let (reached, is_reached) = oneshot::channel();
        let (mut reached, mut n_steps) = (Some(reached), 0);
        events.between_steps(move || {
            n_steps += 1;
            if n_steps < n {
                return None;
            }
            let _ = reached.take()?.send(());
            Some(Box::pin(std::future::pending()))
        });
        is_reached
    }

    /// Runs `work`, and drops it after `n` steps. `false`: it has fewer.
    async fn cut_after(
        events: &Recorder,
        n: usize,
        work: impl Future<Output = ()>,
    ) -> bool {
        let is_reached = stop_after(events, n);
        let was_cut = tokio::select! {
            biased;
            () = work => false,
            r = is_reached => r.is_ok(),
        };
        events.end_life();
        was_cut
    }

    /// A value of four pages.
    fn four_pages(format: Format) -> Vec<u8> {
        noise(
            3,
            match format {
                Format::Compact | Format::Dynamic => 60_000,
                Format::Compressed(size) => size * 7 / 2,
            },
        )
    }

    /// The power fails after `n` steps of `crash`, for the value `big`. After
    /// the recovery nothing is left of it. Returns how many pages the value had
    /// if it was incomplete, or `None` if `crash` has fewer steps.
    async fn crash_after_steps(
        format: Format,
        crash: Crash,
        n: usize,
        big: Vec<u8>,
        mut opts: PoolOpts,
    ) -> Option<Option<usize>> {
        opts.zip_size = format.zip_size();
        let mut e =
            Env::new_pool_with(opts.clone(), KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let before = vec![(1, b"short 1".to_vec()), (2, noise(2, 60_000))];
        let trx = begin().await.unwrap();
        for (c1, c3) in &before {
            insert(&env, &trx, &t, *c1, c3).await;
        }
        trx.commit().await.unwrap();
        let n_pages = pages(&e, &t).await;

        let c1 = match crash {
            Crash::Update | Crash::UndoUpdate => 1,
            _ => 3,
        };
        let trx = begin().await.unwrap();
        let statement = async {
            if c1 == 1 {
                update(&e, &env, &trx, &t, 1, &before[0].1, &big).await;
            } else {
                insert(&env, &trx, &t, 3, &big).await;
            }
        };
        let events = Recorder::default();
        let _listening = events.listen();
        let was_cut = match crash {
            Crash::Insert | Crash::Update => {
                cut_after(&events, n, statement).await
            }
            Crash::UndoInsert | Crash::UndoUpdate => {
                statement.await;
                let rollback =
                    async { trx.rollback(&mut env.undoer()).await.unwrap() };
                cut_after(&events, n, rollback).await
            }
            Crash::Purge => {
                statement.await;
                trx.commit().await.unwrap();
                let trx = begin().await.unwrap();
                delete(&e, &env, &trx, &t, 3).await;
                trx.commit().await.unwrap();
                let purge = TrxPurge::new(&e.sys);
                let purge = async {
                    purge.run_until_idle(&mut env.purger()).await.unwrap();
                };
                cut_after(&events, n, purge).await
            }
        };
        std::mem::forget(trx);
        if !was_cut {
            return None;
        }
        let log = &e.pool.as_ref().unwrap().log;
        log.flush_up_to(log.get_lsn()).await.unwrap();
        drop(env);
        let n_stored = pages(&e, &t).await[0] - n_pages[0];
        let what = format!("{format:?} {crash:?}, {n} steps");
        let dir = e.crash();
        let before = (before, n_pages);
        let is_part =
            after_crash(dir, opts, &t, before, (c1, big), &what).await;
        Some(is_part.then_some(n_stored))
    }

    /// Each page of a long value is a step of its own. The power fails after any
    /// of them, and nothing is left after the next start: the rows, the
    /// segments and the free lists are as before.
    #[rstest]
    #[tokio::test]
    async fn a_crash_after_any_page_leaves_nothing(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
        #[values(
            Crash::Insert,
            Crash::Update,
            Crash::UndoInsert,
            Crash::UndoUpdate,
            Crash::Purge
        )]
        crash: Crash,
    ) {
        let (mut n, mut parts) = (1, BTreeSet::new());
        let opts = PoolOpts::new(pool_from_env(), 512);
        while let Some(part) = crash_after_steps(
            format,
            crash,
            n,
            four_pages(format),
            opts.clone(),
        )
        .await
        {
            n += 1;
            parts.extend(part);
        }
        // Between any two of the four pages.
        assert_eq!(parts, BTreeSet::from([1, 2, 3]), "{} steps", n - 1);
    }

    /// A log of 2 MB in all, and a table that can have values larger than that.
    fn small_log() -> PoolOpts {
        let mut opts = PoolOpts::new(BIG_SPACE_POOL, 512);
        opts.log_file_size = 1 << 20;
        opts
    }

    const LARGER_THAN_THE_LOG: usize = 5 << 19;

    /// The power fails at the beginning, in the middle and near the end of the
    /// work on a value that is larger than the log.
    #[rstest]
    #[tokio::test]
    async fn a_crash_in_a_value_larger_than_the_log(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
        #[values(
            Crash::Insert,
            Crash::Update,
            Crash::UndoInsert,
            Crash::UndoUpdate,
            Crash::Purge
        )]
        crash: Crash,
    ) {
        let page_size = match format {
            Format::Compressed(size) => size,
            _ => UNIV_PAGE_SIZE,
        };
        let n_pages = LARGER_THAN_THE_LOG / page_size;
        for n in [3, n_pages / 2, n_pages - 3] {
            let big = noise(3, LARGER_THAN_THE_LOG);
            let r = crash_after_steps(format, crash, n, big, small_log());
            assert!(r.await.is_some(), "it has fewer than {n} steps");
        }
    }

    /// A value that is larger than the log is stored, replaced, undone and
    /// purged like any other.
    #[rstest]
    #[tokio::test]
    async fn a_value_can_be_larger_than_the_log(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
    ) {
        let mut opts = small_log();
        opts.zip_size = format.zip_size();
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let log = &e.pool.as_ref().unwrap().log;
        let [a, b] = [1, 2].map(|seed| noise(seed, LARGER_THAN_THE_LOG));
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        for commits in [false, true] {
            let start = log.get_lsn();
            let trx = begin().await.unwrap();
            insert(&env, &trx, &t, 1, &a).await;
            assert!(log.get_lsn() - start > LARGER_THAN_THE_LOG as u64);
            if commits {
                trx.commit().await.unwrap();
            } else {
                trx.rollback(&mut env.undoer()).await.unwrap();
            }
            check_pages(&e, &env, &t).await;
            let want = if commits { vec![(1, a.clone())] } else { vec![] };
            assert!(rows(&e, &t).await == want, "insert, {commits}");
        }
        for commits in [false, true] {
            let trx = begin().await.unwrap();
            update(&e, &env, &trx, &t, 1, &a, &b).await;
            if commits {
                trx.commit().await.unwrap();
            } else {
                trx.rollback(&mut env.undoer()).await.unwrap();
            }
            check_pages(&e, &env, &t).await;
            let want = if commits { &b } else { &a };
            assert!(rows(&e, &t).await == [(1, want.clone())], "{commits}");
        }
        let trx = begin().await.unwrap();
        delete(&e, &env, &trx, &t, 1).await;
        trx.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
        assert!(rows(&e, &t).await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn a_crash_in_a_large_value_is_undone(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
        #[values(
            Crash::Insert,
            Crash::Update,
            Crash::UndoInsert,
            Crash::UndoUpdate
        )]
        crash: Crash,
    ) {
        let mut incomplete = 0;
        for seed in 1..=5 {
            incomplete +=
                usize::from(crash_and_recover(format, crash, seed).await);
        }
        println!("{format:?} {crash:?}: {incomplete} of 5 incomplete");
        assert!(incomplete >= 2, "only {incomplete} crashes hit the value");
    }

    /// A statement has stored a part of a long value when it fails after `n`
    /// steps, and its transaction rolls back. Another transaction waits for the
    /// row all the time, and then does its own change. Returns how many pages the
    /// value had if it was incomplete, or `None` if the statement has fewer
    /// steps.
    async fn wait_for_a_half_row(
        format: Format,
        is_insert: bool,
        n: usize,
    ) -> Option<Option<usize>> {
        let what = format!("{format:?} {is_insert} {n}");
        let mut opts = PoolOpts::new(pool_from_env(), 512);
        opts.zip_size = format.zip_size();
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let old = noise(1, 60_000);
        let trx = begin().await.unwrap();
        insert(&env, &trx, &t, 1, &old).await;
        trx.commit().await.unwrap();
        let n_pages = pages(&e, &t).await[0];

        let change = async |trx: &Arc<Trx>, new: &[u8]| {
            if is_insert {
                insert(&env, trx, &t, 3, new).await;
            } else {
                update(&e, &env, trx, &t, 1, &old, new).await;
            }
        };
        let events = Recorder::default();
        let _listening = events.listen();
        let first = begin().await.unwrap();
        let big = four_pages(format);
        let was_cut = cut_after(&events, n, change(&first, &big)).await;
        let c1 = if is_insert { 3 } else { 1 };
        let is_part = reference(&e, &t, c1)
            .await
            .is_some_and(|(page_no, len)| page_no != 0 && len == 0);
        let n_stored = pages(&e, &t).await[0] - n_pages;

        // Others run between the steps of the rollback.
        events.between_steps(|| Some(Box::pin(tokio::task::yield_now())));
        let second = begin().await.unwrap();
        let mine = noise(4, big.len());
        let has_ended = Cell::new(false);
        let my_change = async {
            change(&second, &mine).await;
            has_ended.set(true);
        };
        let rollback = async {
            while e.lock_sys.n_suspended() == 0 && !has_ended.get() {
                tokio::task::yield_now().await;
            }
            let waits = !has_ended.get();
            first.rollback(&mut env.undoer()).await.unwrap();
            waits
        };
        let both = async { tokio::join!(my_change, rollback).1 };
        let limit = Duration::from_secs(30);
        let waits = tokio::time::timeout(limit, both).await.expect(&what);
        events.end_life();
        second.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
        let want = if is_insert {
            vec![(1, old.clone()), (3, mine)]
        } else {
            vec![(1, mine)]
        };
        assert!(rows(&e, &t).await == want, "{what}: rows");
        assert!(waits || !is_part, "{what}: it didn't wait");
        was_cut.then_some(is_part.then_some(n_stored))
    }

    #[rstest]
    #[tokio::test]
    async fn a_waiter_goes_on_after_a_half_value(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
        #[values(false, true)] is_insert: bool,
    ) {
        let (mut n, mut parts) = (1, BTreeSet::new());
        while let Some(part) = wait_for_a_half_row(format, is_insert, n).await
        {
            n += 1;
            parts.extend(part);
        }
        // Between any two of the four pages.
        assert_eq!(parts, BTreeSet::from([1, 2, 3]), "{} steps", n - 1);
    }

    /// A failed read stops a rollback while it applies an undo record. The
    /// next rollback applies it again, for every kind of record, and also
    /// if some pages of a value are already free.
    #[rstest]
    #[tokio::test]
    async fn a_failed_rollback_is_repeated(
        #[values(Format::Compact, Format::Dynamic, Format::Compressed(8192))]
        format: Format,
    ) {
        let io = CrashIo::new();
        let mut opts = PoolOpts::new(pool_from_env(), 1024);
        opts.zip_size = format.zip_size();
        let mut e =
            Env::new_pool_with(opts.clone(), KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        opts.frames = 48;
        opts.backend = Some(io.backend());
        let (e, ..) = Env::open(e.shutdown().await, opts).await.unwrap();
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let before = vec![(1, b"short 1".to_vec()), (2, noise(2, 60_000))];
        let trx = begin().await.unwrap();
        for (c1, c3) in &before {
            insert(&env, &trx, &t, *c1, c3).await;
        }
        trx.commit().await.unwrap();
        let n_pages = pages(&e, &t).await;
        let mut n_failed = 0;
        for n in (0..).step_by(4) {
            let trx = begin().await.unwrap();
            insert(&env, &trx, &t, 4, b"short 4").await;
            trx.commit().await.unwrap();
            let trx = begin().await.unwrap();
            delete(&e, &env, &trx, &t, 4).await;
            trx.commit().await.unwrap();

            // Together more pages than the pool has frames.
            let trx = begin().await.unwrap();
            insert(&env, &trx, &t, 4, &noise(4, 200_000)).await;
            update(&e, &env, &trx, &t, 1, &before[0].1, &noise(5, 200_000))
                .await;
            delete(&e, &env, &trx, &t, 2).await;
            insert(&env, &trx, &t, 2, &noise(6, 200_000)).await;
            insert(&env, &trx, &t, 3, &noise(3, 200_000)).await;
            io.fail_read(n);
            let r = trx.rollback(&mut env.undoer()).await;
            let failed = io.read_failed();
            io.fail_read(u64::MAX);
            assert_eq!(r.is_err(), failed, "{n}: {r:?}");
            if failed {
                n_failed += 1;
                trx.rollback(&mut env.undoer()).await.unwrap();
            }
            check_pages(&e, &env, &t).await;
            assert!(rows(&e, &t).await == before, "{n}: rows");
            assert_eq!(pages(&e, &t).await, n_pages, "{n}: pages");
            if !failed {
                break;
            }
        }
        assert!(n_failed > 3, "only {n_failed} rollbacks failed");
    }

    /// Purge or a rollback can't read the undo page that tells whether an
    /// old index entry is still needed. It must fail and keep the entry, or
    /// an older view misses the row without an error. If a rollback fails in
    /// the middle of a change, the engine stops, and the next start repeats it.
    #[rstest]
    #[tokio::test]
    async fn a_failed_read_of_undo_keeps_the_entry(
        #[values(false, true)] rollback: bool,
    ) {
        let io = CrashIo::new();
        let mut opts = PoolOpts::new(pool_from_env(), 1024);
        let mut e =
            Env::new_pool_with(opts.clone(), KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(Format::Dynamic.flags()).await);
        opts.frames = 48;
        opts.backend = Some(io.backend());
        let (mut e, ..) =
            Env::open(e.shutdown().await, opts.clone()).await.unwrap();
        let env = e.row_env(&[&t]);
        let level = IsolationLevel::RepeatableRead;
        let trx = e.sys.trx_begin(level).await.unwrap();
        insert(&env, &trx, &t, 1, b"a").await;
        insert(&env, &trx, &t, 3, b"0").await;
        trx.commit().await.unwrap();

        drop(env);

        let (mut n_failed, mut n_stopped) = (0, 0);
        for n in 0.. {
            let env = e.row_env(&[&t]);
            let begin = || e.sys.trx_begin(level);
            let change = async |trx: &Arc<Trx>, c1, old: &[u8], new: &[u8]| {
                update(&e, &env, trx, &t, c1, old, new).await;
            };
            // With a change from the start, its undo log is on another page
            // than those of the others.
            let last = begin().await.unwrap();
            change(&last, 3, b"0", b"1").await;
            let mut view = begin().await.unwrap();
            let mut seen = keys_by_c3(&env, &view, &t).await;
            for (old, new) in [(b"a", b"b"), (b"b", b"a")] {
                let trx = begin().await.unwrap();
                let trx = if rollback && old == b"b" { &last } else { &trx };
                change(trx, 1, old, new).await;
                if !Arc::ptr_eq(trx, &last) {
                    trx.commit().await.unwrap();
                }
            }
            if !rollback {
                // It sees both changes, so purge may look at them.
                view.commit().await.unwrap();
                view = begin().await.unwrap();
                seen = keys_by_c3(&env, &view, &t).await;
                change(&last, 1, b"a", b"c").await;
                last.commit().await.unwrap();
            }
            assert_eq!(seen.len(), 2);
            empty_pool(&e).await;

            io.fail_read(n);
            let r = if rollback {
                last.rollback(&mut env.undoer()).await
            } else {
                let purge = TrxPurge::new(&e.sys);
                purge.run_until_idle(&mut env.purger()).await
            };
            let failed = io.read_failed();
            io.fail_read(u64::MAX);
            assert_eq!(r.is_err(), failed, "{n}: {r:?}");
            // An engine that has stopped gives nobody a page.
            let mut m = e.io.mtr().await.unwrap();
            let page = PageId { space_id: SPACE, page_no: 0 };
            let stopped = m.latch_page(page, PageLatch::S).await.is_err();
            m.commit().await.unwrap();
            drop(m);
            if stopped {
                assert!(failed && rollback, "{n}");
                n_stopped += 1;
                drop((last, view, env));
                let files = e.crash();
                let (new, _, open) =
                    Env::open(files, opts.clone()).await.unwrap();
                e = new;
                assert_eq!(open.len(), 1, "{n}");
                let env = e.row_env(&[&t]);
                let undo = &mut env.undoer();
                e.sys.rollback_or_clean_recovered(&open, undo).await.unwrap();
                let view = e.sys.trx_begin(level).await.unwrap();
                assert_eq!(keys_by_c3(&env, &view, &t).await, seen, "{n}");
                view.commit().await.unwrap();
            } else {
                assert_eq!(keys_by_c3(&env, &view, &t).await, seen, "{n}");
                if failed && rollback {
                    last.rollback(&mut env.undoer()).await.unwrap();
                    assert_eq!(keys_by_c3(&env, &view, &t).await, seen, "{n}");
                }
                view.commit().await.unwrap();
            }

            let env = e.row_env(&[&t]);
            let change = async |trx: &Arc<Trx>, c1, old: &[u8], new: &[u8]| {
                update(&e, &env, trx, &t, c1, old, new).await;
            };
            let trx = e.sys.trx_begin(level).await.unwrap();
            if rollback {
                change(&trx, 1, b"b", b"a").await;
            } else {
                change(&trx, 1, b"c", b"a").await;
                change(&trx, 3, b"1", b"0").await;
            }
            trx.commit().await.unwrap();
            let purge = TrxPurge::new(&e.sys);
            purge.run_until_idle(&mut env.purger()).await.unwrap();
            e.validate(&t).await;
            if !failed {
                break;
            }
            n_failed += 1;
        }
        println!("{n_failed} reads failed, {n_stopped} in a change");
        assert!(n_failed - n_stopped > 3, "{n_failed}, {n_stopped}");
    }

    /// The rows after some statements with long values, how many undo records
    /// they have written, and the used pages after purge. With `stops`, each
    /// stops after each of its steps.
    async fn after_statements(
        stops: bool,
    ) -> (Vec<(u32, Vec<u8>)>, u64, Vec<usize>) {
        let mut e = Env::new(KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(Format::Dynamic.flags()).await);
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let (a, b) = (noise(1, 60_000), noise(2, 50_000));
        let stopping = stops.then(Stops::new);
        insert(&env, &trx, &t, 1, &a).await;
        insert(&env, &trx, &t, 2, b"short").await;
        insert(&env, &trx, &t, 3, &b).await;
        update(&e, &env, &trx, &t, 2, b"short", &b).await;
        update(&e, &env, &trx, &t, 1, &a, &b).await;
        delete(&e, &env, &trx, &t, 3).await;
        // The row gets another key, and keeps its long value.
        let mut node = node_on(&e, &t, 1).await;
        node.update = row_upd_calc_diff(
            &t,
            &t1_row(&t, 1, Some(&c2(1)), Some(&b)),
            &t1_row(&t, 4, Some(&c2(4)), Some(&b)),
        );
        row_update_for_client(&env, &trx, &mut node).await.unwrap();
        if let Some(s) = stopping {
            // The inserts alone have 7, 6 and 7 steps.
            assert!(s.count() > 20, "{}", s.count());
        }
        let n = trx.get_undo_no();
        trx.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
        (rows(&e, &t).await, n, pages(&e, &t).await)
    }

    /// A statement can stop after each of its steps, also between the row and
    /// its long values. When it goes on, it does nothing twice and forgets
    /// nothing.
    #[rstest]
    fn a_statement_with_long_values_goes_on(
        #[values(Plant::EntryBeginsAgain, Plant::LongValuesForgotten)]
        mistake: Plant,
    ) {
        finds(mistake, || async {
            let expected = after_statements(false).await;
            assert!(after_statements(true).await == expected);
        });
    }

    /// The tablespace is full. The rollback of the statement finds a
    /// reference to a part of the value, or an empty one if not even the
    /// first page was written.
    #[tokio::test]
    async fn a_value_that_does_not_fit_is_undone() {
        let mut opts = PoolOpts::new(pool_from_env(), 512);
        let disk = FsyncCounter::default();
        opts.backend = Some(disk.backend());
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(Format::Dynamic.flags()).await);
        // The file can't get longer.
        disk.fail(Some("set_len"));
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let short = b"short".to_vec();
        insert(&env, &trx, &t, 1, &short).await;
        let mut before = vec![(1, short.clone())];

        // The first page in the reference after each failure.
        let mut found = vec![];
        for len in [300_000, 75_000, 15_000] {
            loop {
                let c1 = before.len() as u32 + 1;
                let value = noise(c1.into(), len);
                let mut node = InsNode::new(t.clone());
                node.row = t1_row(&t, c1, Some(&c2(c1)), Some(&value));
                let savept = trx.savept_take();
                let (r, _) = row_ins_step(&env, &trx, &mut node).await;
                if r.is_ok() {
                    before.push((c1, value));
                    continue;
                }
                assert_eq!(r, Err(DbErr::OutOfFileSpace));
                found.push(reference(&e, &t, c1).await.map(|(no, _)| no));
                let undo = &mut env.undoer();
                trx.general_rollback(Some(savept), undo).await.unwrap();
                assert!(rows(&e, &t).await == before, "insert of {len}");
                break;
            }
            let mut node = node_on(&e, &t, 1).await;
            node.update = row_upd_calc_diff(
                &t,
                &t1_row(&t, 1, Some(&c2(1)), Some(&short)),
                &t1_row(&t, 1, Some(&c2(1)), Some(&noise(1, len))),
            );
            let savept = trx.savept_take();
            let (r, _) = row_upd_step(&env, &trx, &mut node).await;
            assert_eq!(r, Err(DbErr::OutOfFileSpace));
            found.push(reference(&e, &t, 1).await.map(|(no, _)| no));
            let undo = &mut env.undoer();
            trx.general_rollback(Some(savept), undo).await.unwrap();
            assert!(rows(&e, &t).await == before, "update to {len}");
        }
        trx.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
        assert!(found.contains(&Some(0)), "{found:?}");
        assert!(found.iter().flatten().any(|no| *no != 0), "{found:?}");
    }

    /// Freeing a value logs little for each page, but a value of enough
    /// pages would not fit in one mini-transaction either.
    #[tokio::test]
    async fn freeing_a_value_of_many_pages() {
        let format = Format::Compressed(1024);
        let mut opts = PoolOpts::new(BIG_SPACE_POOL, 1024);
        opts.zip_size = format.zip_size();
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let n_pages = pages(&e, &t).await;
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 1, &noise(1, 4_000_000)).await;
        let log = &e.pool.as_ref().unwrap().log;
        let start = log.get_lsn();
        trx.rollback(&mut env.undoer()).await.unwrap();
        let logged = log.get_lsn() - start;
        println!("freeing 4 MB on pages of 1 KiB: {logged} bytes of log");
        // Half of the log buffer of the test pool.
        assert!(logged > 128 * 1024);
        assert_eq!(rows(&e, &t).await, vec![]);
        assert_eq!(pages(&e, &t).await, n_pages);
        e.validate(&t).await;
    }

    /// The value of a version: the version, then noise that depends on it.
    fn value(version: u32) -> Vec<u8> {
        let mut v = version.to_be_bytes().to_vec();
        v.extend(noise(version.into(), 400_000 + 10_000 * version as usize));
        v
    }

    /// While one task writes, commits, rolls back and purges values larger
    /// than the log buffer, readers always see a whole committed value:
    /// not one that is still being written, and not the pages of one that
    /// is being freed.
    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn readers_see_only_whole_values(
        #[values(
            Format::Compact,
            Format::Dynamic,
            Format::Compressed(8192),
            Format::Compressed(1024)
        )]
        format: Format,
    ) {
        // Too few frames for a value on pages of 1 KiB.
        let mut opts = PoolOpts::new(BIG_SPACE_POOL, 256);
        opts.zip_size = format.zip_size();
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let trx = e.sys.trx_begin(IsolationLevel::RepeatableRead).await;
        let trx = trx.unwrap();
        insert(&env, &trx, &t, 1, &value(0)).await;
        trx.commit().await.unwrap();
        let e = Arc::new(e);

        let done = Arc::new(AtomicBool::new(false));
        let committed = Arc::new(AtomicU32::new(0));
        let mut readers = vec![];
        for level in
            [IsolationLevel::RepeatableRead, IsolationLevel::ReadCommitted]
        {
            let (e, env, t) = (e.clone(), env.clone(), t.clone());
            let (done, committed) = (done.clone(), committed.clone());
            readers.push(tokio::spawn(async move {
                let mut n = 0;
                while !done.load(Ordering::SeqCst) {
                    let oldest = committed.load(Ordering::SeqCst);
                    let trx = e.sys.trx_begin(level).await.unwrap();
                    let mut pb = Prebuilt::new(t.clone(), 0);
                    pb.search_tuple =
                        key1(&t, 0, Some(&1u32.to_be_bytes())).into();
                    row_search_for_client(
                        &env,
                        &trx,
                        &mut pb,
                        SrchMode::Ge,
                        MatchMode::Exact,
                        CurOp::MoveTo,
                    )
                    .await
                    .unwrap();
                    let rec = pb.current().unwrap().clone();
                    let mut io = e.io.mtr().await.unwrap();
                    let v = BtrExtern { io: &mut io, index: &t.clust().def }
                        .ext_full(rec.field(4).unwrap())
                        .await
                        .unwrap();
                    io.commit().await.unwrap();
                    trx.commit().await.unwrap();
                    let version =
                        u32::from_be_bytes(v[..4].try_into().unwrap());
                    assert!(version.is_multiple_of(2) && version >= oldest);
                    assert!(v == value(version), "a part of {version}");
                    n += 1;
                }
                n
            }));
        }
        // Even versions are committed, odd ones are rolled back.
        let mut current = value(0);
        for version in 1..=8 {
            let new = value(version);
            let trx = e.sys.trx_begin(IsolationLevel::RepeatableRead).await;
            let trx = trx.unwrap();
            update(&e, &env, &trx, &t, 1, &current, &new).await;
            if version % 2 == 0 {
                trx.commit().await.unwrap();
                committed.store(version, Ordering::SeqCst);
                current = new;
                TrxPurge::new(&e.sys)
                    .run_until_idle(&mut env.purger())
                    .await
                    .unwrap();
            } else {
                trx.rollback(&mut env.undoer()).await.unwrap();
            }
        }
        done.store(true, Ordering::SeqCst);
        for r in readers {
            assert!(r.await.unwrap() > 0);
        }
        e.validate(&t).await;
    }

    /// The keys of the rows that `trx` finds with the index on `c3`.
    async fn keys_by_c3(
        env: &RowEnv,
        trx: &Arc<Trx>,
        t: &Arc<RowTable>,
    ) -> Vec<u32> {
        let mut pb = Prebuilt::new(t.clone(), 2);
        pb.need_to_access_clustered = true;
        let mut keys = vec![];
        let mut op = CurOp::MoveTo;
        loop {
            let r = row_search_for_client(
                env,
                trx,
                &mut pb,
                SrchMode::G,
                MatchMode::Default,
                op,
            )
            .await;
            match r {
                Ok(()) => {
                    let c1 = pb.current().unwrap().field(0).unwrap();
                    keys.push(u32::from_be_bytes(c1.try_into().unwrap()));
                    pb.leave_row();
                }
                Err(DbErr::EndOfIndex | DbErr::RecordNotFound) => return keys,
                Err(e) => panic!("{e:?}"),
            }
            op = CurOp::Next;
        }
    }

    /// A scan by the prefix index on an off-page column finds each row once,
    /// also if it has to compare the entry with the value of the row.
    #[rstest]
    #[tokio::test]
    async fn a_scan_by_an_off_page_column_finds_every_row(
        #[values(Format::Compact, Format::Dynamic, Format::Compressed(8192))]
        format: Format,
    ) {
        let mut opts = PoolOpts::new(pool_from_env(), 512);
        opts.zip_size = format.zip_size();
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = Arc::new(e.t1_with(format.flags()).await);
        let env = e.row_env(&[&t]);
        let begin = |level| e.sys.trx_begin(level);
        let (big, big2) = (noise(1, 20_000), noise(2, 20_000));
        let trx = begin(IsolationLevel::RepeatableRead).await.unwrap();
        insert(&env, &trx, &t, 1, &big).await;
        insert(&env, &trx, &t, 2, &big2).await;
        trx.commit().await.unwrap();

        let old = begin(IsolationLevel::RepeatableRead).await.unwrap();
        let all = keys_by_c3(&env, &old, &t).await;
        assert_eq!(all.len(), 2);

        // Another column of row 1 changes, and the value of row 2 becomes
        // the beginning of the old one.
        let trx = begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut node = node_on(&e, &t, 1).await;
        node.update = row_upd_calc_diff(
            &t,
            &t1_row(&t, 1, Some(&c2(1)), Some(&big)),
            &t1_row(&t, 1, Some(b"new"), Some(&big)),
        );
        row_update_for_client(&env, &trx, &mut node).await.unwrap();
        trx.mark_sql_stat_end();
        update(&e, &env, &trx, &t, 2, &big2, &big2[..4]).await;
        trx.commit().await.unwrap();

        assert_eq!(keys_by_c3(&env, &old, &t).await, all);
        let dirty = begin(IsolationLevel::ReadUncommitted).await.unwrap();
        assert_eq!(keys_by_c3(&env, &dirty, &t).await, all);
        dirty.commit().await.unwrap();
        old.commit().await.unwrap();
    }

    /// An update of the key that has to wait for a row lock reads the old
    /// row again, which owns its off-page columns no more. The new row
    /// must own them nevertheless, or nobody frees them.
    #[rstest]
    #[tokio::test]
    async fn a_moved_value_is_freed_after_a_lock_wait(
        #[values(Format::Compact, Format::Dynamic)] format: Format,
        // Without and with the index on the value.
        #[values(2, 3)] n_indexes: usize,
    ) {
        let opts = PoolOpts::new(pool_from_env(), 512);
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let t = e.t1_with_indexes(format.flags(), n_indexes).await;
        let t = Arc::new(t);
        let env = e.row_env(&[&t]);
        let begin = || e.sys.trx_begin(IsolationLevel::RepeatableRead);
        let big = noise(1, 60_000);
        let trx = begin().await.unwrap();
        insert(&env, &trx, &t, 1, &big).await;
        trx.commit().await.unwrap();

        let a = begin().await.unwrap();
        insert(&env, &a, &t, 2, b"short").await;
        let b = begin().await.unwrap();
        let mut node = node_on(&e, &t, 1).await;
        node.update = row_upd_calc_diff(
            &t,
            &t1_row(&t, 1, Some(&c2(1)), Some(&big)),
            &t1_row(&t, 2, Some(&c2(1)), Some(&big)),
        );
        let (moved, ()) =
            tokio::join!(row_update_for_client(&env, &b, &mut node), async {
                while e.lock_sys.n_suspended() == 0 {
                    tokio::task::yield_now().await;
                }
                a.rollback(&mut env.undoer()).await.unwrap();
            });
        moved.unwrap();
        b.commit().await.unwrap();
        check_pages(&e, &env, &t).await;

        let trx = begin().await.unwrap();
        delete(&e, &env, &trx, &t, 2).await;
        trx.commit().await.unwrap();
        check_pages(&e, &env, &t).await;
        assert!(e.scan(t.clust()).await.is_empty());
    }

    /// Several values of a few hundred bytes go off-page, too. A longer
    /// column prefix index has the whole value.
    #[rstest]
    #[tokio::test]
    async fn short_off_page_values_with_a_long_index_prefix(
        #[values(false, true)] rollback: bool,
    ) {
        const N: usize = 20;
        let opts = PoolOpts::new(pool_from_env(), 512);
        let mut e = Env::new_pool_with(opts, KeyFormat::default()).await;
        let flags = Format::Dynamic.flags();
        let mut t = DictTable::new("db/t", SPACE, N + 1, flags);
        t.id = 22;
        let not_null = (DATA_NOT_NULL | DATA_UNSIGNED) as u32;
        t.add_col("id", DATA_INT as u32, not_null, 4);
        for i in 0..N {
            t.add_col(format!("b{i}"), DATA_BLOB as u32, 0, 0);
        }
        let primary = DICT_CLUSTERED | DICT_UNIQUE;
        let t = e
            .create_table(
                t,
                &[
                    ("PRIMARY", primary, &[("id", 0)]),
                    ("first", 0, &[("b0", 767)]),
                    ("last", 0, &[("b19", 767)]),
                ],
            )
            .await;
        let t = Arc::new(t);
        let env = e.row_env(&[&t]);
        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let mut node = InsNode::new(t.clone());
        node.row = t.row_template();
        let mut set = |i: usize, d: &[u8]| {
            let ty = col_dtype(&t.dict.cols[i]);
            node.row.fields[i] = data_field(ty, d);
        };
        set(0, &1u32.to_be_bytes());
        for i in 1..=N {
            set(i, &noise(i as u64, 390));
        }
        // The longest go off-page first.
        set(1, &noise(1, 600));
        set(N, &noise(2, 600));
        row_insert_for_client(&env, &trx, &mut node).await.unwrap();
        trx.commit().await.unwrap();
        let recs = e.scan(t.clust()).await;
        // `b0` is after the key and two system columns.
        assert!(recs[0].is_ext(3));

        let trx =
            e.sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        delete(&e, &env, &trx, &t, 1).await;
        if rollback {
            trx.rollback(&mut env.undoer()).await.unwrap();
        } else {
            trx.commit().await.unwrap();
        }
        check_pages(&e, &env, &t).await;
        for i in &t.indexes {
            assert_eq!(e.scan(i).await.len(), usize::from(rollback));
        }
    }
}
