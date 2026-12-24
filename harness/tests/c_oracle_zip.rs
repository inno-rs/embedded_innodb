//! The compressed page codec (`page0zip`) against the 1.0.6 C library.
//!
//! The C engine creates one `IB_TBL_COMPRESSED` table per compressed page
//! size (1K to 16K; file per table, Barracuda), fills it with
//! deterministic rows (nullable, fixed, variable and externally stored
//! columns, a secondary index; several leaf pages and a node pointer
//! level), deletes some rows, and makes a checkpoint so that the `.ibd`
//! files hold the pages. Then, for every index page of those files:
//!
//! - our `page_zip_decompress` must succeed and produce the same
//!   uncompressed frame and descriptor as C's `page_zip_decompress`;
//! - `page_zip_validate` must accept the pair;
//! - our `page_zip_compress` of the frame must return what C's
//!   `page_zip_compress` returns on the same frame and index, byte for
//!   byte;
//! - where the stored page has an empty modification log, our
//!   recompression must reproduce the page from the file exactly.
//!
//! Both sides link the same zlib (libz-sys), which byte identity of the
//! deflate streams depends on.
//!
//! The C functions are internal (`UNIV_INTERN`, hidden visibility), but
//! the oracle library is linked statically into this test binary, so
//! they are callable.
//!
//! Key format: typed ([`TYPED`]) only, because pages are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_zip
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    ffi::c_void,
    os::raw::{c_char, c_ulong},
    path::Path,
};

use harness::formats::{TYPED, rerun_in};
use innodb::{
    data::data0types::{
        DATA_BLOB, DATA_FIXBINARY, DATA_INT, DATA_NOT_NULL, DATA_ROLL_PTR,
        DATA_SYS, DATA_TRX_ID, DATA_UNSIGNED, DATA_VARCHAR,
    },
    log::{
        log0block::log_block_get_first_rec_group,
        log0group::{LogGroupGeometry, recv_find_max_checkpoint},
        log0recv::recv_scan_log,
        log0types::LOG_START_LSN,
    },
    mtr::mtr0types::MlogType,
    page::page0zip::{
        PageZipDes, page_zip_calc_checksum, page_zip_compress,
        page_zip_decompress, page_zip_size_to_ssize, page_zip_validate,
        zlib_version,
    },
    rem::rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
};
use innodb_oracle::{
    ColAttr, ColType, Oracle, TableFormat, TrxLevel, build_database_files,
};

const UNIV_PAGE_SIZE: usize = 16384;
const FIL_PAGE_TYPE: usize = 24;
const FIL_PAGE_INDEX: u16 = 17855;
const PAGE_INDEX_ID: usize = 38 + 28;
const PAGE_LEVEL: usize = 38 + 26;
const ROWS: u32 = 2500;
const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

/// `page_zip_des_t` without `UNIV_DEBUG`: the data pointer and the bit
/// fields `m_end:16, m_nonempty:1, n_blobs:12, ssize:3`.
#[repr(C)]
struct CZipDes {
    data: *mut u8,
    bits: u32,
}

impl CZipDes {
    fn new(data: &mut [u8]) -> Self {
        let ssize =
            page_zip_size_to_ssize(data.len()).expect("zip size") as u32;
        CZipDes { data: data.as_mut_ptr(), bits: ssize << 29 }
    }

    fn m_end(&self) -> u16 {
        self.bits as u16
    }

    fn m_nonempty(&self) -> bool {
        self.bits >> 16 & 1 != 0
    }

    fn n_blobs(&self) -> u16 {
        (self.bits >> 17 & 0xfff) as u16
    }
}

#[repr(C)]
struct Dulint {
    high: c_ulong,
    low: c_ulong,
}

/// The C functions.
mod c {
    use super::*;

