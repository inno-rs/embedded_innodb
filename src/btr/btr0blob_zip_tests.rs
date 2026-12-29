//! Compressed BLOB pages (`FIL_PAGE_TYPE_ZBLOB` / `ZBLOB2`): store, read
//! and free on compressed spaces of every page size, through the
//! in-memory B-tree double and through the buffer pool mini-transaction.
//!
//! The record pages are compressed index pages made here by hand (an
//! uncompressed insert into the root, then `page_zip_compress` of its
//! frame): the zip-aware B-tree comes with a later phase. Their field
//! references go through `page_zip_write_blob_ptr`; the redo self-check
//! replays every mini-transaction on the frames and compressed images of
//! the record pages and the BLOB pages.

#[cfg(test)]
mod tests {
    use rstest::rstest;

    #[allow(unused_imports)]
    use crate::tests::test0utils::block;

    use crate::{
        btr::{
            btr0blob::*,
            btr0btr::{btr_create_index, btr_get_size},
            btr0io::{BtrIo, MemBtr, PageLatch},
            btr0types::*,
        },
        data::data0types::{BigRec, BigRecField, DATA_BLOB},
        fil::fil0types::{
            FIL_PAGE_DATA, FIL_PAGE_FILE_FLUSH_LSN, FIL_PAGE_NEXT,
            FIL_PAGE_OFFSET, FIL_PAGE_PREV, FIL_PAGE_SPACE_ID, FIL_PAGE_TYPE,
            FILL_NULL,
        },
        fsp::fsp0fsp::{fsp_header_init, fsp_validate},
        fut::fut0fut::{FilePages, waiting},
        innodb::innodb0types::{DbErr, PageNo, UNIV_PAGE_SIZE},
        log::{
            log0apply::recv_apply_log_rec_body_zip,
            log0recv::recv_parse_log_rec,
        },
        mtr::{mtr0mtr::redo_verified_pages, mtr0types::MlogType},
        page::{
            page0cur::page_cur_tuple_insert,
            page0page::{
                page_create_zip, page_get_index_id, page_get_infimum_rec,
                page_get_user_recs, page_set_index_id_zip,
            },
            page0zip::page_zip_validate,
            page0zip_zlib::{Z_FINISH, Z_STREAM_END},
        },
        rem::{
            rem0rec::{BTR_EXTERN_FIELD_REF_SIZE, rec_get_offsets},
            rem0types::{DICT_CLUSTERED, FieldDef, IndexDef},
        },
        tests::{
            test0blob::*,
            test0utils::{kv_index_sys, kv_tuple},
        },
    };

    const ZS: u32 = 9;
    const NO_LOG: usize =
        BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG;
    const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

