//! Typed, bounds-checked views over page bytes.
//!
//! [`Page<B>`] replaces the old raw-pointer `Page { ptr }`. It wraps any byte
//! buffer `B` (a `&[u8]`/`&mut [u8]` borrowed from a buffer-pool block, a
//! `Vec<u8>` in tests, later a page guard) in the style of smoltcp packets:
//!
//! - read accessors live in `impl<B: AsRef<[u8]>>`;
//! - writers live in `impl<B: AsRef<[u8]> + AsMut<[u8]>>`, so a view over a
//!   shared borrow cannot write;
//! - the constructor checks the length once and returns an error instead of
//!   panicking.
//!
//! All multi-byte integers are big-endian (`mach_*`), as in 1.0.6
//! (docs/compat/ON_DISK.md section 2). The FIL header and trailer accessors
//! are here; higher layers (index pages, FSP, lists, records) build their own
//! views on top. See docs/design/buffer-pool.md section 2.4.
//!
//! Raw setters are `pub(crate)`: until the logged-write PR (P4, `MtrPage`)
//! they are the interim way to modify a page (`INTERIM(P4)`, design Q14).

use std::ops::Range;

use crate::{
    fil::fil0types::{
        FIL_PAGE_END_LSN_OLD_CHKSUM, FIL_PAGE_FILE_FLUSH_LSN, FIL_PAGE_LSN,
        FIL_PAGE_NEXT, FIL_PAGE_OFFSET, FIL_PAGE_PREV, FIL_PAGE_SPACE_ID,
        FIL_PAGE_SPACE_OR_CHKSUM, FIL_PAGE_TYPE,
    },
    innodb::innodb0types::{
        DbErr, Lsn, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE,
    },
    mach::mach0data::{
        mach_read_from_1, mach_read_from_2, mach_read_from_4,
        mach_read_from_8, mach_write_to_1, mach_write_to_2, mach_write_to_4,
        mach_write_to_8,
    },
};

/// Returns `off..off + len` if it lies inside a buffer of `buf_len` bytes,
/// otherwise [`DbErr::Corruption`]. Never overflows.
#[inline]
pub fn checked_range(
    buf_len: usize,
    off: usize,
    len: usize,
) -> Result<Range<usize>, DbErr> {
    match off.checked_add(len) {
        Some(end) if end <= buf_len => Ok(off..end),
        _ => Err(DbErr::Corruption),
    }
}

/// Bounds-checked big-endian reads and writes on a byte slice. These are the
/// building blocks of every view; an offset that does not fit is reported as
/// [`DbErr::Corruption`] instead of panicking.
pub mod be {
    use super::checked_range;
    use crate::{
        innodb::innodb0types::DbErr,
        mach::mach0data::{
            mach_read_from_1, mach_read_from_2, mach_read_from_4,
            mach_read_from_8, mach_write_to_1, mach_write_to_2,
            mach_write_to_4, mach_write_to_8,
        },
    };

    #[inline]
    pub fn u8_at(b: &[u8], off: usize) -> Result<u8, DbErr> {
        Ok(mach_read_from_1(&b[checked_range(b.len(), off, 1)?]))
    }
    #[inline]
    pub fn u16_at(b: &[u8], off: usize) -> Result<u16, DbErr> {
        Ok(mach_read_from_2(&b[checked_range(b.len(), off, 2)?]))
    }
    #[inline]
    pub fn u32_at(b: &[u8], off: usize) -> Result<u32, DbErr> {
        Ok(mach_read_from_4(&b[checked_range(b.len(), off, 4)?]))
    }
    #[inline]
    pub fn u64_at(b: &[u8], off: usize) -> Result<u64, DbErr> {
        Ok(mach_read_from_8(&b[checked_range(b.len(), off, 8)?]))
    }
    #[inline]
    pub fn set_u8(b: &mut [u8], off: usize, v: u8) -> Result<(), DbErr> {
        let r = checked_range(b.len(), off, 1)?;
        mach_write_to_1(&mut b[r], v);
        Ok(())
    }
    #[inline]
    pub fn set_u16(b: &mut [u8], off: usize, v: u16) -> Result<(), DbErr> {
        let r = checked_range(b.len(), off, 2)?;
        mach_write_to_2(&mut b[r], v);
        Ok(())
    }
    #[inline]
    pub fn set_u32(b: &mut [u8], off: usize, v: u32) -> Result<(), DbErr> {
        let r = checked_range(b.len(), off, 4)?;
        mach_write_to_4(&mut b[r], v);
        Ok(())
    }
    #[inline]
    pub fn set_u64(b: &mut [u8], off: usize, v: u64) -> Result<(), DbErr> {
        let r = checked_range(b.len(), off, 8)?;
        mach_write_to_8(&mut b[r], v);
        Ok(())
    }
}