    unsafe extern "C" {
        pub fn page_zip_decompress(
            page_zip: *mut CZipDes,
            page: *mut u8,
            all: c_ulong,
        ) -> c_ulong;
        pub fn page_zip_compress(
            page_zip: *mut CZipDes,
            page: *const u8,
            index: *mut c_void,
            mtr: *mut c_void,
        ) -> c_ulong;
        pub fn dict_index_find_on_id_low(id: Dulint) -> *mut c_void;
        pub fn log_make_checkpoint_at(lsn: u64, write_always: c_ulong);
        pub fn zlibVersion() -> *const c_char;
    }
}

/// A 16 KiB frame aligned to 16 KiB (`page_align` in C uses the address).
struct Frame {
    buf: Vec<u8>,
    off: usize,
}

impl Frame {
    fn new() -> Self {
        let buf = vec![0u8; 2 * UNIV_PAGE_SIZE];
        let off = buf.as_ptr().align_offset(UNIV_PAGE_SIZE);
        Frame { buf, off }
    }

    fn get(&mut self) -> &mut [u8] {
        &mut self.buf[self.off..self.off + UNIV_PAGE_SIZE]
    }
}

/// What C made of one page of a file.
struct CPage {
    zip_size: usize,
    page_no: usize,
    file: Vec<u8>,
    /// C `page_zip_decompress`: the frame and `(m_end, m_nonempty,
    /// n_blobs)`.
    frame: Vec<u8>,
    desc: (u16, bool, u16),
    /// C `page_zip_compress` of that frame: success, the image and
    /// `(m_end, m_nonempty, n_blobs)`.
    recompressed: Option<(Vec<u8>, (u16, bool, u16))>,
}

fn table(zip_size: usize) -> String {
    format!("t_zip{}k", zip_size / 1024)
}

/// Row `id`: (a VARCHAR(100) NULL, b BINARY(10) NULL, c BLOB NULL, d INT).
/// The column values of a row; `None` is SQL NULL.
type Row = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>, i32);

fn row(id: u32) -> Row {
    let text = |seed: u32, len: usize| -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                b"abcdefgh ijklmnop"[(x % 17) as usize]
            })
            .collect()
    };
    let a = (id % 7 != 3).then(|| text(id, (id % 61) as usize));
    let b = (id % 5 != 1).then(|| text(id + 7, 10));
    let c = match id % 23 {
        0 => Some(text(id + 11, 9000)), // stored externally at every size
        5 => Some(text(id + 13, 700)),  // external on small pages
        1 | 2 | 9 => None,
        _ => Some(text(id + 17, (id % 90) as usize)),
    };
    (a, b, c, (id as i32).wrapping_mul(-7919))
}

fn build(o: &Oracle, zip_size: usize) {
    let name = o.table_name(&table(zip_size));
    let mut s = o
        .table_schema(&name, TableFormat::Compressed, zip_size as u64 / 1024)
        .unwrap();
    s.add_col("id", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 4)
        .unwrap();
    s.add_col("a", ColType::Varchar, ColAttr::NONE, 100).unwrap();
    s.add_col("b", ColType::Binary, ColAttr::NONE, 10).unwrap();
    s.add_col("c", ColType::Blob, ColAttr::NONE, 0).unwrap();
    s.add_col("d", ColType::Int, ColAttr::NOT_NULL, 4).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered().unwrap();
    drop(pk);
    let mut sk = s.add_index("idx_ad").unwrap();
    sk.add_col("a", 0).unwrap();
    sk.add_col("d", 0).unwrap();
    drop(sk);
    o.create_table(&s).unwrap();
    drop(s);

    // Not in key order: splits in the middle of pages too.
    let mut id = 0;
    while id < ROWS {
        let trx = o.begin(TrxLevel::RepeatableRead);
        let crsr = trx.open_table(&name).unwrap();
        for _ in 0..250 {
            let key = (id * 7919) % ROWS;
            let (a, b, c, d) = row(key);
            let mut t = crsr.clust_read_tuple();
            t.write_u32(0, key).unwrap();
            match a {
                Some(v) => t.set_bytes(1, &v).unwrap(),
                None => t.set_null(1).unwrap(),
            }
            match b {
                Some(v) => t.set_bytes(2, &v).unwrap(),
                None => t.set_null(2).unwrap(),
            }
            match c {
                Some(v) => t.set_bytes(3, &v).unwrap(),
                None => t.set_null(3).unwrap(),
            }
            t.write_i32(4, d).unwrap();
            crsr.insert_row(&t).unwrap();
            id += 1;
        }
        drop(crsr);
        trx.commit().unwrap();
    }

    // Delete every 9th row: delete marks, purged records, free lists.
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&name).unwrap();
    let mut n = 0u32;
    let mut more = crsr.first().is_ok();
    while more {
        if n % 9 == 4 {
            crsr.delete_row().unwrap();
        }
        n += 1;
        more = crsr.next().is_ok();
    }
    drop(crsr);
    trx.commit().unwrap();
}

