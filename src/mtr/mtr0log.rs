//! The mini-transaction's private redo buffer and the `mlog_*` writers.
//!
//! Every writer emits the exact 1.0.6 bytes: the record header is the type
//! byte, `compressed(space id)` and `compressed(page no)`, and bodies are
//! encoded by [`MlogRecord::encode`].
//!
//! ref: mtr/mtr0log.c, include/mtr0log.ic.

use crate::{
    innodb::innodb0types::{PageNo, SpaceId},
    log::log0recv::{
        IndexDesc, MlogBody, MlogRecord, ParseError, recv_parse_log_rec,
    },
    mach::mach0data::{mach_push_compressed, mach_push_dulint_compressed},
    mtr::mtr0types::{
        MLOG_BIGGEST_TYPE, MlogType, MtrLogMode, MtrLogMode::MtrLogNone,
    },
    page::page0types::Page,
    ut::ut0dbg::ut_ad,
    ut_panic,
};

/// `TRX_SYS_SPACE`.
const TRX_SYS_SPACE: SpaceId = 0;
/// `FSP_EXTENT_SIZE` (pages).
const FSP_EXTENT_SIZE: PageNo = 64;

/// Mini-transaction log buffer that stores log records for database operations.
pub(in crate::mtr) struct MLog {
    /// Buffer that stores the log records
    pub buf: Vec<u8>,
}

impl MLog {
    /// Creates a new empty mini-transaction log buffer.
    pub(in crate::mtr) fn new() -> Self {
        MLog { buf: Vec::new() }
    }

    /// Clears all log records from the buffer.
    pub(in crate::mtr) fn clear(&mut self) {
        self.buf.clear();
    }

