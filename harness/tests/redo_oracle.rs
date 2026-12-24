//! Golden cross-check of the redo log format against the original
//! Embedded InnoDB 1.0.6 C library: the C engine runs the scenarios, then
//! its `ib_logfile*` files are read with the Rust log format code. Every
//! checkpoint, block and record must validate and parse, and replaying the
//! parsed mtr groups through the Rust log writer must produce the same
//! blocks. Needs `--features c-oracle` and the `oracle/` git submodule.
//!
//! Key format: typed ([`TYPED`]) only, because log records are compared
//! byte for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test redo_oracle
//! ```
#![cfg(feature = "c-oracle")]

use harness::{
    COracleEngine,
    formats::{TYPED, rerun_in},
    scenarios,
};

type Lsn = u64;
use innodb::{
    log::{
        log0block::{
            log_block_checksum_is_ok_or_old_format,
            log_block_convert_lsn_to_no, log_block_get_data_len,
            log_block_get_first_rec_group, log_block_get_hdr_no,
        },
        log0group::{
            LogFileHeader, LogGroupGeometry, recv_find_max_checkpoint,
        },
        log0log::Log,
        log0recv::recv_scan_log,
        log0types::{
            LOG_BLOCK_CHECKPOINT_NO, LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE,
            LOG_BLOCK_TRL_SIZE, LOG_START_LSN,
        },
    },
    mtr::mtr0types::MlogType,
};

/// The oracle's log configuration (oracle/innodb-oracle/src/lib.rs).
const N_FILES: u64 = 2;
const FILE_SIZE: u64 = 4 * 1024 * 1024;
const LOG_BUFFER_SIZE: usize = 384 * 1024;

fn read_logs(dir: &std::path::Path) -> Vec<Vec<u8>> {
    (0..N_FILES)
        .map(|i| std::fs::read(dir.join(format!("ib_logfile{i}"))).unwrap())
        .collect()
}

fn block_at<'a>(
    files: &'a [Vec<u8>],
    g: &LogGroupGeometry,
    anchor: (Lsn, u64),
    lsn: Lsn,
) -> &'a [u8] {
    let off = g.calc_lsn_offset(lsn, anchor.0, anchor.1);
    let (f, o) = g.file_and_offset(off);
    &files[f as usize][o as usize..o as usize + LOG_BLOCK_SIZE]
}

#[test]
fn c_redo_log_parses_and_replays_byte_exact() {
    if rerun_in(&[TYPED], "c_redo_log_parses_and_replays_byte_exact") {
        return;
    }
    let mut engine = COracleEngine::new();
    scenarios::all(&mut engine);
    let files = read_logs(engine.data_dir());
    let g = LogGroupGeometry::new(N_FILES, FILE_SIZE);
    assert!(files.iter().all(|f| f.len() as u64 == FILE_SIZE));

    // File header and checkpoints.
    let hdr = LogFileHeader::parse(&files[0]);
    assert_eq!(hdr.group_id, 0);
    assert_eq!(hdr.start_lsn, LOG_START_LSN);
    assert_eq!(&hdr.created_by[..4], b"    ");
    let (cp, slot) =
        recv_find_max_checkpoint(&files[0]).expect("a valid checkpoint");
    assert!(cp.lsn >= LOG_START_LSN);
    assert_eq!(cp.log_buf_size as usize, LOG_BUFFER_SIZE);
    assert_eq!(cp.archived_lsn, u64::MAX);
    assert!(cp.valid_fsp_free_limit().is_some());
    assert_eq!(slot, if cp.no % 2 == 0 { 512 } else { 1536 });
    let anchor = (cp.lsn, cp.offset as u64);
    assert_eq!(
        g.calc_lsn_offset(LOG_START_LSN, anchor.0, anchor.1),
        2048,
        "the oracle's log must not have wrapped"
    );

    // Every block and record from the start of the log.
    let f: Vec<&[u8]> = files.iter().map(|v| v.as_slice()).collect();
    let scanned = recv_scan_log(
        &f,
        &g,
        anchor.0,
        anchor.1,
        LOG_START_LSN + LOG_BLOCK_HDR_SIZE as Lsn,
    )
    .expect("every record parses");
    assert!(scanned.recovered_lsn >= cp.lsn, "{scanned:?}");
    let n_records: usize =
        scanned.groups.iter().map(|g| g.group.records.len()).sum();
    let mut types: Vec<MlogType> = scanned
        .groups
        .iter()
        .flat_map(|g| g.group.records.iter().map(|r| r.ty))
        .collect();
    types.sort_by_key(|t| *t as u8);
    types.dedup();
    eprintln!(
        "C redo log: {} blocks, {} mtr groups, {} records, LSN {}..{}, \
         checkpoint {} at {}; types {:?}",
        scanned.n_blocks,
        scanned.groups.len(),
        n_records,
        LOG_START_LSN,
        scanned.recovered_lsn,
        cp.no,
        cp.lsn,
        types
    );
    assert!(scanned.groups.len() > 100);
    for t in [MlogType::MLogPageCreate, MlogType::MLogUndoInsert] {
        assert!(types.contains(&t), "{t:?} missing");
    }
    // The parse ends at the end of valid data, not at a corrupt record.
    let end_block = scanned.recovered_lsn - scanned.recovered_lsn % 512;
    let b = block_at(&files, &g, anchor, end_block);
    assert!(log_block_checksum_is_ok_or_old_format(b));
    assert_eq!(
        end_block + log_block_get_data_len(b) as Lsn,
        scanned.recovered_lsn
    );

    // Replay the groups through the Rust writer.
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let rust_files = rt.block_on(async {
        let log =
            Log::create_in_dir(dir.path(), g, LOG_BUFFER_SIZE).await.unwrap();
        for sg in &scanned.groups {
            assert_eq!(log.get_lsn(), sg.start_lsn);
            let end = log.append(&sg.bytes).await.unwrap();
            assert_eq!(end, sg.end_lsn);
        }
        log.flush_up_to(log.get_lsn()).await.unwrap();
        read_logs(dir.path())
    });
    let start = (LOG_START_LSN, 2048);
    let mut lsn = LOG_START_LSN;
    while lsn < scanned.recovered_lsn {
        let c = block_at(&files, &g, anchor, lsn);
        let r = block_at(&rust_files, &g, start, lsn);
        let hdr_no = log_block_convert_lsn_to_no(lsn);
        assert_eq!(log_block_get_hdr_no(c), hdr_no);
        assert_eq!(log_block_get_hdr_no(r), hdr_no);
        assert!(log_block_checksum_is_ok_or_old_format(r));
        assert_eq!(
            log_block_get_first_rec_group(c),
            log_block_get_first_rec_group(r),
            "FIRST_REC_GROUP of block at LSN {lsn}"
        );
        let full = lsn + LOG_BLOCK_SIZE as Lsn <= scanned.recovered_lsn;
        let end = if full {
            assert_eq!(log_block_get_data_len(c), LOG_BLOCK_SIZE);
            assert_eq!(log_block_get_data_len(r), LOG_BLOCK_SIZE);
            LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE
        } else {
            (scanned.recovered_lsn - lsn) as usize
        };
        // Data bytes, excluding the flush bit, the checkpoint number and
        // the checksum (they depend on when the blocks were written).
        assert_eq!(
            c[LOG_BLOCK_CHECKPOINT_NO + 4..end],
            r[LOG_BLOCK_CHECKPOINT_NO + 4..end],
            "block at LSN {lsn}"
        );
        lsn += LOG_BLOCK_SIZE as Lsn;
    }
    drop(engine);
}
