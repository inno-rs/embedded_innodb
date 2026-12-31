//! File-based doubly linked lists (`fut/fut0lst.c`, `include/fut0lst.ic`).
//!
//! A list is anchored in a *base node* (16 bytes: `FLST_LEN` u32,
//! `FLST_FIRST` and `FLST_LAST` file addresses) and threads through *nodes*
//! (12 bytes: `FLST_PREV`, `FLST_NEXT`) embedded in other structures, for
//! example extent descriptors or segment inode pages. Every pointer is a
//! 6-byte [`FilAddr`] (u32 page number, u16 byte offset), big-endian.
//!
//! The views ([`FlstBase`], [`FlstNode`]) work on a byte slice that starts at
//! the base node or node. The list operations (`flst_*`) work on any
//! [`FilePages`] and address the base node and nodes by `(space, FilAddr)`;
//! they read and write exactly the fields 1.0.6 does, in particular a removed
//! node keeps its stale `PREV`/`NEXT` (`flst_remove` never clears them).
//!
//! Every write is redo-logged through [`FilePages::page_mut`] as in 1.0.6:
//! `flst_write_addr` is an `MLOG_4BYTES` (page) plus an `MLOG_2BYTES`
//! (offset) record, the length an `MLOG_4BYTES` record.

use std::mem::{offset_of, size_of};

use zerocopy::{
    FromBytes, Immutable, KnownLayout, Unaligned,
    big_endian::{U16, U32},
};

use crate::{
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL},
    fut::fut0fut::{FilePages, PageLatch},
    innodb::innodb0types::{DbErr, PageId, SpaceId, UNIV_PAGE_SIZE},
    mach::mach0data::{mach_read_from_2, mach_read_from_4},
    mtr::mtr0stop::Stop,
    page::page0types::{HeaderField, PageWrite, be, checked_range, set},
};

/// Offset of the page number in a file address.
pub const FIL_ADDR_PAGE: usize = 0;
/// Offset of the byte offset in a file address.
pub const FIL_ADDR_BYTE: usize = 4;
/// Size of a file address.
pub const FIL_ADDR_SIZE: usize = 6;

/// Offset of the 32-bit list length in a base node.
pub const FLST_LEN: usize = 0;
/// Offset of the address of the first node in a base node.
pub const FLST_FIRST: usize = 4;
/// Offset of the address of the last node in a base node.
pub const FLST_LAST: usize = 4 + FIL_ADDR_SIZE;

/// Offset of the address of the previous node in a node.
pub const FLST_PREV: usize = 0;
/// Offset of the address of the next node in a node.
pub const FLST_NEXT: usize = FIL_ADDR_SIZE;

/// Size of a list base node: LEN (4) + FIRST (6) + LAST (6).
pub const FLST_BASE_NODE_SIZE: usize = 4 + 2 * FIL_ADDR_SIZE;

/// Size of a list node: PREV (6) + NEXT (6).
pub const FLST_NODE_SIZE: usize = 2 * FIL_ADDR_SIZE;

/// A file address as it is stored in a page (`fil_faddr_t`); [`FilAddr`] is
/// its value.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct StoredAddr {
    /// `FIL_ADDR_PAGE`.
    pub page_no: U32,
    /// `FIL_ADDR_BYTE`.
    pub byte_off: U16,
}

/// A list base node (`flst_base_node_t`).
///
/// Like [`FilHeader`](crate::fil::fil0types::FilHeader), these structs must
/// not derive `IntoBytes`.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct ListBase {
    /// `FLST_LEN`: number of nodes.
    pub len: U32,
    /// `FLST_FIRST`.
    pub first: StoredAddr,
    /// `FLST_LAST`.
    pub last: StoredAddr,
}

/// A list node (`flst_node_t`).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
pub struct ListNode {
    /// `FLST_PREV`.
    pub prev: StoredAddr,
    /// `FLST_NEXT`.
    pub next: StoredAddr,
}