    /// `FSP_SPACE_FLAGS` of a compact table with `zip_size` pages.
    pub(crate) fn zflags(zip_size: usize) -> u32 {
        ((zip_size / 512).trailing_zeros() << 1) | 1
    }

    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
    }

    fn be16(b: &[u8], o: usize) -> u16 {
        u16::from_be_bytes([b[o], b[o + 1]])
    }

    /// Deterministic data: `kind` 0 compresses well, 1 not at all.
    pub(crate) fn data(seed: u32, len: usize, kind: u8) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        (0..len)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                match kind {
                    0 => {
                        b"compressed BLOB page "
                            [(i / 3 + (x as usize & 1)) % 21]
                    }
                    _ => x as u8,
                }
            })
            .collect()
    }

    /// The clustered index of the tests: `kv_index_sys` whose value is a
    /// BLOB, in the compressed format.
    pub(crate) fn zip_index() -> IndexDef {
        let mut index = kv_index_sys(true);
        index.fields[3] = FieldDef::new(DATA_BLOB as u16, 0, 0, true);
        index.format_zip = true;
        index
    }

    /// A compressed space of `n_pages` with an empty tree of
    /// [`zip_index`].
    fn zip_tree(zip_size: usize, n_pages: u32) -> (MemBtr, IndexDef) {
        let mut io = MemBtr::new();
        io.spaces.create_space_zip(ZS, n_pages, zip_size);
        fsp_header_init(&mut io, ZS, n_pages, zflags(zip_size)).unwrap();
        let mut index = zip_index();
        index.space = ZS;
        let root = block(waiting(&mut io, |io| {
            btr_create_index(io, DICT_CLUSTERED, ZS, &index)
        }))
        .unwrap();
        block(io.commit()).unwrap();
        index.page = root.unwrap();
        (io, index)
    }

    /// Makes the root a compressed leaf page (`page_create_zip`) holding
    /// the rows `keys`, whose BLOB column is stored externally with a zero
    /// reference (as an insert leaves it before
    /// `btr_store_big_rec_extern_fields`), inserted with the compressed
    /// page cursor (`page_cur_tuple_insert`), all logged.
    fn insert_rows<IO: BtrIo>(io: &mut IO, index: &IndexDef, keys: &[u32]) {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        block(io.latch_page(index.root_page_id(), PageLatch::X)).unwrap();
        let mut mp = block(io.page_mut(index.space, index.page)).unwrap();
        mp.redo_zip(|p, z, r| {
            let z = z.expect("a compressed space");
            let id = page_get_index_id(p);
            page_create_zip(p, z, index, 0, r).unwrap();
            page_set_index_id_zip(p, Some(&mut *z), id, r);
            let mut cur = page_get_infimum_rec(p);
            for key in keys {
                let mut entry = kv_tuple(
                    index,
                    key,
                    Some(&[0u8; BTR_EXTERN_FIELD_REF_SIZE]),
                );
                entry.fields[3].ext = true;
                let ins = page_cur_tuple_insert(
                    p,
                    Some(&mut *z),
                    &mut cur,
                    index,
                    &entry,
                    1,
                    r,
                )
                .unwrap()
                .expect("the row fits");
                cur = ins.rec;
            }
        });
        block(io.commit()).unwrap();
    }

    /// The origin of the record `key` on the root.
    fn rec_of<IO: BtrIo>(io: &mut IO, index: &IndexDef, key: u32) -> usize {
        let p = block(io.page(index.space, index.page)).unwrap();
        page_get_user_recs(p)
            .unwrap()
            .into_iter()
            .find(|&r| be32(p, r) == key)
            .expect("the record")
    }

    /// The root frame and image are consistent.
    fn check_root(io: &mut MemBtr, index: &IndexDef) {
        let frame = io.spaces.frame(index.space, index.page).unwrap().to_vec();
        let zip = io.spaces.zip(index.space, index.page).unwrap().clone();
        assert!(page_zip_validate(&zip, &frame), "root frame and image");
    }

    /// `btr_store_big_rec_extern_fields` of `value` for the record `key`
    /// of the root, in a mini-transaction of its own.
    fn store<IO: BtrIo>(
        io: &mut IO,
        index: &IndexDef,
        key: u32,
        value: &[u8],
    ) -> Result<(), DbErr> {
        let root = index.root_page_id();
        block(io.lock_index(index, true)).unwrap();
        block(io.latch_page(root, PageLatch::X)).unwrap();
        let rec = rec_of(io, index, key);
        let offsets = {
            let p = block(io.page(index.space, index.page)).unwrap();
            rec_get_offsets(p, rec, index, usize::MAX).unwrap()
        };
        let big = BigRec {
            n_fields: 1,
            fields: vec![BigRecField {
                field_no: 3,
                len: value.len(),
                data: value.to_vec(),
            }],
        };
        let r = block(btr_store_big_rec_extern_fields(
            io, index, root, rec, &offsets, &big,
        ));
        block(io.commit()).unwrap();
        r
    }

    /// The local part (the reference) of the BLOB of `key`.
    fn local<IO: BtrIo>(io: &mut IO, index: &IndexDef, key: u32) -> Vec<u8> {
        let rec = rec_of(io, index, key);
        let p = block(io.page(index.space, index.page)).unwrap();
        let offsets = rec_get_offsets(p, rec, index, usize::MAX).unwrap();
        let (start, len) = offsets.nth(3);
        p[rec + start..rec + start + len.unwrap()].to_vec()
    }

    /// The whole BLOB of `key`, through the record.
    fn read<IO: BtrIo>(io: &mut IO, index: &IndexDef, key: u32) -> Vec<u8> {
        let root = index.root_page_id();
        block(io.latch_page(root, PageLatch::S)).unwrap();
        let rec = rec_of(io, index, key);
        let offsets = {
            let p = block(io.page(index.space, index.page)).unwrap();
            rec_get_offsets(p, rec, index, usize::MAX).unwrap()
        };
        let v = block(btr_rec_copy_externally_stored_field(
            io, index, root, rec, &offsets, 3,
        ))
        .unwrap();
        block(io.commit()).unwrap();
        v
    }

    fn prefix<IO: BtrIo>(
        io: &mut IO,
        index: &IndexDef,
        key: u32,
        len: usize,
    ) -> Vec<u8> {
        let l = local(io, index, key);
        let v =
            block(btr_copy_externally_stored_field_prefix(io, index, len, &l))
                .unwrap();
        block(io.commit()).unwrap();
        v
    }

    /// Frees the BLOB of `key` (`btr_rec_free_externally_stored_fields`).
    fn free<IO: BtrIo>(io: &mut IO, index: &IndexDef, key: u32, rb: RbCtx) {
        let root = index.root_page_id();
        block(io.lock_index(index, true)).unwrap();
        block(io.latch_page(root, PageLatch::X)).unwrap();
        let rec = rec_of(io, index, key);
        let offsets = {
            let p = block(io.page(index.space, index.page)).unwrap();
            rec_get_offsets(p, rec, index, usize::MAX).unwrap()
        };
        block(btr_rec_free_externally_stored_fields(
            io, index, root, rec, &offsets, rb,
        ))
        .unwrap();
        block(io.commit()).unwrap();
    }

    /// The pages of the chain of `key`.
    fn chain<IO: BtrIo>(
        io: &mut IO,
        index: &IndexDef,
        key: u32,
    ) -> Vec<PageNo> {
        let l = local(io, index, key);
        let r = &l[l.len() - BTR_EXTERN_FIELD_REF_SIZE..];
        let mut out = vec![];
        let mut page_no = be32(r, BTR_EXTERN_PAGE_NO);
        while page_no != FILL_NULL {
            out.push(page_no);
            page_no = be32(
                block(io.page(index.space, page_no)).unwrap(),
                FIL_PAGE_NEXT,
            );
        }
        block(io.commit()).unwrap();
        out
    }

    /// The deflate stream of `v` as 1.0.6 writes it to pages of
    /// `zip_size` bytes: the payload of each page.
    fn expected_payloads(v: &[u8], zip_size: usize) -> Vec<Vec<u8>> {
        let mut s = zblob_deflate_stream();
        let mut out = vec![];
        loop {
            let mut buf = vec![0u8; zip_size - FIL_PAGE_DATA];
            let step = s.deflate(&v[s.total_in()..], &mut buf, Z_FINISH);
            out.push(buf);
            if step.status == Z_STREAM_END {
                return out;
            }
        }
    }

    /// The page layout of the chain of `key` for `v` (module docs of
    /// `btr0blob`), frame and image equal.
    fn check_chain(
        io: &mut MemBtr,
        index: &IndexDef,
        key: u32,
        v: &[u8],
        zip_size: usize,
    ) -> Vec<PageNo> {
        let pages = chain(io, index, key);
        let payloads = expected_payloads(v, zip_size);
        assert_eq!(pages.len(), payloads.len(), "{} bytes", v.len());
        let l = local(io, index, key);
        let r = &l[l.len() - BTR_EXTERN_FIELD_REF_SIZE..];
        assert_eq!(be32(r, BTR_EXTERN_SPACE_ID), ZS);
        assert_eq!(be32(r, BTR_EXTERN_OFFSET), FIL_PAGE_NEXT as u32);
        assert_eq!(be32(r, BTR_EXTERN_LEN), 0);
        assert_eq!(be32(r, BTR_EXTERN_LEN + 4) as usize, v.len());
        for (i, &n) in pages.iter().enumerate() {
            let f = io.spaces.frame(ZS, n).unwrap().to_vec();
            let z = io.spaces.zip(ZS, n).unwrap().data.clone();
            assert_eq!(&f[..zip_size], &z[..], "frame and image of {n}");
            assert!(
                f[zip_size..].iter().all(|&b| b == 0)
                    || zip_size == UNIV_PAGE_SIZE
            );
            let ty = if i == 0 {
                FIL_PAGE_TYPE_ZBLOB
            } else {
                FIL_PAGE_TYPE_ZBLOB2
            };
            assert_eq!(be16(&z, FIL_PAGE_TYPE), ty);
            assert_eq!(be32(&z, FIL_PAGE_OFFSET), n);
            assert_eq!(be32(&z, FIL_PAGE_SPACE_ID), ZS);
            assert_eq!(be32(&z, FIL_PAGE_PREV), FILL_NULL);
            let next = pages.get(i + 1).copied().unwrap_or(FILL_NULL);
            assert_eq!(be32(&z, FIL_PAGE_NEXT), next);
            assert_eq!(be32(&z, FIL_PAGE_FILE_FLUSH_LSN), ZS);
            assert_eq!(be32(&z, FIL_PAGE_FILE_FLUSH_LSN + 4), index.page);
            assert_eq!(&z[FIL_PAGE_DATA..], &payloads[i][..], "payload {i}");
        }
        pages
    }

    fn leaf_pages(io: &mut MemBtr, index: &IndexDef) -> usize {
        block(btr_get_size(io, index, true)).unwrap()
    }

    /// The length of the deflate stream of `v`.
    fn deflated_len(v: &[u8]) -> usize {
        let mut s = zblob_deflate_stream();
        let mut buf = vec![0u8; v.len() + v.len() / 100 + 1024];
        let step = s.deflate(v, &mut buf, Z_FINISH);
        assert_eq!(step.status, Z_STREAM_END);
        step.produced
    }

    /// Lengths of incompressible data whose stream fills exactly `k`
    /// pages (or the nearest ones on either side).
    fn boundary_lengths(zip_size: usize, k: usize, seed: u32) -> Vec<usize> {
        let cap = k * (zip_size - FIL_PAGE_DATA);
        let mut lo = 1;
        let mut hi = cap + 64;
        // The first length whose stream is at least `cap` bytes.
        while lo < hi {
            let mid = (lo + hi) / 2;
            if deflated_len(&data(seed, mid, 1)) < cap {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        vec![lo - 1, lo, lo + 1]
    }

    /// Stores, reads (whole and prefixes) and frees BLOBs of many sizes on
    /// every compressed page size; the pages are laid out as 1.0.6 lays
    /// them out and all return to the segment.
    #[rstest]
    fn store_read_free(
        #[values(1024, 2048, 4096, 8192, 16384)] zip_size: usize,
    ) {
        let n_pages = (3 * 1024 * 1024 / zip_size + 200) as u32;
        let (mut io, index) = zip_tree(zip_size, n_pages);
        let mut values: Vec<Vec<u8>> = vec![
            data(1, 1, 1),
            data(2, 2, 0),
            data(3, 100, 0),
            data(4, 5000, 1),
            data(5, 70_000, 0),
            data(6, 200_000, 1),
        ];
        for k in [1, 2] {
            for len in boundary_lengths(zip_size, k, 40 + k as u32) {
                values.push(data(40 + k as u32, len, 1));
            }
        }
        // A multi-megabyte BLOB.
        values.push(data(9, 1_100_000, 1));
        values.push(data(10, 2_000_000, 0));
        let keys: Vec<u32> = (0..values.len() as u32).collect();
        insert_rows(&mut io, &index, &keys);
        check_root(&mut io, &index);
        let base = leaf_pages(&mut io, &index);
        let verified = redo_verified_pages();
        let mut used = 0;
        for (k, v) in values.iter().enumerate() {
            store(&mut io, &index, k as u32, v).unwrap();
            check_root(&mut io, &index);
            used += check_chain(&mut io, &index, k as u32, v, zip_size).len();
            assert_eq!(leaf_pages(&mut io, &index), base + used);
        }
        assert!(redo_verified_pages() > verified, "the redo self-check ran");
        for (k, v) in values.iter().enumerate() {
            assert!(read(&mut io, &index, k as u32) == *v, "BLOB {k}");
            for len in [1, 7, 1000, v.len() / 2, v.len(), v.len() + 10] {
                let want = &v[..len.min(v.len())];
                assert!(
                    prefix(&mut io, &index, k as u32, len) == want,
                    "prefix {len} of {k}"
                );
            }
        }
        fsp_validate(&mut io, ZS).unwrap();
        for k in 0..values.len() {
            free(&mut io, &index, k as u32, RbCtx::None);
            check_root(&mut io, &index);
            let l = local(&mut io, &index, k as u32);
            let r = &l[l.len() - BTR_EXTERN_FIELD_REF_SIZE..];
            assert_eq!(be32(r, BTR_EXTERN_PAGE_NO), FILL_NULL);
            assert_eq!(be32(r, BTR_EXTERN_LEN + 4), 0);
            // A half-deleted BLOB reads as empty.
            assert!(prefix(&mut io, &index, k as u32, 10).is_empty());
        }
        assert_eq!(leaf_pages(&mut io, &index), base);
        fsp_validate(&mut io, ZS).unwrap();
    }

    /// The read of a value with some 300 pages, all in memory, lets the
    /// other tasks of the thread run, too.
    #[test]
    fn a_long_read_gives_way_to_other_tasks() {
        let (mut io, index) = zip_tree(1024, 1000);
        insert_rows(&mut io, &index, &[1]);
        let v = data(1, 300_000, 1);
        store(&mut io, &index, 1, &v).unwrap();
        let l = local(&mut io, &index, 1);
        let read = block(async {
            // From here on, this task has all its steps left.
            tokio::task::yield_now().await;
            let other = tokio::spawn(async {});
            let read = btr_copy_externally_stored_field_prefix(
                &mut io,
                &index,
                v.len(),
                &l,
            )
            .await
            .unwrap();
            assert!(other.is_finished(), "the read doesn't give way");
            read
        });
        assert!(read == v);
    }

    /// `dtuple_convert_big_rec` on compressed pages moves columns out
    /// sooner: the record must fit an empty compressed leaf page.
    #[test]
    fn convert_big_rec_on_compressed_pages() {
        let index = zip_index();
        for (zip_size, len, moved) in [
            (0, 1000, false),
            (1024, 1000, true),
            (16384, 1000, false),
            (16384, 9000, true),
        ] {
            let mut t = kv_tuple(&index, 1, Some(&data(1, len, 1)));
            let mut n_ext = 0;
            let big = dtuple_convert_big_rec_zip(
                &index, &mut t, &mut n_ext, zip_size,
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                big.fields.len(),
                usize::from(moved),
                "{zip_size} {len}"
            );
            if moved {
                assert_eq!(big.fields[0].len, len);
                assert_eq!(t.fields[3].len, BTR_EXTERN_FIELD_REF_SIZE);
                assert!(t.fields[3].ext && n_ext == 1);
            }
        }
    }

    /// The boundary lengths straddle a page: one more page for the byte
    /// that does not fit.
    #[test]
    fn boundary_lengths_straddle_pages() {
        for zip_size in ZIP_SIZES {
            for k in [1, 2] {
                let l = boundary_lengths(zip_size, k, 7);
                let n =
                    |len| expected_payloads(&data(7, len, 1), zip_size).len();
                assert!(n(l[0]) == k && n(l[2]) == k + 1, "{zip_size} {k}");
            }
        }
    }

    /// Several BLOBs on one record page (several records, each with its
    /// BLOB pointer in the compressed page's BLOB pointer area), stored,
    /// overwritten and freed in turn.
    #[rstest]
    fn several_records(#[values(1024, 4096, 16384)] zip_size: usize) {
        let (mut io, index) = zip_tree(zip_size, 600);
        let keys = [5, 1, 9, 3];
        insert_rows(&mut io, &index, &keys);
        for &k in &keys {
            store(&mut io, &index, k, &data(k, 3000 * k as usize, 1)).unwrap();
            check_root(&mut io, &index);
        }
        for &k in &keys {
            assert_eq!(
                read(&mut io, &index, k),
                data(k, 3000 * k as usize, 1)
            );
        }
        // Free one in the middle; the others stay readable.
        free(&mut io, &index, 9, RbCtx::None);
        check_root(&mut io, &index);
        for k in [5, 1, 3] {
            assert_eq!(
                read(&mut io, &index, k),
                data(k, 3000 * k as usize, 1)
            );
        }
        // A new BLOB for the freed one (as an update would store it).
        store(&mut io, &index, 9, &data(99, 12_345, 0)).unwrap();
        assert_eq!(read(&mut io, &index, 9), data(99, 12_345, 0));
        check_root(&mut io, &index);
        fsp_validate(&mut io, ZS).unwrap();
    }

    /// The owner and inherited flags on a compressed page: written with
    /// `page_zip_write_blob_ptr`; a record that does not own its BLOB, or a
    /// rollback of an inherited one, frees nothing.
    #[test]
    fn ownership_on_compressed_page() {
        let (mut io, index) = zip_tree(2048, 300);
        insert_rows(&mut io, &index, &[1]);
        let v = data(1, 30_000, 1);
        store(&mut io, &index, 1, &v).unwrap();
        let base = leaf_pages(&mut io, &index);
        let root = index.root_page_id();
        let set = |io: &mut MemBtr, own: bool| {
            block(io.lock_index(&index, true)).unwrap();
            block(io.latch_page(root, PageLatch::X)).unwrap();
            let rec = rec_of(io, &index, 1);
            let offsets = {
                let p = block(io.page(ZS, index.page)).unwrap();
                rec_get_offsets(p, rec, &index, usize::MAX).unwrap()
            };
            let mut mp = block(io.page_mut(ZS, index.page)).unwrap();
            if own {
                btr_cur_unmark_extern_fields(&mut mp, &index, rec, &offsets)
            } else {
                btr_cur_mark_extern_inherited_fields(
                    &mut mp, &index, rec, &offsets, None,
                )
            }
            .unwrap();
            block(io.commit()).unwrap();
            check_root(io, &index);
        };
        set(&mut io, false);
        let l = local(&mut io, &index, 1);
        assert_ne!(l[BTR_EXTERN_LEN] & BTR_EXTERN_OWNER_FLAG, 0);
        free(&mut io, &index, 1, RbCtx::None);
        assert_eq!(leaf_pages(&mut io, &index), base, "not the owner");
        assert_eq!(read(&mut io, &index, 1), v);
        set(&mut io, true);
        let l = local(&mut io, &index, 1);
        assert_eq!(l[BTR_EXTERN_LEN] & BTR_EXTERN_OWNER_FLAG, 0);
        // Inherited: a rollback keeps it.
        {
            block(io.latch_page(root, PageLatch::X)).unwrap();
            let rec = rec_of(&mut io, &index, 1);
            let offsets = {
                let p = block(io.page(ZS, index.page)).unwrap();
                rec_get_offsets(p, rec, &index, usize::MAX).unwrap()
            };
            let fref = btr_rec_field_ref_offset(rec, &offsets, 3).unwrap();
            let mut mp = block(io.page_mut(ZS, index.page)).unwrap();
            mp.redo_zip(|page, zip, redo| {
                page[fref + BTR_EXTERN_LEN] |= BTR_EXTERN_INHERITED_FLAG;
                crate::page::page0zip::page_zip_write_blob_ptr(
                    zip.unwrap(),
                    page,
                    rec,
                    &index,
                    &offsets,
                    3,
                    Some(redo),
                );
            });
            block(io.commit()).unwrap();
        }
        free(&mut io, &index, 1, RbCtx::Normal);
        assert_eq!(leaf_pages(&mut io, &index), base);
        free(&mut io, &index, 1, RbCtx::None);
        assert!(leaf_pages(&mut io, &index) < base);
        check_root(&mut io, &index);
        fsp_validate(&mut io, ZS).unwrap();
    }

    /// Reads of damaged chains end early, as in 1.0.6 (a message, fewer
    /// bytes); the whole-column read reports the corruption.
    #[test]
    fn damaged_chains() {
        let zip_size = 1024;
        let (mut io, index) = zip_tree(zip_size, 300);
        insert_rows(&mut io, &index, &[1, 2]);
        let v = data(1, 20_000, 1);
        store(&mut io, &index, 1, &v).unwrap();
        store(&mut io, &index, 2, &v).unwrap();
        let p1 = chain(&mut io, &index, 1);
        let p2 = chain(&mut io, &index, 2);
        // A wrong type on the third page of the first chain.
        io.spaces.frame_mut_unlogged(ZS, p1[2]).unwrap()[FIL_PAGE_TYPE + 1] =
            FIL_PAGE_TYPE_ZBLOB as u8;
        let got = prefix(&mut io, &index, 1, v.len());
        let per_page = zip_size - FIL_PAGE_DATA;
        assert!(got.len() < v.len() && got.len() >= per_page);
        assert_eq!(got, v[..got.len()]);
        let l = local(&mut io, &index, 1);
        assert_eq!(
            block(btr_copy_externally_stored_field(&mut io, &index, &l)),
            Err(DbErr::Corruption)
        );
        block(io.commit()).unwrap();
        // Garbage in the stream of the second chain: inflate reports it
        // (at the latest when the checksum at the end does not match) and,
        // as in 1.0.6, what was inflated is returned.
        io.spaces.frame_mut_unlogged(ZS, p2[1]).unwrap()[FIL_PAGE_DATA..]
            .fill(0xff);
        let got = prefix(&mut io, &index, 2, v.len());
        assert!(got.len() <= v.len() && got != v);
        // A stream that does not start with a zlib header yields nothing.
        io.spaces.frame_mut_unlogged(ZS, p2[0]).unwrap()[FIL_PAGE_DATA] = 0xff;
        assert!(prefix(&mut io, &index, 2, v.len()).is_empty());
        // Freeing a chain with a page that is no compressed BLOB page is
        // an error (1.0.6: ut_error) after the pages before it are freed.
        io.spaces.frame_mut_unlogged(ZS, p1[2]).unwrap()
            [FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]
            .copy_from_slice(&17855u16.to_be_bytes());
        block(io.lock_index(&index, true)).unwrap();
        block(io.latch_page(index.root_page_id(), PageLatch::X)).unwrap();
        let rec = rec_of(&mut io, &index, 1);
        let offsets = {
            let p = block(io.page(ZS, index.page)).unwrap();
            rec_get_offsets(p, rec, &index, usize::MAX).unwrap()
        };
        let r = block(btr_rec_free_externally_stored_fields(
            &mut io,
            &index,
            index.root_page_id(),
            rec,
            &offsets,
            RbCtx::None,
        ));
        assert_eq!(r, Err(DbErr::Corruption));
        block(io.commit()).unwrap();
    }

    /// The redo records of the BLOB pages, replayed from zero pages,
    /// reproduce them (frame and image), and are the records 1.0.6
    /// writes: `MLOG_2BYTES` type, `MLOG_4BYTES` next, prev and back
    /// pointer, `MLOG_WRITE_STRING` from `FIL_PAGE_FILE_FLUSH_LSN` to the
    /// end of the page; the previous page's next pointer `MLOG_4BYTES`.
    #[rstest]
    fn redo_replays_blob_pages(#[values(1024, 8192, 16384)] zip_size: usize) {
        let (mut io, index) = zip_tree(zip_size, 400);
        insert_rows(&mut io, &index, &[1]);
        io.spaces.committed.clear();
        let v = data(3, 40_000, 1);
        store(&mut io, &index, 1, &v).unwrap();
        let pages = chain(&mut io, &index, 1);
        assert!(pages.len() > 1);
        let groups = std::mem::take(&mut io.spaces.committed);
        let mut recs = vec![];
        for g in &groups {
            let mut pos = 0;
            while pos < g.len() {
                let (r, n) = recv_parse_log_rec(&g[pos..]).unwrap();
                pos += n;
                recs.push(r);
            }
        }
        for (i, &n) in pages.iter().enumerate() {
            let mine: Vec<_> = recs
                .iter()
                .filter(|r| r.space == ZS && r.page_no == n)
                .collect();
            let types: Vec<MlogType> = mine.iter().map(|r| r.ty).collect();
            let mut want = vec![
                MlogType::MLogInitFilePage,
                MlogType::MLog2Bytes,
                MlogType::MLog4Bytes,
                MlogType::MLog4Bytes,
                MlogType::MLog4Bytes,
                MlogType::MLog4Bytes,
                MlogType::MLogWriteString,
            ];
            if i + 1 < pages.len() {
                want.push(MlogType::MLog4Bytes);
            }
            // Allocation may log more (descriptor pages are other pages).
            assert_eq!(types, want, "page {i}");
            let mut img = vec![0u8; UNIV_PAGE_SIZE];
            for r in mine {
                recv_apply_log_rec_body_zip(r, &mut img, zip_size).unwrap();
            }
            let z = io.spaces.zip(ZS, n).unwrap().data.clone();
            assert_eq!(&img[..zip_size], &z[..], "page {i} from redo");
            assert_eq!(&img[..], io.spaces.frame(ZS, n).unwrap());
        }
    }

    /// The same BLOB on the buffer pool: stored, read and freed through
    /// `Mtr`, written to disk as compressed images, and read again from
    /// disk after the pages are evicted.
    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn on_the_buffer_pool(#[values(1024, 4096, 16384)] zip_size: usize) {
        use crate::{
            buf::{
                buf0zip::{
                    buf_flush_init_for_writing_zip, buf_page_is_corrupted_zip,
                },
                pool::{
                    BufPoolConfig, BufferPool, HashPool, ShutdownFlush,
                    tests::conformance::Env,
                },
            },
            fil::fil0types::FilType,
            fsp::fsp0io::SysAutoExtend,
            innodb::innodb0types::Lsn,
            mtr::{
                mtr0mtr::{Mtr, MtrEnv},
                mtr0mtr_tests::Recorder,
            },
            os::os0file::{CreateMode, OsFile},
        };
        const N: u32 = 256;
        let env = Env::new();
        let path = env.dir.path().join("zb.ibd");
        let f =
            OsFile::create(path.to_str().unwrap(), CreateMode::OsFileCreate)
                .unwrap();
        for n in 0..N {
            let mut p = vec![0u8; zip_size];
            buf_flush_init_for_writing_zip(&mut p, 0, true);
            f.write_all_at(&p, u64::from(n) * zip_size as u64).unwrap();
        }
        assert!(env.fil.space_create(
            "zb",
            ZS,
            zflags(zip_size) as usize,
            FilType::FilTablespace
        ));
        assert!(env.fil.node_create(
            path.to_str().unwrap(),
            N as usize,
            ZS,
            false
        ));
        let pool = HashPool::new(
            BufPoolConfig::with_frames(N as usize + 64),
            env.deps(),
        )
        .unwrap();
        pool.space_added(ZS, N).unwrap();
        let log = Recorder::new(&env);
        let menv = MtrEnv::new(
            env.fil.clone(),
            Some(SysAutoExtend::default_for(256)),
            None,
        );
        let mtr = || Mtr::with_env(&pool, &log, &menv);
        let mut index = zip_index();
        {
            let mut m = mtr();
            waiting(&mut m, |io| fsp_header_init(io, ZS, N, zflags(zip_size)))
                .await
                .unwrap();
            m.commit().await.unwrap();
            index.space = ZS;
            index.page = waiting(&mut m, |io| {
                btr_create_index(io, DICT_CLUSTERED, ZS, &index)
            })
            .await
            .unwrap()
            .unwrap();
            m.commit().await.unwrap();
        }
        // The helpers block_on a runtime of their own; run them on a
        // blocking thread.
        let v = data(77, 90_000, 1);
        let w = data(78, 5000, 0);
        let index2 = index.clone();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut m = mtr();
                insert_rows(&mut m, &index2, &[1, 2]);
                store(&mut m, &index2, 1, &v).unwrap();
                store(&mut m, &index2, 2, &w).unwrap();
                assert_eq!(read(&mut m, &index2, 1), v);
                assert_eq!(prefix(&mut m, &index2, 2, 100), w[..100]);
            })
            .join()
            .unwrap();
        });
        // Flush, evict and read again from the files.
        pool.flush_list_up_to(Lsn::MAX, usize::MAX).await.unwrap();
        let mut zblob_pages = 0;
        for n in 0..N {
            let img = env.fil.read(ZS, n, 0, zip_size).await.unwrap();
            assert!(!buf_page_is_corrupted_zip(&img, true), "page {n}");
            let ty = be16(&img, FIL_PAGE_TYPE);
            if ty == FIL_PAGE_TYPE_ZBLOB || ty == FIL_PAGE_TYPE_ZBLOB2 {
                zblob_pages += 1;
                // The back pointer is not written to disk.
                assert_eq!(
                    &img[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8],
                    &[0; 8]
                );
                assert_eq!(be32(&img, FIL_PAGE_OFFSET), n);
            }
        }
        let want_pages = expected_payloads(&v, zip_size).len()
            + expected_payloads(&w, zip_size).len();
        assert_eq!(zblob_pages, want_pages);
        pool.drop_space(ZS).await.unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut m = mtr();
                assert_eq!(read(&mut m, &index, 1), v);
                assert_eq!(read(&mut m, &index, 2), w);
                let base = block(btr_get_size(&mut m, &index, true)).unwrap();
                block(m.commit()).unwrap();
                free(&mut m, &index, 1, RbCtx::None);
                let after = block(btr_get_size(&mut m, &index, true)).unwrap();
                block(m.commit()).unwrap();
                assert_eq!(
                    base - after,
                    expected_payloads(&v, zip_size).len()
                );
                assert_eq!(read(&mut m, &index, 2), w);
                fsp_validate(&mut m, ZS).unwrap();
            })
            .join()
            .unwrap();
        });
        pool.shutdown(ShutdownFlush::Normal).await.unwrap();
    }
}
