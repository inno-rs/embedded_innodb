//! The pool as the log sees it ([`Preflush`]) and as recovery sees it
//! ([`PoolPageStore`], [`FilStore`]), and the consolidated doublewrite.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tracing::Level;

use super::conformance::{
    Env, SPACE, WriteGate, bump, cfg, initial_page, pid,
};
use crate::{
    buf::{
        buf0checksum::buf_flush_init_for_writing,
        pool::{
            BufPool, BufPoolConfig, BufferPool, GetMode, HashPool, LatchMode,
            dblwr::{
                DblwrArea, DoubleWrite,
                trx_sys_doublewrite_init_or_restore_pages,
            },
            store::{FilStore, PoolPageStore},
            wal::RedoWal,
        },
    },
    innodb::innodb0types::{DbErr, Lsn, UNIV_PAGE_SIZE},
    log::{
        log0group::LogGroupGeometry,
        log0log::{Log, Preflush, log_calc_max_ages},
        log0recovery::{
            LogFiles, RecoveryConfig, recv_recovery_from_checkpoint_start,
        },
        log0store::PageStore,
    },
    mtr::mtr0mtr::Mtr,
    page::page0types::PageWrite,
    tests::test0logged::Logged,
    trx::trx0sys::{
        TRX_SYS_DOUBLEWRITE, TRX_SYS_DOUBLEWRITE_BLOCK1,
        TRX_SYS_DOUBLEWRITE_BLOCK2, TRX_SYS_DOUBLEWRITE_MAGIC,
        TRX_SYS_DOUBLEWRITE_MAGIC_N, TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED,
        TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N, TRX_SYS_PAGE_NO,
    },
};

/// Dirty page `n` with one logged 4-byte write; returns the mtr's start.
async fn dirty<P: BufferPool + Preflush>(
    p: &P,
    env: &Env,
    n: u32,
    v: u32,
) -> Lsn {
    let mut m = Mtr::start(p, &*env.wal.lsn).await.unwrap();
    let s = m.get_x(pid(n)).await.unwrap();
    m.page_mut(s).write_u32(200, v);
    m.commit().await.unwrap().unwrap().0
}

#[tokio::test]
async fn preflush_flushes_pages_older_than_the_limit() {
    let env = Env::new();
    let c = BufPoolConfig { flush_batch: 2, ..BufPoolConfig::with_frames(16) };
    let p: BufPool = HashPool::new(c, env.deps()).unwrap().into();
    assert_eq!(Preflush::oldest_modification(&p), None);
    let l3 = dirty(&p, &env, 3, 33).await;
    let l4 = dirty(&p, &env, 4, 44).await;
    let l5 = dirty(&p, &env, 5, 55).await;
    assert!(l3 < l4 && l4 < l5);
    assert_eq!(Preflush::oldest_modification(&p), Some(l3));

    assert!(Preflush::flush_list(&p, l5, true).await.unwrap());
    let be = |b: &[u8]| u32::from_be_bytes(b[200..204].try_into().unwrap());
    assert_eq!(be(&env.disk_page(SPACE, 3).await), 33);
    assert_eq!(be(&env.disk_page(SPACE, 4).await), 44);
    assert_eq!(be(&env.disk_page(SPACE, 5).await), be(&initial_page(5)[..]));
    assert_eq!(Preflush::oldest_modification(&p), Some(l5));
    p.sync_data_files().await.unwrap();

    // An asynchronous request writes the batch in the background.
    assert!(Preflush::flush_list(&p, Lsn::MAX, false).await.unwrap());
    p.wait_io_idle().await;
    assert_eq!(Preflush::oldest_modification(&p), None);
    assert_eq!(be(&env.disk_page(SPACE, 5).await), 55);
}

