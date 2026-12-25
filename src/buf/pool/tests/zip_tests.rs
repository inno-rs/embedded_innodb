//! Compressed pages in both pools: a compressed space's pages are read as
//! `zip_size`-byte images into a frame plus a `PageZipDes`, written back
//! as stamped images, carried by the doublewrite area in zero-padded
//! slots, and their images are accounted to buddy chunks.
//!
//! ref: buf/buf0buf.c `buf_zip_decompress`, buf/buf0flu.c
//! `buf_flush_init_for_writing`, `buf_flush_post_to_doublewrite_buf`.

use std::{sync::Arc, time::Duration};

use super::{
    conformance::{Env, PoolFactory},
    hash_tests::HashFactory,
    vm_tests::VmFactory,
};
use crate::{
    buf::{
        buf0checksum::BUF_NO_CHECKSUM_MAGIC,
        buf0zip::{buf_flush_init_for_writing_zip, buf_page_is_corrupted_zip},
        pool::{
            BufPoolConfig, BufferPool, GetMode, LatchMode, ResizeError,
            ShutdownFlush, dblwr::DoubleWrite,
        },
    },
    fil::fil0types::{
        FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_FILE_FLUSH_LSN,
        FIL_PAGE_LSN, FIL_PAGE_OFFSET, FIL_PAGE_SPACE_OR_CHKSUM,
        FIL_PAGE_TYPE, FilPageType, FilType,
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    os::os0file::{CreateMode, OsFile},
    page::page0zip::page_zip_calc_checksum,
};

/// The compressed space of the tests.
const ZSPACE: u32 = 5;
/// Its pages.
const ZPAGES: u32 = 64;
/// Payload offset (after the FIL header, inside every `zip_size`).
const PAYLOAD: usize = 38;
/// The compressed page sizes.
const SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

/// `FSP_SPACE_FLAGS` of a compact table with compressed pages of
/// `zip_size` bytes.
fn zip_flags(zip_size: usize) -> usize {
    let ssize = (zip_size / 512).trailing_zeros() as usize;
    (ssize << 1) | 1
}

fn zid(n: u32) -> PageId {
    PageId { space_id: ZSPACE, page_no: n }
}

fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}

/// The initial file image of page `n`: `ZBLOB` on odd pages (the image
/// is the page), `ALLOCATED` on even ones (the frame is the page).
fn initial_zip_page(zip_size: usize, n: u32) -> Vec<u8> {
    let mut p = vec![0u8; zip_size];
    p[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4].copy_from_slice(&n.to_be_bytes());
    p[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID + 4]
        .copy_from_slice(&ZSPACE.to_be_bytes());
    if n % 2 == 1 {
        p[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            .copy_from_slice(&(FilPageType::ZBlob as u16).to_be_bytes());
    }
    p[PAYLOAD..PAYLOAD + 4].copy_from_slice(&(n ^ 0x5A5A_0000).to_be_bytes());
    // A byte at the end of the image, which must survive the round trip.
    p[zip_size - 9] = n as u8 | 0x80;
    buf_flush_init_for_writing_zip(&mut p, 500 + u64::from(n), true);
    p
}

/// Adds the compressed space (before the pool is made).
fn add_zip_space(env: &Env, zip_size: usize) {
    let path = env.dir.path().join("z.ibd");
    let f = OsFile::create(path.to_str().unwrap(), CreateMode::OsFileCreate)
        .unwrap();
    for n in 0..ZPAGES {
        f.write_all_at(
            &initial_zip_page(zip_size, n),
            u64::from(n) * zip_size as u64,
        )
        .unwrap();
    }
    assert!(env.fil.space_create(
        "z",
        ZSPACE,
        zip_flags(zip_size),
        FilType::FilTablespace
    ));
    assert!(env.fil.node_create(
        path.to_str().unwrap(),
        ZPAGES as usize,
        ZSPACE,
        false
    ));
    assert_eq!(env.fil.space_zip_size(ZSPACE), Some(zip_size));
}

fn cfg(frames: usize) -> BufPoolConfig {
    BufPoolConfig {
        alloc_wait: Duration::from_secs(10),
        ..BufPoolConfig::with_frames(frames)
    }
}

async fn disk(env: &Env, zip_size: usize, n: u32) -> Vec<u8> {
    env.fil.read(ZSPACE, n, 0, zip_size).await.unwrap()
}

async fn xget<P: BufferPool>(
    p: &P,
    n: u32,
) -> Result<crate::buf::pool::PageWriteGuard<'_>, DbErr> {
    Ok(p.get(zid(n), LatchMode::Exclusive, GetMode::Always)
        .await?
        .expect("Always yields")
        .into_write())
}

