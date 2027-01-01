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
//! [`Page`] is read-only apart from page creation: modifications go through
//! [`PageWrite`], whose `MtrPage` implementation logs each write
//! (`MLOG_1..8BYTES`, `MLOG_WRITE_STRING`); [`be`] holds the unlogged byte
//! helpers that redo apply and page initialisation use.

use std::ops::Range;

use zerocopy::big_endian::{U16, U32, U64};

use crate::{
    fil::fil0types::{FIL_PAGE_END_LSN_OLD_CHKSUM, FilHeader},
    innodb::innodb0types::{
        DbErr, Lsn, PageId, PageNo, SpaceId, UNIV_PAGE_SIZE,
    },
    mach::mach0data::{mach_read_from_1, mach_read_from_4, mach_write_to_1},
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

    /// A file address: [`Self::write_u32`] of the page number, and then
    /// [`Self::write_u16`] of the offset.
    fn write_addr(&mut self, off: usize, page_no: u32, byte_off: u16) {
        self.write_u32(off, page_no);
        self.write_u16(off + 4, byte_off);
    }

    /// The part `off..off + len` of this view, as a view of its own.
    fn sub(&mut self, off: usize, len: usize) -> Sub<&mut Self>
    where
        Self: Sized,
    {
        Sub::new(self, off, len)
    }

    /// Writes `v` to a header field at `off`; use [`set!`], which takes the
    /// offset and the type from the field.
    fn write_field<S, T: HeaderField>(
        &mut self,
        off: usize,
        _field: fn(&S) -> &T,
        v: T,
    ) where
        Self: Sized,
    {
        v.write_to(self, off)
    }
}

/// The types of header struct fields that [`set!`] can write: the integers,
/// each with the [`PageWrite`] call that stores it, and file addresses.
pub trait HeaderField {
    /// Writes the value at `off`.
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize);
}

impl HeaderField for u8 {
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize) {
        w.write_u8(off, self)
    }
}

impl HeaderField for U16 {
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize) {
        w.write_u16(off, self.get())
    }
}

impl HeaderField for U32 {
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize) {
        w.write_u32(off, self.get())
    }
}

impl HeaderField for U64 {
    fn write_to<W: PageWrite>(self, w: &mut W, off: usize) {
        w.write_u64(off, self.get())
    }
}