/// Writing several times the log capacity through `Mtr::start` (which
/// runs `log_free_check` with the pool as `Preflush`) keeps the checkpoint
/// age within the margins. After a crash, recovery over a fresh pool
/// (`PoolPageStore`) rebuilds every page.
#[tokio::test]
async fn log_margins_flush_the_pool_and_recovery_runs_over_it() {
    let env = Env::new();
    let logdir = tempfile::tempdir().unwrap();
    let geometry = LogGroupGeometry::new(2, 1 << 20);
    let ages = log_calc_max_ages(&geometry).unwrap();
    let log = Arc::new(
        Log::create_in_dir(logdir.path(), geometry, 256 * 1024).await.unwrap(),
    );
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    let p = HashPool::new(BufPoolConfig::with_frames(16), deps).unwrap();
    log.make_checkpoint_at(&p, None, true).await.unwrap();

    let n_pages = 8u32;
    let mut model: Vec<Vec<u8>> =
        (0..n_pages).map(|n| initial_page(n).to_vec()).collect();
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    let mut max_age = 0;
    while log.get_lsn() < 5 * geometry.capacity() {
        let n = rng.random_range(0..n_pages);
        let len = rng.random_range(100..2000);
        let off = rng.random_range(38..UNIV_PAGE_SIZE - 8 - len);
        let data: Vec<u8> = (0..len).map(|_| rng.random()).collect();
        let mut m = Mtr::start(&p, &*log).await.unwrap();
        let s = m.get_x(pid(n)).await.unwrap();
        m.page_mut(s).write_bytes(off, &data);
        m.commit().await.unwrap().unwrap();
        model[n as usize][off..off + len].copy_from_slice(&data);
        max_age = max_age.max(log.get_lsn() - log.last_checkpoint_lsn());
    }
    assert!(max_age <= ages.max_checkpoint_age + 4096, "{max_age} {ages:?}");
    let lsn = log.get_lsn();
    log.flush_up_to(lsn).await.unwrap();
    // Crash: dirty frames are lost.
    drop(p);

    let rp =
        HashPool::new(BufPoolConfig::with_frames(16), env.deps()).unwrap();
    // A page already cached before recovery is kept in step by the store.
    drop(rp.get(pid(0), LatchMode::Shared, GetMode::Always).await.unwrap());
    let store = PoolPageStore::new(&rp, env.fil.clone());
    let files = LogFiles::open_in_dir(logdir.path(), 2).await.unwrap();
    let recovery = recv_recovery_from_checkpoint_start(
        files,
        &store,
        &RecoveryConfig::new(256 * 1024, 0),
    )
    .await
    .unwrap();
    assert!(recovery.doublewrite.is_none());
    let (_log, report) = recovery.finish(&store).await.unwrap();
    assert_eq!(report.recovered_lsn, lsn);
    let payload = 38..UNIV_PAGE_SIZE - 8;
    for n in 0..n_pages {
        let disk = env.disk_page(SPACE, n).await;
        assert!(
            disk[payload.clone()] == model[n as usize][payload.clone()],
            "page {n} on disk"
        );
        let g = rp
            .get(pid(n), LatchMode::Shared, GetMode::Always)
            .await
            .unwrap()
            .unwrap();
        assert!(g.as_ref() == &disk[..], "page {n} in the pool");
    }
    rp.debug_check_quiescent();
}

/// Each change is of another page, so the pages get too old one after the
/// other. The margin of the log then writes them in batches, and not each
/// one alone (#774). The writer never waits for anything else, so on this
/// runtime of one thread the batches go on only while it waits for them.
#[tokio::test]
async fn log_margins_write_whole_batches() {
    let env = Env::with_pages(512);
    let logdir = tempfile::tempdir().unwrap();
    let geometry = LogGroupGeometry::new(2, 1 << 20);
    let log = Arc::new(
        Log::create_in_dir(logdir.path(), geometry, 256 * 1024).await.unwrap(),
    );
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    deps.doublewrite = Some([64, 128]);
    let p = HashPool::new(BufPoolConfig::with_frames(1024), deps).unwrap();
    log.make_checkpoint_at(&p, None, true).await.unwrap();
    let mut n = 0;
    while log.get_lsn() < 3 * geometry.capacity() {
        let mut m = Mtr::start(&p, &*log).await.unwrap();
        let s = m.get_x(pid(n % 512)).await.unwrap();
        m.page_mut(s).write_bytes(100, &[n as u8; 4000]);
        m.commit().await.unwrap().unwrap();
        n += 1;
    }
    let s = p.stats();
    // One batch has one block of the doublewrite buffer.
    let mean = s.pages_written / s.dblwr_writes.max(1);
    assert!(s.dblwr_writes > 5 && mean >= 60, "{s:?}");
}

