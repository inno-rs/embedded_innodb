//! B-tree cross-check against the original Embedded InnoDB 1.0.6 C
//! library: the C library builds clustered index trees (REDUNDANT and
//! COMPACT, ascending, descending and random inserts); we parse its `.ibd`
//! pages with our page and record code and check them with our
//! `btr_validate_index`; then we build the same trees with our B-tree
//! code and check that they validate and have exactly the same shape
//! (levels, pages per level, records per page), which pins the split
//! point heuristics, root raises and the page-full decisions to 1.0.6.
//!
//! The C engine only writes its pages to disk at shutdown, which happens
//! at process exit, so the C part runs in a child process (this test
//! binary re-executed with `BTR_ORACLE_CHILD` set).
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p harness --features c-oracle --test btr_oracle
//! ```
#![cfg(feature = "c-oracle")]

use std::{path::PathBuf, process::Command};

use innodb::{
    btr::{
        btr0btr::{btr_create, btr_page_get_next, btr_validate_index},
        btr0cur::{
            BtrCur, InsertResult, UpdateResult, btr_cur_optimistic_insert,
            btr_cur_optimistic_update, btr_cur_pessimistic_insert,
            btr_cur_pessimistic_update, btr_cur_search_to_nth_level,
        },
        btr0io::{BtrIo, MemBtr},
        btr0types::*,
        btr0upd::{Upd, UpdField},
    },
    data::data0types::{
        DATA_BINARY, DATA_INT, DATA_NOT_NULL, DATA_ROLL_PTR,
        DATA_ROLL_PTR_LEN, DATA_SYS, DATA_TRX_ID, DATA_TRX_ID_LEN,
        DATA_UNSIGNED, DFieldBuilder, DTuple,
    },
    fsp::fsp0fsp::fsp_header_init,
    fut::fut0fut::FilePages,
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{
            page_get_index_id, page_get_level, page_get_n_recs,
            page_get_user_recs,
        },
    },
    rem::{
        rem0rec::{rec_get_nth_field, rec_get_offsets},
        rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
    },
};
use innodb_oracle::{
    ColAttr, ColType, LockMode, Oracle, SearchMode, TableFormat, TrxLevel,
};

const N: u32 = 2500;
/// Rows of the wide-key tables: enough for three levels.
const N_WIDE: u32 = 6000;
const DB: &str = "btrx";
const PAGE: usize = 16384;
/// `ib_col_set_value` stores integers, even unsigned ones, with the
/// sign bit flipped.
const SIGN: u32 = 0x8000_0000;
/// `FIL_NULL`.
const FILL_NULL: u32 = u32::MAX;

#[derive(Clone, Copy, Debug)]
enum Order {
    Ascending,
    Descending,
    Random,
}

const ORDERS: [Order; 3] =
    [Order::Ascending, Order::Descending, Order::Random];

/// One table: its format, insert order, and whether its primary key is
/// a 250-byte `VARBINARY` (`wide`, which makes node pointers big enough
/// for a three-level tree) or a 4-byte `INT UNSIGNED`.
#[derive(Clone, Copy, Debug)]
struct Scenario {
    comp: bool,
    order: Order,
    wide: bool,
}

fn scenarios() -> Vec<Scenario> {
    let mut out = vec![];
    for wide in [false, true] {
        for comp in [false, true] {
            for order in ORDERS {
                out.push(Scenario { comp, order, wide });
            }
        }
    }
    out
}

/// The stored key column of row `k`.
fn key_bytes(k: u32, wide: bool) -> Vec<u8> {
    if wide {
        let mut b = k.to_be_bytes().to_vec();
        b.resize(250, (k % 251) as u8);
        b
    } else {
        (k ^ SIGN).to_be_bytes().to_vec()
    }
}

fn n_rows(wide: bool) -> u32 {
    if wide { N_WIDE } else { N }
}

fn keys(order: Order, wide: bool) -> Vec<u32> {
    let mut k: Vec<u32> = (0..n_rows(wide)).map(|i| i * 2).collect();
    match order {
        Order::Ascending => {}
        Order::Descending => k.reverse(),
        Order::Random => {
            // A fixed LCG permutation (Fisher-Yates).
            let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
            for i in (1..k.len()).rev() {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                k.swap(i, (s >> 33) as usize % (i + 1));
            }
        }
    }
    k
}

fn value(k: u32, wide: bool) -> Vec<u8> {
    let len = if wide {
        10 + (k as usize * 7) % 90
    } else {
        20 + (k as usize * 7) % 230
    };
    (0..len).map(|i| (k as usize + i) as u8).collect()
}

