//! Compressed B-trees (`ROW_FORMAT=COMPRESSED`) against the original
//! Embedded InnoDB 1.0.6 C library.
//!
//! The C library builds one compressed table per page size (1K to 16K)
//! and insert order (ascending, descending, random), then updates every
//! fifth row to a value of another length. We build the same trees with
//! our B-tree code in compressed tablespaces, and:
//!
//! - the C library decompresses every index page we wrote
//!   (`page_zip_decompress`) to the frame our decompression gives, and
//!   recompresses that frame (`page_zip_compress`, with its dictionary
//!   index) to the image ours gives, byte for byte; a page we compressed
//!   and did not modify since is the C image exactly;
//! - after the C engine shut down, we load its `.ibd` files, check them
//!   with our `btr_validate_index` (which validates every compressed
//!   page) and compare the rows, and our trees must have exactly the C
//!   trees' shape (levels, pages per level, records per page): the split
//!   points, root raises, merges and the page-full decisions of the
//!   compressed paths are those of 1.0.6.
//!
//! Key format: typed ([`TYPED`]) only, because pages and tree shapes are
//! compared with the C library's.
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p harness --features c-oracle --test btr_oracle_zip
//! ```
#![cfg(feature = "c-oracle")]

use std::{
    ffi::c_void,
    os::raw::c_ulong,
    path::{Path, PathBuf},
};

use harness::formats::{TYPED, rerun_in};
#[allow(unused_imports)]
use innodb::fut::fut0fut::FilePages;
use innodb::{
    btr::{
        btr0btr::{
            MERGES_FILL_PAGES, btr_create_index, btr_page_get_next,
            btr_validate_index,
        },
        btr0cur::{
            BtrCur, InsertResult, UpdateResult, btr_cur_optimistic_insert,
            btr_cur_optimistic_update, btr_cur_pessimistic_insert,
            btr_cur_pessimistic_update, btr_cur_search_to_nth_level,
        },
        btr0io::MemBtr,
        btr0types::*,
        btr0upd::{Upd, UpdField},
    },
    data::data0types::{
        DATA_BINARY, DATA_INT, DATA_NOT_NULL, DATA_ROLL_PTR,
        DATA_ROLL_PTR_LEN, DATA_SYS, DATA_TRX_ID, DATA_TRX_ID_LEN,
        DATA_UNSIGNED, DFieldBuilder, DTuple,
    },
    fsp::fsp0fsp::fsp_header_init,
    page::{
        page0cur::PAGE_CUR_LE,
        page0page::{page_get_level, page_get_n_recs, page_get_user_recs},
        page0zip::{
            PageZipDes, page_zip_compress, page_zip_decompress,
            page_zip_size_to_ssize, page_zip_validate,
        },
    },
    rem::{
        rem0rec::{rec_get_nth_field, rec_get_offsets},
        rem0types::{DICT_CLUSTERED, DICT_UNIQUE, FieldDef, IndexDef},
    },
};
use innodb_oracle::{
    ColAttr, ColType, LockMode, Oracle, SearchMode, TableFormat, TrxLevel,
    build_database_files,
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

const N: u32 = 2500;
const UNIV_PAGE_SIZE: usize = 16384;
const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];
/// `ib_col_set_value` stores integers, even unsigned ones, with the
/// sign bit flipped.
const SIGN: u32 = 0x8000_0000;
const FILL_NULL: u32 = u32::MAX;
const FIL_PAGE_TYPE: usize = 24;
const FIL_PAGE_INDEX: u16 = 17855;

#[derive(Clone, Copy, Debug)]
enum Order {
    Ascending,
    Descending,
    Random,
}

#[derive(Clone, Copy, Debug)]
struct Scenario {
    zip_size: usize,
    order: Order,
}

fn scenarios() -> Vec<Scenario> {
    let mut out = vec![];
    for zip_size in ZIP_SIZES {
        for order in [Order::Ascending, Order::Descending, Order::Random] {
            out.push(Scenario { zip_size, order });
        }
    }
    out
}

fn table(sc: Scenario) -> String {
    format!("z{}k_{:?}", sc.zip_size / 1024, sc.order).to_lowercase()
}