/// While the disk is full, each caller starts a batch that fails. The log says
/// so once, and not for each page.
#[test]
fn a_full_disk_is_reported_once() {
    let logged = Logged::of(Level::ERROR, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let env = Env::new();
            let p = HashPool::new(cfg(16), env.deps()).unwrap();
            for n in 0..4 {
                bump(&env, &p, n).await.unwrap();
            }
            env.io.fail_writes.store(true, Ordering::SeqCst);
            for _ in 0..5 {
                p.preflush(Lsn::MAX, false).await.unwrap();
                p.wait_io_idle().await;
            }
            assert_eq!(p.stats().pages_dirty, 4);
            env.io.fail_writes.store(false, Ordering::SeqCst);
            p.flush_all().await.unwrap();
        });
    });
    assert_eq!(logged.lines().count(), 1, "{logged}");
    assert!(logged.contains("a page can't be written"), "{logged}");
}

/// Many writers with the smallest log, each mini-transaction
/// with up to twelve pages, while the disk is full from time to time and
/// others make checkpoints. Then the pool is lost, and recovery has
/// everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn many_writers_and_a_full_disk() {
    const WRITERS: u32 = 8;
    const PAGES: u32 = 30;
    let env = Arc::new(Env::with_pages(512));
    let logdir = tempfile::tempdir().unwrap();
    let geometry = LogGroupGeometry::new(2, 1 << 20);
    let log = Arc::new(
        Log::create_in_dir(logdir.path(), geometry, 256 * 1024).await.unwrap(),
    );
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    deps.doublewrite = Some([64, 128]);
    let c = BufPoolConfig::with_frames(1024);
    let p = Arc::new(HashPool::new(c, deps).unwrap());
    log.make_checkpoint_at(&*p, None, true).await.unwrap();
    let end = 20 * geometry.capacity();
    let writers = (0..WRITERS).map(|w| {
        let (p, log) = (p.clone(), log.clone());
        tokio::spawn(async move {
            let mut rng = ChaCha8Rng::seed_from_u64(u64::from(w));
            let mut model = vec![0u8; PAGES as usize];
            let mut errors = 0;
            while log.get_lsn() < end {
                let mut m = match Mtr::start(&*p, &*log).await {
                    Ok(m) => m,
                    Err(e) => {
                        assert_eq!(e, DbErr::OutOfFileSpace);
                        errors += 1;
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        continue;
                    }
                };
                let first = rng.random_range(0..PAGES);
                for i in 0..rng.random_range(1..=12) {
                    let n = (first + i) % PAGES;
                    let v = model[n as usize].wrapping_add(1);
                    let s = m.get_x(pid(w * PAGES + n)).await.unwrap();
                    m.page_mut(s).write_bytes(100, &[v; 4000]);
                    model[n as usize] = v;
                }
                m.commit().await.unwrap().unwrap();
                let age = log.get_lsn() - log.last_checkpoint_lsn();
                assert!(age <= geometry.capacity(), "{age}");
            }
            (model, errors)
        })
    });
    let writers: Vec<_> = writers.collect();
    let trouble = tokio::spawn({
        let (env, p, log) = (env.clone(), p.clone(), log.clone());
        async move {
            while log.get_lsn() < end {
                env.io.fail_writes.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(3)).await;
                env.io.fail_writes.store(false, Ordering::SeqCst);
                let _ = log.checkpoint_at_oldest(&*p, true, false).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
    });
    let mut models = Vec::new();
    let mut errors = 0;
    for w in writers {
        let w = tokio::time::timeout(Duration::from_secs(100), w).await;
        let (model, n) = w.expect("a writer hangs").unwrap();
        models.push(model);
        errors += n;
    }
    trouble.await.unwrap();
    println!("{errors} errors, {:?}", p.stats());
    log.flush_up_to(log.get_lsn()).await.unwrap();
    p.wait_io_idle().await;
    drop(p);

    let rp =
        HashPool::new(BufPoolConfig::with_frames(600), env.deps()).unwrap();
    let store = PoolPageStore::new(&rp, env.fil.clone());
    let files = LogFiles::open_in_dir(logdir.path(), 2).await.unwrap();
    let c = RecoveryConfig::new(256 * 1024, 0);
    let recovery =
        recv_recovery_from_checkpoint_start(files, &store, &c).await.unwrap();
    recovery.finish(&store).await.unwrap();
    for (w, model) in models.iter().enumerate() {
        for (n, &v) in model.iter().enumerate() {
            let n = w as u32 * PAGES + n as u32;
            let disk = env.disk_page(SPACE, n).await;
            if v != 0 {
                assert!(disk[100..4100].iter().all(|&x| x == v), "page {n}");
            }
        }
    }
}

