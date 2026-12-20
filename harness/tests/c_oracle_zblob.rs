//! Compressed BLOB pages (`FIL_PAGE_TYPE_ZBLOB` / `ZBLOB2`) against the
//! 1.0.6 C library.
//!
//! The C engine creates one `IB_TBL_COMPRESSED` table per compressed page
//! size (1K to 16K; file per table, Barracuda) and stores BLOBs of many
//! sizes in it: small ones that go off-page only on small pages, lengths
//! whose deflate stream ends right at a page boundary, and multi-megabyte
//! ones, compressible and not. A checkpoint puts the pages in the `.ibd`
//! files. Then, for each table loaded into the in-memory B-tree double:
//!
//! - every BLOB C stored reads back whole, and as prefixes, through our
//!   `btr_rec_copy_externally_stored_field` /
//!   `btr_copy_externally_stored_field_prefix`;
//! - our `btr_free_externally_stored_field` frees C's chain (pages back to
//!   the segment, the reference zeroed on C's compressed record page via
//!   `page_zip_write_blob_ptr`, which still validates), and our
//!   `btr_store_big_rec_extern_fields` stores the same bytes again for the
//!   same record: each of our pages, stamped for writing with C's LSN,
//!   equals C's page byte for byte (page numbers are the allocator's; where
//!   they differ ours are replaced by C's before the comparison, and the
//!   number of identical chains is reported), and the new reference equals
//!   C's but for the page number;
//! - the `MLOG_WRITE_STRING` records C logged for its BLOB pages that are
//!   still in its redo log (from `FIL_PAGE_FILE_FLUSH_LSN` to the end of
//!   the page: the back pointer, which is never written to disk, and the
//!   stream) equal the bytes our pages hold before they are written.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_zblob
//! ```
#![cfg(feature = "c-oracle")]

use std::{collections::BTreeMap, path::Path};

#[allow(unused_imports)]
use innodb::fut::fut0fut::FilePages;
use innodb::{
    btr::{
        btr0blob::{
            BTR_EXTERN_LEN, BTR_EXTERN_OFFSET, BTR_EXTERN_PAGE_NO,
            FIL_PAGE_TYPE_ZBLOB, FIL_PAGE_TYPE_ZBLOB2, RbCtx,
            btr_copy_externally_stored_field_prefix,
            btr_rec_copy_externally_stored_field,
            btr_rec_free_externally_stored_fields,
            btr_store_big_rec_extern_fields,
        },
        btr0btr::btr_get_size,
        btr0io::{BtrIo, MemBtr, PageLatch},
    },
    buf::buf0zip::buf_flush_init_for_writing_zip,
    data::data0types::{
        BigRec, BigRecField, DATA_BLOB, DATA_INT, DATA_NOT_NULL,
        DATA_ROLL_PTR, DATA_SYS, DATA_TRX_ID,
    },
    fsp::{
        fsp0fsp::{fsp_header_get_space_id, fsp_validate},
        fsp0io::MemSpaces,
    },
    log::{
        log0block::log_block_get_first_rec_group,
        log0group::{LogGroupGeometry, recv_find_max_checkpoint},
        log0recv::{MlogBody, recv_scan_log},
        log0types::LOG_START_LSN,
    },
    mtr::mtr0types::MlogType,
    page::{
        page0page::page_get_user_recs,
        page0zip::{page_zip_validate, zlib_version},
    },
    rem::{
        rem0rec::{BTR_EXTERN_FIELD_REF_SIZE, RecOffsets, rec_get_offsets},
        rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
    },
};
use innodb_oracle::{
    ColAttr, ColType, Oracle, TableFormat, TrxLevel, build_database_files,
};

const FIL_PAGE_TYPE: usize = 24;
const FIL_PAGE_NEXT: usize = 12;
const FIL_PAGE_OFFSET: usize = 4;
const FIL_PAGE_LSN: usize = 16;
const FIL_PAGE_FILE_FLUSH_LSN: usize = 26;
const FIL_PAGE_DATA: usize = 38;
const FIL_PAGE_INDEX: u16 = 17855;
const PAGE_LEVEL: usize = 38 + 26;
const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