/// Writes to a page, or to a part of one ([`Sub`]).
///
/// The mini-transaction's [`MtrPage`](crate::mtr::mtr0mtr::MtrPage) logs
/// every write with the record `mlog_write_ulint` / `mlog_write_dulint` /
/// `mlog_write_string` emit in 1.0.6 (`MLOG_1BYTE`, `MLOG_2BYTES`,
/// `MLOG_4BYTES`, `MLOG_8BYTES`, `MLOG_WRITE_STRING`). [`Unlogged`] writes
/// without logging; it is for page initialization whose record is logged
/// separately, redo apply and tests (design 2.5). Offsets are relative to
/// the start of the view; a write outside it panics (a programming error).
pub trait PageWrite: AsRef<[u8]> {
    /// A 1-byte write (`MLOG_1BYTE`).
    fn write_u8(&mut self, off: usize, v: u8);
    /// A 2-byte big-endian write (`MLOG_2BYTES`).
    fn write_u16(&mut self, off: usize, v: u16);
    /// A 4-byte big-endian write (`MLOG_4BYTES`).
    fn write_u32(&mut self, off: usize, v: u32);
    /// An 8-byte big-endian write (`MLOG_8BYTES`).
    fn write_u64(&mut self, off: usize, v: u64);
    /// A byte string (`MLOG_WRITE_STRING`).
    fn write_bytes(&mut self, off: usize, b: &[u8]);

    /// The part `off..off + len` of this view, as a view of its own.
    fn sub(&mut self, off: usize, len: usize) -> Sub<&mut Self>
    where
        Self: Sized,
    {
        Sub::new(self, off, len)
    }
}

impl<W: PageWrite + ?Sized> PageWrite for &mut W {
    fn write_u8(&mut self, off: usize, v: u8) {
        (**self).write_u8(off, v)
    }
    fn write_u16(&mut self, off: usize, v: u16) {
        (**self).write_u16(off, v)
    }
    fn write_u32(&mut self, off: usize, v: u32) {
        (**self).write_u32(off, v)
    }
    fn write_u64(&mut self, off: usize, v: u64) {
        (**self).write_u64(off, v)
    }
    fn write_bytes(&mut self, off: usize, b: &[u8]) {
        (**self).write_bytes(off, b)
    }
}

/// The part `base..base + len` of a [`PageWrite`] view.
pub struct Sub<W> {
    w: W,
    base: usize,
    len: usize,
}

impl<W: PageWrite> Sub<W> {
    /// The part `base..base + len` of `w`. Panics if it does not fit.
    pub fn new(w: W, base: usize, len: usize) -> Self {
        assert!(
            base.checked_add(len).is_some_and(|e| e <= w.as_ref().len()),
            "sub-view {base}+{len} outside the page"
        );
        Sub { w, base, len }
    }

    fn at(&self, off: usize, n: usize) -> usize {
        assert!(
            off.checked_add(n).is_some_and(|e| e <= self.len),
            "write of {n} bytes at {off} outside a {}-byte view",
            self.len
        );
        self.base + off
    }
}

impl<W: PageWrite> AsRef<[u8]> for Sub<W> {
    fn as_ref(&self) -> &[u8] {
        &self.w.as_ref()[self.base..self.base + self.len]
    }
}

