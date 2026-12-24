//! Compressed single-table tablespaces written by the 1.0.6 C library,
//! read with the Rust fil/fsp/ibuf-bitmap code, and the reverse: the file
//! space pages the Rust code writes for a new compressed table are
//! byte-identical to the C library's. Needs `--features c-oracle`; it is
//! a test binary of its own because the C engine can be started once per
//! process.
//!
//! Key format: typed ([`TYPED`]) only, because pages are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_zip_space
//! ```
#![cfg(feature = "c-oracle")]

use std::path::Path;

use harness::formats::{TYPED, rerun_in};
#[allow(unused_imports)]
use innodb::fut::fut0fut::FilePages;
use innodb::{
    buf::buf0zip::{
        buf_flush_init_for_writing_zip, buf_page_is_corrupted_zip,
        buf_zip_decompress,
    },
    fsp::{
        fsp0fsp::{
            FspHeader, FspList, InodePage, fsp_header_get_flags,
            fsp_header_get_space_id, fsp_header_init, fsp_seg_inodes_per_page,
            fsp_validate,
        },
        fsp0io::MemSpaces,
        fsp0sys::{TreeType, btr_create},
        fsp0types::fsp_flags_get_zip_size,
    },
    ibuf::{
        ibuf0bitmap::{ibuf_bitmap_page_get_bits, ibuf_bitmap_page_no_calc},
        ibuf0types::{IBUF_BITMAP_BUFFERED, IBUF_BITMAP_IBUF},
    },
};
use innodb_oracle::{
    ColAttr, ColType, LockMode, Oracle, TableFormat, TrxLevel,
};

/// Runs `fut` on this thread's current-thread runtime (synchronous tests).
fn block<F: std::future::Future>(fut: F) -> F::Output {
    thread_local! {
        static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
    }
    RT.with(|rt| rt.block_on(fut))
}

/// `ib_table_schema_create` page sizes (KiB) of the compressed tables.
const KIB: [usize; 5] = [1, 2, 4, 8, 16];
/// Rows inserted into each loaded table.
const ROWS: u32 = 3000;

const PAGE_TYPE_FSP_HDR: u16 = 8;
const PAGE_TYPE_XDES: u16 = 9;
const PAGE_TYPE_IBUF_BITMAP: u16 = 5;
const PAGE_TYPE_INODE: u16 = 3;

fn be16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}

/// A deterministic, poorly compressible string.
fn noise(seed: u32, len: usize) -> String {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            char::from(b'!' + (x % 90) as u8)
        })
        .collect()
}

