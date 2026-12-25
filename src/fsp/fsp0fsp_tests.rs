#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use crate::tests::test0utils::block;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use crate::{
        fil::fil0types::{
            FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID, FIL_PAGE_TYPE, FILL_NULL,
        },
        fsp::{
            fsp0fsp::*,
            fsp0io::{FspIo, MemSpaces, SysAutoExtend},
            fsp0sys::{IBUF_HEADER, ibuf_tree_create},
            fsp0types::{AllocType, Direction},
        },
        fut::fut0lst::{FilAddr, flst_collect},
        innodb::innodb0types::{PageNo, SpaceId},
        page::page0types::{Unlogged, be},
    };

    const S: SpaceId = 5;

    /// A single-table space as `fil_create_new_single_table_tablespace`
    /// leaves it: 4 pages, header initialized.
    fn ibd(size: u32) -> MemSpaces {
        let mut m = MemSpaces::new();
        m.create_space(S, size);
        block(fsp_header_init(&mut m, S, size, 0)).unwrap();
        m
    }

    /// A system space of `size` pages with the ibuf tree, as
    /// `block(fsp_header_init(0, ..))` leaves it.
    fn sys(size: u32) -> MemSpaces {
        let mut m = MemSpaces::new();
        m.create_space(0, size);
        m.set_sys_autoextend(Some(SysAutoExtend::default_for(size)));
        block(fsp_header_init(&mut m, 0, size, 0)).unwrap();
        block(ibuf_tree_create(&mut m)).unwrap();
        m
    }

    fn hdr(m: &mut MemSpaces, space: SpaceId) -> (u32, u32, u32, u64) {
        let h =
            FspHeader::new_checked(block(m.page(space, 0)).unwrap()).unwrap();
        (h.size(), h.free_limit(), h.frag_n_used(), h.seg_id())
    }

    fn list_pages(
        m: &mut MemSpaces,
        space: SpaceId,
        base: FilAddr,
    ) -> Vec<PageNo> {
        block(flst_collect(m, space, base))
            .unwrap()
            .into_iter()
            .map(|a| XdesRef::from_node(a).unwrap().first_page())
            .collect()
    }

    fn validate(m: &mut MemSpaces, space: SpaceId) {
        if let Err(e) = block(fsp_validate(m, space)) {
            panic!("fsp_validate: {e:?}");
        }
    }

    /// Creates a segment whose header lives on a new page of its own.
    fn new_seg(m: &mut MemSpaces, space: SpaceId) -> FsegHeaderRef {
        let page_no = block(fseg_create(m, space, 0, 100)).unwrap().unwrap();
        FsegHeaderRef { page_no, off: 100 }
    }

    // ---- layout (ON_DISK.md section 3) --------------------------------

    #[test]
    fn layout_constants_match_1_0_6() {
        assert_eq!(FSP_HEADER_OFFSET, 38);
        assert_eq!(FSP_FREE, 24);
        assert_eq!(FSP_FREE_FRAG, 40);
        assert_eq!(FSP_FULL_FRAG, 56);
        assert_eq!(FSP_SEG_ID, 72);
        assert_eq!(FSP_SEG_INODES_FULL, 80);
        assert_eq!(FSP_SEG_INODES_FREE, 96);
        assert_eq!(FSP_HEADER_SIZE, 112);
        // The descriptor list node is at 8, after XDES_ID (was 0).
        assert_eq!(XDES_FLST_NODE, 8);
        assert_eq!(XDES_STATE, 20);
        assert_eq!(XDES_BITMAP, 24);
        assert_eq!(XDES_SIZE, 40);
        assert_eq!(XDES_ARR_OFFSET, 150);
        assert_eq!(FSEG_ARR_OFFSET, 50);
        assert_eq!(FSEG_MAGIC_N, 60);
        // The fragment array is at 64, after the magic number (was 50).
        assert_eq!(FSEG_FRAG_ARR, 64);
        assert_eq!(FSEG_INODE_SIZE, 192);
        assert_eq!(FSP_SEG_INODES_PER_PAGE, 85);
    }

    #[test]
    fn descriptor_page_arithmetic() {
        assert_eq!(xdes_calc_descriptor_page(0, 0), 0);
        assert_eq!(xdes_calc_descriptor_page(0, 16383), 0);
        assert_eq!(xdes_calc_descriptor_page(0, 16384), 16384);
        assert_eq!(xdes_calc_descriptor_index(0, 64), 1);
        assert_eq!(xdes_calc_descriptor_index(0, 16384 + 130), 2);
        // Compressed spaces: a descriptor page per zip_size pages.
        assert_eq!(xdes_calc_descriptor_page(1024, 1023), 0);
        assert_eq!(xdes_calc_descriptor_page(1024, 1024), 1024);
        assert_eq!(xdes_calc_descriptor_page(4096, 9000), 8192);
        assert_eq!(xdes_calc_descriptor_index(1024, 1024 + 130), 2);
        assert_eq!(xdes_calc_descriptor_index(2048, 2047), 31);
        assert_eq!(xdes_per_page(1024), 16);
        assert_eq!(xdes_per_page(0), XDES_PER_PAGE);
        assert_eq!(
            [0, 1024, 2048, 4096, 8192, 16384].map(fsp_seg_inodes_per_page),
            [85, 5, 10, 21, 42, 85]
        );
        let x =
            XdesRef { page_no: 16384, off: XDES_ARR_OFFSET + 3 * XDES_SIZE };
        assert_eq!(x.first_page(), 16384 + 192);
        assert_eq!(
            x.node(),
            FilAddr::new(16384, XDES_ARR_OFFSET + 3 * 40 + 8)
        );
        assert_eq!(XdesRef::from_node(x.node()).unwrap(), x);
        assert!(XdesRef::from_node(FilAddr::new(0, 151)).is_err());
    }

    #[test]
    fn xdes_bits_and_search() {
        let mut buf = [0u8; XDES_SIZE];
        let mut x = Xdes::new_checked(Unlogged(&mut buf[..])).unwrap();
        x.init();
        assert!(x.is_free());
        assert_eq!(x.state(), XDES_FREE);
        for p in [0, 5, 63] {
            x.set_bit(XDES_FREE_BIT, p, false);
        }
        assert_eq!(x.n_used(), 3);
        assert_eq!(x.find_bit(XDES_FREE_BIT, false, 6), Some(63));
        assert_eq!(x.find_bit(XDES_FREE_BIT, true, 63), Some(1));
        assert_eq!(x.find_bit_downward(XDES_FREE_BIT, false, 4), Some(0));
        assert_eq!(x.find_bit_downward(XDES_FREE_BIT, true, 0), Some(62));
        // Bit index 2*page + bit, LSB first: page 0 free bit is bit 0 of
        // byte 0, page 5 free bit is bit 2 of byte 1.
        assert_eq!(buf[XDES_BITMAP], 0xfe);
        assert_eq!(buf[XDES_BITMAP + 1], 0xfb);
        assert_eq!(buf[XDES_BITMAP + 15], 0xbf);
    }

    // ---- space header ---------------------------------------------------

    #[test]
    fn header_init_single_table_space_golden_bytes() {
        let mut m = ibd(4);
        validate(&mut m, S);
        let p = block(m.page(S, 0)).unwrap().to_vec();
        assert_eq!(be::u16_at(&p, FIL_PAGE_TYPE).unwrap(), 8);
        assert_eq!(be::u32_at(&p, FIL_PAGE_OFFSET).unwrap(), 0);
        assert_eq!(be::u32_at(&p, FIL_PAGE_SPACE_ID).unwrap(), S);
        #[rustfmt::skip]
        let expected_header: [u8; 112] = [
            0, 0, 0, 5,             // SPACE_ID
            0, 0, 0, 0,             // NOT_USED
            0, 0, 0, 4,             // SIZE
            0, 0, 0, 64,            // FREE_LIMIT
            0, 0, 0, 0,             // FLAGS
            0, 0, 0, 2,             // FRAG_N_USED: pages 0 and 1
            0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, // FREE
            0, 0, 0, 1, 0, 0, 0, 0, 0, 158, 0, 0, 0, 0, 0, 158,                     // FREE_FRAG
            0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, // FULL_FRAG
            0, 0, 0, 0, 0, 0, 0, 1, // SEG_ID = 1 as an 8-byte dulint
            0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, // INODES_FULL
            0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, // INODES_FREE
        ];
        assert_eq!(&p[38..150], &expected_header[..]);
        #[rustfmt::skip]
        let expected_xdes0: [u8; 40] = [
            0, 0, 0, 0, 0, 0, 0, 0,                         // XDES_ID
            0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, // node at 8
            0, 0, 0, 2,                                     // FREE_FRAG
            0xfa, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // pages 0, 1 used
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(&p[150..190], &expected_xdes0[..]);
        // Page 1 is the ibuf bitmap.
        let p1 = block(m.page(S, 1)).unwrap();
        assert_eq!(be::u16_at(p1, FIL_PAGE_TYPE).unwrap(), 5);
        assert_eq!(be::u32_at(p1, FIL_PAGE_OFFSET).unwrap(), 1);
        assert_eq!(be::u32_at(p1, FIL_PAGE_SPACE_ID).unwrap(), S);
    }

    #[test]
    fn header_init_fields_and_space_id() {
        let mut page = vec![0u8; 16384];
        fsp_header_init_fields(&mut page, 9, 0x21);
        be::set_u32(&mut page, FIL_PAGE_SPACE_ID, 9).unwrap();
        assert_eq!(fsp_header_get_space_id(&page), Some(9));
        assert_eq!(fsp_header_get_flags(&page), Some(0x21));
        be::set_u32(&mut page, FIL_PAGE_SPACE_ID, 8).unwrap();
        assert_eq!(fsp_header_get_space_id(&page), None);
    }

    #[test]
    fn system_space_header_init_and_ibuf_tree() {
        let mut m = sys(1024);
        validate(&mut m, 0);
        // Extent 0 to FREE_FRAG, extents 1..=4 to FREE (FSP_FREE_ADD).
        let (size, limit, frag, seg_id) = hdr(&mut m, 0);
        assert_eq!((size, limit, frag, seg_id), (1024, 320, 5, 2));
        assert_eq!(
            list_pages(&mut m, 0, FspList::Free.base()),
            vec![64, 128, 192, 256]
        );
        assert_eq!(list_pages(&mut m, 0, FspList::FreeFrag.base()), vec![0]);
        // Page 2 is the first inode page; inode 0 is the ibuf segment with
        // fragment pages 3 (header) and 4 (root).
        let ip = InodePage::new_checked(block(m.page(0, 2)).unwrap()).unwrap();
        let i = ip.inode(0).unwrap();
        assert_eq!(i.id(), 1);
        assert_eq!(i.magic(), FSEG_MAGIC_N_VALUE);
        assert_eq!(i.frag_pages(), vec![3, 4]);
        assert_eq!(ip.inode(1).unwrap().id(), 0);
        let p3 = block(m.page(0, 3)).unwrap();
        assert_eq!(be::u16_at(p3, FIL_PAGE_TYPE).unwrap(), 6);
        // fseg header on page 3: space 0, page 2, offset 50.
        assert_eq!(
            &p3[IBUF_HEADER..IBUF_HEADER + 10],
            &[0, 0, 0, 0, 0, 0, 0, 2, 0, 50]
        );
        let p4 = block(m.page(0, 4)).unwrap();
        assert_eq!(be::u16_at(p4, FIL_PAGE_TYPE).unwrap(), 17855);
        assert_eq!(be::u64_at(p4, 38 + 28).unwrap(), 0xFFFF_FFFF_0000_0000);
    }

    // ---- the inode page (old test_alloc_seg_inode_page bug) -------------

    #[test]
    fn inode_page_has_page_header_and_type() {
        let mut m = ibd(4);
        let seg = new_seg(&mut m, S);
        // The inode page (2) and the segment's first page (3).
        assert_eq!(seg.page_no, 3);
        let p2 = block(m.page(S, 2)).unwrap();
        assert_eq!(be::u32_at(p2, FIL_PAGE_OFFSET).unwrap(), 2);
        assert_eq!(be::u32_at(p2, FIL_PAGE_SPACE_ID).unwrap(), S);
        assert_eq!(be::u16_at(p2, FIL_PAGE_TYPE).unwrap(), 3);
        assert_eq!(be::u32_at(p2, 8).unwrap(), FILL_NULL, "FIL_PAGE_PREV");
        let p3 = block(m.page(S, 3)).unwrap();
        assert_eq!(be::u32_at(p3, FIL_PAGE_OFFSET).unwrap(), 3);
        assert_eq!(be::u16_at(p3, FIL_PAGE_TYPE).unwrap(), 6);
        // Pages 2 and 3 fit in the initial 4 pages.
        assert_eq!(hdr(&mut m, S).0, 4);
        assert_eq!(block(m.space_size(S)).unwrap(), 4);
        // On the INODES_FREE list, with null links.
        let ip = InodePage::new_checked(block(m.page(S, 2)).unwrap()).unwrap();
        assert!(ip.node().prev().is_null() && ip.node().next().is_null());
        let i = ip.inode(0).unwrap();
        let mut frag = [FILL_NULL; 32];
        frag[0] = 3;
        assert_eq!((0..32).map(|n| i.frag_page(n)).collect::<Vec<_>>(), frag);
        validate(&mut m, S);
    }

    #[test]
    fn inode_page_fills_up_and_a_second_one_is_allocated() {
        let mut m = sys(1024);
        // 84 more segments fill the first inode page (85 slots).
        for _ in 0..84 {
            block(fseg_create(&mut m, 0, 0, 100)).unwrap().unwrap();
        }
        let full =
            block(flst_collect(&mut m, 0, FspList::SegInodesFull.base()))
                .unwrap();
        assert_eq!(full, vec![FilAddr::new(2, 38)]);
        assert_eq!(
            block(flst_collect(&mut m, 0, FspList::SegInodesFree.base()))
                .unwrap(),
            vec![]
        );
        let seg = new_seg(&mut m, 0);
        let free =
            block(flst_collect(&mut m, 0, FspList::SegInodesFree.base()))
                .unwrap();
        assert_eq!(free.len(), 1);
        let hdr = block(fseg_header_at(&mut m, 0, seg)).unwrap();
        assert_eq!(hdr.page_no(), free[0].page_no);
        assert_eq!(hdr.offset() as usize, FSEG_ARR_OFFSET);
        validate(&mut m, 0);
        // Dropping it frees the second inode page again.
        block(fseg_free(&mut m, 0, seg)).unwrap();
        assert_eq!(
            block(flst_collect(&mut m, 0, FspList::SegInodesFree.base()))
                .unwrap(),
            vec![]
        );
        validate(&mut m, 0);
        // Freeing a slot of the full page moves it back to INODES_FREE.
        let any = FsegHeaderRef { page_no: 5, off: 100 };
        block(fseg_free(&mut m, 0, any)).unwrap();
        let free =
            block(flst_collect(&mut m, 0, FspList::SegInodesFree.base()))
                .unwrap();
        assert_eq!(free, vec![FilAddr::new(2, 38)]);
        let freed =
            InodePage::new_checked(block(m.page(0, 2)).unwrap()).unwrap();
        assert_eq!(freed.inode(1).unwrap().magic(), FSEG_MAGIC_N_FREED);
        validate(&mut m, 0);
    }

    // ---- extents --------------------------------------------------------

    #[test]
    fn alloc_free_extent_unlinks_hinted_middle_extent() {
        let mut m = sys(1024);
        let d = block(fsp_alloc_free_extent(&mut m, 0, 130)).unwrap().unwrap();
        assert_eq!(d.first_page(), 128);
        // FREE was 64, 128, 192, 256: the neighbours are relinked
        // (prev and next were swapped by the old code).
        assert_eq!(
            list_pages(&mut m, 0, FspList::Free.base()),
            vec![64, 192, 256]
        );
        let x64 =
            block(xdes_at(&mut m, 0, XdesRef { page_no: 0, off: 150 + 40 }))
                .unwrap();
        assert_eq!(x64.node().next(), FilAddr::new(0, 150 + 3 * 40 + 8));
        let x192 = block(xdes_at(
            &mut m,
            0,
            XdesRef { page_no: 0, off: 150 + 3 * 40 },
        ))
        .unwrap();
        assert_eq!(x192.node().prev(), FilAddr::new(0, 150 + 40 + 8));
        // Without a usable hint the first free extent is taken.
        let d = block(fsp_alloc_free_extent(&mut m, 0, 5)).unwrap().unwrap();
        assert_eq!(d.first_page(), 64);
    }

    #[test]
    fn fragment_pages_fill_extent_to_full_frag_and_back() {
        let mut m = sys(1024);
        let mut pages = vec![];
        for _ in 0..59 {
            pages.push(block(fsp_alloc_free_page(&mut m, 0, 0)).unwrap());
        }
        assert_eq!(pages, (5..64).collect::<Vec<_>>());
        validate(&mut m, 0);
        assert_eq!(list_pages(&mut m, 0, FspList::FullFrag.base()), vec![0]);
        assert_eq!(hdr(&mut m, 0).2, 0, "FRAG_N_USED counts FREE_FRAG only");
        // The next one opens a new FREE_FRAG extent.
        assert_eq!(block(fsp_alloc_free_page(&mut m, 0, 0)).unwrap(), 64);
        assert_eq!(list_pages(&mut m, 0, FspList::FreeFrag.base()), vec![64]);
        block(fsp_free_page(&mut m, 0, 30)).unwrap();
        assert_eq!(
            list_pages(&mut m, 0, FspList::FreeFrag.base()),
            vec![64, 0]
        );
        assert_eq!(hdr(&mut m, 0).2, 64);
        validate(&mut m, 0);
        // Freeing the last used page of a fragment extent frees the extent.
        block(fsp_free_page(&mut m, 0, 64)).unwrap();
        assert_eq!(
            list_pages(&mut m, 0, FspList::Free.base()),
            vec![128, 192, 256, 64]
        );
        validate(&mut m, 0);
        // A double free is tolerated, as in 1.0.6.
        block(fsp_free_page(&mut m, 0, 30)).unwrap();
        validate(&mut m, 0);
    }

    // ---- segments -------------------------------------------------------

    #[test]
    fn segment_uses_32_fragment_pages_then_extents() {
        let mut m = sys(1024);
        let seg = new_seg(&mut m, 0);
        assert_eq!(seg.page_no, 5);
        let mut prev = 0;
        let mut got = vec![];
        for _ in 0..(32 + 128 - 1) {
            let p = block(fseg_alloc_free_page(
                &mut m,
                0,
                seg,
                prev + 1,
                Direction::FspUp,
            ))
            .unwrap();
            got.push(p);
            prev = p;
        }
        // Fragment pages 6..=36 (31, plus the header page 5), then whole
        // extents 64.. and 128.., consecutive: the doublewrite pattern.
        assert_eq!(&got[..31], &(6..37).collect::<Vec<_>>()[..]);
        assert_eq!(&got[31..], &(64..192).collect::<Vec<_>>()[..]);
        let inode = block(fseg_inode_get(&mut m, 0, seg)).unwrap();
        assert_eq!(
            block(fseg_n_reserved_pages_low(&mut m, 0, inode)).unwrap(),
            (160, 160)
        );
        let i = block(inode_at(&mut m, 0, inode)).unwrap();
        assert_eq!(i.list(FsegList::Full).len(), 2);
        assert_eq!(i.not_full_n_used(), 0);
        let x = block(xdes_at(&mut m, 0, XdesRef { page_no: 0, off: 190 }))
            .unwrap();
        assert_eq!((x.state(), x.id()), (XDES_FSEG, 2));
        validate(&mut m, 0);
    }

    #[test]
    fn direction_down_takes_the_top_page_of_a_new_extent() {
        let mut m = sys(1024);
        let seg = new_seg(&mut m, 0);
        for _ in 0..31 {
            block(fseg_alloc_free_page(
                &mut m,
                0,
                seg,
                0,
                Direction::FspNoDir,
            ))
            .unwrap();
        }
        // 32 used, none free: case 3 takes a new extent, top page first.
        let p =
            block(fseg_alloc_free_page(&mut m, 0, seg, 0, Direction::FspDown))
                .unwrap();
        assert_eq!(p, 127);
        // Then the hinted page of that extent (case 1).
        let p = block(fseg_alloc_free_page(
            &mut m,
            0,
            seg,
            100,
            Direction::FspDown,
        ))
        .unwrap();
        assert_eq!(p, 100);
        // Without a direction, a page of the hinted own extent (case 4).
        let p = block(fseg_alloc_free_page(
            &mut m,
            0,
            seg,
            100,
            Direction::FspNoDir,
        ))
        .unwrap();
        assert_eq!(p, 101);
        validate(&mut m, 0);
    }

    #[test]
    fn big_segment_fills_its_free_list_ahead() {
        let mut m = sys(1024);
        m.set_sys_autoextend(Some(SysAutoExtend::default_for(1024)));
        let seg = new_seg(&mut m, 0);
        let mut prev = 0;
        for _ in 0..(32 + 64 * 40) {
            prev = block(fseg_alloc_free_page(
                &mut m,
                0,
                seg,
                prev + 1,
                Direction::FspUp,
            ))
            .unwrap();
            assert_ne!(prev, FILL_NULL);
        }
        // 1.0.6 calls fseg_fill_free_list only right after putting the new
        // extent on the segment free list, so the "free list not empty"
        // check always returns early: the list never holds more than the
        // extent being allocated from.
        let inode = block(fseg_inode_get(&mut m, 0, seg)).unwrap();
        let free = block(inode_at(&mut m, 0, inode))
            .unwrap()
            .list(FsegList::Free)
            .len();
        assert!(free <= 1);
        validate(&mut m, 0);
        // The space auto-extended in 8 MiB steps.
        let (size, ..) = hdr(&mut m, 0);
        assert_eq!(size % 512, 0);
        assert!(size > 1024);
    }

    #[test]
    fn free_page_of_extent_and_fragment() {
        let mut m = sys(1024);
        let seg = new_seg(&mut m, 0);
        let mut pages = vec![];
        for _ in 0..40 {
            pages.push(
                block(fseg_alloc_free_page(
                    &mut m,
                    0,
                    seg,
                    0,
                    Direction::FspUp,
                ))
                .unwrap(),
            );
        }
        let ext_page = *pages.last().unwrap();
        assert!(ext_page >= 64);
        block(fseg_free_page(&mut m, 0, seg, ext_page)).unwrap();
        block(fseg_free_page(&mut m, 0, seg, pages[3])).unwrap();
        validate(&mut m, 0);
        let inode = block(fseg_inode_get(&mut m, 0, seg)).unwrap();
        assert!(
            !block(inode_at(&mut m, 0, inode))
                .unwrap()
                .frag_pages()
                .contains(&pages[3])
        );
        // Freeing a free page is corruption.
        assert!(block(fseg_free_page(&mut m, 0, seg, ext_page)).is_err());
    }

    #[test]
    fn free_step_drops_the_segment_incrementally() {
        let mut m = sys(1024);
        let seg = new_seg(&mut m, 0);
        for _ in 0..200 {
            block(fseg_alloc_free_page(&mut m, 0, seg, 0, Direction::FspUp))
                .unwrap();
        }
        assert_eq!(
            block(fseg_n_reserved_pages(&mut m, 0, seg)).unwrap(),
            (32 + 4 * 64, 201)
        );
        let mut steps = 0;
        while !block(fseg_free_step(&mut m, 0, seg)).unwrap() {
            steps += 1;
            validate(&mut m, 0);
        }
        // 201 pages: 32 fragment pages and 169 in 3 extents, plus a 4th
        // extent taken ahead once fewer than 1/8 of the reserved pages were
        // free (case 3). One step per extent, then one per fragment page;
        // the last step frees the last fragment page and the inode.
        assert_eq!(steps, 4 + 31);
        validate(&mut m, 0);
        // Everything but the fixed pages 0..=4 is free again.
        let (_, _, frag, _) = hdr(&mut m, 0);
        assert_eq!(frag, 5);
        assert_eq!(
            InodePage::new_checked(block(m.page(0, 2)).unwrap())
                .unwrap()
                .inode(1)
                .unwrap()
                .id(),
            0
        );
    }

    #[test]
    fn free_step_not_header_keeps_the_header_page() {
        let mut m = sys(1024);
        let seg = new_seg(&mut m, 0);
        for _ in 0..70 {
            block(fseg_alloc_free_page(&mut m, 0, seg, 0, Direction::FspUp))
                .unwrap();
        }
        while !block(fseg_free_step_not_header(&mut m, 0, seg)).unwrap() {}
        let inode = block(fseg_inode_get(&mut m, 0, seg)).unwrap();
        assert_eq!(
            block(inode_at(&mut m, 0, inode)).unwrap().frag_pages(),
            vec![seg.page_no]
        );
        assert_eq!(
            block(fseg_n_reserved_pages(&mut m, 0, seg)).unwrap(),
            (1, 1)
        );
        validate(&mut m, 0);
    }

    // ---- extension and reservation --------------------------------------

    #[test]
    fn single_table_space_grows_like_1_0_6() {
        let mut m = ibd(4);
        let seg = new_seg(&mut m, S);
        // While the space is < 32 pages, each reservation makes room for
        // 2 more pages (fsp_reserve_free_pages): pages 4..=23 need 25.
        for _ in 0..20 {
            block(fseg_alloc_free_page(&mut m, S, seg, 0, Direction::FspUp))
                .unwrap();
        }
        assert_eq!(hdr(&mut m, S).0, 25);
        // Past 32 pages the reservation extends to 64, then by one extent.
        for _ in 0..80 {
            assert_ne!(
                block(fseg_alloc_free_page(
                    &mut m,
                    S,
                    seg,
                    0,
                    Direction::FspUp
                ))
                .unwrap(),
                FILL_NULL
            );
        }
        let (size, limit, ..) = hdr(&mut m, S);
        assert_eq!(size % 64, 0);
        assert!(limit <= size);
        validate(&mut m, S);
    }

    #[test]
    fn reserve_free_extents_counts_margins() {
        let mut m = MemSpaces::new();
        m.create_space(0, 1024);
        block(fsp_header_init(&mut m, 0, 1024, 0)).unwrap();
        // 4 free extents + (1024 - 320)/64 - 1 = 10 above the limit = 14.
        assert_eq!(
            block(fsp_get_available_space_in_free_extents(&mut m, 0)).unwrap(),
            12 * 1024
        );
        assert_eq!(
            block(fsp_reserve_free_extents(&mut m, 0, 2, AllocType::Normal))
                .unwrap(),
            (true, 2)
        );
        assert_eq!(m.n_reserved_extents(0), 2);
        // 14 free; FSP_NORMAL keeps 2 back: 12 more do not fit.
        assert!(
            !block(fsp_reserve_free_extents(&mut m, 0, 12, AllocType::Normal))
                .unwrap()
                .0
        );
        assert!(
            block(fsp_reserve_free_extents(&mut m, 0, 11, AllocType::Undo))
                .unwrap()
                .0
        );
        assert!(
            block(fsp_reserve_free_extents(&mut m, 0, 1, AllocType::Cleaning))
                .unwrap()
                .0
        );
        assert!(
            !block(fsp_reserve_free_extents(
                &mut m,
                0,
                1,
                AllocType::Cleaning
            ))
            .unwrap()
            .0
        );
        m.release_free_extents(0, 14);
        assert_eq!(m.n_reserved_extents(0), 0);
        // With auto-extend a failing reservation extends by 8 MiB.
        m.set_sys_autoextend(Some(SysAutoExtend::default_for(1024)));
        assert_eq!(
            block(fsp_reserve_free_extents(&mut m, 0, 20, AllocType::Normal))
                .unwrap(),
            (true, 20)
        );
        // 1536 pages give 22 free extents, not > 2 + 20; 2048 give 30.
        assert_eq!(hdr(&mut m, 0).0, 2048);
        assert_eq!(m.sys_autoextend().unwrap().last_file_size, 2048);
    }

    #[test]
    fn autoextend_respects_max_size() {
        let mut m = MemSpaces::new();
        m.create_space(0, 1024);
        m.set_sys_autoextend(Some(SysAutoExtend {
            increment: 512,
            last_file_size_max: 1024 + 128,
            last_file_size: 1024,
        }));
        block(fsp_header_init(&mut m, 0, 1024, 0)).unwrap();
        assert_eq!(
            block(fsp_try_extend_data_file(&mut m, 0)).unwrap(),
            (true, 128)
        );
        assert_eq!(
            block(fsp_try_extend_data_file(&mut m, 0)).unwrap(),
            (true, 0)
        );
    }

    #[test]
    fn out_of_space_returns_fil_null() {
        let mut m = ibd(4);
        m.set_max_size(S, Some(6));
        let seg = new_seg(&mut m, S);
        assert_ne!(
            block(fseg_alloc_free_page(&mut m, S, seg, 0, Direction::FspUp))
                .unwrap(),
            FILL_NULL
        );
        assert_eq!(
            block(fseg_alloc_free_page(&mut m, S, seg, 0, Direction::FspUp))
                .unwrap(),
            FILL_NULL
        );
        validate(&mut m, S);
        // Without auto-extend, the system space is full at its size.
        let mut m = MemSpaces::new();
        m.create_space(0, 64);
        block(fsp_header_init(&mut m, 0, 64, 0)).unwrap();
        let mut n = 0;
        while block(fsp_alloc_free_page(&mut m, 0, 0)).unwrap() != FILL_NULL {
            n += 1;
        }
        assert_eq!(n, 62);
        validate(&mut m, 0);
    }

    /// If the file can't grow, a free page before the hint is found, too.
    #[test]
    fn a_free_page_before_the_hint() {
        let mut m = ibd(8);
        m.set_max_size(S, Some(8));
        let mut pages = Vec::new();
        loop {
            match block(fsp_alloc_free_page(&mut m, S, 0)).unwrap() {
                FILL_NULL => break,
                p => pages.push(p),
            }
        }
        assert_eq!(pages.last(), Some(&7));
        block(fsp_free_page(&mut m, S, pages[0])).unwrap();
        assert_eq!(
            block(fsp_alloc_free_page(&mut m, S, 7)).unwrap(),
            pages[0]
        );
        assert_eq!(
            block(fsp_alloc_free_page(&mut m, S, 7)).unwrap(),
            FILL_NULL
        );
        validate(&mut m, S);
    }

    #[test]
    fn descriptor_pages_of_later_groups() {
        let mut m = MemSpaces::new();
        m.create_space(0, 16384 + 512);
        block(fsp_header_init(&mut m, 0, 16384 + 512, 0)).unwrap();
        while hdr(&mut m, 0).1 <= 16384 {
            block(fsp_fill_free_list(&mut m, false, 0)).unwrap();
        }
        let p = block(m.page(0, 16384)).unwrap();
        assert_eq!(be::u16_at(p, FIL_PAGE_TYPE).unwrap(), 9);
        assert_eq!(be::u32_at(p, FIL_PAGE_OFFSET).unwrap(), 16384);
        let p = block(m.page(0, 16385)).unwrap();
        assert_eq!(be::u16_at(p, FIL_PAGE_TYPE).unwrap(), 5);
        // The extent holding the descriptor page went to FREE_FRAG.
        assert_eq!(
            list_pages(&mut m, 0, FspList::FreeFrag.base()),
            vec![0, 16384]
        );
        assert_eq!(hdr(&mut m, 0).2, 4);
        validate(&mut m, 0);
    }

    // ---- compressed spaces ----------------------------------------------

    /// `FSP_SPACE_FLAGS` of a compact table with `zip_size` pages.
    fn zflags(zip_size: usize) -> u32 {
        ((zip_size / 512).trailing_zeros() << 1) | 1
    }

    fn zibd(size: u32, zip_size: usize) -> MemSpaces {
        let mut m = MemSpaces::new();
        m.create_space_zip(S, size, zip_size);
        block(fsp_header_init(&mut m, S, size, zflags(zip_size))).unwrap();
        m
    }

    const ZIP_SIZES: [usize; 5] = [1024, 2048, 4096, 8192, 16384];

    #[test]
    fn header_flags_must_match_the_space() {
        // Compressed flags on an uncompressed space and the reverse.
        let mut m = MemSpaces::new();
        m.create_space(S, 4);
        assert!(block(fsp_header_init(&mut m, S, 4, zflags(1024))).is_err());
        let mut m = MemSpaces::new();
        m.create_space_zip(S, 4, 2048);
        assert!(block(fsp_header_init(&mut m, S, 4, 0)).is_err());
        assert!(block(fsp_header_init(&mut m, S, 4, zflags(4096))).is_err());
        // An invalid size code.
        assert!(block(fsp_header_init(&mut m, S, 4, 7 << 1 | 1)).is_err());
        // The system space is never compressed.
        let mut m = MemSpaces::new();
        m.create_space_zip(0, 64, 1024);
        assert!(block(fsp_header_init(&mut m, 0, 64, zflags(1024))).is_err());
    }

    #[test]
    fn compressed_space_header_and_first_pages() {
        for z in ZIP_SIZES {
            let mut m = zibd(4, z);
            assert_eq!(m.space_zip_size(S), Ok(z));
            let (size, limit, frag, _) = hdr(&mut m, S);
            // Pages 0 and 1; the first segment allocates the inode page.
            assert_eq!((size, limit, frag), (4, 64, 2), "zip {z}");
            let h =
                FspHeader::new_checked(block(m.page(S, 0)).unwrap()).unwrap();
            assert_eq!(h.space_flags(), zflags(z));
            new_seg(&mut m, S);
            for (n, t) in [(0u32, 8u16), (1, 5), (2, 3)] {
                let p = block(m.page(S, n)).unwrap();
                assert_eq!(be::u16_at(p, FIL_PAGE_TYPE).unwrap(), t);
                assert_eq!(be::u32_at(p, FIL_PAGE_OFFSET).unwrap(), n);
                assert_eq!(be::u32_at(p, FIL_PAGE_SPACE_ID).unwrap(), S);
                // Nothing beyond the compressed page size is used.
                assert!(p[z..].iter().all(|&b| b == 0), "zip {z} page {n}");
            }
            let img = m.image(S).unwrap();
            assert_eq!(img.len(), 4 * z);
            validate(&mut m, S);
        }
    }

    #[test]
    fn compressed_inode_pages_hold_fewer_inodes() {
        for z in [1024, 2048] {
            let mut m = zibd(4, z);
            let per_page = fsp_seg_inodes_per_page(z);
            for _ in 0..per_page {
                new_seg(&mut m, S);
            }
            // The first inode page is full, none has a free slot.
            assert_eq!(
                block(flst_collect(&mut m, S, FspList::SegInodesFull.base()))
                    .unwrap()
                    .len(),
                1
            );
            assert!(
                block(flst_collect(&mut m, S, FspList::SegInodesFree.base()))
                    .unwrap()
                    .is_empty()
            );
            new_seg(&mut m, S);
            assert_eq!(
                block(flst_collect(&mut m, S, FspList::SegInodesFree.base()))
                    .unwrap()
                    .len(),
                1
            );
            validate(&mut m, S);
        }
    }

    #[test]
    fn compressed_space_grows_and_places_descriptor_pages() {
        for z in ZIP_SIZES {
            let mut m = zibd(4, z);
            let seg = new_seg(&mut m, S);
            // Enough pages to pass the first descriptor group of small
            // page sizes (1024 or 2048 pages).
            let n = if z <= 2048 { 2200 } else { 300 };
            for i in 0..n {
                let p = block(fseg_alloc_free_page(
                    &mut m,
                    S,
                    seg,
                    0,
                    Direction::FspUp,
                ))
                .unwrap();
                assert_ne!(p, FILL_NULL, "zip {z} alloc {i}");
                assert_ne!(p as usize % z, 0, "descriptor page handed out");
                assert_ne!(p as usize % z, 1, "bitmap page handed out");
            }
            let (size, limit, ..) = hdr(&mut m, S);
            // Sizes are whole megabytes of compressed pages once past the
            // first extent.
            assert_eq!(size as usize % (1024 * 1024 / z), 0, "zip {z}");
            assert!(limit <= size);
            if z <= 2048 {
                for g in [z as u32, 2 * z as u32] {
                    if g >= limit {
                        continue;
                    }
                    let p = block(m.page(S, g)).unwrap();
                    assert_eq!(be::u16_at(p, FIL_PAGE_TYPE).unwrap(), 9);
                    assert_eq!(be::u32_at(p, FIL_PAGE_OFFSET).unwrap(), g);
                    let p = block(m.page(S, g + 1)).unwrap();
                    assert_eq!(be::u16_at(p, FIL_PAGE_TYPE).unwrap(), 5);
                }
            }
            validate(&mut m, S);
            assert_eq!(m.image(S).unwrap().len(), size as usize * z);
        }
    }

    #[test]
    fn compressed_single_table_space_extends_by_compressed_megabytes() {
        // 1 KiB pages: the "extent" of fsp_try_extend_data_file is a
        // megabyte, 1024 pages: first up to it, then one more.
        let mut m = zibd(4, 1024);
        assert_eq!(
            block(fsp_try_extend_data_file(&mut m, S)).unwrap(),
            (true, 2044)
        );
        assert_eq!(hdr(&mut m, S).0, 2048);
        assert_eq!(
            block(fsp_try_extend_data_file(&mut m, S)).unwrap(),
            (true, 1024)
        );
        assert_eq!(hdr(&mut m, S).0, 3072);
        // 16 KiB compressed pages extend like uncompressed ones.
        let mut m = zibd(4, 16384);
        block(fsp_try_extend_data_file(&mut m, S)).unwrap();
        assert_eq!(hdr(&mut m, S).0, 128);
    }

    #[test]
    fn compressed_available_space_and_reservations() {
        // 4096 pages of 4 KiB: descriptor pages every 4096 pages.
        let mut m = zibd(4096, 4096);
        block(fsp_fill_free_list(&mut m, false, S)).unwrap();
        let (size, limit, ..) = hdr(&mut m, S);
        assert_eq!(size, 4096);
        // n_free_up = (4096 - limit) / 64 - 1, minus one per 64 extents.
        let up = (size - limit) / 64 - 1;
        let up = up - up / 64;
        let free_list = block(flst_collect(&mut m, S, FspList::Free.base()))
            .unwrap()
            .len() as u32;
        let n_free = free_list + up;
        let reserve = 2 + ((size / 64) * 2) / 200;
        assert_eq!(
            block(fsp_get_available_space_in_free_extents(&mut m, S)).unwrap(),
            u64::from(n_free - reserve) * 64 * 4
        );
    }

    /// Random segment operations keep every invariant of `fsp_validate`.
    #[test]
    fn random_segment_operations_validate() {
        for seed in 0..4u64 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let mut m = sys(1024);
            let mut segs: Vec<(FsegHeaderRef, Vec<PageNo>)> = vec![];
            for step in 0..600 {
                match rng.random_range(0..10) {
                    0 if segs.len() < 8 => {
                        segs.push((new_seg(&mut m, 0), vec![]));
                    }
                    1 if !segs.is_empty() => {
                        let (seg, _) =
                            segs.swap_remove(rng.random_range(0..segs.len()));
                        block(fseg_free(&mut m, 0, seg)).unwrap();
                    }
                    2..=6 if !segs.is_empty() => {
                        let i = rng.random_range(0..segs.len());
                        let dir = [
                            Direction::FspUp,
                            Direction::FspDown,
                            Direction::FspNoDir,
                        ][rng.random_range(0..3)];
                        let hint = rng.random_range(0..1500);
                        let p = block(fseg_alloc_free_page(
                            &mut m, 0, segs[i].0, hint, dir,
                        ))
                        .unwrap();
                        assert_ne!(p, FILL_NULL);
                        segs[i].1.push(p);
                    }
                    7..=9 if !segs.is_empty() => {
                        let i = rng.random_range(0..segs.len());
                        if !segs[i].1.is_empty() {
                            let j = rng.random_range(0..segs[i].1.len());
                            let p = segs[i].1.swap_remove(j);
                            block(fseg_free_page(&mut m, 0, segs[i].0, p))
                                .unwrap();
                        }
                    }
                    _ => {}
                }
                if step % 25 == 0 {
                    validate(&mut m, 0);
                }
            }
            validate(&mut m, 0);
            for (seg, pages) in &segs {
                let (_, used) =
                    block(fseg_n_reserved_pages(&mut m, 0, *seg)).unwrap();
                assert_eq!(used as usize, pages.len() + 1, "seed {seed}");
            }
            for (seg, _) in segs {
                block(fseg_free(&mut m, 0, seg)).unwrap();
            }
            validate(&mut m, 0);
            assert_eq!(
                hdr(&mut m, 0).2,
                5,
                "seed {seed}: only pages 0..=4 used"
            );
        }
    }
}
