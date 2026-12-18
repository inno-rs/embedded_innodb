#[cfg(test)]
mod tests {
    use crate::{
        fsp::fsp0io::MemSpaces,
        fut::{fut0fut::FilePages, fut0lst::*},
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
        let p = m.page(S, 0).unwrap();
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
        let p = m.page(S, 1).unwrap();
        assert_eq!(&p[200..212], &[0, 0, 0, 3, 0, 200, 0, 0, 0, 2, 0, 200]);
        // Base: LEN 3, FIRST (3, 200), LAST (2, 200).
        let p = m.page(S, 0).unwrap();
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
    }

    #[test]
    fn corrupt_addresses_are_errors() {
        let mut m = spaces();
        // A node address inside the FIL header is rejected.
        assert!(flst_add_last(&mut m, S, BASE, FilAddr::new(1, 10)).is_err());
        // A length that claims more nodes than the chain holds.
        flst_add_last(&mut m, S, BASE, node(1)).unwrap();
        m.page_mut(S, 0).unwrap()[103] = 5;
        assert!(!flst_validate(&mut m, S, BASE).unwrap());
        assert!(flst_collect(&mut m, S, BASE).is_err());
    }
}