/// Runs the C functions on every index page of the table of `zip_size`.
fn c_side(dir: &Path, zip_size: usize) -> Vec<CPage> {
    let path = dir.join("oracle").join(format!("{}.ibd", table(zip_size)));
    let img = std::fs::read(&path).unwrap();
    assert_eq!(img.len() % zip_size, 0);
    let mut out = Vec::new();
    let mut frame = Frame::new();
    for (page_no, file) in img.chunks(zip_size).enumerate() {
        let ty =
            u16::from_be_bytes([file[FIL_PAGE_TYPE], file[FIL_PAGE_TYPE + 1]]);
        if ty != FIL_PAGE_INDEX {
            continue;
        }
        // A page written while we read is skipped (it would fail its
        // checksum).
        let stored = u32::from_be_bytes(file[..4].try_into().unwrap());
        if stored != page_zip_calc_checksum(file) {
            continue;
        }
        let mut data = file.to_vec();
        let mut des = CZipDes::new(&mut data);
        frame.get().fill(0);
        // SAFETY: valid descriptor over `data` and an aligned frame.
        let ok = unsafe {
            c::page_zip_decompress(&mut des, frame.get().as_mut_ptr(), 1)
        };
        assert_ne!(
            ok, 0,
            "C page_zip_decompress of page {page_no} at {zip_size}"
        );
        let desc = (des.m_end(), des.m_nonempty(), des.n_blobs());
        let c_frame = frame.get().to_vec();

        let id = u64::from_be_bytes(
            c_frame[PAGE_INDEX_ID..PAGE_INDEX_ID + 8].try_into().unwrap(),
        );
        // SAFETY: the engine is running; the table is in the cache.
        let index = unsafe {
            c::dict_index_find_on_id_low(Dulint {
                high: (id >> 32) as c_ulong,
                low: (id & 0xffff_ffff) as c_ulong,
            })
        };
        assert!(!index.is_null(), "index {id} not in the C cache");
        let mut z = file.to_vec();
        let mut des = CZipDes::new(&mut z);
        // SAFETY: as above; no mini-transaction.
        let ok = unsafe {
            c::page_zip_compress(
                &mut des,
                frame.get().as_ptr(),
                index,
                std::ptr::null_mut(),
            )
        };
        let recompressed = (ok != 0).then(|| {
            (z.clone(), (des.m_end(), des.m_nonempty(), des.n_blobs()))
        });
        out.push(CPage {
            zip_size,
            page_no,
            file: file.to_vec(),
            frame: c_frame,
            desc,
            recompressed,
        });
    }
    out
}

