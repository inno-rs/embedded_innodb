//! The B-tree (`btr/btr0btr.c`).

use crate::innodb::innodb0types::PageNo;

/// Decodes the 4-byte child page number of a node pointer: big-endian
/// (`btr_node_ptr_get_child_page_no` uses `mach_read_from_4`).
pub fn node_ptr_decode_page_no(bytes: [u8; 4]) -> PageNo {
    u32::from_be_bytes(bytes)
}

/// Encodes the 4-byte child page number of a node pointer; see
/// [`node_ptr_decode_page_no`].
pub fn node_ptr_encode_page_no(page_no: PageNo) -> [u8; 4] {
    page_no.to_be_bytes()
}