/// One page is changed by each mini-transaction, so it changes
/// while the batch in the background writes it, and stays the oldest one.
/// The load must still go on, and in batches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hot_page_and_the_margin_of_the_log() {
    let env = Env::with_pages(512);
    let logdir = tempfile::tempdir().unwrap();
    let geometry = LogGroupGeometry::new(2, 8 << 20);
    let log = Arc::new(
        Log::create_in_dir(logdir.path(), geometry, 256 * 1024).await.unwrap(),
    );
    let ages = log_calc_max_ages(&geometry).unwrap();
    let mut deps = env.deps();
    deps.wal = Arc::new(RedoWal(log.clone()));
    deps.doublewrite = Some([64, 128]);
    let p = HashPool::new(BufPoolConfig::with_frames(1024), deps).unwrap();
    log.make_checkpoint_at(&p, None, true).await.unwrap();
    let (mut n, mut at_limit, mut slowest) = (0, 0, Duration::ZERO);
    while log.get_lsn() < 6 * geometry.capacity() {
        let oldest = Preflush::oldest_modification(&p);
        let age = oldest.map_or(0, |o| log.get_lsn() - o);
        at_limit += u32::from(age > ages.max_modified_age_sync);
        let t = std::time::Instant::now();
        let mut m = Mtr::start(&p, &*log).await.unwrap();
        slowest = slowest.max(t.elapsed());
        let s = m.get_x(pid(0)).await.unwrap();
        m.page_mut(s).write_bytes(100, &[n as u8; 8]);
        let s = m.get_x(pid(1 + n % 511)).await.unwrap();
        m.page_mut(s).write_bytes(100, &[n as u8; 4000]);
        m.commit().await.unwrap().unwrap();
        n += 1;
    }
    let s = p.stats();
    println!("{n} mtrs, {at_limit} at the limit, slowest {slowest:?}, {s:?}");
    assert!(s.pages_written / s.dblwr_writes.max(1) >= 20, "{s:?}");
}

/// Recovery's restore entry point and the pool's restore are one code
/// path, reading the trx-sys header through `trx0sys`.
#[tokio::test]
async fn doublewrite_restore_from_trx_sys_header() {
    let env = Env::new();
    let fs = FilStore::new(env.fil.clone());
    assert_eq!(
        trx_sys_doublewrite_init_or_restore_pages(&fs, true, 0, true)
            .await
            .unwrap(),
        None
    );

    let area = DblwrArea { block1: 64, block2: 128 };
    let mut sys = vec![0u8; UNIV_PAGE_SIZE];
    let h = TRX_SYS_DOUBLEWRITE;
    let put = |p: &mut [u8], o: usize, v: u32| {
        p[o..o + 4].copy_from_slice(&v.to_be_bytes())
    };
    put(&mut sys, h + TRX_SYS_DOUBLEWRITE_MAGIC, TRX_SYS_DOUBLEWRITE_MAGIC_N);
    put(&mut sys, h + TRX_SYS_DOUBLEWRITE_BLOCK1, 64);
    put(&mut sys, h + TRX_SYS_DOUBLEWRITE_BLOCK2, 128);
    put(
        &mut sys,
        h + TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED,
        TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N,
    );
    env.fil.write(0, TRX_SYS_PAGE_NO, 0, &sys).await.unwrap();
    assert_eq!(DblwrArea::from_trx_sys_page(&sys).unwrap(), Some(area));

    // A batch written as recovery writes it, then a torn home page.
    let mut good = initial_page(7);
    good[300] = 0x5A;
    buf_flush_init_for_writing(&mut good, 5000, true);
    area.write_pages(&fs, &[(SPACE, 7, &good)]).await.unwrap();
    assert_eq!(fs.read_page(SPACE, 7).await.unwrap()[..], good[..]);
    let mut torn = good.clone();
    torn[8192..].copy_from_slice(&initial_page(7)[8192..]);
    torn[UNIV_PAGE_SIZE - 4..].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    env.put_disk_page(7, &torn[..]).await;

    let got = trx_sys_doublewrite_init_or_restore_pages(&fs, true, 0, true)
        .await
        .unwrap();
    assert_eq!(got, Some(area));
    assert_eq!(env.disk_page(SPACE, 7).await, good.to_vec());

    // The area has several copies of the page, in any order: the newest
    // intact one is restored.
    let copy = |lsn: u64| {
        let mut p = initial_page(7);
        p[300] = lsn as u8;
        buf_flush_init_for_writing(&mut p, lsn, true);
        p
    };
    let mut torn_copy = copy(9000);
    torn_copy[8192..].copy_from_slice(&torn[8192..]);
    for (i, p) in [(3, copy(6001)), (70, copy(6003)), (90, copy(6002))] {
        fs.write_page(0, area.page_no(i), &p).await.unwrap();
    }
    fs.write_page(0, area.page_no(100), &torn_copy).await.unwrap();
    env.put_disk_page(7, &torn[..]).await;
    assert_eq!(
        area.restore_pages(&fs, true, false, 0, true).await.unwrap(),
        1
    );
    assert!(env.disk_page(SPACE, 7).await == copy(6003).to_vec());

    // The pool's handle restores through the same code: nothing left.
    let d = crate::buf::pool::DoubleWrite::from_area(area);
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), 0);
}