impl<W: PageWrite> PageWrite for Sub<W> {
    fn write_u8(&mut self, off: usize, v: u8) {
        let o = self.at(off, 1);
        self.w.write_u8(o, v)
    }
    fn write_u16(&mut self, off: usize, v: u16) {
        let o = self.at(off, 2);
        self.w.write_u16(o, v)
    }
    fn write_u32(&mut self, off: usize, v: u32) {
        let o = self.at(off, 4);
        self.w.write_u32(o, v)
    }
    fn write_u64(&mut self, off: usize, v: u64) {
        let o = self.at(off, 8);
        self.w.write_u64(o, v)
    }
    fn write_bytes(&mut self, off: usize, b: &[u8]) {
        let o = self.at(off, b.len());
        self.w.write_bytes(o, b)
    }
}

/// Unlogged [`PageWrite`] over a byte slice: page initialization whose
/// redo record is written separately, redo apply and tests only.
pub struct Unlogged<'a>(pub &'a mut [u8]);

impl AsRef<[u8]> for Unlogged<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

impl PageWrite for Unlogged<'_> {
    fn write_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }
    fn write_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_be_bytes());
    }
    fn write_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }
    fn write_u64(&mut self, off: usize, v: u64) {
        self.0[off..off + 8].copy_from_slice(&v.to_be_bytes());
    }
    fn write_bytes(&mut self, off: usize, b: &[u8]) {
        self.0[off..off + b.len()].copy_from_slice(b);
    }
}

/// Where a compound page operation (record insert, delete, list copy,
/// page create, ...) puts the redo records that describe it, as 1.0.6
/// writes them into `mtr->log`. The records are for the page being
/// modified; the caller adds its space id and page number
/// ([`crate::mtr::mtr0mtr::MtrPage::redo`]).
pub trait PageRedo {
    /// Whether records are wanted; [`NoLog`] (redo apply, scratch pages,
    /// `MTR_LOG_NONE` sections) says no, so they need not be built.
    fn enabled(&self) -> bool {
        true
    }

    /// Appends one record.
    fn log(
        &mut self,
        ty: crate::mtr::mtr0types::MlogType,
        body: crate::log::log0recv::MlogBody,
    );
}

/// A [`PageRedo`] that drops everything: redo apply (1.0.6 applies in an
/// `MTR_LOG_NONE` mtr), the parts of an operation 1.0.6 runs with
/// `MTR_LOG_NONE`, scratch pages and tests.
pub struct NoLog;

impl PageRedo for NoLog {
    fn enabled(&self) -> bool {
        false
    }

    fn log(
        &mut self,
        _: crate::mtr::mtr0types::MlogType,
        _: crate::log::log0recv::MlogBody,
    ) {
    }
}

impl PageRedo
    for Vec<(crate::mtr::mtr0types::MlogType, crate::log::log0recv::MlogBody)>
{
    fn log(
        &mut self,
        ty: crate::mtr::mtr0types::MlogType,
        body: crate::log::log0recv::MlogBody,
    ) {
        self.push((ty, body));
    }
}

/// `mlog_write_ulint(.., MLOG_1BYTE)` on a page whose records go to `r`.
pub fn mlog_write_u8(p: &mut [u8], r: &mut dyn PageRedo, off: usize, v: u8) {
    p[off] = v;
    r.log(
        crate::mtr::mtr0types::MlogType::MLog1Byte,
        crate::log::log0recv::MlogBody::NBytes {
            offset: off as u16,
            value: v.into(),
        },
    );
}

/// `mlog_write_ulint(.., MLOG_2BYTES)` on a page whose records go to `r`.
pub fn mlog_write_u16(p: &mut [u8], r: &mut dyn PageRedo, off: usize, v: u16) {
    p[off..off + 2].copy_from_slice(&v.to_be_bytes());
    r.log(
        crate::mtr::mtr0types::MlogType::MLog2Bytes,
        crate::log::log0recv::MlogBody::NBytes {
            offset: off as u16,
            value: v.into(),
        },
    );
}

/// `mlog_write_ulint(.., MLOG_4BYTES)` on a page whose records go to `r`.
pub fn mlog_write_u32(p: &mut [u8], r: &mut dyn PageRedo, off: usize, v: u32) {
    p[off..off + 4].copy_from_slice(&v.to_be_bytes());
    r.log(
        crate::mtr::mtr0types::MlogType::MLog4Bytes,
        crate::log::log0recv::MlogBody::NBytes {
            offset: off as u16,
            value: v,
        },
    );
}