/// Bumps the payload of page `n`: in the frame of an `ALLOCATED` page, in
/// the image of a `ZBLOB` page (what the flush writes for each).
async fn modify<P: BufferPool>(env: &Env, p: &P, n: u32) {
    let mut g = xget(p, n).await.unwrap();
    {
        let (frame, zip) = g.page_and_zip_mut();
        let zip = zip.expect("a compressed page has an image");
        let target: &mut [u8] = if n % 2 == 1 { &mut zip.data } else { frame };
        let v = be32(target, PAYLOAD) + 1;
        target[PAYLOAD..PAYLOAD + 4].copy_from_slice(&v.to_be_bytes());
    }
    let (s, e) = env.lsn();
    p.note_modification(&mut g, s, e);
}

pub(crate) async fn zip_read_modify_flush_reread<F: PoolFactory>() {
    for zip_size in SIZES {
        let env = Env::new();
        add_zip_space(&env, zip_size);
        let p = F::make(&env, cfg(24), env.deps());
        p.space_added(ZSPACE, ZPAGES).unwrap();
        assert_eq!(p.space_zip_size(ZSPACE), Some(zip_size));
        assert_eq!(p.space_zip_size(1), Some(0));
        // Read: the image is the file's, the frame holds it followed by
        // zeros.
        for n in [2, 3] {
            let g = p
                .get(zid(n), LatchMode::Shared, GetMode::Always)
                .await
                .unwrap()
                .unwrap();
            let want = initial_zip_page(zip_size, n);
            let z = g.zip().expect("image");
            assert_eq!(&z.data[..], &want[..], "zip {zip_size} page {n}");
            assert_eq!(&g.as_ref()[..zip_size], &want[..]);
            assert!(g.as_ref()[zip_size..].iter().all(|&b| b == 0));
            drop(g);
        }
        // An uncompressed space has no image.
        let g = p
            .get(
                PageId { space_id: 1, page_no: 3 },
                LatchMode::Shared,
                GetMode::Always,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(g.zip().is_none());
        drop(g);
        assert!(p.stats().zip_chunks >= 1 || zip_size == UNIV_PAGE_SIZE);

        for n in 0..8 {
            modify(&env, &p, n).await;
        }
        let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
        assert_eq!(r.pages_written, 8);
        for n in 0..8 {
            let img = disk(&env, zip_size, n).await;
            assert!(!buf_page_is_corrupted_zip(&img, true), "page {n}");
            assert_eq!(
                be32(&img, FIL_PAGE_SPACE_OR_CHKSUM),
                page_zip_calc_checksum(&img)
            );
            assert_ne!(be32(&img, FIL_PAGE_LSN + 4), 0, "LSN stamped");
            assert!(
                img[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8]
                    .iter()
                    .all(|&b| b == 0)
            );
            assert_eq!(be32(&img, PAYLOAD), (n ^ 0x5A5A_0000) + 1);
            assert_eq!(img[zip_size - 9], n as u8 | 0x80);
        }
        // The neighbours on disk are untouched (writes are zip_size long
        // at page_no * zip_size).
        assert_eq!(
            disk(&env, zip_size, 8).await,
            initial_zip_page(zip_size, 8)
        );
        // Evict everything, read again.
        p.drop_space(ZSPACE).await.unwrap();
        assert_eq!(p.stats().zip_chunks, 0, "chunks return with the pages");
        for n in 0..8 {
            let g = xget(&p, n).await.unwrap();
            assert_eq!(be32(g.as_ref(), PAYLOAD), (n ^ 0x5A5A_0000) + 1);
            assert_eq!(
                be32(&g.zip().unwrap().data, PAYLOAD),
                (n ^ 0x5A5A_0000) + 1
            );
        }
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
        F::quiescent(&p).await;
    }
}

pub(crate) async fn zip_eviction_under_pressure<F: PoolFactory>() {
    // More pages than frames: images come and go with their frames, and
    // buddy chunks are taken and given back.
    for zip_size in [1024, 4096] {
        let env = Env::new();
        add_zip_space(&env, zip_size);
        let p = F::make(&env, cfg(12), env.deps());
        p.space_added(ZSPACE, ZPAGES).unwrap();
        for round in 0..2u32 {
            for n in 0..ZPAGES {
                modify(&env, &p, n).await;
                let g = xget(&p, n).await.unwrap();
                assert_eq!(be32(g.as_ref(), FIL_PAGE_OFFSET), n);
                let z = g.zip().unwrap();
                let v = if n % 2 == 1 {
                    be32(&z.data, PAYLOAD)
                } else {
                    be32(g.as_ref(), PAYLOAD)
                };
                assert_eq!(v, (n ^ 0x5A5A_0000) + round + 1);
            }
        }
        p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
        for n in 0..ZPAGES {
            let img = disk(&env, zip_size, n).await;
            assert!(!buf_page_is_corrupted_zip(&img, true));
            assert_eq!(be32(&img, PAYLOAD), (n ^ 0x5A5A_0000) + 2);
        }
        let st = p.stats();
        assert!(st.pages_free + st.pages_data + st.zip_chunks <= 12, "{st:?}");
        p.shutdown(ShutdownFlush::Normal).await.unwrap();
        F::quiescent(&p).await;
    }
}

pub(crate) async fn zip_corruption_is_detected<F: PoolFactory>() {
    let zip_size = 2048;
    let env = Env::new();
    add_zip_space(&env, zip_size);
    let p = F::make(&env, cfg(16), env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let mut bad = initial_zip_page(zip_size, 6);
    bad[zip_size - 100] ^= 1;
    env.fil.write(ZSPACE, 6, 0, &bad).await.unwrap();
    assert_eq!(
        p.get(zid(6), LatchMode::Shared, GetMode::Always).await.err(),
        Some(DbErr::Corruption)
    );
    // The magic value is accepted whatever the contents.
    bad[..4].copy_from_slice(&BUF_NO_CHECKSUM_MAGIC.to_be_bytes());
    env.fil.write(ZSPACE, 6, 0, &bad).await.unwrap();
    let g = p
        .get(zid(6), LatchMode::Shared, GetMode::Always)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g.zip().unwrap().data[zip_size - 100], bad[zip_size - 100]);
    drop(g);
    // A compressed index page whose stream does not decompress: its read
    // fails cleanly.
    let mut idx = initial_zip_page(zip_size, 7);
    idx[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
        .copy_from_slice(&(FilPageType::Index as u16).to_be_bytes());
    buf_flush_init_for_writing_zip(&mut idx, 1, true);
    env.fil.write(ZSPACE, 7, 0, &idx).await.unwrap();
    let r = p.get(zid(7), LatchMode::Shared, GetMode::Always).await;
    assert_eq!(r.err(), Some(DbErr::Corruption));
    F::quiescent(&p).await;
}

/// A compressed index page built by the page codec, at every compressed
/// page size: read through the pool, the frame is the decompressed page
/// and the image the page on disk.
pub(crate) async fn zip_index_page_is_decompressed_on_read<F: PoolFactory>() {
    use crate::{
        page::{
            page0cur::page_cur_tuple_insert_logged,
            page0page::{
                PAGE_DATA, PAGE_HEADER, PAGE_NEW_INFIMUM, page_create,
                page_get_n_recs,
            },
            page0types::NoLog,
            page0zip::{PageZipDes, page_zip_compress, page_zip_validate},
        },
        tests::test0utils::{kv_index_sys, kv_tuple},
    };
    for zip_size in SIZES {
        let env = Env::new();
        add_zip_space(&env, zip_size);
        let index = kv_index_sys(true);
        let mut page = vec![0u8; UNIV_PAGE_SIZE];
        page_create(&mut page, true).unwrap();
        let mut prev = PAGE_NEW_INFIMUM;
        for key in 0..8u32 {
            let val = vec![b'v'; key as usize * 3];
            let t = kv_tuple(&index, key, Some(&val));
            prev = page_cur_tuple_insert_logged(
                &mut page, prev, &index, &t, 0, &mut NoLog,
            )
            .unwrap()
            .unwrap();
        }
        let mut zip = PageZipDes::new(zip_size);
        assert!(page_zip_compress(&mut zip, &page, &index, None));
        let mut img = zip.data.to_vec();
        img[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]
            .copy_from_slice(&9u32.to_be_bytes());
        img[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID
            ..FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID + 4]
            .copy_from_slice(&ZSPACE.to_be_bytes());
        buf_flush_init_for_writing_zip(&mut img, 77, true);
        env.fil.write(ZSPACE, 9, 0, &img).await.unwrap();

        let p = F::make(&env, cfg(16), env.deps());
        p.space_added(ZSPACE, ZPAGES).unwrap();
        let g = p
            .get(zid(9), LatchMode::Shared, GetMode::Always)
            .await
            .unwrap()
            .unwrap();
        let frame = g.as_ref();
        assert_eq!(page_get_n_recs(frame), 8, "{zip_size}");
        assert_eq!(
            frame[PAGE_HEADER..UNIV_PAGE_SIZE - 8],
            page[PAGE_HEADER..UNIV_PAGE_SIZE - 8],
            "{zip_size}"
        );
        let z = g.zip().unwrap();
        assert_eq!(&z.data[..], &img[..]);
        assert!(page_zip_validate(z, frame), "{zip_size}");
        drop(g);
        F::quiescent(&p).await;

        // With `read_damaged`, a wrong checksum doesn't matter. But without
        // the compressed data nothing can be read.
        img[..4].fill(0xAB);
        env.fil.write(ZSPACE, 9, 0, &img).await.unwrap();
        img[PAGE_DATA..zip_size - 100].fill(0xAB);
        buf_flush_init_for_writing_zip(&mut img, 77, true);
        env.fil.write(ZSPACE, 10, 0, &img).await.unwrap();
        for read_damaged in [false, true] {
            let c = BufPoolConfig { read_damaged, ..cfg(16) };
            let p = F::make(&env, c, env.deps());
            p.space_added(ZSPACE, ZPAGES).unwrap();
            let r = p.get(zid(9), LatchMode::Shared, GetMode::Always).await;
            let n = r.map(|g| page_get_n_recs(g.unwrap().as_ref()));
            let n = n.map_err(|e| assert_eq!(e, DbErr::Corruption));
            assert_eq!(n.ok(), read_damaged.then_some(8), "{zip_size}");
            let r = p.get(zid(10), LatchMode::Shared, GetMode::Always).await;
            assert_eq!(r.err(), Some(DbErr::Corruption), "{zip_size}");
            F::quiescent(&p).await;
        }
    }
}

pub(crate) async fn zip_checksums_off_stamps_magic<F: PoolFactory>() {
    let zip_size = 1024;
    let env = Env::new();
    add_zip_space(&env, zip_size);
    let c = BufPoolConfig { use_checksums: false, ..cfg(16) };
    let p = F::make(&env, c, env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    modify(&env, &p, 4).await;
    p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
    let img = disk(&env, zip_size, 4).await;
    assert_eq!(be32(&img, FIL_PAGE_SPACE_OR_CHKSUM), BUF_NO_CHECKSUM_MAGIC);
    F::quiescent(&p).await;
}

pub(crate) async fn zip_create_gives_a_zero_image<F: PoolFactory>() {
    let zip_size = 4096;
    let env = Env::new();
    add_zip_space(&env, zip_size);
    let p = F::make(&env, cfg(16), env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let (s, e) = env.lsn();
    // Absent and resident pages alike.
    drop(xget(&p, 9).await.unwrap());
    for n in [9, 10] {
        let mut g = p.create(zid(n)).await.unwrap();
        assert!(g.zip().unwrap().data.iter().all(|&b| b == 0));
        assert_eq!(g.zip_size(), zip_size);
        let (frame, _) = g.page_and_zip_mut();
        frame[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]
            .copy_from_slice(&n.to_be_bytes());
        frame[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID
            ..FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID + 4]
            .copy_from_slice(&ZSPACE.to_be_bytes());
        frame[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            .copy_from_slice(&(FilPageType::Xdes as u16).to_be_bytes());
        p.note_modification(&mut g, s, e);
    }
    p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
    for n in [9, 10] {
        let img = disk(&env, zip_size, n).await;
        assert!(!buf_page_is_corrupted_zip(&img, true));
        assert_eq!(be32(&img, FIL_PAGE_OFFSET), n);
        assert!(img[PAYLOAD..zip_size - 8].iter().all(|&b| b == 0));
    }
    F::quiescent(&p).await;
}

pub(crate) async fn zip_doublewrite_layout_and_restore<F: PoolFactory>() {
    for zip_size in [1024, 8192] {
        let env = Env::new();
        add_zip_space(&env, zip_size);
        let mut deps = env.deps();
        deps.doublewrite = Some([64, 128]);
        let p = F::make(&env, cfg(32), deps);
        p.space_added(ZSPACE, ZPAGES).unwrap();
        for n in 0..6 {
            modify(&env, &p, n).await;
        }
        let r = p.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
        assert_eq!(r.dblwr_pages, 6);
        // Each slot: the image, then zeros up to 16 KiB.
        let mut seen = Vec::new();
        for i in 0..6 {
            let slot =
                env.fil.read(0, 64 + i, 0, UNIV_PAGE_SIZE).await.unwrap();
            let home = be32(&slot, FIL_PAGE_OFFSET);
            assert_eq!(be32(&slot, FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID), ZSPACE);
            assert_eq!(
                &slot[..zip_size],
                &disk(&env, zip_size, home).await[..]
            );
            assert!(slot[zip_size..].iter().all(|&b| b == 0));
            seen.push(home);
        }
        seen.sort();
        assert_eq!(seen, (0..6).collect::<Vec<_>>());
        // Tear a home page, restore it from the area.
        let mut torn = disk(&env, zip_size, 3).await;
        torn[zip_size / 2..]
            .copy_from_slice(&initial_zip_page(zip_size, 3)[zip_size / 2..]);
        torn[PAYLOAD] ^= 0x40;
        env.fil.write(ZSPACE, 3, 0, &torn).await.unwrap();
        assert!(buf_page_is_corrupted_zip(&torn, true));
        let d = DoubleWrite::new(64, 128);
        assert_eq!(d.restore(&env.fil, true).await.unwrap(), 1);
        let fixed = disk(&env, zip_size, 3).await;
        assert!(!buf_page_is_corrupted_zip(&fixed, true));
        assert_eq!(be32(&fixed, PAYLOAD), (3 ^ 0x5A5A_0000) + 1);
        // The neighbour was not overwritten by a 16 KiB write.
        assert_eq!(
            be32(&disk(&env, zip_size, 4).await, PAYLOAD),
            (4 ^ 0x5A5A_0000) + 1
        );
        assert_eq!(
            disk(&env, zip_size, 6).await,
            initial_zip_page(zip_size, 6)
        );
        assert_eq!(d.restore(&env.fil, true).await.unwrap(), 0);
        F::quiescent(&p).await;
    }
}

pub(crate) async fn zip_pool_page_store<F: PoolFactory>() {
    use crate::{buf::pool::store::PoolPageStore, log::log0store::PageStore};
    let zip_size = 2048;
    let env = Env::new();
    add_zip_space(&env, zip_size);
    let p = F::make(&env, cfg(16), env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let store = PoolPageStore::new(&p, env.fil.clone());
    assert_eq!(store.zip_size(ZSPACE), zip_size);
    assert_eq!(store.zip_size(1), 0);
    let page = store.read_page(ZSPACE, 5).await.unwrap();
    assert_eq!(&page[..zip_size], &initial_zip_page(zip_size, 5)[..]);
    assert!(page[zip_size..].iter().all(|&b| b == 0));
    // A write reaches the file (zip_size bytes) and the resident copy.
    drop(xget(&p, 5).await.unwrap());
    let mut new = page.clone();
    new[PAYLOAD] ^= 0xff;
    buf_flush_init_for_writing_zip(&mut new[..zip_size], 7, true);
    store.write_page(ZSPACE, 5, &new).await.unwrap();
    assert_eq!(&disk(&env, zip_size, 5).await[..], &new[..zip_size]);
    assert_eq!(disk(&env, zip_size, 6).await, initial_zip_page(zip_size, 6));
    let g = xget(&p, 5).await.unwrap();
    assert_eq!(&g.zip().unwrap().data[..], &new[..zip_size]);
    assert_eq!(&g.as_ref()[..zip_size], &new[..zip_size]);
    drop(g);
    F::quiescent(&p).await;
}

/// Images of compressed pages take whole descriptors. A shrink can't have them
/// while the pages of the images are in use, and gets them once these pages
/// have left the pool.
async fn zip_pages_make_room_for_a_shrink<F: PoolFactory>() {
    for zip_size in SIZES {
        let env = Env::new();
        add_zip_space(&env, zip_size);
        let alloc_wait = Duration::from_millis(100);
        let c = BufPoolConfig { alloc_wait, ..cfg(160) };
        let p = F::make(&env, c, env.deps());
        p.space_added(ZSPACE, ZPAGES).unwrap();
        for n in 0..ZPAGES {
            modify(&env, &p, n).await;
        }
        // The pages alone would fit, but not their images.
        let mut held = Vec::new();
        for n in 0..ZPAGES {
            held.push(xget(&p, n).await.unwrap());
        }
        let r = p.resize(ZPAGES as usize).await;
        let missing = p.stats().zip_chunks;
        assert!(missing > 0);
        assert_eq!(r, Err(ResizeError::Busy { missing }));
        assert_eq!(p.stats().pages_total, 160);
        drop(held);
        F::quiescent(&p).await;
        for page_no in 0..100 {
            let id = PageId { space_id: 1, page_no };
            drop(p.get(id, LatchMode::Shared, GetMode::Always).await.unwrap());
        }
        p.resize(64).await.unwrap();
        let st = p.stats();
        assert_eq!(st.pages_total, 64);
        assert!(st.pages_data + st.zip_chunks <= 64, "{st:?}");
        F::quiescent(&p).await;
        p.resize(160).await.unwrap();
        for n in 0..ZPAGES {
            let g = xget(&p, n).await.unwrap();
            let v = be32(&g.zip().unwrap().data, PAYLOAD);
            assert_eq!(v, (n ^ 0x5A5A_0000) + 1, "page {n} of {zip_size}");
        }
        F::quiescent(&p).await;
    }
}

/// A read of a compressed page has its block and waits for a frame. If it is
/// dropped then, the block is free again (trees X10).
async fn a_dropped_zip_read_frees_its_block<F: PoolFactory>() {
    let env = Env::new();
    add_zip_space(&env, 8192);
    let p = F::make(&env, cfg(4), env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let mut held = Vec::new();
    for page_no in 0..3 {
        let id = PageId { space_id: 1, page_no };
        held.push(p.get(id, LatchMode::Shared, GetMode::Always).await);
    }
    let read = tokio::time::timeout(Duration::from_millis(50), xget(&p, 1));
    assert!(read.await.is_err(), "there is a frame");
    assert_eq!(p.stats().zip_chunks, 0);
    drop(held);
    drop(xget(&p, 1).await.unwrap());
    F::quiescent(&p).await;
}

/// A read waits for a frame for its block. The page that leaves the pool for
/// it also leaves room for the block, so the read takes only that one frame.
async fn a_freed_block_saves_a_chunk<F: PoolFactory>() {
    let env = Env::new();
    add_zip_space(&env, 8192);
    let p = Arc::new(F::make(&env, cfg(4), env.deps()));
    p.space_added(ZSPACE, ZPAGES).unwrap();
    // One chunk has the blocks of two pages.
    let one = xget(&*p, 1).await.unwrap();
    let _two = xget(&*p, 2).await.unwrap();
    let id = PageId { space_id: 1, page_no: 0 };
    let _other = p.get(id, LatchMode::Shared, GetMode::Always).await.unwrap();
    assert_eq!((p.stats().pages_free, p.stats().zip_chunks), (0, 1));
    let read = tokio::spawn({
        let p = p.clone();
        async move { xget(&*p, 3).await.map(drop) }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!read.is_finished());
    drop(one);
    read.await.unwrap().unwrap();
    assert_eq!(p.stats().zip_chunks, 1);
    drop((_two, _other));
    F::quiescent(&p).await;
}

/// Two reads need two frames each, and get one after the other. If both take
/// one for a block, none of them can go on. Then they fail, and give the
/// frames back (trees C13).
async fn two_zip_reads_take_all_frames<F: PoolFactory>() {
    let env = Env::new();
    add_zip_space(&env, 16384);
    let cfg =
        BufPoolConfig { alloc_wait: Duration::from_millis(500), ..cfg(4) };
    let p = F::make(&env, cfg, env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let mut held = Vec::new();
    for page_no in 0..4 {
        let id = PageId { space_id: 1, page_no };
        held.push(p.get(id, LatchMode::Shared, GetMode::Always).await);
    }
    let (a, b, ()) = tokio::join!(
        async { xget(&p, 1).await.map(drop) },
        async { xget(&p, 2).await.map(drop) },
        async {
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                held.pop();
            }
        }
    );
    for r in [a, b] {
        assert!(matches!(r, Ok(()) | Err(DbErr::OutOfMemory)), "{r:?}");
    }
    assert_eq!(p.ensure_free(2).await, Ok(2));
    assert_eq!(p.stats().zip_chunks, 0);
    for n in [1, 2] {
        drop(xget(&p, n).await.unwrap());
    }
    drop(held);
    F::quiescent(&p).await;
}

/// Two tasks have a frame and a block for the same page. The one that comes
/// second gives both back (trees B6).
async fn two_readers_of_one_zip_page<F: PoolFactory>() {
    let env = Env::new();
    add_zip_space(&env, 8192);
    let p = F::make(&env, cfg(8), env.deps());
    p.space_added(ZSPACE, ZPAGES).unwrap();
    let mut held = Vec::new();
    for page_no in 0..8 {
        let id = PageId { space_id: 1, page_no };
        held.push(p.get(id, LatchMode::Shared, GetMode::Always).await);
    }
    let (a, b, ()) = tokio::join!(
        async { xget(&p, 1).await.map(drop) },
        async { xget(&p, 1).await.map(drop) },
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            held.truncate(4);
        }
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(p.stats().reads, 9);
    p.ensure_free(4).await.unwrap();
    assert_eq!(p.stats().zip_chunks, 0);
    drop(held);
    F::quiescent(&p).await;
}

/// Instantiates the compressed-page tests for a factory.
macro_rules! zip_suite {
    ($factory:ty; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                super::$name::<$factory>().await
            }
        )*
    };
}

mod hash_pool {
    zip_suite!(super::HashFactory;
        zip_read_modify_flush_reread,
        zip_eviction_under_pressure,
        zip_corruption_is_detected,
        zip_index_page_is_decompressed_on_read,
        zip_checksums_off_stamps_magic,
        zip_create_gives_a_zero_image,
        zip_doublewrite_layout_and_restore,
        zip_pool_page_store,
        a_dropped_zip_read_frees_its_block,
        a_freed_block_saves_a_chunk,
        two_zip_reads_take_all_frames,
        two_readers_of_one_zip_page,
    );
}

mod vm_pool {
    zip_suite!(super::VmFactory;
        zip_read_modify_flush_reread,
        zip_eviction_under_pressure,
        zip_corruption_is_detected,
        zip_index_page_is_decompressed_on_read,
        zip_checksums_off_stamps_magic,
        zip_create_gives_a_zero_image,
        zip_doublewrite_layout_and_restore,
        zip_pool_page_store,
        a_dropped_zip_read_frees_its_block,
        a_freed_block_saves_a_chunk,
        two_zip_reads_take_all_frames,
        two_readers_of_one_zip_page,
        zip_pages_make_room_for_a_shrink,
    );
}
