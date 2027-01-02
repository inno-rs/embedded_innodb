#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use crate::tests::test0utils::block;
    use crate::{
        fsp::fsp0io::MemSpaces, fut::fut0lst::*, page::page0types::PageWrite,
    };

    const S: u32 = 7;
    const BASE: FilAddr = FilAddr::new(0, 100);

    fn spaces() -> MemSpaces {
        let mut m = MemSpaces::new();
        m.create_space(S, 8);
        flst_init(&mut m, S, BASE).unwrap();
        m
    }

    fn node(page: u32) -> FilAddr {
        FilAddr::new(page, 200)
    }

    fn list(m: &mut MemSpaces) -> Vec<u32> {
        assert!(flst_validate(m, S, BASE).unwrap());
        flst_collect(m, S, BASE).unwrap().iter().map(|a| a.page_no).collect()
    }

    #[test]
    fn init_writes_null_addresses_big_endian() {
        let mut m = spaces();
        let p = block(m.page(S, 0)).unwrap();
        assert_eq!(
            &p[100..116],
            &[
                0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff,
                0xff, 0, 0
            ]
        );
    }

    #[test]
    fn add_last_and_first_link_nodes() {
        let mut m = spaces();
        flst_add_last(&mut m, S, BASE, node(1)).unwrap();
        flst_add_last(&mut m, S, BASE, node(2)).unwrap();
        flst_add_first(&mut m, S, BASE, node(3)).unwrap();
        assert_eq!(list(&mut m), vec![3, 1, 2]);
        assert_eq!(flst_get_len(&mut m, S, BASE).unwrap(), 3);
        // Golden bytes of node 1: PREV = (3, 200), NEXT = (2, 200).
        let p = block(m.page(S, 1)).unwrap();
        assert_eq!(&p[200..212], &[0, 0, 0, 3, 0, 200, 0, 0, 0, 2, 0, 200]);
        // Base: LEN 3, FIRST (3, 200), LAST (2, 200).
        let p = block(m.page(S, 0)).unwrap();
        assert_eq!(
            &p[100..116],
            &[0, 0, 0, 3, 0, 0, 0, 3, 0, 200, 0, 0, 0, 2, 0, 200]
        );
    }

    #[test]
    fn remove_first_middle_last_and_keep_stale_pointers() {
        let mut m = spaces();
        for p in 1..=5 {
            flst_add_last(&mut m, S, BASE, node(p)).unwrap();
        }
        flst_remove(&mut m, S, BASE, node(3)).unwrap();
        assert_eq!(list(&mut m), vec![1, 2, 4, 5]);
        // 1.0.6 leaves the removed node's own pointers untouched.
        assert_eq!(flst_get_prev_addr(&mut m, S, node(3)).unwrap(), node(2));
        assert_eq!(flst_get_next_addr(&mut m, S, node(3)).unwrap(), node(4));
        flst_remove(&mut m, S, BASE, node(1)).unwrap();
        flst_remove(&mut m, S, BASE, node(5)).unwrap();
        assert_eq!(list(&mut m), vec![2, 4]);
        assert_eq!(flst_get_first(&mut m, S, BASE).unwrap(), node(2));
        assert_eq!(flst_get_last(&mut m, S, BASE).unwrap(), node(4));
        flst_remove(&mut m, S, BASE, node(2)).unwrap();
        flst_remove(&mut m, S, BASE, node(4)).unwrap();
        assert_eq!(list(&mut m), Vec::<u32>::new());
        assert!(flst_get_first(&mut m, S, BASE).unwrap().is_null());
    }

    #[test]
    fn insert_before_and_after() {
        let mut m = spaces();
        flst_add_last(&mut m, S, BASE, node(1)).unwrap();
        flst_add_last(&mut m, S, BASE, node(2)).unwrap();
        flst_insert_after(&mut m, S, BASE, node(1), node(3)).unwrap();
        flst_insert_before(&mut m, S, BASE, node(4), node(1)).unwrap();
        flst_insert_after(&mut m, S, BASE, node(2), node(5)).unwrap();
        assert_eq!(list(&mut m), vec![4, 1, 3, 2, 5]);
    }

    /// If a page can't be had, the list stays as it was.
    #[test]
    fn a_missing_neighbour_changes_nothing() {
        let mut m = spaces();
        for p in 1..=3 {
            flst_add_last(&mut m, S, BASE, node(p)).unwrap();
        }
        let mut p = block(m.page_mut(S, 2)).unwrap();
        // The space has 8 pages.
        p.write_u32(200 + FLST_NEXT, 99);
        let all = |m: &mut MemSpaces| -> Vec<_> {
            (0..5).map(|p| block(m.page(S, p)).unwrap().to_vec()).collect()
        };
        let before = all(&mut m);
        crate::mtr::mtr0stop::failure(
            flst_remove(&mut m, S, BASE, node(2)).unwrap_err(),
        );
        let r = flst_insert_after(&mut m, S, BASE, node(2), node(4));
        crate::mtr::mtr0stop::failure(r.unwrap_err());
        assert!(all(&mut m) == before);
    }

    #[test]
    fn cut_and_truncate_end() {
        let mut m = spaces();
        for p in 1..=6 {
            flst_add_last(&mut m, S, BASE, node(p)).unwrap();
        }
        flst_cut_end(&mut m, S, BASE, node(5), 2).unwrap();
        assert_eq!(list(&mut m), vec![1, 2, 3, 4]);
        flst_truncate_end(&mut m, S, BASE, node(2), 2).unwrap();
        assert_eq!(list(&mut m), vec![1, 2]);
        flst_cut_end(&mut m, S, BASE, node(1), 2).unwrap();
        assert_eq!(list(&mut m), Vec::<u32>::new());
    }

    #[test]
    fn nodes_on_the_same_page_as_the_base() {
        let mut m = spaces();
        let a = FilAddr::new(0, 300);
        let b = FilAddr::new(0, 400);
        flst_add_last(&mut m, S, BASE, a).unwrap();
        flst_add_last(&mut m, S, BASE, b).unwrap();
        flst_remove(&mut m, S, BASE, a).unwrap();
        assert_eq!(flst_collect(&mut m, S, BASE).unwrap(), vec![b]);
        let c = FilAddr::new(0, 500);
        flst_add_first(&mut m, S, BASE, a).unwrap();
        flst_insert_before(&mut m, S, BASE, c, b).unwrap();
        assert_eq!(flst_collect(&mut m, S, BASE).unwrap(), vec![a, c, b]);
        assert!(flst_validate(&mut m, S, BASE).unwrap());
    }

    #[test]
    fn corrupt_addresses_are_errors() {
        let mut m = spaces();
        // A node address inside the FIL header is rejected.
        assert!(flst_add_last(&mut m, S, BASE, FilAddr::new(1, 10)).is_err());
        // A length that claims more nodes than the chain holds.
        flst_add_last(&mut m, S, BASE, node(1)).unwrap();
        block(m.page_mut(S, 0))
            .map(crate::mtr::mtr0mtr::MtrPage::into_raw)
            .unwrap()[103] = 5;
        assert!(!flst_validate(&mut m, S, BASE).unwrap());
        assert!(flst_collect(&mut m, S, BASE).is_err());
    }
}