fn keys(order: Order) -> Vec<u32> {
    let mut k: Vec<u32> = (0..N).map(|i| i * 2).collect();
    match order {
        Order::Ascending => {}
        Order::Descending => k.reverse(),
        Order::Random => {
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

/// The longest values: every record stays on its page at every size.
fn vmax(zip_size: usize) -> usize {
    match zip_size {
        1024 => 120,
        2048 => 200,
        _ => 230,
    }
}

/// Compressible, but not trivially: a few distinct byte runs.
fn bytes(seed: usize, len: usize) -> Vec<u8> {
    (0..len).map(|i| (seed + i / 3) as u8).collect()
}

fn value(k: u32, zip_size: usize) -> Vec<u8> {
    bytes(k as usize, 10 + (k as usize * 7) % vmax(zip_size))
}

fn updated(k: u32) -> bool {
    k % 10 == 0
}

fn new_value(k: u32, zip_size: usize) -> Vec<u8> {
    bytes(k as usize * 3, 5 + (k as usize * 13) % (vmax(zip_size) * 3 / 2))
}

fn final_value(k: u32, zip_size: usize) -> Vec<u8> {
    if updated(k) { new_value(k, zip_size) } else { value(k, zip_size) }
}

// ---------------------------------------------------------------------------
// The C side.

fn c_build(o: &Oracle, sc: Scenario) {
    let name = o.table_name(&table(sc));
    let mut sch = o
        .table_schema(
            &name,
            TableFormat::Compressed,
            sc.zip_size as u64 / 1024,
        )
        .unwrap();
    sch.add_col("k", ColType::Int, ColAttr::UNSIGNED | ColAttr::NOT_NULL, 4)
        .unwrap();
    sch.add_col("v", ColType::Varbinary, ColAttr::NONE, 400).unwrap();
    let mut pk = sch.add_index("PRIMARY").unwrap();
    pk.add_col("k", 0).unwrap();
    pk.set_clustered().unwrap();
    drop(pk);
    o.create_table(&sch).unwrap();
    drop(sch);
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&name).unwrap();
    for k in keys(sc.order) {
        let mut tpl = crsr.clust_read_tuple();
        tpl.write_u32(0, k).unwrap();
        tpl.set_bytes(1, &value(k, sc.zip_size)).unwrap();
        crsr.insert_row(&tpl).unwrap();
    }
    drop(crsr);
    trx.commit().unwrap();
    let trx = o.begin(TrxLevel::RepeatableRead);
    let crsr = trx.open_table(&name).unwrap();
    crsr.set_lock_mode(LockMode::Exclusive).unwrap();
    for k in keys(sc.order).into_iter().filter(|&k| updated(k)) {
        let mut key = crsr.clust_search_tuple();
        key.write_u32(0, k).unwrap();
        assert_eq!(crsr.moveto(&key, SearchMode::Ge).unwrap(), 0);
        drop(key);
        let mut old = crsr.clust_read_tuple();
        crsr.read_row(&mut old).unwrap();
        let mut new = crsr.clust_read_tuple();
        new.write_u32(0, k).unwrap();
        new.set_bytes(1, &new_value(k, sc.zip_size)).unwrap();
        crsr.update_row(&old, &new).unwrap();
    }
    drop(crsr);
    trx.commit().unwrap();
}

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

    fn desc(&self) -> (u16, bool, u16) {
        (
            self.bits as u16,
            self.bits >> 16 & 1 != 0,
            (self.bits >> 17 & 0xfff) as u16,
        )
    }
}

#[repr(C)]
struct Dulint {
    high: c_ulong,
    low: c_ulong,
}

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

/// What the C functions make of our compressed index pages. Returns the
/// number of pages checked and of those reproduced exactly.
fn c_reads_our_pages(
    io: &mut MemBtr,
    index: &IndexDef,
    c_index: *mut c_void,
    n_pages: u32,
    what: &str,
) -> (usize, usize) {
    let mut frame = Frame::new();
    let (mut n, mut exact) = (0, 0);
    for no in 0..n_pages {
        let Ok((f, Some(z))) = io.spaces.page_and_zip(index.space, no) else {
            continue;
        };
        if u16::from_be_bytes([f[FIL_PAGE_TYPE], f[FIL_PAGE_TYPE + 1]])
            != FIL_PAGE_INDEX
        {
            continue;
        }
        let what = format!("{what} page {no}");
        assert!(page_zip_validate(z, f), "{what}: our pair");
        // Our decompression.
        let mut ours = PageZipDes::new(z.data.len());
        ours.data.copy_from_slice(&z.data);
        let mut r_frame = vec![0u8; UNIV_PAGE_SIZE];
        assert!(page_zip_decompress(&mut ours, &mut r_frame), "{what}");
        // C's.
        let mut data = z.data.to_vec();
        let mut des = CZipDes::new(&mut data);
        frame.get().fill(0);
        // SAFETY: a valid descriptor over `data`, an aligned frame.
        let ok = unsafe {
            c::page_zip_decompress(&mut des, frame.get().as_mut_ptr(), 1)
        };
        assert_ne!(ok, 0, "{what}: C page_zip_decompress");
        assert!(frame.get()[..] == r_frame[..], "{what}: C frame differs");
        assert_eq!(
            des.desc(),
            (ours.m_end, ours.m_nonempty, ours.n_blobs),
            "{what}: descriptor"
        );
        // Recompression of that frame, C and ours.
        let mut c_img = z.data.to_vec();
        let mut des = CZipDes::new(&mut c_img);
        // SAFETY: as above; the index is in the C cache; no mtr.
        let c_ok = unsafe {
            c::page_zip_compress(
                &mut des,
                frame.get().as_ptr(),
                c_index,
                std::ptr::null_mut(),
            )
        };
        let mut r = PageZipDes::new(z.data.len());
        r.data.copy_from_slice(&z.data);
        let r_ok = page_zip_compress(&mut r, &r_frame, index, None);
        assert_eq!(c_ok != 0, r_ok, "{what}: recompression outcome");
        if r_ok {
            assert!(r.data[..] == c_img[..], "{what}: recompressed image");
            if !z.m_nonempty {
                assert!(z.data[..] == c_img[..], "{what}: stored image");
                exact += 1;
            }
        }
        n += 1;
    }
    (n, exact)
}

// ---------------------------------------------------------------------------
// Our side.

/// The clustered index of the tables: `k`, `DB_TRX_ID`, `DB_ROLL_PTR`,
/// `v`.
fn clust_index(space: u32, root: u32, id: u64) -> IndexDef {
    let comp = true;
    IndexDef::new(
        id,
        space,
        root,
        comp,
        DICT_CLUSTERED | DICT_UNIQUE,
        1,
        vec![
            FieldDef::new(
                DATA_INT as u16,
                (DATA_NOT_NULL | DATA_UNSIGNED) as u32,
                4,
                comp,
            ),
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

fn tuple(index: &IndexDef, k: u32, v: Vec<u8>) -> DTuple {
    let data: [Vec<u8>; 4] = [
        (k ^ SIGN).to_be_bytes().to_vec(),
        vec![0, 0, 0, 0, 0, 1],
        vec![0x80, 0, 0, 0, 0, 0, 0],
        v,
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

const SPACE: u32 = 9;
const N_PAGES: u32 = 4096;

/// The same tree with our B-tree code, in a compressed space.
fn build_rust_tree(sc: Scenario, id: u64) -> (MemBtr, IndexDef) {
    let flags = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
    let mut io = MemBtr::new();
    io.spaces.create_space_zip(SPACE, N_PAGES, sc.zip_size);
    let zflags = ((sc.zip_size / 512).trailing_zeros() << 1) | 1;
    fsp_header_init(&mut io, SPACE, N_PAGES, zflags).unwrap();
    block(io.commit()).unwrap();
    let mut index = clust_index(SPACE, 0, id);
    index.page = btr_create_index(&mut io, index.type_, SPACE, &index)
        .unwrap()
        .unwrap();
    block(io.commit()).unwrap();
    for k in keys(sc.order) {
        let mut entry = tuple(&index, k, value(k, sc.zip_size));
        let mut cur = BtrCur::for_index(&index);
        block(btr_cur_search_to_nth_level(
            &mut io,
            &index,
            0,
            &entry,
            PAGE_CUR_LE,
            BTR_MODIFY_LEAF,
            &mut cur,
        ))
        .unwrap();
        let r = btr_cur_optimistic_insert(
            &mut io, flags, &mut cur, &index, &mut entry, 0, &mut None,
            &mut None,
        )
        .unwrap();
        block(io.commit()).unwrap();
        if let InsertResult::Fail = r {
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &entry,
                PAGE_CUR_LE,
                BTR_MODIFY_TREE,
                &mut cur,
            ))
            .unwrap();
            btr_cur_pessimistic_insert(
                &mut io, flags, &mut cur, &index, &mut entry, 0, &mut None,
                &mut None,
            )
            .unwrap();
            block(io.commit()).unwrap();
        }
    }
    for k in keys(sc.order).into_iter().filter(|&k| updated(k)) {
        let key = tuple(&index, k, vec![]);
        let mut new_val = key.fields[3].clone();
        new_val.data = new_value(k, sc.zip_size);
        new_val.len = new_val.data.len();
        let update = Upd {
            info_bits: 0,
            fields: vec![UpdField { field_no: 3, new_val, orig_len: 0 }],
        };
        let mut cur = BtrCur::for_index(&index);
        for (pass, latch) in
            [BTR_MODIFY_LEAF, BTR_MODIFY_TREE].into_iter().enumerate()
        {
            block(btr_cur_search_to_nth_level(
                &mut io,
                &index,
                0,
                &key,
                PAGE_CUR_LE,
                latch,
                &mut cur,
            ))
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
                    &mut None,
                )
                .unwrap();
                true
            };
            block(io.commit()).unwrap();
            if done {
                break;
            }
        }
    }
    (io, index)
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
            let p = block(io.page(index.space, page_no)).unwrap().to_vec();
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
fn leaf_rows(io: &mut MemBtr, index: &IndexDef) -> Vec<(u32, Vec<u8>)> {
    let mut page_no = index.page;
    loop {
        let p = block(io.page(index.space, page_no)).unwrap().to_vec();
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
        let p = block(io.page(index.space, page_no)).unwrap().to_vec();
        for r in page_get_user_recs(&p).unwrap() {
            let offsets = rec_get_offsets(&p, r, index, usize::MAX).unwrap();
            let k = rec_get_nth_field(&p, r, &offsets, 0).unwrap();
            let v = rec_get_nth_field(&p, r, &offsets, 3).unwrap();
            let k = u32::from_be_bytes(k.try_into().unwrap()) ^ SIGN;
            out.push((k, v.to_vec()));
        }
        page_no = btr_page_get_next(&p);
    }
    out
}

/// Loads a compressed C `.ibd` file; the io and its clustered index.
fn load_c_tree(path: &Path, sc: Scenario) -> (MemBtr, IndexDef) {
    let image =
        std::fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    assert_eq!(image.len() % sc.zip_size, 0);
    let space = u32::from_be_bytes(image[34..38].try_into().unwrap());
    let mut io = MemBtr::new();
    io.spaces.load_space_zip(space, &image, sc.zip_size);
    // The first index of a file-per-table space has its root on page 3.
    let root = 3;
    let id = innodb::page::page0page::page_get_index_id(
        block(io.page(space, root)).unwrap(),
    );
    (io, clust_index(space, root, id))
}

#[test]
fn compressed_btr_matches_c_oracle() {
    if rerun_in(&[TYPED], "compressed_btr_matches_c_oracle") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut db: Option<PathBuf> = None;
    let ours: Vec<(Scenario, MemBtr, IndexDef, usize, usize)> =
        build_database_files(dir.path(), "ibdata1:16M:autoextend", |o| {
            db = Some(o.data_dir().join("oracle"));
            let mut out = vec![];
            for sc in scenarios() {
                c_build(o, sc);
                let name = o.table_name(&table(sc));
                let id = o.index_id(&name, "PRIMARY").unwrap() & 0xffff_ffff;
                // SAFETY: the engine is running; the table is cached.
                let c_index = unsafe {
                    c::dict_index_find_on_id_low(Dulint {
                        high: (id >> 32) as c_ulong,
                        low: (id & 0xffff_ffff) as c_ulong,
                    })
                };
                assert!(!c_index.is_null(), "index {id} not in the C cache");
                MERGES_FILL_PAGES.set(true);
                let (mut io, index) = build_rust_tree(sc, id);
                MERGES_FILL_PAGES.set(false);
                let (n, exact) = c_reads_our_pages(
                    &mut io,
                    &index,
                    c_index,
                    N_PAGES,
                    &table(sc),
                );
                out.push((sc, io, index, n, exact));
            }
            out
        });
    let db = db.unwrap();
    let mut failures = vec![];
    let mut heights = vec![];
    let (mut n_pages, mut n_exact) = (0, 0);
    for (sc, mut r_io, r_index, n, exact) in ours {
        let name = table(sc);
        n_pages += n;
        n_exact += exact;
        let want: Vec<(u32, Vec<u8>)> =
            (0..N).map(|i| (i * 2, final_value(i * 2, sc.zip_size))).collect();
        let (mut c_io, c_index) =
            load_c_tree(&db.join(format!("{name}.ibd")), sc);
        block(btr_validate_index(&mut c_io, &c_index)).unwrap_or_else(|e| {
            panic!("{name}: C tree fails our validator: {e}")
        });
        assert_eq!(leaf_rows(&mut c_io, &c_index), want, "{name}: C rows");
        let c_shape = shape(&mut c_io, &c_index);
        block(btr_validate_index(&mut r_io, &r_index))
            .unwrap_or_else(|e| panic!("{name}: our tree: {e}"));
        assert_eq!(leaf_rows(&mut r_io, &r_index), want, "{name}: our rows");
        let r_shape = shape(&mut r_io, &r_index);
        // With our own rule for merges, the shape may differ.
        let (mut io, index) = build_rust_tree(sc, r_index.id);
        block(btr_validate_index(&mut io, &index)).unwrap();
        assert_eq!(leaf_rows(&mut io, &index), want, "{name}");
        eprintln!(
            "{name}: C height {} leaves {}; ours height {} leaves {}; \
             {n} pages read by C, {exact} reproduced exactly",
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
    eprintln!("{n_pages} of our compressed pages read by C, {n_exact} exact");
    assert!(n_exact > 0);
    assert!(heights.contains(&3), "no three-level tree: {heights:?}");
    assert!(
        failures.is_empty(),
        "tree shapes differ:\n{}",
        failures.join("\n")
    );
}