/// The indexes of the tables as the C dictionary defines them.
fn rust_index(clustered: bool) -> IndexDef {
    let nn = DATA_NOT_NULL as u32;
    let id =
        FieldDef::new(DATA_INT as u16, nn | DATA_UNSIGNED as u32, 4, true);
    let a = FieldDef::new(DATA_VARCHAR as u16, 0, 100, true);
    let d = FieldDef::new(DATA_INT as u16, nn, 4, true);
    if clustered {
        let fields = vec![
            id,
            FieldDef::new(DATA_SYS as u16, DATA_TRX_ID as u32 | nn, 6, true),
            FieldDef::new(DATA_SYS as u16, DATA_ROLL_PTR as u32 | nn, 7, true),
            a,
            FieldDef::new(DATA_FIXBINARY as u16, 0, 10, true),
            FieldDef::new(DATA_BLOB as u16, 0, 0, true),
            d,
        ];
        IndexDef::new(0, 0, 0, true, DICT_CLUSTERED | DICT_UNIQUE, 1, fields)
    } else {
        IndexDef::new(0, 0, 0, true, 0, 3, vec![a, d, id])
    }
}

#[test]
fn page_zip_matches_c_on_c_written_pages() {
    if rerun_in(&[TYPED], "page_zip_matches_c_on_c_written_pages") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut index_ids = Vec::new();
    let c_pages: Vec<CPage> =
        build_database_files(dir.path(), "ibdata1:16M:autoextend", |o| {
            for zip_size in ZIP_SIZES {
                build(o, zip_size);
                let name = o.table_name(&table(zip_size));
                // ib_index_get_id: (space id << 32) | index id.
                let id = |i| o.index_id(&name, i).unwrap() & 0xffff_ffff;
                index_ids.push((id("PRIMARY"), id("idx_ad")));
            }
            // Flush every page to the files.
            // SAFETY: the engine is running.
            unsafe { c::log_make_checkpoint_at(u64::MAX, 1) };
            ZIP_SIZES.iter().flat_map(|&z| c_side(o.data_dir(), z)).collect()
        });

    // SAFETY: zlibVersion returns a static string.
    let c_zlib = unsafe { std::ffi::CStr::from_ptr(c::zlibVersion()) }
        .to_str()
        .unwrap();
    assert_eq!(zlib_version(), c_zlib, "one zlib for both");
    eprintln!("zlib {c_zlib}");

    let clust = rust_index(true);
    let sec = rust_index(false);
    let mut stats =
        std::collections::BTreeMap::<(usize, bool, bool), usize>::new();
    let mut exact_from_file = 0;
    let with_blobs = c_pages.iter().filter(|p| p.desc.2 > 0).count();
    let with_log = c_pages.iter().filter(|p| p.desc.1).count();
    let c_failed = c_pages.iter().filter(|p| p.recompressed.is_none()).count();
    for p in &c_pages {
        let what = format!("page {} of {}K", p.page_no, p.zip_size / 1024);
        let id = u64::from_be_bytes(
            p.frame[PAGE_INDEX_ID..PAGE_INDEX_ID + 8].try_into().unwrap(),
        );
        let is_clust = index_ids.iter().any(|&(c, _)| c == id);
        assert!(
            is_clust || index_ids.iter().any(|&(_, s)| s == id),
            "{what}: index {id} not in {index_ids:?}"
        );
        let index = if is_clust { &clust } else { &sec };
        let leaf = p.frame[PAGE_LEVEL..PAGE_LEVEL + 2] == [0, 0];
        *stats.entry((p.zip_size, is_clust, leaf)).or_default() += 1;

        // Decompress.
        let mut zip = PageZipDes::new(p.zip_size);
        zip.data.copy_from_slice(&p.file);
        let mut frame = vec![0u8; UNIV_PAGE_SIZE];
        assert!(
            page_zip_decompress(&mut zip, &mut frame),
            "{what}: decompress"
        );
        assert!(frame == p.frame, "{what}: decompressed frame differs from C");
        assert_eq!(
            (zip.m_end, zip.m_nonempty, zip.n_blobs),
            p.desc,
            "{what}: descriptor"
        );
        assert!(page_zip_validate(&zip, &frame), "{what}: validate");

        // Recompress.
        let mut z = PageZipDes::new(p.zip_size);
        z.data.copy_from_slice(&p.file);
        let ok = page_zip_compress(&mut z, &frame, index, None);
        match &p.recompressed {
            None => {
                assert!(!ok, "{what}: C failed to recompress, we succeeded")
            }
            Some((image, desc)) => {
                assert!(ok, "{what}: C recompressed, we failed");
                assert!(
                    z.data[..] == image[..],
                    "{what}: recompressed image differs from C"
                );
                assert_eq!(
                    (z.m_end, z.m_nonempty, z.n_blobs),
                    *desc,
                    "{what}"
                );
                if !p.desc.1 {
                    assert!(
                        z.data[..] == p.file[..],
                        "{what}: differs from the file"
                    );
                    exact_from_file += 1;
                }
            }
        }
    }
    eprintln!("pages (zip size, clustered, leaf) -> count: {stats:?}");
    eprintln!(
        "{exact_from_file} pages without modification log reproduced exactly"
    );
    for zip_size in ZIP_SIZES {
        for clustered in [true, false] {
            assert!(
                stats.get(&(zip_size, clustered, true)).copied().unwrap_or(0)
                    > 1,
                "several leaf pages at {zip_size}, clustered {clustered}"
            );
            assert!(
                stats.get(&(zip_size, clustered, false)).copied().unwrap_or(0)
                    > 0,
                "a node pointer page at {zip_size}, clustered {clustered}"
            );
        }
    }
    eprintln!(
        "{} pages: {with_blobs} with BLOB pointers, {with_log} with a \
         modification log, {c_failed} that C could not recompress",
        c_pages.len()
    );
    assert!(exact_from_file > 0 && with_blobs > 0 && with_log > 0);

    c_redo_zip_records(dir.path());
}