/// `CREATE TABLE <name> (id INT UNSIGNED PRIMARY KEY, k INT UNSIGNED,
/// v VARCHAR(200), b BLOB, INDEX k(k)) ROW_FORMAT=COMPRESSED
/// KEY_BLOCK_SIZE=<kib>`.
fn create(o: &Oracle, name: &str, kib: usize) {
    let mut s = o
        .table_schema(name, TableFormat::Compressed, kib as u64)
        .expect("table schema");
    s.add_col("id", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    s.add_col("k", ColType::Int, ColAttr::UNSIGNED, 4).unwrap();
    s.add_col("v", ColType::Varchar, ColAttr::NONE, 200).unwrap();
    s.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
    {
        let mut i = s.add_index("PRIMARY").unwrap();
        i.add_col("id", 0).unwrap();
        i.set_clustered().unwrap();
    }
    {
        let mut i = s.add_index("k").unwrap();
        i.add_col("k", 0).unwrap();
    }
    let trx = o.begin(TrxLevel::RepeatableRead);
    trx.schema_lock_exclusive().unwrap();
    trx.create_table(&s).expect("create compressed table");
    trx.commit().unwrap();
}

fn fill(o: &Oracle, name: &str, rows: u32) {
    let trx = o.begin(TrxLevel::RepeatableRead);
    let c = trx.open_table(name).unwrap();
    c.lock(LockMode::IntentionExclusive).unwrap();
    let mut t = c.clust_read_tuple();
    for id in 0..rows {
        t.write_u32(0, id).unwrap();
        t.write_u32(1, id.wrapping_mul(7919) % 1000).unwrap();
        t.set_str(2, &noise(id, 120)).unwrap();
        // Every 50th row has an off-page (ZBLOB) column.
        let blob = if id % 50 == 0 { noise(!id, 6000) } else { noise(id, 10) };
        t.set_bytes(3, blob.as_bytes()).unwrap();
        c.insert_row(&t).unwrap();
        t.clear();
    }
    drop(t);
    drop(c);
    trx.commit().unwrap();
}

/// Checks a compressed `.ibd` written by C with the Rust code.
fn check_loaded(path: &Path, kib: usize) -> usize {
    let zip_size = kib * 1024;
    let bytes = std::fs::read(path).unwrap();
    let page0 = &bytes[..zip_size];
    let id = fsp_header_get_space_id(page0).unwrap();
    let flags = fsp_header_get_flags(page0).unwrap();
    assert_eq!(fsp_flags_get_zip_size(flags), Ok(zip_size), "{path:?}");
    assert_eq!(bytes.len() % zip_size, 0);
    let n_pages = bytes.len() / zip_size;
    let page = |n: usize| &bytes[n * zip_size..(n + 1) * zip_size];
    // Every page passes the compressed-page checksum check.
    for n in 0..n_pages {
        assert!(
            !buf_page_is_corrupted_zip(page(n), true),
            "{path:?}: page {n} fails the zip checksum"
        );
    }
    // Every index page decompresses as the read path of the pool does it
    // (`buf_zip_read_complete`: the checksum check above, then
    // `buf_zip_decompress` into a frame).
    let mut n_index = 0;
    for n in 0..n_pages {
        if be16(page(n), 24) != 17855 {
            continue;
        }
        let mut zip = innodb::page::page0zip::PageZipDes::new(zip_size);
        zip.data.copy_from_slice(page(n));
        let mut frame = vec![0u8; 16384];
        assert!(
            buf_zip_decompress(&mut zip, &mut frame, true),
            "{path:?}: index page {n} does not decompress"
        );
        assert!(innodb::page::page0zip::page_zip_validate(&zip, &frame));
        n_index += 1;
    }
    assert!(n_index >= 2, "{path:?}: index pages");
    // The views take a whole frame: the image followed by zeros, as the
    // buffer pool holds it.
    let mut frame0 = vec![0u8; 16384];
    frame0[..zip_size].copy_from_slice(page0);
    let h = FspHeader::new_checked(&frame0[..]).unwrap();
    assert_eq!(h.space_id(), id);
    assert_eq!(h.space_flags(), flags);
    let size = h.size() as usize;
    assert!(
        size <= n_pages
            && h.free_limit() as usize <= size.next_multiple_of(64)
    );
    // Descriptor and bitmap pages at every zip_size-th page.
    for g in (0..h.free_limit() as usize).step_by(zip_size) {
        let t = if g == 0 { PAGE_TYPE_FSP_HDR } else { PAGE_TYPE_XDES };
        assert_eq!(be16(page(g), 24), t, "{path:?}: descriptor page {g}");
        assert_eq!(be32(page(g), 4), g as u32);
        assert_eq!(be16(page(g + 1), 24), PAGE_TYPE_IBUF_BITMAP);
        assert_eq!(
            ibuf_bitmap_page_no_calc(zip_size, g as u32 + 5),
            g as u32 + 1
        );
    }
    // No page has buffered changes or is an ibuf page.
    for n in 0..size as u32 {
        let bm = page(ibuf_bitmap_page_no_calc(zip_size, n) as usize);
        assert_eq!(
            ibuf_bitmap_page_get_bits(bm, zip_size, n, IBUF_BITMAP_IBUF),
            0
        );
        assert_eq!(
            ibuf_bitmap_page_get_bits(bm, zip_size, n, IBUF_BITMAP_BUFFERED),
            0
        );
    }
    // The inode page: two indexes, two segments each.
    assert_eq!(be16(page(2), 24), PAGE_TYPE_INODE);
    let mut m = MemSpaces::new();
    m.load_space_zip(id, &bytes, zip_size);
    {
        let frame = block(m.page(id, 2)).unwrap();
        let ip = InodePage::new_checked_zip(frame, zip_size).unwrap();
        assert_eq!(ip.n_inodes(), fsp_seg_inodes_per_page(zip_size));
        let used = (0..ip.n_inodes())
            .filter(|&i| ip.inode(i).unwrap().id() != 0)
            .count();
        assert_eq!(used, 4, "{path:?}");
    }
    // The lists and descriptors are consistent.
    if let Err(e) = block(fsp_validate(&mut m, id)) {
        panic!("{path:?}: fsp_validate: {e:?}");
    }
    assert!(
        h.list(FspList::Free).len() + h.list(FspList::FreeFrag).len() < 10_000
    );
    size
}

/// The file-space pages (0: header, 1: bitmap, 2: inodes) of a new,
/// empty compressed table built by the Rust code, stamped with the LSNs
/// the C pages carry, against the C pages: byte-identical.
fn check_identical(path: &Path, kib: usize) {
    let zip_size = kib * 1024;
    let c = std::fs::read(path).unwrap();
    let id = fsp_header_get_space_id(&c).unwrap();
    let flags = fsp_header_get_flags(&c).unwrap();
    let mut m = MemSpaces::new();
    m.create_space_zip(id, 4, zip_size);
    block(fsp_header_init(&mut m, id, 4, flags)).unwrap();
    block(btr_create(&mut m, id, 1, TreeType::Clustered)).unwrap().unwrap();
    block(btr_create(&mut m, id, 2, TreeType::Secondary)).unwrap().unwrap();
    let rust = m.image(id).unwrap();
    for n in 0..3 {
        let cp = &c[n * zip_size..(n + 1) * zip_size];
        let mut ours = rust[n * zip_size..(n + 1) * zip_size].to_vec();
        let lsn = u64::from_be_bytes(cp[16..24].try_into().unwrap());
        buf_flush_init_for_writing_zip(&mut ours, lsn, true);
        let diff: Vec<_> =
            (0..zip_size).filter(|&i| cp[i] != ours[i]).collect();
        assert!(
            diff.is_empty(),
            "{path:?} page {n} differs at {:?}",
            &diff[..diff.len().min(16)]
        );
    }
}

#[test]
fn compressed_tablespaces_match_c() {
    if rerun_in(&[TYPED], "compressed_tablespaces_match_c") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    innodb_oracle::build_database_files(
        dir.path(),
        "ibdata1:16M:autoextend",
        |o| {
            for kib in KIB {
                create(o, &o.table_name(&format!("z{kib}")), kib);
                fill(o, &o.table_name(&format!("z{kib}")), ROWS);
                create(o, &o.table_name(&format!("e{kib}")), kib);
            }
        },
    );
    let db = dir.path().join("oracle");
    for kib in KIB {
        let size = check_loaded(&db.join(format!("z{kib}.ibd")), kib);
        eprintln!("z{kib}.ibd: {size} pages of {kib} KiB valid");
        check_loaded(&db.join(format!("e{kib}.ibd")), kib);
        check_identical(&db.join(format!("e{kib}.ibd")), kib);
    }
}