/// Writes one field of a header struct through a [`PageWrite`]:
/// `set!(page, IndexPage, page.n_recs, 7u16)`. The offset and the width
/// come from the field, so a value that is too wide does not compile. The
/// view must start where the struct does.
macro_rules! set {
    ($page:expr, $header:ty, $($field:ident).+, $v:expr) => {
        $page.write_field(
            ::std::mem::offset_of!($header, $($field).+),
            |h: &$header| &h.$($field).+,
            $v.into(),
        )
    };
}
pub(crate) use set;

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
    fn write_addr(&mut self, off: usize, page_no: u32, byte_off: u16) {
        (**self).write_addr(off, page_no, byte_off)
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
    fn write_addr(&mut self, off: usize, page_no: u32, byte_off: u16) {
        let o = self.at(off, 6);
        self.w.write_addr(o, page_no, byte_off)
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

/// A whole-page [`PageWrite`] that can also carry compound redo records
/// (`MLOG_UNDO_INSERT`, `MLOG_UNDO_HDR_CREATE`, ...): the physical change
/// is made by a closure on the raw frame and the record that describes it
/// is appended for the page. [`MtrPage`](crate::mtr::mtr0mtr::MtrPage)
/// logs; [`Unlogged`] drops the records.
pub trait PageLog: PageWrite {
    /// `f` changes the page and returns its value and the record (type
    /// and body) describing the change, or `None` if it changed nothing
    /// that needs a record.
    fn compound_with<R>(
        &mut self,
        f: impl FnOnce(
            &mut [u8],
        ) -> Result<
            (
                R,
                Option<(
                    crate::mtr::mtr0types::MlogType,
                    crate::log::log0recv::MlogBody,
                )>,
            ),
            DbErr,
        >,
    ) -> Result<R, DbErr>;

    /// `f` changes the page; the change is described by `(ty, body)`.
    fn compound<R>(
        &mut self,
        ty: crate::mtr::mtr0types::MlogType,
        body: crate::log::log0recv::MlogBody,
        f: impl FnOnce(&mut [u8]) -> Result<R, DbErr>,
    ) -> Result<R, DbErr> {
        self.compound_with(|p| Ok((f(p)?, Some((ty, body)))))
    }
}

impl<W: PageLog + ?Sized> PageLog for &mut W {
    fn compound_with<R>(
        &mut self,
        f: impl FnOnce(
            &mut [u8],
        ) -> Result<
            (
                R,
                Option<(
                    crate::mtr::mtr0types::MlogType,
                    crate::log::log0recv::MlogBody,
                )>,
            ),
            DbErr,
        >,
    ) -> Result<R, DbErr> {
        (**self).compound_with(f)
    }
}

impl PageLog for Unlogged<'_> {
    fn compound_with<R>(
        &mut self,
        f: impl FnOnce(
            &mut [u8],
        ) -> Result<
            (
                R,
                Option<(
                    crate::mtr::mtr0types::MlogType,
                    crate::log::log0recv::MlogBody,
                )>,
            ),
            DbErr,
        >,
    ) -> Result<R, DbErr> {
        f(self.0).map(|(r, _)| r)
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

    /// [`Self::log`] for the insert `rec` into `index`. There is one for each
    /// row, so the log of a mini-transaction gets its bytes at once.
    fn log_insert(
        &mut self,
        index: &crate::rem::rem0types::IndexDef,
        rec: crate::log::log0recv::InsertRec<&[u8]>,
    ) {
        let desc = crate::log::log0apply::mlog_index_desc(index);
        let rec = rec.to_owned();
        self.log(
            crate::log::log0recv::rec_insert_type(index),
            crate::log::log0recv::MlogBody::RecInsert { index: desc, rec },
        );
    }

    /// [`Self::log`] for the copy of records of `index` to an empty page.
    /// `inserts` has the short insert of each, as they are in the log.
    fn log_list_end_copy(
        &mut self,
        index: &crate::rem::rem0types::IndexDef,
        inserts: &[u8],
    ) {
        use crate::log::{log0apply, log0recv};
        let recs = log0recv::parse_short_inserts(inserts)
            .expect("inserts that were just written");
        let index_desc = log0apply::mlog_index_desc(index);
        self.log(
            log0recv::list_end_copy_type(index),
            log0recv::MlogBody::ListEndCopyCreated { index: index_desc, recs },
        );
    }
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

    /// The FIL header (ON_DISK.md section 2).
    #[inline]
    fn fil(&self) -> &FilHeader {
        FilHeader::of(self.as_bytes())
    }

    /// A trailer field; the length was checked.
    #[inline]
    fn fixed_u32(&self, off: usize) -> u32 {
        mach_read_from_4(&self.as_bytes()[off..off + 4])
    }

    /// `FIL_PAGE_SPACE_OR_CHKSUM`: the new-formula checksum (bytes 0..4).
    pub fn checksum(&self) -> u32 {
        self.fil().checksum.get()
    }
    /// `FIL_PAGE_OFFSET`: the page number.
    pub fn page_no(&self) -> PageNo {
        self.fil().page_no.get()
    }
    /// `FIL_PAGE_PREV`.
    pub fn prev(&self) -> PageNo {
        self.fil().prev.get()
    }
    /// `FIL_PAGE_NEXT`.
    pub fn next(&self) -> PageNo {
        self.fil().next.get()
    }
    /// `FIL_PAGE_LSN`: the 8-byte LSN of the newest modification.
    pub fn lsn(&self) -> Lsn {
        self.fil().lsn.get()
    }
    /// `FIL_PAGE_TYPE`.
    pub fn page_type(&self) -> u16 {
        self.fil().page_type.get()
    }
    /// `FIL_PAGE_FILE_FLUSH_LSN` (only meaningful on page 0 of space 0).
    pub fn flush_lsn(&self) -> Lsn {
        self.fil().file_flush_lsn.get()
    }
    /// `FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID`: the space id.
    pub fn space_id(&self) -> SpaceId {
        self.fil().space_id.get()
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
    /// The whole page, mutably: only for page creation
    /// ([`page_create`](crate::page::page0page::page_create)), whose
    /// writes are covered by an `MLOG_*_PAGE_CREATE` record. Every other
    /// modification goes through [`PageWrite`] (`MtrPage`).
    #[inline]
    pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut()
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