/// Every fifth row is updated after the inserts, to a value of another
/// length: in place, on the page, or with a page split.
fn updated(k: u32) -> bool {
    k % 10 == 0
}

fn new_value(k: u32, wide: bool) -> Vec<u8> {
    let len = if wide {
        5 + (k as usize * 13) % 200
    } else {
        10 + (k as usize * 13) % 390
    };
    (0..len).map(|i| (k as usize * 3 + i) as u8).collect()
}

/// The final value of row `k`.
fn final_value(k: u32, wide: bool) -> Vec<u8> {
    if updated(k) { new_value(k, wide) } else { value(k, wide) }
}

fn table(sc: Scenario) -> String {
    format!(
        "{DB}/t_{}_{}_{:?}",
        if sc.comp { "c" } else { "r" },
        if sc.wide { "w" } else { "n" },
        sc.order
    )
    .to_lowercase()
}

/// The child: builds the tables with the C library, then exits so that
/// the engine shuts down and flushes its pages.
fn c_child() {
    let o = Oracle::acquire();
    assert!(o.create_database(DB));
    for sc in scenarios() {
        let name = table(sc);
        let fmt = if sc.comp {
            TableFormat::Compact
        } else {
            TableFormat::Redundant
        };
        let mut sch = o.table_schema(&name, fmt, 0).unwrap();
        if sc.wide {
            sch.add_col("k", ColType::Varbinary, ColAttr::NOT_NULL, 300)
                .unwrap();
        } else {
            sch.add_col(
                "k",
                ColType::Int,
                ColAttr::UNSIGNED | ColAttr::NOT_NULL,
                4,
            )
            .unwrap();
        }
        sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 400).unwrap();
        let mut pk = sch.add_index("PRIMARY").unwrap();
        pk.add_col("k", 0).unwrap();
        pk.set_clustered().unwrap();
        drop(pk);
        o.create_table(&sch).unwrap();
        drop(sch);
        let trx = o.begin(TrxLevel::RepeatableRead);
        let crsr = trx.open_table(&name).unwrap();
        for k in keys(sc.order, sc.wide) {
            let mut tpl = crsr.clust_read_tuple();
            if sc.wide {
                tpl.set_bytes(0, &key_bytes(k, true)).unwrap();
            } else {
                tpl.write_u32(0, k).unwrap();
            }
            tpl.set_bytes(1, &value(k, sc.wide)).unwrap();
            crsr.insert_row(&tpl).unwrap();
        }
        drop(crsr);
        trx.commit().unwrap();
        // The updates, as `ib_cursor_update_row` (row_upd_clust_rec:
        // optimistic, else pessimistic update).
        let trx = o.begin(TrxLevel::RepeatableRead);
        let crsr = trx.open_table(&name).unwrap();
        crsr.set_lock_mode(LockMode::Exclusive).unwrap();
        for k in keys(sc.order, sc.wide).into_iter().filter(|&k| updated(k)) {
            let mut key = crsr.clust_search_tuple();
            if sc.wide {
                key.set_bytes(0, &key_bytes(k, true)).unwrap();
            } else {
                key.write_u32(0, k).unwrap();
            }
            assert_eq!(crsr.moveto(&key, SearchMode::Ge).unwrap(), 0);
            drop(key);
            let mut old = crsr.clust_read_tuple();
            crsr.read_row(&mut old).unwrap();
            let mut new = crsr.clust_read_tuple();
            if sc.wide {
                new.set_bytes(0, &key_bytes(k, true)).unwrap();
            } else {
                new.write_u32(0, k).unwrap();
            }
            new.set_bytes(1, &new_value(k, sc.wide)).unwrap();
            crsr.update_row(&old, &new).unwrap();
        }
        drop(crsr);
        trx.commit().unwrap();
    }
    println!("BTR_ORACLE_DIR={}", o.data_dir().join(DB).display());
    // Ends the session (unlocking the engine) and exits: the atexit hook
    // shuts the engine down, which writes all pages.
    drop(o);
    std::process::exit(0);
}