mod c {
    unsafe extern "C" {
        pub fn log_make_checkpoint_at(lsn: u64, write_always: u64);
        pub fn zlibVersion() -> *const std::os::raw::c_char;
    }
}

/// Runs `fut` on this thread's current-thread runtime.
fn block<F: std::future::Future>(fut: F) -> F::Output {
    thread_local! {
        static RT: tokio::runtime::Runtime =
            tokio::runtime::Builder::new_current_thread().build().unwrap();
    }
    RT.with(|rt| rt.block_on(fut))
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

fn table(zip_size: usize) -> String {
    format!("zb{}k", zip_size / 1024)
}

/// Deterministic BLOB bytes: `kind` 0 compresses well, 1 not at all.
fn data(seed: u32, len: usize, kind: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761) | 1;
    (0..len)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if kind == 0 {
                b"ZBLOB page chain, "[(i / 5 + (x as usize & 1)) % 18]
            } else {
                x as u8
            }
        })
        .collect()
}

/// The BLOBs of the table of `zip_size`: id -> bytes.
fn blobs(zip_size: usize) -> BTreeMap<u32, Vec<u8>> {
    let mut lens: Vec<(usize, u32)> = vec![
        (600, 1),
        (700, 0),
        (9_000, 1),
        (9_000, 0),
        (40_000, 1),
        (250_000, 0),
        (1_200_000, 1),
        (2_100_000, 0),
    ];
    // Incompressible data whose stream ends at or around the end of the
    // first, second and third page (stored blocks: a few bytes of
    // overhead each).
    let cap = zip_size - FIL_PAGE_DATA;
    for k in 1..=3 {
        for d in 0..24 {
            lens.push(((k * cap).saturating_sub(d), 1));
        }
    }
    lens.into_iter()
        .filter(|&(len, _)| len > 2 * BTR_EXTERN_FIELD_REF_SIZE)
        .enumerate()
        .map(|(i, (len, kind))| (i as u32, data(i as u32 + 100, len, kind)))
        .collect()
}

fn build(o: &Oracle, zip_size: usize) {
    let name = o.table_name(&table(zip_size));
    let mut s = o
        .table_schema(&name, TableFormat::Compressed, zip_size as u64 / 1024)
        .unwrap();
    s.add_col("id", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 4)
        .unwrap();
    s.add_col("c", ColType::Blob, ColAttr::NONE, 0).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered().unwrap();
    drop(pk);
    o.create_table(&s).unwrap();
    drop(s);
    for (id, v) in blobs(zip_size) {
        let trx = o.begin(TrxLevel::RepeatableRead);
        let crsr = trx.open_table(&name).unwrap();
        let mut t = crsr.clust_read_tuple();
        t.write_u32(0, id).unwrap();
        t.set_bytes(1, &v).unwrap();
        crsr.insert_row(&t).unwrap();
        drop(t);
        drop(crsr);
        trx.commit().unwrap();
    }
}

/// The clustered index of the tables, as the C dictionary defines it.
fn clust_index(space: u32) -> IndexDef {
    let nn = DATA_NOT_NULL as u32;
    let fields = vec![
        FieldDef::new(DATA_INT as u16, nn, 4, true),
        FieldDef::new(DATA_SYS as u16, DATA_TRX_ID as u32 | nn, 6, true),
        FieldDef::new(DATA_SYS as u16, DATA_ROLL_PTR as u32 | nn, 7, true),
        FieldDef::new(DATA_BLOB as u16, 0, 0, true),
    ];
    let mut i = IndexDef::new(
        0,
        space,
        3,
        true,
        DICT_CLUSTERED | DICT_UNIQUE,
        1,
        fields,
    );
    i.format_zip = true;
    i
}

