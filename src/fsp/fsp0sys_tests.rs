#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use crate::tests::test0utils::block;
    use crate::{
        dict::dict0boot::{DictHdrId, DictHdrRoot, DictHeader},
        fil::fil0types::{FIL_PAGE_TYPE, FILL_NULL, FilPageType},
        fsp::{
            fsp0fsp::{FspHeader, FspList, fsp_validate},
            fsp0io::{MemSpaces, SysAutoExtend},
            fsp0sys::create_system_tablespace,
        },
        fut::fut0fut::waiting,
        page::page0types::be,
        trx::{
            trx0rseg::{RsegHeader, TRX_RSEG_N_SLOTS},
            trx0sys::{
                RsegSlot, TRX_SYS_DOUBLEWRITE_MAGIC_N,
                TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N, TrxSysHeader,
            },
        },
    };

    fn new_db() -> MemSpaces {
        let mut m = MemSpaces::new();
        m.create_space(0, 1024);
        m.set_sys_autoextend(Some(SysAutoExtend::default_for(1024)));
        block(waiting(&mut m, |io| create_system_tablespace(io, 1024)))
            .unwrap();
        m
    }

    fn page_type(m: &mut MemSpaces, no: u32) -> u16 {
        be::u16_at(block(m.page(0, no)).unwrap(), FIL_PAGE_TYPE).unwrap()
    }

    #[test]
    fn fixed_pages_have_their_types() {
        let mut m = new_db();
        let types = [
            FilPageType::FspHdr,
            FilPageType::IbufBitmap,
            FilPageType::Inode,
            FilPageType::Sys, // ibuf header: segment header pages are SYS
            FilPageType::Index,
            FilPageType::TrxSys,
            FilPageType::Sys, // rseg header
            FilPageType::Sys, // dict header
        ];
        for (no, t) in types.into_iter().enumerate() {
            assert_eq!(page_type(&mut m, no as u32), t as u16, "page {no}");
        }
        for no in 8..=12 {
            assert_eq!(page_type(&mut m, no), FilPageType::Index as u16);
        }
        fsp_validate(&mut m, 0).unwrap();
    }

    #[test]
    fn space_header_after_creation() {
        let mut m = new_db();
        let h = FspHeader::new_checked(block(m.page(0, 0)).unwrap()).unwrap();
        assert_eq!(h.size(), 1024);
        assert_eq!(h.free_limit(), 320);
        // Pages 0..=44 of extent 0 (the doublewrite took 13..=44).
        assert_eq!(h.frag_n_used(), 45);
        // ibuf 1, trx sys 2, rseg 3, dict hdr 4, roots 5..=14, doublewrite 15.
        assert_eq!(h.seg_id(), 16);
        // Extents 1 and 2 are the doublewrite blocks; 3 and 4 are free.
        assert_eq!(h.list(FspList::Free).len(), 2);
        assert_eq!(h.list(FspList::FreeFrag).len(), 1);
        assert_eq!(h.list(FspList::FullFrag).len(), 0);
    }

    #[test]
    fn trx_sys_rseg_and_doublewrite_headers() {
        let mut m = new_db();
        let h =
            TrxSysHeader::new_checked(block(m.page(0, 5)).unwrap()).unwrap();
        assert_eq!(h.trx_id_store(), 1);
        assert_eq!(h.fseg_header().page_no(), 2);
        assert_eq!(h.rseg(0), RsegSlot { space: 0, page_no: 6 });
        for i in 1..256 {
            assert_eq!(h.rseg(i), RsegSlot::UNUSED);
        }
        assert_eq!(h.rseg_find_free(), Some(1));
        let dw = h.doublewrite();
        assert!(dw.is_created());
        assert_eq!(dw.magic(), TRX_SYS_DOUBLEWRITE_MAGIC_N);
        assert_eq!((dw.block1(), dw.block2()), (64, 128));
        assert_eq!(dw.repeat(), (TRX_SYS_DOUBLEWRITE_MAGIC_N, 64, 128));
        assert_eq!(
            dw.space_id_stored(),
            TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N
        );
        assert_eq!(h.file_format_tag(), 0);
        assert_eq!(h.file_format_id(), None);

        let r = RsegHeader::new_checked(block(m.page(0, 6)).unwrap()).unwrap();
        assert_eq!(r.max_size(), 0xFFFF_FFFE);
        assert_eq!(r.history_size(), 0);
        assert!(r.history().is_empty());
        assert!(r.history().first().is_null());
        for n in 0..TRX_RSEG_N_SLOTS {
            assert_eq!(r.undo_slot(n), FILL_NULL);
        }
    }

    #[test]
    fn dict_header_and_roots() {
        let mut m = new_db();
        let d = DictHeader::new_checked(block(m.page(0, 7)).unwrap()).unwrap();
        for id in [
            DictHdrId::Row,
            DictHdrId::Table,
            DictHdrId::Index,
            DictHdrId::Mix,
        ] {
            assert_eq!(d.id(id), 10);
        }
        let roots: Vec<_> =
            DictHdrRoot::ALL.iter().map(|(r, ..)| d.root(*r)).collect();
        assert_eq!(roots, [8, 9, 10, 11, 12]);
        assert_eq!(d.fseg_header().page_no(), 2);
        // PAGE_INDEX_ID of each root (PAGE_HEADER 38 + 28).
        let ids: Vec<_> = (8..=12)
            .map(|no| {
                be::u64_at(block(m.page(0, no)).unwrap(), 38 + 28).unwrap()
            })
            .collect();
        assert_eq!(ids, [1, 5, 2, 3, 4]);
    }
}