/// The `MLOG_ZIP_*` records in C's redo log parse, and encode back to
/// the bytes C wrote.
fn c_redo_zip_records(dir: &Path) {
    // The oracle's log: 2 files of 4 MiB.
    let files: Vec<Vec<u8>> = (0..2)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect();
    let g = LogGroupGeometry::new(2, 4 * 1024 * 1024);
    let (cp, _) = recv_find_max_checkpoint(&files[0]).expect("a checkpoint");
    let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
    // The log wraps: parse from the first group that starts in the
    // oldest blocks still in it.
    let capacity = g.capacity();
    let mut lsn = cp.lsn.saturating_sub(capacity - 8 * 512).max(LOG_START_LSN);
    lsn -= lsn % 512;
    let start = loop {
        let off = g.calc_lsn_offset(lsn, cp.lsn, cp.offset as u64);
        let (fi, o) = g.file_and_offset(off);
        let block = &files[fi as usize][o as usize..o as usize + 512];
        let first = log_block_get_first_rec_group(block) as u64;
        if first != 0 {
            break lsn + first;
        }
        lsn += 512;
    };
    let scanned = recv_scan_log(&f, &g, cp.lsn, cp.offset as u64, start)
        .expect("the C log parses");
    let mut counts = std::collections::BTreeMap::<u8, usize>::new();
    for sg in &scanned.groups {
        for r in &sg.group.records {
            if !matches!(
                r.ty,
                MlogType::MLogZipWriteNodePtr
                    | MlogType::MLogZipWriteBlobPtr
                    | MlogType::MLogZipWriteHeader
                    | MlogType::MLogZipPageCompress
            ) {
                continue;
            }
            *counts.entry(r.ty as u8).or_default() += 1;
            let enc = r.to_bytes();
            assert!(
                sg.bytes.windows(enc.len() - 1).any(|w| w == &enc[1..]),
                "{:?} re-encodes differently",
                r.ty
            );
        }
    }
    eprintln!("MLOG_ZIP_* records in the C log (type -> count): {counts:?}");
    assert!(counts.contains_key(&(MlogType::MLogZipPageCompress as u8)));
}
