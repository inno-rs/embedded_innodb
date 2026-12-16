/*
The fut0lst module (in C++ fut0lst.h, here ported to fut0lst.rs) is simply InnoDB’s on-disk intrusive doubly-linked-list library. Its job is to give you a uniform, low-level way to:

Anchor a list in a header (the “base-node”), which stores:

A 4-byte length (LEN)

A 6-byte pointer to the first element (FIRST)

A 6-byte pointer to the last element (LAST)

Link each element (a “list-node” embedded in, say, an extent descriptor) by storing in that element:

A 6-byte prev pointer (PREV)

A 6-byte next pointer (NEXT)

All pointers on-disk are represented by a 6-byte FilAddr (4 bytes of page number + 2 bytes of byte-offset within that page).

With these primitives you can in O(1):

Append a new element to the tail of any list (flst_add_last),

Remove an existing element from anywhere in the list (flst_remove),

Traverse forward or backward through the chain.
*/

use std::{ops::Range, sync::Arc};

use crate::{
    buf::buf0buf::BufPool,
    fil::fil0types::FILL_NULL,
    innodb::innodb0types::{DbErr, SpaceId},
    mach::mach0data::{
        mach_read_from_2, mach_read_from_4, mach_write_to_2, mach_write_to_4,
    },
    mtr::mtr0mtr::Mtr,
    some_or_panic,
    ut::ut0dbg::ut_ad,
};

// On-disk list-node constants specific to this module
pub const FIL_ADDR_PAGE: usize = 0; // page_no at buf[offset+0..offset+4]
pub const FIL_ADDR_BYTE: usize = 4; // byte_off at buf[offset+4..offset+6]
pub const FIL_ADDR_SIZE: usize = 6; // total size for a FilAddr

pub const FLST_LEN: usize = 0; // length field at buf[0..4] of a base node
pub const FLST_FIRST: usize = 4; // first pointer at buf[4..10]
pub const FLST_LAST: usize = FLST_FIRST + FIL_ADDR_SIZE; // last pointer at buf[10..16]

const FLST_FIRST_PAGE_NO_RANGE: Range<usize> = FLST_FIRST..FLST_FIRST + 4;
const FLST_FIRST_BYTE_OFF_RANGE: Range<usize> = FLST_FIRST + 4..FLST_FIRST + 6;

const FLST_LAST_PAGE_NO_RANGE: Range<usize> = FLST_LAST..FLST_LAST + 4;
const FLST_LAST_BYTE_OFF_RANGE: Range<usize> = FLST_LAST + 4..FLST_LAST + 6;

pub const FLST_PREV: usize = 0; // prev pointer at buf[0..6] of a node
pub const FLST_NEXT: usize = FIL_ADDR_SIZE; // next pointer at buf[6..12] of a node

const FLST_PREV_PAGE_NO_RANGE: Range<usize> = FLST_PREV..FLST_PREV + 4;
const FLST_PREV_BYTE_OFF_RANGE: Range<usize> = FLST_PREV + 4..FLST_PREV + 6;

const FLST_NEXT_PAGE_NO_RANGE: Range<usize> = FLST_NEXT..FLST_NEXT + 4;
const FLST_NEXT_BYTE_OFF_RANGE: Range<usize> = FLST_NEXT + 4..FLST_NEXT + 6;

/// A 6-byte on-disk pointer: 4 bytes page number + 2 bytes byte offset.
///
/// Read more here https://docs.google.com/document/d/17Cv1R1ELip8PYuCrQFgbkxe1KRfgsjWFyCje9bS9dRI/edit?tab=t.0#heading=h.z4emgsn9c5v6
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilAddr {
    pub page_no: u32,
    pub byte_off: u16,
}

impl FilAddr {
    /// All-0xFF page_no means “null pointer”
    pub const NULL: FilAddr = FilAddr { page_no: u32::MAX, byte_off: 0 };