/// The clustered index of the test tables: `k`, `DB_TRX_ID`,
/// `DB_ROLL_PTR`, `v`.
fn clust_index(sc: Scenario, space: u32, root: u32, id: u64) -> IndexDef {
    let comp = sc.comp;
    let key = if sc.wide {
        FieldDef::new(DATA_BINARY as u16, DATA_NOT_NULL as u32, 300, comp)
    } else {
        FieldDef::new(
            DATA_INT as u16,
            (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
            4,
            comp,
        )
    };
    IndexDef::new(
        id,
        space,
        root,
        comp,
        DICT_CLUSTERED | DICT_UNIQUE,
        1,
        vec![
            key,
            FieldDef::new(
                DATA_SYS as u16,
                (DATA_TRX_ID | DATA_NOT_NULL) as u32,
                DATA_TRX_ID_LEN as u16,
                comp,
            ),
            FieldDef::new(
                DATA_SYS as u16,
                (DATA_ROLL_PTR | DATA_NOT_NULL) as u32,
                DATA_ROLL_PTR_LEN as u16,
                comp,
            ),
            FieldDef::new(DATA_BINARY as u16, 0, 400, comp),
        ],
    )
}

/// Per level from the root down: the record count of each page in
/// level-list order.
fn shape(io: &mut MemBtr, index: &IndexDef) -> Vec<Vec<usize>> {
    let mut out = vec![];
    let mut first = index.page;
    loop {
        let mut level = vec![];
        let mut page_no = first;
        let mut lvl = 0;
        let mut next_first = None;
        while page_no != FILL_NULL {
            let p = io.page(index.space, page_no).unwrap().to_vec();
            lvl = page_get_level(&p);
            level.push(page_get_n_recs(&p));
            if next_first.is_none() && lvl > 0 {
                let r = page_get_user_recs(&p).unwrap()[0];
                let offsets =
                    rec_get_offsets(&p, r, index, usize::MAX).unwrap();
                let f = rec_get_nth_field(&p, r, &offsets, 1).unwrap();
                next_first = Some(u32::from_be_bytes(f.try_into().unwrap()));
            }
            page_no = btr_page_get_next(&p);
        }
        out.push(level);
        if lvl == 0 {
            return out;
        }
        first = next_first.unwrap();
    }
}

/// (key, value) pairs of the leaf level, left to right.
fn leaf_rows(io: &mut MemBtr, index: &IndexDef) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut page_no = index.page;
    // Descend along the leftmost node pointers.
    loop {
        let p = io.page(index.space, page_no).unwrap().to_vec();
        if page_get_level(&p) == 0 {
            break;
        }
        let r = page_get_user_recs(&p).unwrap()[0];
        let offsets = rec_get_offsets(&p, r, index, usize::MAX).unwrap();
        let f = rec_get_nth_field(&p, r, &offsets, 1).unwrap();
        page_no = u32::from_be_bytes(f.try_into().unwrap());
    }
    let mut out = vec![];
    while page_no != FILL_NULL {
        let p = io.page(index.space, page_no).unwrap().to_vec();
        for r in page_get_user_recs(&p).unwrap() {
            let offsets = rec_get_offsets(&p, r, index, usize::MAX).unwrap();
            let k = rec_get_nth_field(&p, r, &offsets, 0).unwrap();
            let v = rec_get_nth_field(&p, r, &offsets, 3).unwrap();
            out.push((k.to_vec(), v.to_vec()));
        }
        page_no = btr_page_get_next(&p);
    }
    out
}

/// Loads a C `.ibd` file; returns the io and its clustered index.
fn load_c_tree(path: &PathBuf, sc: Scenario) -> (MemBtr, IndexDef) {
    let image =
        std::fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    assert_eq!(image.len() % PAGE, 0);
    let space = u32::from_be_bytes(image[34..38].try_into().unwrap());
    let mut io = MemBtr::new();
    io.spaces.create_space(space, (image.len() / PAGE) as u32);
    for (no, page) in image.chunks(PAGE).enumerate() {
        io.page_mut(space, no as u32).unwrap().copy_from_slice(page);
    }
    // The first index of a file-per-table space has its root on page 3.
    let root = 3;
    let id = page_get_index_id(io.page(space, root).unwrap());
    (io, clust_index(sc, space, root, id))
}

fn tuple(index: &IndexDef, k: u32, wide: bool) -> DTuple {
    let data: [Vec<u8>; 4] = [
        key_bytes(k, wide),
        vec![0, 0, 0, 0, 0, 1],
        vec![0x80, 0, 0, 0, 0, 0, 0],
        value(k, wide),
    ];
    let mut t = DTuple::new(4);
    for (i, d) in data.into_iter().enumerate() {
        t.fields[i] = DFieldBuilder::default()
            .len(d.len())
            .data(d)
            .dtype(index.fields[i].dtype())
            .build()
            .unwrap();
    }
    t.n_fields_cmp = 1;
    t
}