/// The (page number, record origin, offsets) of record `id`.
fn find(
    io: &mut MemBtr,
    space: u32,
    id: u32,
    leaves: &[u32],
    index: &IndexDef,
) -> (u32, usize, RecOffsets) {
    for &page_no in leaves {
        let p = block(io.page(space, page_no)).unwrap();
        for r in page_get_user_recs(p).unwrap() {
            // The key is stored with its sign bit flipped.
            if be32(p, r) ^ 0x8000_0000 == id {
                let offsets =
                    rec_get_offsets(p, r, index, usize::MAX).unwrap();
                return (page_no, r, offsets);
            }
        }
    }
    let keys: Vec<_> = leaves
        .iter()
        .map(|&n| {
            let p = block(io.page(space, n)).unwrap();
            (
                n,
                page_get_user_recs(p)
                    .unwrap()
                    .iter()
                    .map(|&r| be32(p, r))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    panic!("record {id} not found in {keys:?}");
}

/// The 20-byte reference of field 3 of `rec`.
fn field_ref(
    io: &mut MemBtr,
    space: u32,
    page_no: u32,
    rec: usize,
    offsets: &RecOffsets,
) -> Vec<u8> {
    let p = block(io.page(space, page_no)).unwrap();
    let (start, len) = offsets.nth(3);
    let end = rec + start + len.unwrap();
    p[end - BTR_EXTERN_FIELD_REF_SIZE..end].to_vec()
}

fn chain(io: &mut MemBtr, space: u32, r: &[u8]) -> Vec<u32> {
    let mut out = vec![];
    let mut n = be32(r, BTR_EXTERN_PAGE_NO);
    while n != u32::MAX {
        out.push(n);
        n = be32(block(io.page(space, n)).unwrap(), FIL_PAGE_NEXT);
    }
    out
}

/// What the checks found, for the summary.
#[derive(Default, Debug)]
struct Stats {
    blobs: usize,
    pages: usize,
    identical_chains: usize,
    renumbered_chains: usize,
    log_strings: usize,
    log_strings_same_rec_page: usize,
}

/// The C BLOB pages' `MLOG_WRITE_STRING` bodies at
/// `FIL_PAGE_FILE_FLUSH_LSN` still in C's redo log: (space, page) -> data
/// (the last one logged).
fn c_log_strings(dir: &Path) -> BTreeMap<(u32, u32), Vec<u8>> {
    let files: Vec<Vec<u8>> = (0..2)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect();
    let g = LogGroupGeometry::new(2, 4 * 1024 * 1024);
    let (cp, _) = recv_find_max_checkpoint(&files[0]).expect("a checkpoint");
    let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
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
    let mut out = BTreeMap::new();
    for sg in &scanned.groups {
        for r in &sg.group.records {
            if r.ty != MlogType::MLogWriteString || r.space == 0 {
                continue;
            }
            if let MlogBody::WriteString { offset, data } = &r.body
                && *offset as usize == FIL_PAGE_FILE_FLUSH_LSN
            {
                out.insert((r.space, r.page_no), data.clone());
            }
        }
    }
    out
}

/// Exempts `page` from the redo self-check of this mini-transaction: its
/// `MLOG_ZIP_WRITE_BLOB_PTR` records cannot be applied by the self-check
/// yet (see `btr0blob_zip_tests`).
fn exempt(io: &mut MemBtr, space: u32, page_no: u32) {
    block(io.page_mut(space, page_no)).unwrap().raw_mut();
}

fn check_table(
    path: &Path,
    zip_size: usize,
    log: &BTreeMap<(u32, u32), Vec<u8>>,
    stats: &mut Stats,
) {
    let img = std::fs::read(path).unwrap();
    let space = fsp_header_get_space_id(&img).unwrap();
    let c_page =
        |n: u32| &img[n as usize * zip_size..(n as usize + 1) * zip_size];
    let mut spaces = MemSpaces::new();
    spaces.load_space_zip(space, &img, zip_size);
    let mut io = MemBtr::with_spaces(spaces);
    let mut index = clust_index(space);
    index.space = space;
    let leaves: Vec<u32> = (0..(img.len() / zip_size) as u32)
        .filter(|&n| {
            let p = c_page(n);
            be16(p, FIL_PAGE_TYPE) == FIL_PAGE_INDEX
                && be16(p, PAGE_LEVEL) == 0
        })
        .collect();
    assert!(!leaves.is_empty());
    let want = blobs(zip_size);
    let root = index.root_page_id();

    // Read everything C stored.
    for (&id, v) in &want {
        let (page_no, rec, offsets) =
            find(&mut io, space, id, &leaves, &index);
        let mut page = root;
        page.page_no = page_no;
        block(io.latch_page(page, PageLatch::S)).unwrap();
        let got = if offsets.nth_extern(3) {
            block(btr_rec_copy_externally_stored_field(
                &mut io, &index, page, rec, &offsets, 3,
            ))
            .unwrap()
        } else {
            let p = block(io.page(space, page_no)).unwrap();
            let (s, l) = offsets.nth(3);
            p[rec + s..rec + s + l.unwrap()].to_vec()
        };
        assert!(got == *v, "{path:?}: BLOB {id} ({} bytes) differs", v.len());
        if offsets.nth_extern(3) {
            let local = {
                let p = block(io.page(space, page_no)).unwrap();
                let (s, l) = offsets.nth(3);
                p[rec + s..rec + s + l.unwrap()].to_vec()
            };
            for len in [1, 100, v.len() / 3, v.len() - 1] {
                let pre = block(btr_copy_externally_stored_field_prefix(
                    &mut io, &index, len, &local,
                ))
                .unwrap();
                assert!(pre == v[..len], "{path:?}: prefix {len} of {id}");
            }
        }
        block(io.commit()).unwrap();
    }

    // Free and store again: the same pages.
    for (&id, v) in &want {
        let (page_no, rec, offsets) =
            find(&mut io, space, id, &leaves, &index);
        let mut page = root;
        page.page_no = page_no;
        if !offsets.nth_extern(3) {
            continue;
        }
        stats.blobs += 1;
        let c_ref = field_ref(&mut io, space, page_no, rec, &offsets);
        let c_chain = chain(&mut io, space, &c_ref);
        block(io.commit()).unwrap();
        assert!(!c_chain.is_empty());
        stats.pages += c_chain.len();
        let leaf_before = block(btr_get_size(&mut io, &index, true)).unwrap();

        block(io.lock_index(root, true)).unwrap();
        block(io.latch_page(page, PageLatch::X)).unwrap();
        block(btr_rec_free_externally_stored_fields(
            &mut io,
            &index,
            page,
            rec,
            &offsets,
            RbCtx::None,
        ))
        .unwrap();
        exempt(&mut io, space, page_no);
        block(io.commit()).unwrap();
        let freed =
            leaf_before - block(btr_get_size(&mut io, &index, true)).unwrap();
        assert_eq!(freed, c_chain.len(), "{path:?}: BLOB {id} freed pages");
        {
            let f = block(io.page(space, page_no)).unwrap().to_vec();
            let z = io.spaces.zip(space, page_no).unwrap().clone();
            assert!(
                page_zip_validate(&z, &f),
                "{path:?}: record page after free"
            );
            let r = field_ref(&mut io, space, page_no, rec, &offsets);
            assert_eq!(be32(&r, BTR_EXTERN_PAGE_NO), u32::MAX);
            assert_eq!(be32(&r, BTR_EXTERN_LEN + 4), 0);
            block(io.commit()).unwrap();
        }

        block(io.lock_index(root, true)).unwrap();
        block(io.latch_page(page, PageLatch::X)).unwrap();
        let big = BigRec {
            n_fields: 1,
            fields: vec![BigRecField {
                field_no: 3,
                len: v.len(),
                data: v.clone(),
            }],
        };
        block(btr_store_big_rec_extern_fields(
            &mut io, &index, page, rec, &offsets, &big,
        ))
        .unwrap();
        exempt(&mut io, space, page_no);
        block(io.commit()).unwrap();

        let ours_ref = field_ref(&mut io, space, page_no, rec, &offsets);
        let ours = chain(&mut io, space, &ours_ref);
        block(io.commit()).unwrap();
        assert_eq!(ours.len(), c_chain.len(), "{path:?}: BLOB {id} pages");
        assert_eq!(
            ours_ref[..BTR_EXTERN_PAGE_NO],
            c_ref[..BTR_EXTERN_PAGE_NO]
        );
        assert_eq!(
            ours_ref[BTR_EXTERN_OFFSET..],
            c_ref[BTR_EXTERN_OFFSET..],
            "{path:?}: BLOB {id} reference"
        );
        if ours == c_chain {
            stats.identical_chains += 1;
        } else {
            stats.renumbered_chains += 1;
        }
        for (i, (&n, &cn)) in ours.iter().zip(&c_chain).enumerate() {
            let cp = c_page(cn);
            let frame = block(io.page(space, n)).unwrap()[..zip_size].to_vec();
            let mut mine = io.spaces.zip(space, n).unwrap().data.to_vec();
            assert_eq!(frame, mine, "{path:?}: frame and image of page {n}");
            // Before it is written: C's logged string.
            if let Some(s) = log.get(&(space, cn)) {
                // The back pointer names the record's page when C stored
                // the BLOB; the record may have moved since.
                let m = &mine[FIL_PAGE_FILE_FLUSH_LSN..];
                assert_eq!(s.len(), m.len());
                assert!(
                    s[..4] == m[..4] && s[8..] == m[8..],
                    "{path:?}: BLOB {id} page {i}: C's MLOG_WRITE_STRING differs"
                );
                stats.log_strings += 1;
                if s[4..8] == m[4..8] {
                    stats.log_strings_same_rec_page += 1;
                }
            }
            // Renumber as C's chain, then stamp as C's write did.
            mine[FIL_PAGE_OFFSET..FIL_PAGE_OFFSET + 4]
                .copy_from_slice(&cn.to_be_bytes());
            let next = c_chain.get(i + 1).copied().unwrap_or(u32::MAX);
            mine[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4]
                .copy_from_slice(&next.to_be_bytes());
            let lsn = u64::from_be_bytes(
                cp[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].try_into().unwrap(),
            );
            buf_flush_init_for_writing_zip(&mut mine, lsn, true);
            let ty = be16(cp, FIL_PAGE_TYPE);
            assert!(ty == FIL_PAGE_TYPE_ZBLOB || ty == FIL_PAGE_TYPE_ZBLOB2);
            if mine != cp {
                let diff: Vec<_> =
                    (0..zip_size).filter(|&j| mine[j] != cp[j]).collect();
                panic!(
                    "{path:?}: BLOB {id} ({} bytes) page {i} differs from C at {:?}",
                    v.len(),
                    &diff[..diff.len().min(16)]
                );
            }
        }
        // And it reads back.
        block(io.latch_page(page, PageLatch::S)).unwrap();
        let got = block(btr_rec_copy_externally_stored_field(
            &mut io, &index, page, rec, &offsets, 3,
        ))
        .unwrap();
        block(io.commit()).unwrap();
        assert!(got == *v);
    }
    block(fsp_validate(&mut io, space)).unwrap();
}

#[test]
fn zblob_pages_match_c() {
    let dir = tempfile::tempdir().unwrap();
    build_database_files(dir.path(), "ibdata1:16M:autoextend", |o| {
        for zip_size in ZIP_SIZES {
            build(o, zip_size);
        }
        // Flush every page to the files.
        // SAFETY: the engine is running.
        unsafe { c::log_make_checkpoint_at(u64::MAX, 1) };
    });
    // SAFETY: zlibVersion returns a static string.
    let c_zlib = unsafe { std::ffi::CStr::from_ptr(c::zlibVersion()) }
        .to_str()
        .unwrap();
    assert_eq!(zlib_version(), c_zlib, "one zlib for both");
    let log = c_log_strings(dir.path());
    let mut stats = Stats::default();
    for zip_size in ZIP_SIZES {
        let path =
            dir.path().join("oracle").join(format!("{}.ibd", table(zip_size)));
        check_table(&path, zip_size, &log, &mut stats);
    }
    eprintln!("{stats:?}");
    assert!(stats.blobs > 100 && stats.log_strings > 0);
}