/// `mlog_write_dulint` (`MLOG_8BYTES`) on a page whose records go to `r`.
pub fn mlog_write_u64(p: &mut [u8], r: &mut dyn PageRedo, off: usize, v: u64) {
    p[off..off + 8].copy_from_slice(&v.to_be_bytes());
    r.log(
        crate::mtr::mtr0types::MlogType::MLog8Bytes,
        crate::log::log0recv::MlogBody::EightBytes {
            offset: off as u16,
            value: v,
        },
    );
}

/// `mlog_write_string` (`MLOG_WRITE_STRING`) on a page whose records go
/// to `r`.
pub fn mlog_write_string(
    p: &mut [u8],
    r: &mut dyn PageRedo,
    off: usize,
    data: &[u8],
) {
    p[off..off + data.len()].copy_from_slice(data);
    r.log(
        crate::mtr::mtr0types::MlogType::MLogWriteString,
        crate::log::log0recv::MlogBody::WriteString {
            offset: off as u16,
            data: data.to_vec(),
        },
    );
}

/// Offset of the trailer's low 32 bits of the page LSN.
pub const FIL_PAGE_END_LSN_LOW: usize = UNIV_PAGE_SIZE - 4;

/// Offset of the trailer's old-formula checksum.
pub const FIL_PAGE_OLD_CHKSUM: usize =
    UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_OLD_CHKSUM;

/// A typed view over one `UNIV_PAGE_SIZE` page.
///
/// The length is checked once in [`Page::new_checked`]; after that every FIL
/// header/trailer accessor reads a fixed, in-bounds offset.
#[derive(Clone, Copy, Debug)]
pub struct Page<B> {
    buf: B,
}

impl<B: AsRef<[u8]>> Page<B> {
    /// Wraps `buf`. Fails with [`DbErr::Corruption`] unless it is exactly
    /// `UNIV_PAGE_SIZE` bytes.
    pub fn new_checked(buf: B) -> Result<Self, DbErr> {
        if buf.as_ref().len() != UNIV_PAGE_SIZE {
            return Err(DbErr::Corruption);
        }
        Ok(Page { buf })
    }

    /// Returns the wrapped buffer.
    pub fn into_inner(self) -> B {
        self.buf
    }

