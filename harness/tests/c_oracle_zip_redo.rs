//! Redo of compressed pages against the 1.0.6 C library: the Rust
//! recovery code replays the C library's redo log onto the C library's
//! compressed pages and must produce, byte for byte, the pages the C
//! library wrote.
//!
//! The C engine creates one `IB_TBL_COMPRESSED` table per compressed page
//! size (1K to 16K), fills it and makes a checkpoint: a snapshot of the
//! `.ibd` files is the state at that checkpoint. Then it inserts rows
//! (in no key order: page splits, reorganizations, compression failures),
//! deletes rows (delete marks, purge) and shuts down normally, which
//! flushes every page. The log written since the snapshot's checkpoint
//! is scanned, and for every page of the compressed tablespaces that it
//! changes, `recv_recover_zip_page` (the compressed branch of the apply
//! loop of crash recovery: decompress, apply each record to the frame
//! and the compressed page, take the image to write) is run on the
//! snapshot's page. The result must equal the page in the final files.
//!
//! Two fields are not compared. `FIL_PAGE_LSN`: a 1.0.6 mtr stamps its
//! end LSN on every page it holds X-latched once it has changed anything,
//! also on pages it wrote no record for, which no redo can reproduce (the
//! LSN must only be no later than C's). And the frame of a 16 KiB
//! file-space page is written whole, and recovery stamps the old-style
//! trailer LSN into the frame (`recv_recover_page`), which the C
//! library's normal operation leaves alone on compressed pages: those 8
//! bytes (and the checksum covering them) are not compared.
//!
//! Key format: typed ([`TYPED`]) only, because pages are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_zip_redo
//! ```
#![cfg(feature = "c-oracle")]

use std::{collections::BTreeMap, path::Path};

use harness::formats::{TYPED, rerun_in};
use innodb::{
    buf::buf0zip::buf_page_is_corrupted_zip,
    log::{
        log0apply::RecvRecord,
        log0group::{LogGroupGeometry, recv_find_max_checkpoint},
        log0recovery::recv_recover_zip_page,
        log0recv::{
            recv_calc_lsn_on_data_add, recv_parse_log_rec, recv_scan_log,
        },
    },
    mtr::mtr0types::MlogType,
};
use innodb_oracle::{
    ColAttr, ColType, Oracle, TableFormat, TrxLevel, build_database_files,
};

const UNIV_PAGE_SIZE: usize = 16384;
const FIL_PAGE_TYPE: usize = 24;
const FIL_PAGE_INDEX: u16 = 17855;
/// `FSP_HEADER_OFFSET + FSP_SPACE_ID`.
const FSP_SPACE_ID: usize = 38;
const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];
/// Rows loaded before the snapshot, and inserted after it.
const ROWS: u32 = 1200;
const MORE_ROWS: u32 = 900;

unsafe extern "C" {
    fn log_make_checkpoint_at(lsn: u64, write_always: std::os::raw::c_ulong);
}

/// `mach_get_compressed_size`.
fn mach_get_compressed_size(n: u32) -> usize {
    match n {
        0..0x80 => 1,
        0x80..0x4000 => 2,
        0x4000..0x20_0000 => 3,
        0x20_0000..0x1000_0000 => 4,
        _ => 5,
    }
}

fn table(zip_size: usize) -> String {
    format!("t_zredo{}k", zip_size / 1024)
}

/// Row `id`: (id, a VARCHAR(100) NULL, b BLOB NULL, c INT).
fn text(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            b"abcdefgh ijklmnop"[(x % 17) as usize]
        })
        .collect()
}

fn create(o: &Oracle, zip_size: usize) {
    let name = o.table_name(&table(zip_size));
    let mut s = o
        .table_schema(&name, TableFormat::Compressed, zip_size as u64 / 1024)
        .unwrap();
    s.add_col("id", ColType::Int, ColAttr::NOT_NULL | ColAttr::UNSIGNED, 4)
        .unwrap();
    s.add_col("a", ColType::Varchar, ColAttr::NONE, 100).unwrap();
    s.add_col("b", ColType::Blob, ColAttr::NONE, 0).unwrap();
    s.add_col("c", ColType::Int, ColAttr::NOT_NULL, 4).unwrap();
    let mut pk = s.add_index("PRIMARY").unwrap();
    pk.add_col("id", 0).unwrap();
    pk.set_clustered().unwrap();
    drop(pk);
    let mut sk = s.add_index("idx_ac").unwrap();
    sk.add_col("a", 0).unwrap();
    sk.add_col("c", 0).unwrap();
    drop(sk);
    o.create_table(&s).unwrap();
}