    /// Write this 6-byte FilAddr into `buf[offset..offset+FIL_ADDR_SIZE]`
    pub fn write(self, buf: &mut [u8], offset: usize) {
        // (Optional) sanity‐check in debug builds
        debug_assert!(
            buf.len() >= offset + FIL_ADDR_SIZE,
            "buffer too small for FilAddr::write"
        );

        // 4-byte big-endian page_no, then 2-byte big-endian byte offset
        // (include/fut0lst.ic, ON_DISK.md section 3).
        mach_write_to_4(&mut buf[offset + FIL_ADDR_PAGE..], self.page_no);
        mach_write_to_2(&mut buf[offset + FIL_ADDR_BYTE..], self.byte_off);
    }

    /// Read a FilAddr from `buf[offset..offset+6]` (big-endian).
    pub fn read(buf: &[u8], offset: usize) -> FilAddr {
        let page_no = mach_read_from_4(&buf[offset + FIL_ADDR_PAGE..]);
        let byte_off = mach_read_from_2(&buf[offset + FIL_ADDR_BYTE..]);
        FilAddr { page_no, byte_off }
    }

    /// True for the null address (`page_no == FIL_NULL`).
    pub fn is_null(&self) -> bool {
        self.page_no == FILL_NULL
    }
}

/// Size of a list base node: LEN (4) + FIRST (6) + LAST (6).
pub const FLST_BASE_NODE_SIZE: usize = 4 + 2 * FIL_ADDR_SIZE;

/// Size of a list node: PREV (6) + NEXT (6).
pub const FLST_NODE_SIZE: usize = 2 * FIL_ADDR_SIZE;