    /// The whole page.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.as_ref()
    }

    /// A shorter-lived read-only view of the same page.
    #[inline]
    pub fn as_ref_page(&self) -> Page<&[u8]> {
        Page { buf: self.buf.as_ref() }
    }

    /// Bounds-checked big-endian read of 1 byte at `off`.
    pub fn u8_at(&self, off: usize) -> Result<u8, DbErr> {
        be::u8_at(self.as_bytes(), off)
    }
    /// Bounds-checked big-endian read of 2 bytes at `off`.
    pub fn u16_at(&self, off: usize) -> Result<u16, DbErr> {
        be::u16_at(self.as_bytes(), off)
    }
    /// Bounds-checked big-endian read of 4 bytes at `off`.
    pub fn u32_at(&self, off: usize) -> Result<u32, DbErr> {
        be::u32_at(self.as_bytes(), off)
    }
    /// Bounds-checked big-endian read of 8 bytes at `off`.
    pub fn u64_at(&self, off: usize) -> Result<u64, DbErr> {
        be::u64_at(self.as_bytes(), off)
    }

    /// Bounds-checked sub-slice `off..off + len`.
    pub fn slice(&self, off: usize, len: usize) -> Result<&[u8], DbErr> {
        let r = checked_range(UNIV_PAGE_SIZE, off, len)?;
        Ok(&self.as_bytes()[r])
    }

    // ---- FIL header (ON_DISK.md section 2); offsets are constants, so
    // these cannot fail once the length was checked.

    #[inline]
    fn fixed_u16(&self, off: usize) -> u16 {
        mach_read_from_2(&self.as_bytes()[off..off + 2])
    }
    #[inline]
    fn fixed_u32(&self, off: usize) -> u32 {
        mach_read_from_4(&self.as_bytes()[off..off + 4])
    }
    #[inline]
    fn fixed_u64(&self, off: usize) -> u64 {
        mach_read_from_8(&self.as_bytes()[off..off + 8])
    }

    /// `FIL_PAGE_SPACE_OR_CHKSUM`: the new-formula checksum (bytes 0..4).
    pub fn checksum(&self) -> u32 {
        self.fixed_u32(FIL_PAGE_SPACE_OR_CHKSUM)
    }
    /// `FIL_PAGE_OFFSET`: the page number.
    pub fn page_no(&self) -> PageNo {
        self.fixed_u32(FIL_PAGE_OFFSET)
    }
    /// `FIL_PAGE_PREV`.
    pub fn prev(&self) -> PageNo {
        self.fixed_u32(FIL_PAGE_PREV)
    }
    /// `FIL_PAGE_NEXT`.
    pub fn next(&self) -> PageNo {
        self.fixed_u32(FIL_PAGE_NEXT)
    }
    /// `FIL_PAGE_LSN`: the 8-byte LSN of the newest modification.
    pub fn lsn(&self) -> Lsn {
        self.fixed_u64(FIL_PAGE_LSN)
    }
    /// `FIL_PAGE_TYPE`.
    pub fn page_type(&self) -> u16 {
        self.fixed_u16(FIL_PAGE_TYPE)
    }
    /// `FIL_PAGE_FILE_FLUSH_LSN` (only meaningful on page 0 of space 0).
    pub fn flush_lsn(&self) -> Lsn {
        self.fixed_u64(FIL_PAGE_FILE_FLUSH_LSN)
    }
    /// `FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID`: the space id.
    pub fn space_id(&self) -> SpaceId {
        self.fixed_u32(FIL_PAGE_SPACE_ID)
    }
    /// The page id stored in the FIL header.
    pub fn page_id(&self) -> PageId {
        PageId { space_id: self.space_id(), page_no: self.page_no() }
    }
    /// Trailer: the old-formula checksum (`UNIV_PAGE_SIZE - 8`).
    pub fn old_checksum(&self) -> u32 {
        self.fixed_u32(FIL_PAGE_OLD_CHKSUM)
    }
    /// Trailer: the low 32 bits of the page LSN (`UNIV_PAGE_SIZE - 4`).
    pub fn end_lsn_low(&self) -> u32 {
        self.fixed_u32(FIL_PAGE_END_LSN_LOW)
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> Page<B> {
    /// The whole page, mutably.
    // INTERIM(P4): raw page access; becomes MtrPage-only after P5.
    #[inline]
    pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut()
    }

    /// A shorter-lived mutable view of the same page.
    #[inline]
    pub(crate) fn as_mut_page(&mut self) -> Page<&mut [u8]> {
        Page { buf: self.buf.as_mut() }
    }

    /// Bounds-checked mutable sub-slice `off..off + len`.
    pub(crate) fn slice_mut(
        &mut self,
        off: usize,
        len: usize,
    ) -> Result<&mut [u8], DbErr> {
        let r = checked_range(UNIV_PAGE_SIZE, off, len)?;
        Ok(&mut self.as_bytes_mut()[r])
    }

    // ---- Raw (unlogged) setters. INTERIM(P4): these become the
    // implementation of MtrPage::write_u8/16/32/64 (MLOG_1..8BYTES) and are
    // then reachable only from page create/init, redo apply and tests.

    /// Raw 1-byte write (`MLOG_1BYTE` once logged).
    pub(crate) fn write_u8(&mut self, off: usize, v: u8) -> Result<(), DbErr> {
        be::set_u8(self.as_bytes_mut(), off, v)
    }
    /// Raw 2-byte big-endian write (`MLOG_2BYTES` once logged).
    pub(crate) fn write_u16(
        &mut self,
        off: usize,
        v: u16,
    ) -> Result<(), DbErr> {
        be::set_u16(self.as_bytes_mut(), off, v)
    }
    /// Raw 4-byte big-endian write (`MLOG_4BYTES` once logged).
    pub(crate) fn write_u32(
        &mut self,
        off: usize,
        v: u32,
    ) -> Result<(), DbErr> {
        be::set_u32(self.as_bytes_mut(), off, v)
    }
    /// Raw 8-byte big-endian write (`MLOG_8BYTES` once logged).
    pub(crate) fn write_u64(
        &mut self,
        off: usize,
        v: u64,
    ) -> Result<(), DbErr> {
        be::set_u64(self.as_bytes_mut(), off, v)
    }
    /// Raw byte-string write (`MLOG_WRITE_STRING` once logged).
    pub(crate) fn write_bytes(
        &mut self,
        off: usize,
        src: &[u8],
    ) -> Result<(), DbErr> {
        self.slice_mut(off, src.len())?.copy_from_slice(src);
        Ok(())
    }

    #[inline]
    fn fixed_set_u16(&mut self, off: usize, v: u16) {
        mach_write_to_2(&mut self.as_bytes_mut()[off..off + 2], v)
    }
    #[inline]
    fn fixed_set_u32(&mut self, off: usize, v: u32) {
        mach_write_to_4(&mut self.as_bytes_mut()[off..off + 4], v)
    }
    #[inline]
    fn fixed_set_u64(&mut self, off: usize, v: u64) {
        mach_write_to_8(&mut self.as_bytes_mut()[off..off + 8], v)
    }

    /// Sets `FIL_PAGE_SPACE_OR_CHKSUM`.
    pub(crate) fn set_checksum(&mut self, v: u32) {
        self.fixed_set_u32(FIL_PAGE_SPACE_OR_CHKSUM, v)
    }
    /// Sets `FIL_PAGE_OFFSET`.
    pub(crate) fn set_page_no(&mut self, v: PageNo) {
        self.fixed_set_u32(FIL_PAGE_OFFSET, v)
    }
    /// Sets `FIL_PAGE_PREV`.
    pub(crate) fn set_prev(&mut self, v: PageNo) {
        self.fixed_set_u32(FIL_PAGE_PREV, v)
    }
    /// Sets `FIL_PAGE_NEXT`.
    pub(crate) fn set_next(&mut self, v: PageNo) {
        self.fixed_set_u32(FIL_PAGE_NEXT, v)
    }
    /// Sets `FIL_PAGE_LSN`.
    pub(crate) fn set_lsn(&mut self, v: Lsn) {
        self.fixed_set_u64(FIL_PAGE_LSN, v)
    }
    /// Sets `FIL_PAGE_TYPE`.
    pub(crate) fn set_page_type(&mut self, v: u16) {
        self.fixed_set_u16(FIL_PAGE_TYPE, v)
    }
    /// Sets `FIL_PAGE_FILE_FLUSH_LSN`.
    pub(crate) fn set_flush_lsn(&mut self, v: Lsn) {
        self.fixed_set_u64(FIL_PAGE_FILE_FLUSH_LSN, v)
    }
    /// Sets the space id (`FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID`).
    pub(crate) fn set_space_id(&mut self, v: SpaceId) {
        self.fixed_set_u32(FIL_PAGE_SPACE_ID, v)
    }
    /// Sets the trailer's old-formula checksum.
    pub(crate) fn set_old_checksum(&mut self, v: u32) {
        self.fixed_set_u32(FIL_PAGE_OLD_CHKSUM, v)
    }
    /// Sets the trailer's low 32 bits of the page LSN.
    pub(crate) fn set_end_lsn_low(&mut self, v: u32) {
        self.fixed_set_u32(FIL_PAGE_END_LSN_LOW, v)
    }
    /// Zeroes the whole page.
    pub(crate) fn zero(&mut self) {
        self.as_bytes_mut().fill(0)
    }
}

/// Reads a 1-byte value at a constant offset of a slice that is known to be
/// long enough; used by sub-slice views after their constructor checked the
/// length.
#[inline]
pub(crate) fn fixed_u8(b: &[u8], off: usize) -> u8 {
    mach_read_from_1(&b[off..off + 1])
}

/// See [`fixed_u8`].
#[inline]
pub(crate) fn fixed_set_u8(b: &mut [u8], off: usize, v: u8) {
    mach_write_to_1(&mut b[off..off + 1], v)
}