const _: () = {
    assert!(offset_of!(StoredAddr, page_no) == FIL_ADDR_PAGE);
    assert!(offset_of!(StoredAddr, byte_off) == FIL_ADDR_BYTE);
    assert!(size_of::<StoredAddr>() == FIL_ADDR_SIZE);
    assert!(offset_of!(ListBase, len) == FLST_LEN);
    assert!(offset_of!(ListBase, first) == FLST_FIRST);
    assert!(offset_of!(ListBase, last) == FLST_LAST);
    assert!(size_of::<ListBase>() == FLST_BASE_NODE_SIZE);
    assert!(offset_of!(ListNode, prev) == FLST_PREV);
    assert!(offset_of!(ListNode, next) == FLST_NEXT);
    assert!(size_of::<ListNode>() == FLST_NODE_SIZE);
};

impl StoredAddr {
    /// The address.
    pub fn get(&self) -> FilAddr {
        FilAddr { page_no: self.page_no.get(), byte_off: self.byte_off.get() }
    }
}

impl From<FilAddr> for StoredAddr {
    fn from(a: FilAddr) -> Self {
        StoredAddr { page_no: a.page_no.into(), byte_off: a.byte_off.into() }
    }
}

/// `flst_write_addr`: the page number as `MLOG_4BYTES`, then the offset as
/// `MLOG_2BYTES`.
impl HeaderField for StoredAddr {
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize) {
        w.write_u32(off + FIL_ADDR_PAGE, self.page_no.get());
        w.write_u16(off + FIL_ADDR_BYTE, self.byte_off.get());
    }
}

/// A file address (`fil_addr_t`): page number and byte offset in the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FilAddr {
    pub page_no: u32,
    pub byte_off: u16,
}

impl FilAddr {
    /// `fil_addr_null`: page `FIL_NULL`, offset 0.
    pub const NULL: FilAddr = FilAddr { page_no: FILL_NULL, byte_off: 0 };

    /// An address inside a page.
    pub const fn new(page_no: u32, byte_off: usize) -> FilAddr {
        FilAddr { page_no, byte_off: byte_off as u16 }
    }

    /// Reads an address from `buf[offset..offset + 6]` (big-endian).
    pub fn read(buf: &[u8], offset: usize) -> FilAddr {
        let page_no = mach_read_from_4(&buf[offset + FIL_ADDR_PAGE..]);
        let byte_off = mach_read_from_2(&buf[offset + FIL_ADDR_BYTE..]);
        FilAddr { page_no, byte_off }
    }

    /// True for the null address (`page_no == FIL_NULL`).
    pub fn is_null(&self) -> bool {
        self.page_no == FILL_NULL
    }

    /// The byte offset, as a page offset.
    pub fn off(&self) -> usize {
        self.byte_off as usize
    }

    /// `ut_a(addr.page == FIL_NULL || addr.boffset >= FIL_PAGE_DATA)` from
    /// `flst_read_addr` / `flst_write_addr`, plus the page bound.
    fn check(self) -> Result<FilAddr, DbErr> {
        if self.is_null()
            || (FIL_PAGE_DATA..UNIV_PAGE_SIZE).contains(&self.off())
        {
            Ok(self)
        } else {
            Err(DbErr::Corruption)
        }
    }
}

/// A typed view of a list base node (`flst_base_node_t`): a slice that
/// starts at the base node and is at least [`FLST_BASE_NODE_SIZE`] bytes.
pub struct FlstBase<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> FlstBase<B> {
    /// Wraps `buf`, which must start at the base node.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FLST_BASE_NODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FlstBase { buf })
    }

    fn base(&self) -> &ListBase {
        ListBase::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// `FLST_LEN`.
    pub fn len(&self) -> u32 {
        self.base().len.get()
    }

    /// True if `FLST_LEN` is 0.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `FLST_FIRST`.
    pub fn first(&self) -> FilAddr {
        self.base().first.get()
    }

    /// `FLST_LAST`.
    pub fn last(&self) -> FilAddr {
        self.base().last.get()
    }
}

impl<B: PageWrite> FlstBase<B> {
    /// Sets `FLST_LEN` (`MLOG_4BYTES`).
    pub fn set_len(&mut self, len: u32) {
        set!(self.buf, ListBase, len, len);
    }

    /// Sets `FLST_FIRST`.
    pub fn set_first(&mut self, addr: FilAddr) {
        set!(self.buf, ListBase, first, addr);
    }

    /// Sets `FLST_LAST`.
    pub fn set_last(&mut self, addr: FilAddr) {
        set!(self.buf, ListBase, last, addr);
    }

