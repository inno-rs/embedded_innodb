//! The system tablespace of a new database, created by the Rust fsp, trx-sys
//! and dict-boot code, against the `ibdata1` that the 1.0.6 C library
//! creates. Needs `--features c-oracle`; it is a test binary of its own
//! because the C engine can be started once per process.
//!
//! Key format: typed ([`TYPED`]) only, because pages are compared byte
//! for byte.
//!
//! ```sh
//! cargo test -p harness --features c-oracle --test c_oracle_system_space
//! ```
#![cfg(feature = "c-oracle")]

use harness::formats::{TYPED, rerun_in};
#[allow(unused_imports)]
use innodb::fut::fut0fut::FilePages;

/// Runs `fut` on this thread's current-thread runtime (synchronous tests).
fn block<F: std::future::Future>(fut: F) -> F::Output {
    thread_local! {
        static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
    }
    RT.with(|rt| rt.block_on(fut))
}
use innodb::{
    dict::dict0boot::{
        DictHdrId, DictHdrRoot, DictHeader, dict_hdr_get_new_id,
    },
    fsp::{
        fsp0fsp::{
            FspHeader, FspList, fseg_create_general, fsp_reserve_free_extents,
            fsp_validate,
        },
        fsp0io::{FspIo, MemSpaces, SysAutoExtend},
        fsp0sys::{TreeType, btr_create, create_system_tablespace},
        fsp0types::AllocType,
    },
    trx::{
        trx0rseg::{RsegHeader, TRX_RSEG, TRX_RSEG_UNDO_SLOTS},
        trx0sys::{
            TRX_SYS, TRX_SYS_DOUBLEWRITE_MAGIC_N, TRX_SYS_TRX_ID_STORE,
            TrxSysHeader,
        },
    },
};

const PAGE: usize = 16384;
const SIZE: u32 = 1024; // ibdata1:16M:autoextend

/// Replays on `m` the file-space operations of the rest of 1.0.6 database
/// creation (`dict_create_or_check_foreign_constraint_tables`): the undo
/// log segment of the creating transaction (page 45) and the four empty
/// trees of SYS_FOREIGN and SYS_FOREIGN_COLS (pages 46..=49), with the
/// table and index ids they take.
fn replay_sys_foreign(m: &mut MemSpaces) {
    // trx_undo_seg_create: block(fseg_create_general(0, 0, TRX_UNDO_SEG_HDR +
    // TRX_UNDO_FSEG_HEADER)) under an FSP_UNDO reservation of 2 extents.
    let (ok, n) =
        block(fsp_reserve_free_extents(m, 0, 2, AllocType::Undo)).unwrap();
    assert!(ok);
    assert_eq!(
        block(fseg_create_general(m, 0, 0, 38 + 18 + 4, true)).unwrap(),
        Some(45)
    );
    m.release_free_extents(0, n);
    // SYS_FOREIGN: CLUST_IND, FOR_IND, REF_IND; SYS_FOREIGN_COLS: CLUST_IND.
    let tables = [
        &[TreeType::Clustered, TreeType::Secondary, TreeType::Secondary][..],
        &[TreeType::Clustered][..],
    ];
    for indexes in tables {
        block(dict_hdr_get_new_id(m, DictHdrId::Table)).unwrap();
        for &tree in indexes {
            let id = block(dict_hdr_get_new_id(m, DictHdrId::Index)).unwrap();
            block(btr_create(m, 0, id, tree)).unwrap().unwrap();
        }
    }
}

/// Zeroes the fields that legitimately differ between two writers of the
/// same page: the checksums, the page LSN and the flush LSN.
fn mask(page: &[u8]) -> Vec<u8> {
    let mut p = page.to_vec();
    p[0..4].fill(0); // FIL_PAGE_SPACE_OR_CHKSUM
    p[16..24].fill(0); // FIL_PAGE_LSN
    p[26..34].fill(0); // FIL_PAGE_FILE_FLUSH_LSN
    p[PAGE - 8..].fill(0); // FIL_PAGE_END_LSN_OLD_CHKSUM
    p
}