/// Inserts the rows `keys` (one transaction per 200).
fn insert(o: &Oracle, zip_size: usize, keys: impl IntoIterator<Item = u32>) {
    let name = o.table_name(&table(zip_size));
    let keys: Vec<u32> = keys.into_iter().collect();
    for chunk in keys.chunks(200) {
        let trx = o.begin(TrxLevel::RepeatableRead);
        let crsr = trx.open_table(&name).unwrap();
        for &key in chunk {
            let mut t = crsr.clust_read_tuple();
            t.write_u32(0, key).unwrap();
            if key % 7 == 3 {
                t.set_null(1).unwrap();
            } else {
                t.set_bytes(1, &text(key, (key % 61) as usize)).unwrap();
            }
            match key % 29 {
                0 => t.set_bytes(2, &text(key + 5, 6000)).unwrap(),
                1 | 2 => t.set_null(2).unwrap(),
                _ => t
                    .set_bytes(2, &text(key + 9, (key % 80) as usize))
                    .unwrap(),
            }
            t.write_i32(3, key as i32 * -31).unwrap();
            crsr.insert_row(&t).unwrap();
        }
        drop(crsr);
        trx.commit().unwrap();
    }
}

/// Deletes every `n`th row from the `start`th.
fn delete(o: &Oracle, zip_size: usize, n: u32, start: u32) {
    let name = o.table_name(&table(zip_size));
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&name).unwrap();
    let mut i = 0u32;
    let mut more = crsr.first().is_ok();
    while more {
        if i % n == start {
            crsr.delete_row().unwrap();
        }
        i += 1;
        more = crsr.next().is_ok();
    }
    drop(crsr);
    trx.commit().unwrap();
}

fn ibd(dir: &Path, zip_size: usize) -> std::path::PathBuf {
    dir.join("oracle").join(format!("{}.ibd", table(zip_size)))
}

fn read_log(dir: &Path) -> Vec<Vec<u8>> {
    (0..2)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect()
}