    /// `flst_init`: an empty list.
    pub fn init(&mut self) {
        self.set_len(0);
        self.set_first(FilAddr::NULL);
        self.set_last(FilAddr::NULL);
    }
}

/// A typed view of a list node (`flst_node_t`): a slice that starts at the
/// node and is at least [`FLST_NODE_SIZE`] bytes.
pub struct FlstNode<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> FlstNode<B> {
    /// Wraps `buf`, which must start at the node.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() < FLST_NODE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(FlstNode { buf })
    }

    fn node(&self) -> &ListNode {
        ListNode::ref_from_prefix(self.buf.as_ref()).expect("sized").0
    }

    /// `FLST_PREV`.
    pub fn prev(&self) -> FilAddr {
        self.node().prev.get()
    }

    /// `FLST_NEXT`.
    pub fn next(&self) -> FilAddr {
        self.node().next.get()
    }
}

impl<B: PageWrite> FlstNode<B> {
    /// Sets `FLST_PREV`.
    pub fn set_prev(&mut self, addr: FilAddr) {
        set!(self.buf, ListNode, prev, addr);
    }

    /// Sets `FLST_NEXT`.
    pub fn set_next(&mut self, addr: FilAddr) {
        set!(self.buf, ListNode, next, addr);
    }
}

// ---------------------------------------------------------------------------
// Field access by file address. Every list operation below is built from
// these: one page per access, as in 1.0.6 where each step dereferences a
// pointer into an x-latched frame.

/// Reads the file address stored at `at + field`.
fn read_addr<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    at: FilAddr,
    field: usize,
) -> Result<FilAddr, Stop> {
    let page = io.try_page(space, at.page_no)?;
    let r = checked_range(page.len(), at.off() + field, FIL_ADDR_SIZE)?;
    Ok(FilAddr::read(&page[r], 0).check()?)
}

/// `flst_write_addr`: writes `addr` at `at + field`.
fn write_addr<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    at: FilAddr,
    field: usize,
    addr: FilAddr,
) -> Result<(), Stop> {
    addr.check()?;
    let mut page = io.try_page_mut(space, at.page_no)?;
    checked_range(page.bytes().len(), at.off() + field, FIL_ADDR_SIZE)?;
    StoredAddr::from(addr).write_to(&mut page, at.off() + field);
    Ok(())
}

/// Writes both addresses of the list node at `node`.
fn write_node<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    node: FilAddr,
    prev: FilAddr,
    next: FilAddr,
) -> Result<(), Stop> {
    let (prev, next) = (prev.check()?, next.check()?);
    let mut page = io.try_page_mut(space, node.page_no)?;
    checked_range(page.bytes().len(), node.off(), FLST_NODE_SIZE)?;
    StoredAddr::from(prev).write_to(&mut page, node.off() + FLST_PREV);
    StoredAddr::from(next).write_to(&mut page, node.off() + FLST_NEXT);
    Ok(())
}

/// Latches the pages of these nodes, so that a list isn't left half changed
/// if one of them can't be read.
fn latch_nodes<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    nodes: &[FilAddr],
) -> Result<(), Stop> {
    for node in nodes.iter().filter(|n| !n.is_null()) {
        let page = PageId { space_id: space, page_no: node.page_no };
        io.try_latch(page, PageLatch::X)?;
    }
    Ok(())
}

/// Writes the list length of the base node at `base`.
fn write_len<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    len: u32,
) -> Result<(), Stop> {
    let mut page = io.try_page_mut(space, base.page_no)?;
    checked_range(page.bytes().len(), base.off() + FLST_LEN, 4)?;
    page.write_u32(base.off() + FLST_LEN, len);
    Ok(())
}

/// `flst_get_len`.
pub fn flst_get_len<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<u32, Stop> {
    let page = io.try_page(space, base.page_no)?;
    Ok(be::u32_at(page, base.off() + FLST_LEN)?)
}

/// `flst_get_first`.
pub fn flst_get_first<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<FilAddr, Stop> {
    read_addr(io, space, base, FLST_FIRST)
}

/// `flst_get_last`.
pub fn flst_get_last<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<FilAddr, Stop> {
    read_addr(io, space, base, FLST_LAST)
}

/// `flst_get_next_addr`.
pub fn flst_get_next_addr<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    node: FilAddr,
) -> Result<FilAddr, Stop> {
    read_addr(io, space, node, FLST_NEXT)
}