#[test]
fn system_tablespace_matches_c() {
    if rerun_in(&[TYPED], "system_tablespace_matches_c") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    innodb_oracle::create_database_files(dir.path(), "ibdata1:16M:autoextend");
    let c = std::fs::read(dir.path().join("ibdata1")).unwrap();
    assert_eq!(c.len(), SIZE as usize * PAGE);
    let cp = |no: usize| &c[no * PAGE..(no + 1) * PAGE];

    // The C file, read with the Rust views.
    let h = FspHeader::new_checked(cp(0)).unwrap();
    assert_eq!((h.space_id(), h.size(), h.free_limit()), (0, SIZE, 320));
    assert_eq!((h.frag_n_used(), h.seg_id()), (50, 25));
    assert_eq!(h.list(FspList::Free).len(), 2);
    let t = TrxSysHeader::new_checked(cp(5)).unwrap();
    let dw = t.doublewrite();
    assert_eq!(
        (dw.magic(), dw.block1(), dw.block2()),
        (TRX_SYS_DOUBLEWRITE_MAGIC_N, 64, 128)
    );
    assert_eq!(t.rseg(0).page_no, 6);
    assert_eq!(t.file_format_tag(), 0);
    let r = RsegHeader::new_checked(cp(6)).unwrap();
    assert_eq!((r.max_size(), r.undo_slot(0)), (0xFFFF_FFFE, 45));
    let d = DictHeader::new_checked(cp(7)).unwrap();
    let roots: Vec<_> =
        DictHdrRoot::ALL.iter().map(|(r, ..)| d.root(*r)).collect();
    assert_eq!(roots, [8, 9, 10, 11, 12]);
    assert_eq!((d.id(DictHdrId::Table), d.id(DictHdrId::Index)), (12, 14));
    let mut cm = MemSpaces::new();
    cm.load_space(0, &c);
    block(fsp_validate(&mut cm, 0)).unwrap();

    // The same database built by the Rust code.
    let mut m = MemSpaces::new();
    m.create_space(0, SIZE);
    m.set_sys_autoextend(Some(SysAutoExtend::default_for(SIZE)));
    block(create_system_tablespace(&mut m, SIZE)).unwrap();
    replay_sys_foreign(&mut m);
    block(fsp_validate(&mut m, 0)).unwrap();
    let rust = m.image(0).unwrap();
    assert_eq!(rust.len(), c.len());

    // Documented differences (ON_DISK.md section 7, "system tablespace of a
    // new database"):
    // - page 5: TRX_SYS_TRX_ID_STORE (the C startup ran transactions);
    // - page 6: undo slot 0 (the C undo log on page 45);
    // - pages 8..=12: the system tables' records (Rust trees are empty);
    // - page 45: the undo log page contents;
    // - 64..=191: the doublewrite blocks hold copies of flushed pages.
    let mut identical = 0;
    let mut differing = Vec::new();
    for no in 0..SIZE as usize {
        let (mut a, mut b) =
            (mask(cp(no)), mask(&rust[no * PAGE..(no + 1) * PAGE]));
        // One documented field per page, zeroed on both sides.
        let field = match no {
            5 => Some(
                TRX_SYS + TRX_SYS_TRX_ID_STORE
                    ..TRX_SYS + TRX_SYS_TRX_ID_STORE + 8,
            ),
            6 => Some(
                TRX_RSEG + TRX_RSEG_UNDO_SLOTS
                    ..TRX_RSEG + TRX_RSEG_UNDO_SLOTS + 4,
            ),
            8..=12 | 45 | 64..=191 => {
                if a != b {
                    differing.push(no);
                }
                continue;
            }
            _ => None,
        };
        if let Some(f) = field {
            a[f.clone()].fill(0);
            b[f].fill(0);
        }
        let diff: Vec<_> = (0..PAGE).filter(|&i| a[i] != b[i]).collect();
        assert!(
            diff.is_empty(),
            "page {no} differs at offsets {:?}",
            &diff[..diff.len().min(16)]
        );
        identical += 1;
    }
    // Pages 0..=7, 13..=44, 46..=63 and 192..=1023 match apart from the
    // checksums and LSNs (pages 5 and 6 apart from the one field each).
    assert_eq!(identical, SIZE as usize - 5 - 1 - 128);
    eprintln!(
        "identical: {identical} pages; differing (documented): {differing:?}"
    );
}