#[test]
fn rust_redo_reproduces_c_compressed_pages() {
    if rerun_in(&[TYPED], "rust_redo_reproduces_c_compressed_pages") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let snap = tempfile::tempdir().unwrap();
    let start_lsn =
        build_database_files(dir.path(), "ibdata1:16M:autoextend", |o| {
            for zip_size in ZIP_SIZES {
                create(o, zip_size);
                insert(o, zip_size, (0..ROWS).map(|i| (i * 7919) % ROWS * 2));
                delete(o, zip_size, 11, 5);
            }
            // Flush every page; the files are the state at the checkpoint.
            // SAFETY: the engine is running.
            unsafe { log_make_checkpoint_at(u64::MAX, 1) };
            let (cp, _) = recv_find_max_checkpoint(&read_log(o.data_dir())[0])
                .expect("a checkpoint");
            for zip_size in ZIP_SIZES {
                std::fs::copy(
                    ibd(o.data_dir(), zip_size),
                    snap.path().join(table(zip_size)),
                )
                .unwrap();
            }
            for zip_size in ZIP_SIZES {
                // Odd keys between the loaded even ones, in no order.
                insert(
                    o,
                    zip_size,
                    (0..MORE_ROWS).map(|i| (i * 7907) % MORE_ROWS * 2 + 1),
                );
                delete(o, zip_size, 5, 2);
            }
            cp.lsn
        });

    // The log since the snapshot's checkpoint (2 files of 4 MiB).
    let files = read_log(dir.path());
    let g = LogGroupGeometry::new(2, 4 * 1024 * 1024);
    let (cp, _) = recv_find_max_checkpoint(&files[0]).expect("a checkpoint");
    let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
    let scanned = recv_scan_log(&f, &g, cp.lsn, cp.offset as u64, start_lsn)
        .expect("the C log parses");
    assert_eq!(scanned.groups.first().map(|g| g.start_lsn), Some(start_lsn));

    // The compressed tablespaces: space id -> (zip size, snapshot, final).
    let mut spaces = BTreeMap::new();
    for zip_size in ZIP_SIZES {
        let before = std::fs::read(snap.path().join(table(zip_size))).unwrap();
        let after = std::fs::read(ibd(dir.path(), zip_size)).unwrap();
        let space = u32::from_be_bytes(
            before[FSP_SPACE_ID..FSP_SPACE_ID + 4].try_into().unwrap(),
        );
        spaces.insert(space, (zip_size, before, after));
    }

    // Hash the records of those spaces by page, as recovery does.
    let mut pages: BTreeMap<(u32, u32), Vec<RecvRecord>> = BTreeMap::new();
    let mut types = BTreeMap::<u8, usize>::new();
    for sg in &scanned.groups {
        let mut lsn = sg.start_lsn;
        let mut pos = 0;
        while pos < sg.bytes.len() {
            let (rec, len) = recv_parse_log_rec(&sg.bytes[pos..]).unwrap();
            pos += len;
            let start = lsn;
            lsn = recv_calc_lsn_on_data_add(lsn, len as u64);
            if matches!(
                rec.ty,
                MlogType::MLogMultiRecEnd
                    | MlogType::MLogDummyRecord
                    | MlogType::MLogFileCreate
                    | MlogType::MLogFileCreate2
                    | MlogType::MLogFileRename
                    | MlogType::MLogFileDelete
            ) || !spaces.contains_key(&rec.space)
            {
                continue;
            }
            *types.entry(rec.ty as u8).or_default() += 1;
            let body_len = len
                - 1
                - mach_get_compressed_size(rec.space)
                - mach_get_compressed_size(rec.page_no);
            pages.entry((rec.space, rec.page_no)).or_default().push(
                RecvRecord {
                    rec,
                    start_lsn: start,
                    end_lsn: sg.end_lsn,
                    body_len,
                },
            );
        }
        assert_eq!(lsn, sg.end_lsn);
    }
    eprintln!("records on compressed pages (type -> count): {types:?}");
    for ty in [
        MlogType::MLogCompRecInsert,
        MlogType::MLogCompRecDelete,
        MlogType::MLogZipPageCompress,
        MlogType::MLogZipWriteHeader,
        MlogType::MLogCompRecClustDeleteMark,
    ] {
        assert!(types.contains_key(&(ty as u8)), "no {ty:?} record");
    }

    let mut compared = BTreeMap::<(usize, bool), usize>::new();
    for ((space, page_no), recs) in &pages {
        let (zip_size, before, after) = &spaces[space];
        let zip_size = *zip_size;
        let at = |img: &[u8]| -> Vec<u8> {
            let o = *page_no as usize * zip_size;
            img.get(o..o + zip_size)
                .map_or_else(|| vec![0; zip_size], <[u8]>::to_vec)
        };
        let want = at(after);
        let what = format!("{}K page {page_no}", zip_size / 1024);
        let mut page = Box::new([0u8; UNIV_PAGE_SIZE]);
        page[..zip_size].copy_from_slice(&at(before));
        let modified = recv_recover_zip_page(
            &mut page, zip_size, *space, *page_no, recs, true,
        )
        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        if !modified {
            // Every record predates the page in the snapshot (flushed
            // after the checkpoint).
            assert_eq!(&at(before), &want, "{what}: not modified");
            continue;
        }
        assert!(!buf_page_is_corrupted_zip(&page[..zip_size], true));
        let mut got = page[..zip_size].to_vec();
        let mut want = want;
        let ty =
            u16::from_be_bytes([got[FIL_PAGE_TYPE], got[FIL_PAGE_TYPE + 1]]);
        let index = ty == FIL_PAGE_INDEX;
        if !index && zip_size == UNIV_PAGE_SIZE {
            // See the module docs.
            for p in [&mut got, &mut want] {
                p[UNIV_PAGE_SIZE - 8..].fill(0);
                p[..4].fill(0);
            }
        }
        // FIL_PAGE_LSN: a 1.0.6 mtr stamps its end LSN on every page it
        // holds X-latched once it has changed anything
        // (`mtr_memo_slot_note_modification`), also on pages it wrote no
        // record for, which recovery cannot know. The checksum of a
        // compressed page does not cover the LSN.
        let lsn = |p: &[u8]| u64::from_be_bytes(p[16..24].try_into().unwrap());
        assert!(lsn(&want) >= lsn(&got), "{what}: LSN");
        got[16..24].fill(0);
        want[16..24].fill(0);
        if let Some(i) = got.iter().zip(&want).position(|(a, b)| a != b) {
            panic!(
                "{what} (type {ty}, {} records): byte {i} is {:#04x}, C wrote {:#04x}",
                recs.len(),
                got[i],
                want[i]
            );
        }
        assert!(page[zip_size..].iter().all(|&b| b == 0));
        *compared.entry((zip_size, index)).or_default() += 1;
    }
    eprintln!(
        "pages replayed byte-identically ((zip size, index) -> count): {compared:?}"
    );
    for zip_size in ZIP_SIZES {
        assert!(
            compared.get(&(zip_size, true)).copied().unwrap_or(0) > 2,
            "index pages replayed at {zip_size}"
        );
    }
}