/// A batch that the log waits for has 100 pages. With both blocks of the
/// doublewrite buffer free, all copies need one fsync, and a start restores torn
/// pages from both. While another batch has one block, nobody waits for that: the
/// pages go through the other one in two rounds.
#[tokio::test]
async fn a_batch_for_the_log_takes_the_free_blocks() {
    const PAGES: u32 = 100;
    let env = Env::with_pages(512);
    let mut deps = env.deps();
    deps.doublewrite = Some([64, 128]);
    let p = HashPool::new(BufPoolConfig::with_frames(256), deps).unwrap();
    let change = async || {
        let oldest = env.wal.lsn.current();
        for n in 0..PAGES {
            bump(&env, &p, n).await.unwrap();
        }
        env.wal.flushed.store(env.wal.lsn.current(), Ordering::SeqCst);
        oldest + 1
    };
    let limit = change().await;
    assert_eq!(p.preflush(limit, true).await, Ok(true));
    let s = p.stats();
    assert_eq!((s.pages_dirty, s.dblwr_writes), (0, 1), "{s:?}");
    let torn = [3, 63, 64, 99];
    for n in torn {
        let mut page = env.disk_page(SPACE, n).await;
        page[8192..].fill(1);
        env.put_disk_page(n, &page).await;
    }
    let d = DoubleWrite::new(64, 128);
    assert_eq!(d.restore(&env.fil, true).await.unwrap(), torn.len());

    bump(&env, &p, 200).await.unwrap();
    let gate = Arc::new(WriteGate::default());
    let at = 200 * UNIV_PAGE_SIZE as u64;
    env.io.gate_writes_at.lock().insert(at, gate.clone());
    let mut other = Box::pin(p.flush_list_up_to(Lsn::MAX, 1));
    tokio::select! {
        _ = &mut other => panic!("the page is still being written"),
        () = gate.reached.notified() => {}
    }
    let limit = change().await;
    let batch = p.preflush(limit, true);
    let batch = tokio::time::timeout(Duration::from_secs(20), batch).await;
    // The page of the other one is older.
    assert_eq!(batch.expect("it waits for the other batch"), Ok(false));
    let s = p.stats();
    assert_eq!((s.pages_dirty, s.dblwr_writes), (1, 4), "{s:?}");
    gate.open.notify_one();
    assert_eq!(other.await.unwrap().pages_written, 1);
    p.debug_check_quiescent();
}

/// Torn pages are written again from their copies before any batch gets a
/// block, not only the block with the copies. Otherwise the copy could replace a newer
/// version.
#[tokio::test]
async fn a_torn_page_is_written_before_a_newer_version() {
    let env = Env::new();
    let fil = &env.fil;
    let d = DoubleWrite::new(64, 128);
    let image = |n, lsn| {
        let mut p = initial_page(n);
        buf_flush_init_for_writing(&mut p, lsn, true);
        p.to_vec()
    };
    let [old, new, other_page] =
        [image(3, 8000), image(3, 9000), image(4, 8000)];
    let write = async |pages| {
        let mut slots = d.write_blocks(fil, pages).await.unwrap();
        assert_eq!(slots.len(), 1);
        slots.remove(0)
    };
    let busy = write(&[]).await;
    let slot = write(&old).await;
    assert_eq!(slot.first_page, 128);
    slot.keep(vec![(pid(4), other_page.clone()), (pid(3), old.clone())]);
    drop(busy);
    let slot = write(&new).await;
    assert_eq!(slot.first_page, 64);
    assert!(env.disk_page(SPACE, 3).await == old);
    assert!(env.disk_page(SPACE, 4).await == other_page);
    env.put_disk_page(3, &new).await;
    let other = write(&[]).await;
    assert_eq!(other.first_page, 128);
    assert!(env.disk_page(SPACE, 3).await == new);
}