    /// Appends the given bytes to the log buffer.
    pub(in crate::mtr) fn append(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Append a complete record.
    pub(in crate::mtr) fn push_record(&mut self, rec: &MlogRecord) {
        rec.encode(&mut self.buf);
    }

    /// Writes 1, 2 or 4 bytes to `page` at `offset` and logs
    /// `MLOG_nBYTES`: u16 offset, `compressed(val)`.
    ///
    /// ref: mtr/mtr0log.c `mlog_write_ulint`.
    pub(in crate::mtr) fn mlog_write_u32(
        &mut self,
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        offset: usize,
        val: u32,
        mlog_type: MlogType,
        log_mode: MtrLogMode,
    ) {
        let written = match mlog_type {
            MlogType::MLog1Byte => page.write_u8(offset, val as u8),
            MlogType::MLog2Bytes => page.write_u16(offset, val as u16),
            MlogType::MLog4Bytes => page.write_u32(offset, val),
            _ => ut_panic!("Invalid mlog type for u32 write: {:?}", mlog_type),
        };
        written.expect("mlog write offset inside the page");

        if log_mode == MtrLogNone {
            return;
        }
        let rec = MlogRecord::new(
            mlog_type,
            page.space_id(),
            page.page_no(),
            MlogBody::NBytes { offset: offset as u16, value: val },
        );
        self.push_record(&rec);
    }

    /// Writes 8 bytes to `page` at `offset` and logs `MLOG_8BYTES`: u16
    /// offset, dulint-compressed value.
    ///
    /// ref: mtr/mtr0log.c `mlog_write_dulint`.
    pub(in crate::mtr) fn mlog_write_uint64(
        &mut self,
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        offset: usize,
        val: u64,
        log_mode: MtrLogMode,
    ) {
        page.write_u64(offset, val)
            .expect("mlog write offset inside the page");
        if log_mode == MtrLogNone {
            return;
        }
        let rec = MlogRecord::new(
            MlogType::MLog8Bytes,
            page.space_id(),
            page.page_no(),
            MlogBody::EightBytes { offset: offset as u16, value: val },
        );
        self.push_record(&rec);
    }

    /// Copies `data` to `page` at `offset` and logs `MLOG_WRITE_STRING`:
    /// u16 offset, u16 length, bytes.
    ///
    /// ref: mtr/mtr0log.c `mlog_write_string`, `mlog_log_string`.
    pub(in crate::mtr) fn mlog_write_string(
        &mut self,
        page: &mut Page<impl AsRef<[u8]> + AsMut<[u8]>>,
        offset: usize,
        data: &[u8],
        log_mode: MtrLogMode,
    ) {
        page.write_bytes(offset, data)
            .expect("mlog write range inside the page");
        if log_mode == MtrLogNone {
            return;
        }
        let rec = MlogRecord::new(
            MlogType::MLogWriteString,
            page.space_id(),
            page.page_no(),
            MlogBody::WriteString {
                offset: offset as u16,
                data: data.to_vec(),
            },
        );
        self.push_record(&rec);
    }

    /// Appends `MLOG_MULTI_REC_END`.
    pub(in crate::mtr) fn mlog_multi_rec_end(&mut self) {
        self.buf.push(MlogType::MLogMultiRecEnd as u8);
    }

    /// Appends a dulint-compressed 64-bit value.
    ///
    /// ref: include/mtr0log.ic `mlog_catenate_dulint_compressed`.
    pub(in crate::mtr) fn mlog_catenate_u64_compressed(
        &mut self,
        val: u64,
        log_mode: MtrLogMode,
    ) {
        if log_mode != MtrLogNone {
            mach_push_dulint_compressed(&mut self.buf, val);
        }
    }

    /// Appends a compressed 32-bit value.
    ///
    /// ref: include/mtr0log.ic `mlog_catenate_ulint_compressed`.
    pub(in crate::mtr) fn mlog_catenate_ulint_compressed(
        &mut self,
        val: u32,
        log_mode: MtrLogMode,
    ) {
        if log_mode != MtrLogNone {
            mach_push_compressed(&mut self.buf, val);
        }
    }

    /// Appends `buf[offset..offset + len]`.
    ///
    /// ref: mtr/mtr0log.c `mlog_catenate_string`.
    pub(in crate::mtr) fn mlog_catenate_string(
        &mut self,
        buf: &[u8],
        offset: usize,
        len: usize,
        log_mode: MtrLogMode,
    ) {
        if log_mode != MtrLogNone {
            self.buf.extend_from_slice(&buf[offset..offset + len]);
        }
    }

    /// Writes the record header (type, `compressed(space id)`,
    /// `compressed(page no)`) at `log_pos`, truncating anything after it,
    /// and returns the position after the header.
    ///
    /// ref: include/mtr0log.ic `mlog_write_initial_log_record_fast`.
    pub(in crate::mtr) fn mlog_write_initial_log_record_fast(
        &mut self,
        page: &Page<impl AsRef<[u8]>>,
        mlog_type: MlogType,
        log_pos: usize,
    ) -> usize {
        self.buf.resize(log_pos, 0);
        self.buf.push(mlog_type as u8);
        mach_push_compressed(&mut self.buf, page.space_id());
        mach_push_compressed(&mut self.buf, page.page_no());
        self.buf.len()
    }

    /// Writes the header of a record whose body the caller appends.
    ///
    /// No record is written for pages 64..191 of the system space while
    /// the doublewrite buffer is being created (its pages are written
    /// directly and must not be redone).
    ///
    /// ref: mtr/mtr0log.c `mlog_write_initial_log_record`,
    /// include/mtr0log.ic `mlog_write_initial_log_record_fast`.
    pub(in crate::mtr) fn mlog_write_initial_log_record(
        &mut self,
        page: &Page<impl AsRef<[u8]>>,
        mlog_type: MlogType,
        log_mode: MtrLogMode,
        dblwr_create_in_progress: bool,
    ) {
        let t = mlog_type as u8;
        ut_ad!(t <= MLOG_BIGGEST_TYPE);
        ut_ad!(t > MlogType::MLog8Bytes as u8);
        if log_mode == MtrLogNone {
            return;
        }
        let page_no = page.page_no();
        if dblwr_create_in_progress
            && page.space_id() == TRX_SYS_SPACE
            && (FSP_EXTENT_SIZE..3 * FSP_EXTENT_SIZE).contains(&page_no)
        {
            return;
        }
        let pos = self.buf.len();
        self.mlog_write_initial_log_record_fast(page, mlog_type, pos);
    }

    /// Parse an `MLOG_WRITE_STRING` body (u16 offset, u16 length, bytes)
    /// and, if `page` is given, apply it. Returns the rest of `input`, or
    /// `None` if the body is incomplete or corrupt.
    ///
    /// ref: mtr/mtr0log.c `mlog_parse_string`.
    pub(in crate::mtr) fn mlog_parse_string<'a>(
        &mut self,
        input: &'a [u8],
        page: Option<&mut [u8]>,
    ) -> Option<&'a [u8]> {
        // Reuse the record parser on a synthetic header.
        let mut rec = vec![MlogType::MLogWriteString as u8, 0, 0];
        rec.extend_from_slice(input);
        let (r, len) = match recv_parse_log_rec(&rec) {
            Ok(v) => v,
            Err(ParseError::Incomplete | ParseError::Corrupt(_)) => {
                return None;
            }
            Err(ParseError::Unsupported(_)) => return None,
        };
        let MlogBody::WriteString { offset, data } = r.body else {
            return None;
        };
        if let Some(p) = page {
            let o = offset as usize;
            p[o..o + data.len()].copy_from_slice(&data);
        }
        Some(&input[len - 3..])
    }

    /// Writes the header of a record-level record and, for a record on a
    /// compact page, the index field description `index` (see
    /// [`mlog_index_desc`](crate::log::log0apply::mlog_index_desc)), then
    /// reserves `size` bytes for the caller's body; returns that area, or
    /// `None` if logging is off. Redundant pages pass `None`: no
    /// description is written for them.
    ///
    /// ref: mtr/mtr0log.c `mlog_open_and_write_index`.
    pub(in crate::mtr) fn mlog_open_and_write_index(
        &mut self,
        page: &Page<impl AsRef<[u8]>>,
        mlog_type: MlogType,
        index: Option<&IndexDesc>,
        size: usize,
        mtr_log_mode: MtrLogMode,
    ) -> Option<&mut [u8]> {
        if mtr_log_mode == MtrLogNone {
            return None;
        }
        let pos = self.buf.len();
        self.mlog_write_initial_log_record_fast(page, mlog_type, pos);
        if let Some(ix) = index {
            self.buf
                .extend_from_slice(&(ix.fields.len() as u16).to_be_bytes());
            self.buf.extend_from_slice(&ix.n_uniq.to_be_bytes());
            for f in &ix.fields {
                self.buf.extend_from_slice(&f.to_be_bytes());
            }
        }
        let after = self.buf.len();
        self.buf.resize(after + size, 0);
        Some(&mut self.buf[after..])
    }
}