/// A typed view of a list base node (`flst_base_node_t`): a sub-slice of a
/// page starting at the base node. The constructor checks that the slice
/// holds at least [`FLST_BASE_NODE_SIZE`] bytes; all fields are big-endian.
pub struct FlstBase<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> FlstBase<B> {
    /// Wraps `buf`, which must start at the base node and be at least
    /// [`FLST_BASE_NODE_SIZE`] bytes long.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FLST_BASE_NODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FlstBase { buf })
    }

    /// `FLST_LEN`.
    pub fn len(&self) -> u32 {
        mach_read_from_4(&self.buf.as_ref()[FLST_LEN..])
    }

    /// True if `FLST_LEN` is 0.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `FLST_FIRST`.
    pub fn first(&self) -> FilAddr {
        FilAddr::read(self.buf.as_ref(), FLST_FIRST)
    }

    /// `FLST_LAST`.
    pub fn last(&self) -> FilAddr {
        FilAddr::read(self.buf.as_ref(), FLST_LAST)
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> FlstBase<B> {
    // INTERIM(P4): raw (unlogged) setters; MLOG_4BYTES/2BYTES once logged.

    /// Sets `FLST_LEN`.
    pub(crate) fn set_len(&mut self, len: u32) {
        mach_write_to_4(&mut self.buf.as_mut()[FLST_LEN..], len);
    }

    /// Sets `FLST_FIRST`.
    pub(crate) fn set_first(&mut self, addr: FilAddr) {
        addr.write(self.buf.as_mut(), FLST_FIRST);
    }

    /// Sets `FLST_LAST`.
    pub(crate) fn set_last(&mut self, addr: FilAddr) {
        addr.write(self.buf.as_mut(), FLST_LAST);
    }

    /// `flst_init`: an empty list.
    pub(crate) fn init(&mut self) {
        self.set_len(0);
        self.set_first(FilAddr::NULL);
        self.set_last(FilAddr::NULL);
    }

    /// Appends the node at `addr` (whose bytes are `node`) when the old last
    /// node, if any, lives in `prev` (`flst_add_last` with every node in
    /// buffers the caller already holds).
    pub(crate) fn add_last<N, P>(
        &mut self,
        addr: FilAddr,
        node: &mut FlstNode<N>,
        prev: Option<&mut FlstNode<P>>,
    ) -> Result<(), DbErr>
    where
        N: AsRef<[u8]> + AsMut<[u8]>,
        P: AsRef<[u8]> + AsMut<[u8]>,
    {
        let len = self.len();
        if len == 0 {
            node.set_prev(FilAddr::NULL);
            self.set_first(addr);
        } else {
            node.set_prev(self.last());
            prev.ok_or(DbErr::Corruption)?.set_next(addr);
        }
        node.set_next(FilAddr::NULL);
        self.set_last(addr);
        self.set_len(len.checked_add(1).ok_or(DbErr::Corruption)?);
        Ok(())
    }

    /// Removes `node` (`flst_remove`). Its neighbours, when they are not
    /// null, must be passed in `prev` / `next`.
    pub(crate) fn remove<N, P, Q>(
        &mut self,
        node: &FlstNode<N>,
        prev: Option<&mut FlstNode<P>>,
        next: Option<&mut FlstNode<Q>>,
    ) -> Result<(), DbErr>
    where
        N: AsRef<[u8]>,
        P: AsRef<[u8]> + AsMut<[u8]>,
        Q: AsRef<[u8]> + AsMut<[u8]>,
    {
        let len = self.len();
        let prev_addr = node.prev();
        let next_addr = node.next();

        if prev_addr.is_null() {
            self.set_first(next_addr);
        } else {
            prev.ok_or(DbErr::Corruption)?.set_next(next_addr);
        }

        if next_addr.is_null() {
            self.set_last(prev_addr);
        } else {
            next.ok_or(DbErr::Corruption)?.set_prev(prev_addr);
        }

        self.set_len(len.checked_sub(1).ok_or(DbErr::Corruption)?);
        Ok(())
    }
}

/// A typed view of a list node (`flst_node_t`): a sub-slice of a page
/// starting at the node, at least [`FLST_NODE_SIZE`] bytes long.
pub struct FlstNode<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> FlstNode<B> {
    /// Wraps `buf`, which must start at the node and be at least
    /// [`FLST_NODE_SIZE`] bytes long.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FLST_NODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FlstNode { buf })
    }

    /// `FLST_PREV`.
    pub fn prev(&self) -> FilAddr {
        FilAddr::read(self.buf.as_ref(), FLST_PREV)
    }

    /// `FLST_NEXT`.
    pub fn next(&self) -> FilAddr {
        FilAddr::read(self.buf.as_ref(), FLST_NEXT)
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> FlstNode<B> {
    /// Sets `FLST_PREV`. INTERIM(P4): unlogged.
    pub(crate) fn set_prev(&mut self, addr: FilAddr) {
        addr.write(self.buf.as_mut(), FLST_PREV);
    }

    /// Sets `FLST_NEXT`. INTERIM(P4): unlogged.
    pub(crate) fn set_next(&mut self, addr: FilAddr) {
        addr.write(self.buf.as_mut(), FLST_NEXT);
    }
}

pub trait PersistFLstOperation {
    /// Persist the operation to the file system.
    fn persist(
        &self,
        space_id: SpaceId,
        buf_pool: &Arc<BufPool>,
        mtr: &mut Mtr,
    ) -> Result<(), String>;
}

pub struct FLstOperation {
    pub flst_base_node: FLstBaseNode,
    pub nodes: Vec<FLstNode>,
}

const FLST_BASE_NODE_LEN: usize = 16;
/// A base-node for an intrusive list, which contains the length and pointers to the first and last nodes.
/// The base-node is used to anchor the list and provides a uniform way to access the list
/// properties such as length, first, and last nodes.
#[derive(Debug, Clone, Copy)]
pub struct FLstBaseNode {
    /// The fil address of the node.
    fil_addr: FilAddr,
    /// Length of the list.
    len: usize,
    /// Pointer to the first node in the list.
    first: FilAddr,
    /// Pointer to the last node in the list.
    last: FilAddr,
}

impl FLstBaseNode {
    pub fn new(
        fil_addr: FilAddr,
        len: usize,
        first: FilAddr,
        last: FilAddr,
    ) -> Self {
        Self { fil_addr, len, first, last }
    }

    /// Check if the list is empty.
    ///
    /// # Returns
    ///
    /// `true` if the list is empty, `false` otherwise.
    ///
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the length of the list.
    ///
    /// # Returns
    ///
    /// `usize` specifying the length of the list.
    ///
    pub fn len(&self) -> usize {
        self.len
    }

    /// Set the length of the list.
    ///
    /// # Arguments
    ///
    /// * `len` - Length of the list to set, as u32.
    ///
    pub fn set_len(&mut self, len: usize) {
        self.len = len;
    }

    /// Get the fil address of the base node.
    ///
    /// # Returns
    ///
    /// `FilAddr` of the base node.
    ///
    pub fn get_fil_addr(&self) -> FilAddr {
        self.fil_addr
    }

    /// Get the first node of the list.
    ///
    /// # Returns
    ///
    /// `FilAddr` of the first node.
    ///
    pub fn get_first(&self) -> &FilAddr {
        &self.first
    }

    /// Set the first node of the linked list.
    ///
    /// # Arguments
    ///
    /// * `addr` - `FilAddr` of the first node.
    ///
    pub fn set_first(&mut self, addr: &FilAddr) {
        self.first = *addr;
    }

    /// Get the fil address of the last node.
    ///
    /// # Returns
    ///
    /// `FilAddr` of the last node of the list.
    ///
    pub fn get_last(&self) -> &FilAddr {
        &self.last
    }

    /// Set the last node of the linked list.
    ///
    /// # Arguments
    ///
    /// * `addr` - `FilAddr` of the last node.
    ///
    pub fn set_last(&mut self, addr: &FilAddr) {
        self.last = *addr;
    }
}

const FLST_NODE_LEN: usize = 12;
#[derive(Debug, Clone, Copy)]
pub struct FLstNode {
    fil_addr: FilAddr,
    prev: FilAddr,
    next: FilAddr,
}

impl FLstNode {
    pub fn new(
        fil_addr: FilAddr,
        prev: Option<FilAddr>,
        next: Option<FilAddr>,
    ) -> Self {
        Self {
            fil_addr,
            prev: prev.unwrap_or(FilAddr::NULL),
            next: next.unwrap_or(FilAddr::NULL),
        }
    }

    pub fn get_fil_addr(&self) -> &FilAddr {
        &self.fil_addr
    }

    pub fn get_prev(&self) -> &FilAddr {
        &self.prev
    }

    pub fn set_prev(&mut self, addr: &FilAddr) {
        self.prev = *addr;
    }

    pub fn get_next(&self) -> &FilAddr {
        &self.next
    }

    pub fn set_next(&mut self, addr: &FilAddr) {
        self.next = *addr;
    }
}

/// A file-based doubly-linked list (intrusive list) implementation.
/// This structure provides methods to manipulate the list, such as adding nodes to the end,
/// removing nodes, and accessing the first and last nodes.
/// It uses `FLstBaseNode` to anchor the list and `FLstNode` to represent each node in the list.
#[derive(Debug, Clone, Copy)]
pub struct FLst {
    base: FLstBaseNode,
}

impl FLst {
    pub fn new(base: FLstBaseNode) -> Self {
        Self { base }
    }

    /// Get the base node of the flst.
    ///
    /// # Returns
    ///
    /// `FLstBaseNode` a reference to the base node.
    ///
    pub fn get_base(&self) -> &FLstBaseNode {
        &self.base
    }

    /// Add a node at the end of the linked list.
    ///
    /// # Arguments
    ///
    /// * `node` - A mutable reference to the node to be added.
    /// * `last` - An optional mutable reference to the last node in the list.
    ///
    pub fn add_last(
        &mut self,
        node: &mut FLstNode,
        last: Option<FLstNode>,
    ) -> FLstOperation {
        // Get the current length of the list
        let len = self.base.len();

        // If the list is empty, set the first and last pointers to the new node
        if len == 0 {
            ut_ad!(last.is_none());

            self.base.set_first(node.get_fil_addr());
            self.base.set_last(node.get_fil_addr());

            node.set_prev(&FilAddr::NULL);
            node.set_next(&FilAddr::NULL);
        } else {
            // If the list is not empty, the caller should provide the previous last node.
            let mut prev = some_or_panic!(last);
            // Otherwise, we need to update the last node's next pointer
            let last_addr = self.base.get_last();

            ut_ad!(last_addr == prev.get_fil_addr());
            ut_ad!(prev.get_next() == &FilAddr::NULL);

            prev.set_next(node.get_fil_addr());
            node.set_next(&FilAddr::NULL);
            node.set_prev(last_addr);

            self.base.set_last(node.get_fil_addr());
        }

        // Increment the length of the list
        self.base.set_len(len + 1);

        let mut ret =
            FLstOperation { flst_base_node: self.base, nodes: vec![*node] };

        if let Some(last) = last {
            ret.nodes.push(last);
        }

        ret
    }

    /// Remove *this* node from the intrusive list in `base`.
    /// Can remove the item from anywhere in the list.
    /// - `node_buf` is the 12-byte PREV/NEXT area for this node.
    /// - `prev_node_buf` is `Some(&mut [u8])` of the previous neighbor, if any.
    /// - `next_node_buf` is `Some(&mut [u8])` of the next neighbor, if any.
    ///
    /// # Arguments
    ///
    /// * `node` - The node to remove to.
    /// * `prev_node` - An optional previous node in the list.
    /// * `next_node` - An optional next node in the list.
    ///
    pub fn remove(
        mut self,
        node: FLstNode,
        prev_node: Option<FLstNode>,
        next_node: Option<FLstNode>,
    ) -> FLstOperation {
        // 1) load list state
        let len = self.base.len();

        // 2) patch the previous neighbor (or FIRST in base)
        if let Some(mut prev_node) = prev_node {
            ut_ad!(
                prev_node.get_fil_addr() != node.get_prev(),
                "prev_node_buf required when prev != NULL"
            );

            // old-prev.next = my next
            prev_node.set_next(node.get_next());
        } else {
            // I was the first node → update base.FIRST to my next
            self.base.set_first(node.get_next());
        }

        // 3) patch the next neighbor (or LAST in base)
        if let Some(mut next_node) = next_node {
            ut_ad!(
                next_node.get_fil_addr() != node.get_next(),
                "next_node_buf required when next != NULL"
            );

            // old-next.prev = my prev
            next_node.set_prev(node.get_prev());
        } else {
            // I was the last node → update base.LAST = my prev
            self.base.set_last(node.get_prev());
        }

        // 4) decrement the stored length
        self.base.set_len(len - 1);

        let mut ret =
            FLstOperation { flst_base_node: self.base, nodes: vec![node] };

        if let Some(prev_node) = prev_node {
            ret.nodes.push(prev_node);
        }

        if let Some(next_node) = next_node {
            ret.nodes.push(next_node);
        }

        ret
    }

    /// Get the last element of the linked list.
    ///
    /// # Returns
    ///
    /// `FillAddr` of the last element in the list.
    ///
    pub fn get_last(&self) -> &FilAddr {
        self.base.get_last()
    }

    /// Get the first element of the linked list.
    ///
    /// # Returns
    ///
    /// `FillAddr` of the first element in the list.
    ///
    pub fn get_first(&self) -> &FilAddr {
        self.base.get_first()
    }

    /// Get the length of the list
    ///
    /// # Returns
    ///
    /// `usize` representing the length of the list.
    ///
    pub fn len(&self) -> usize {
        self.base.len()
    }

    /// Check if the list is empty
    ///
    /// # Returns
    ///
    /// `true` is the list is empty, `false` otherwise.
    pub fn is_empty(&self) -> bool {
        self.base.is_empty()
    }

    // ****** Start Low-level list operations ******
    // The methods listed below are only used in the scenarios where the caller takes on the responsibility of managing the list state.

    /// Set the first element of the linked list.
    ///
    /// * `addr` - `FilAddr` of the first element to be added.
    ///
    pub fn set_first(&mut self, addr: FilAddr) {
        self.base.set_first(&addr);
    }

    /// Set the first element of the linked list.
    ///
    /// * `addr` - `FilAddr` of the last element to be added.
    ///
    pub fn set_last(&mut self, addr: FilAddr) {
        self.base.set_last(&addr);
    }

    /// Increase the length of the linked list by 1.
    pub fn incr_length(&mut self) {
        self.base.set_len(self.base.len() + 1);
    }

    /// Decrease the length of the linked list by 1.
    pub fn decr_length(&mut self) {
        self.base.set_len(self.base.len() - 1);
    }

    // ****** End Low-level list operations ******
}