/// `flst_get_prev_addr`.
pub fn flst_get_prev_addr<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    node: FilAddr,
) -> Result<FilAddr, Stop> {
    read_addr(io, space, node, FLST_PREV)
}

/// `flst_init`: LEN 0, FIRST and LAST null.
pub fn flst_init<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<(), Stop> {
    let mut page = io.try_page_mut(space, base.page_no)?;
    checked_range(page.bytes().len(), base.off(), FLST_BASE_NODE_SIZE)?;
    FlstBase::new_checked(page.sub(base.off(), FLST_BASE_NODE_SIZE))?.init();
    Ok(())
}

/// `flst_add_to_empty`.
fn flst_add_to_empty<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node: FilAddr,
) -> Result<(), Stop> {
    let len = flst_get_len(io, space, base)?;
    if len != 0 {
        return Err(DbErr::Corruption.into());
    }
    latch_nodes(io, space, &[node])?;
    write_addr(io, space, base, FLST_FIRST, node)?;
    write_addr(io, space, base, FLST_LAST, node)?;
    write_addr(io, space, node, FLST_PREV, FilAddr::NULL)?;
    write_addr(io, space, node, FLST_NEXT, FilAddr::NULL)?;
    write_len(io, space, base, len + 1)
}

/// `flst_add_last`: appends `node`.
pub fn flst_add_last<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node: FilAddr,
) -> Result<(), Stop> {
    let len = flst_get_len(io, space, base)?;
    let last = flst_get_last(io, space, base)?;
    if len != 0 {
        flst_insert_after(io, space, base, last, node)
    } else {
        flst_add_to_empty(io, space, base, node)
    }
}

/// `flst_add_first`: prepends `node`.
pub fn flst_add_first<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node: FilAddr,
) -> Result<(), Stop> {
    let page = io.try_page(space, base.page_no)?;
    let r = checked_range(page.len(), base.off(), FLST_BASE_NODE_SIZE)?;
    let len = be::u32_at(page, base.off() + FLST_LEN)?;
    let first = FilAddr::read(&page[r], FLST_FIRST).check()?;
    if len != 0 {
        insert_before(io, space, base, len, node, first)
    } else {
        flst_add_to_empty(io, space, base, node)
    }
}

/// `flst_insert_after`: inserts `node2` after `node1`.
pub fn flst_insert_after<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node1: FilAddr,
    node2: FilAddr,
) -> Result<(), Stop> {
    if node1.is_null() {
        return Err(DbErr::Corruption.into());
    }
    let node3 = flst_get_next_addr(io, space, node1)?;
    latch_nodes(io, space, &[node2, node3, base])?;
    write_addr(io, space, node2, FLST_PREV, node1)?;
    write_addr(io, space, node2, FLST_NEXT, node3)?;
    if !node3.is_null() {
        write_addr(io, space, node3, FLST_PREV, node2)?;
    } else {
        write_addr(io, space, base, FLST_LAST, node2)?;
    }
    write_addr(io, space, node1, FLST_NEXT, node2)?;
    let len = flst_get_len(io, space, base)?;
    write_len(io, space, base, len.checked_add(1).ok_or(DbErr::Corruption)?)
}

/// `flst_insert_before`: inserts `node2` before `node3`.
pub fn flst_insert_before<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node2: FilAddr,
    node3: FilAddr,
) -> Result<(), Stop> {
    let len = flst_get_len(io, space, base)?;
    insert_before(io, space, base, len, node2, node3)
}

/// [`flst_insert_before`] in a list with `len` nodes.
fn insert_before<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    len: u32,
    node2: FilAddr,
    node3: FilAddr,
) -> Result<(), Stop> {
    if node3.is_null() {
        return Err(DbErr::Corruption.into());
    }
    let node1 = flst_get_prev_addr(io, space, node3)?;
    latch_nodes(io, space, &[node2, node1, base])?;
    write_node(io, space, node2, node1, node3)?;
    if !node1.is_null() {
        write_addr(io, space, node1, FLST_NEXT, node2)?;
    } else {
        write_addr(io, space, base, FLST_FIRST, node2)?;
    }
    write_addr(io, space, node3, FLST_PREV, node2)?;
    write_len(io, space, base, len.checked_add(1).ok_or(DbErr::Corruption)?)
}

