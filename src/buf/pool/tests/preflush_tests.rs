//! The pool as the log sees it ([`Preflush`]) and as recovery sees it
//! ([`PoolPageStore`], [`FilStore`]), and the consolidated doublewrite.

use std::sync::Arc;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::conformance::{Env, SPACE, initial_page, pid};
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
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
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
    let p: BufPool = HashPool::new(BufPoolConfig::with_frames(16), env.deps())
        .unwrap()
        .into();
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

    // An asynchronous request also writes the batch before returning.
    assert!(Preflush::flush_list(&p, Lsn::MAX, false).await.unwrap());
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
    let busy = d.write_block(fil, &[]).await.unwrap();
    let slot = d.write_block(fil, &old).await.unwrap();
    assert_eq!(slot.first_page, 128);
    slot.keep(vec![(pid(4), other_page.clone()), (pid(3), old.clone())]);
    drop(busy);
    let slot = d.write_block(fil, &new).await.unwrap();
    assert_eq!(slot.first_page, 64);
    assert!(env.disk_page(SPACE, 3).await == old);
    assert!(env.disk_page(SPACE, 4).await == other_page);
    env.put_disk_page(3, &new).await;
    let other = d.write_block(fil, &[]).await.unwrap();
    assert_eq!(other.first_page, 128);
    assert!(env.disk_page(SPACE, 3).await == new);
}