/// Builds the same tree with our B-tree code (as `row_ins_index_entry`
/// does: optimistic insert under `BTR_MODIFY_LEAF`, else pessimistic
/// under `BTR_MODIFY_TREE`).
fn build_rust_tree(sc: Scenario) -> (MemBtr, IndexDef) {
    const SPACE: u32 = 9;
    let flags = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
    let mut io = MemBtr::new();
    io.spaces.create_space(SPACE, 4096);
    fsp_header_init(&mut io, SPACE, 4096, 0).unwrap();
    let root =
        btr_create(&mut io, DICT_CLUSTERED | DICT_UNIQUE, SPACE, 77, sc.comp)
            .unwrap()
            .unwrap();
    io.commit();
    let index = clust_index(sc, SPACE, root, 77);
    for k in keys(sc.order, sc.wide) {
        let mut entry = tuple(&index, k, sc.wide);
        let mut cur = BtrCur::for_index(&index);
        btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        )
        .unwrap();
        let r = btr_cur_optimistic_insert(
            &mut io, flags, &mut cur, &index, &mut entry, 0, &mut None,
        )
        .unwrap();
        io.commit();
        if let InsertResult::Fail = r {
            btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_TREE,
                &mut cur,
            )
            .unwrap();
            btr_cur_pessimistic_insert(
                &mut io, flags, &mut cur, &index, &mut entry, 0, &mut None,
            )
            .unwrap();
            io.commit();
        }
    }
    for k in keys(sc.order, sc.wide).into_iter().filter(|&k| updated(k)) {
        let key = tuple(&index, k, sc.wide);
        let mut new_val = key.fields[3].clone();
        new_val.data = new_value(k, sc.wide);
        new_val.len = new_val.data.len();
        let update = Upd {
            info_bits: 0,
            fields: vec![UpdField { field_no: 3, new_val }],
        };
        let mut cur = BtrCur::for_index(&index);
        for (pass, latch) in
            [BTR_MODIFY_LEAF, BTR_MODIFY_TREE].into_iter().enumerate()
        {
            btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &key,
                PAGE_CUR_LE,
                latch,
                &mut cur,
            )
            .unwrap();
            let done = if pass == 0 {
                btr_cur_optimistic_update(
                    &mut io, flags, &mut cur, &index, &update, 0, &mut None,
                )
                .unwrap()
                    == UpdateResult::Success
            } else {
                btr_cur_pessimistic_update(
                    &mut io, flags, &mut cur, &index, &update, 0, &mut None,
                )
                .unwrap();
                true
            };
            io.commit();
            if done {
                break;
            }
        }
    }
    (io, index)
}

#[test]
fn btr_matches_c_oracle() {
    if std::env::var_os("BTR_ORACLE_CHILD").is_some() {
        c_child();
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "btr_matches_c_oracle",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BTR_ORACLE_CHILD", "1")
        .env("INNODB_ORACLE_KEEP_DIR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "child failed: {stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = PathBuf::from(
        stdout
            .lines()
            .find_map(|l| {
                l.split_once("BTR_ORACLE_DIR=").map(|(_, d)| d.trim())
            })
            .unwrap_or_else(|| {
                panic!("no data dir in child output: {stdout}")
            }),
    );

    let mut failures = vec![];
    let mut heights = vec![];
    for sc in scenarios() {
        {
            let want: Vec<(Vec<u8>, Vec<u8>)> = (0..n_rows(sc.wide))
                .map(|i| {
                    (key_bytes(i * 2, sc.wide), final_value(i * 2, sc.wide))
                })
                .collect();
            let name = table(sc);
            let file = dir.join(format!(
                "{}.ibd",
                name.trim_start_matches(&format!("{DB}/"))
            ));
            let (mut c_io, c_index) = load_c_tree(&file, sc);
            btr_validate_index(&mut c_io, &c_index).unwrap_or_else(|e| {
                panic!("{name}: C tree fails our validator: {e}")
            });
            assert_eq!(leaf_rows(&mut c_io, &c_index), want, "{name}: C rows");
            let c_shape = shape(&mut c_io, &c_index);

            let (mut r_io, r_index) = build_rust_tree(sc);
            btr_validate_index(&mut r_io, &r_index).unwrap_or_else(|e| {
                panic!("{name}: our tree fails validation: {e}")
            });
            assert_eq!(
                leaf_rows(&mut r_io, &r_index),
                want,
                "{name}: our rows"
            );
            let r_shape = shape(&mut r_io, &r_index);
            eprintln!(
                "{name}: C height {} leaves {}; ours height {} leaves {}",
                c_shape.len(),
                c_shape.last().unwrap().len(),
                r_shape.len(),
                r_shape.last().unwrap().len()
            );
            heights.push(c_shape.len());
            if c_shape != r_shape {
                failures.push(format!(
                    "{name}:\n  C    {c_shape:?}\n  ours {r_shape:?}"
                ));
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    assert!(heights.contains(&3), "no three-level tree: {heights:?}");
    assert!(
        failures.is_empty(),
        "tree shapes differ:\n{}",
        failures.join("\n")
    );
}