/// `flst_remove`: unlinks `node2`. The node's own PREV/NEXT are left as
/// they were, as in 1.0.6.
pub fn flst_remove<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node2: FilAddr,
) -> Result<(), Stop> {
    let node1 = flst_get_prev_addr(io, space, node2)?;
    let node3 = flst_get_next_addr(io, space, node2)?;
    latch_nodes(io, space, &[node1, node3, base])?;
    if !node1.is_null() {
        write_addr(io, space, node1, FLST_NEXT, node3)?;
    } else {
        write_addr(io, space, base, FLST_FIRST, node3)?;
    }
    if !node3.is_null() {
        write_addr(io, space, node3, FLST_PREV, node1)?;
    } else {
        write_addr(io, space, base, FLST_LAST, node1)?;
    }
    let len = flst_get_len(io, space, base)?;
    write_len(io, space, base, len.checked_sub(1).ok_or(DbErr::Corruption)?)
}

/// `flst_cut_end`: cuts off the tail of the list starting at `node2`
/// (inclusive); the caller gives the number of nodes removed.
pub fn flst_cut_end<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node2: FilAddr,
    n_nodes: u32,
) -> Result<(), Stop> {
    if n_nodes == 0 {
        return Err(DbErr::Corruption.into());
    }
    let node1 = flst_get_prev_addr(io, space, node2)?;
    latch_nodes(io, space, &[node1, base])?;
    if !node1.is_null() {
        write_addr(io, space, node1, FLST_NEXT, FilAddr::NULL)?;
    } else {
        write_addr(io, space, base, FLST_FIRST, FilAddr::NULL)?;
    }
    write_addr(io, space, base, FLST_LAST, node1)?;
    let len = flst_get_len(io, space, base)?;
    write_len(
        io,
        space,
        base,
        len.checked_sub(n_nodes).ok_or(DbErr::Corruption)?,
    )
}

/// `flst_truncate_end`: cuts off the tail of the list after `node2`
/// (exclusive); the caller gives the number of nodes removed.
pub fn flst_truncate_end<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
    node2: FilAddr,
    n_nodes: u32,
) -> Result<(), Stop> {
    if n_nodes == 0 {
        let next = flst_get_next_addr(io, space, node2)?;
        return if next.is_null() {
            Ok(())
        } else {
            Err(DbErr::Corruption.into())
        };
    }
    latch_nodes(io, space, &[node2, base])?;
    write_addr(io, space, node2, FLST_NEXT, FilAddr::NULL)?;
    write_addr(io, space, base, FLST_LAST, node2)?;
    let len = flst_get_len(io, space, base)?;
    write_len(
        io,
        space,
        base,
        len.checked_sub(n_nodes).ok_or(DbErr::Corruption)?,
    )
}

/// `flst_validate`: walks the list forward and backward and checks that
/// both walks visit `FLST_LEN` nodes and end at null.
pub fn flst_validate<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<bool, Stop> {
    let len = flst_get_len(io, space, base)?;
    let mut addr = flst_get_first(io, space, base)?;
    for _ in 0..len {
        if addr.is_null() {
            return Ok(false);
        }
        addr = flst_get_next_addr(io, space, addr)?;
    }
    if !addr.is_null() {
        return Ok(false);
    }
    let mut addr = flst_get_last(io, space, base)?;
    for _ in 0..len {
        if addr.is_null() {
            return Ok(false);
        }
        addr = flst_get_prev_addr(io, space, addr)?;
    }
    Ok(addr.is_null())
}

/// The addresses of the nodes of a list, first to last (test and
/// validation helper).
pub fn flst_collect<P: FilePages + ?Sized>(
    io: &mut P,
    space: SpaceId,
    base: FilAddr,
) -> Result<Vec<FilAddr>, Stop> {
    let len = flst_get_len(io, space, base)?;
    let mut out = Vec::with_capacity(len as usize);
    let mut addr = flst_get_first(io, space, base)?;
    while !addr.is_null() {
        if out.len() as u32 >= len {
            return Err(DbErr::Corruption.into());
        }
        out.push(addr);
        addr = flst_get_next_addr(io, space, addr)?;
    }
    if out.len() as u32 != len {
        return Err(DbErr::Corruption.into());
    }
    Ok(out)
}
