//! Crash recovery: the `recv_sys` of 1.0.6.
//!
//! [`recv_recovery_from_checkpoint_start`] reads the newest valid
//! checkpoint, scans the log group from the checkpoint LSN in
//! `RECV_SCAN_SIZE` chunks, parses complete mtr groups into a hash of
//! records per page, restores torn pages from the doublewrite buffer
//! before any record is applied, and returns the [`Log`] positioned after
//! the last complete mtr group, with a new checkpoint written.
//! [`Recovery::finish`] applies the hashed records page by page, in LSN
//! order, and writes the pages back through the doublewrite buffer. The pages
//! of a batch are read at the same time, and written at the same time.
//!
//! The end of the log is found exactly as in `recv_scan_log_recs`: a block
//! whose header number or checksum does not match its position, a block
//! left over from before the previous recovery (checkpoint number more
//! than 2^31 behind), or a block with `DATA_LEN < 512` ends the scan, and
//! an mtr group that does not end (with `MLOG_MULTI_REC_END`, for a
//! multi-record group) inside the scanned log is ignored.
//!
//! Differences from 1.0.6, none of which changes a byte written:
//!
//! * Pages are read and written through a [`PageStore`], not the buffer
//!   pool; 1.0.6 applies records when a page is read into the buffer pool
//!   (`recv_recover_page` from `buf_page_io_complete`), here
//!   [`Recovery::finish`] applies them all and writes the pages, which
//!   should be called before anything reads pages (dictionary boot).
//! * The insert buffer is not merged into recovered pages.
//! * Only one log group; no archive recovery, no `limit_lsn`.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use tracing::{error, info, warn};

#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
use crate::{
    buf::pool::dblwr::{DblwrArea, trx_sys_doublewrite_init_or_restore_pages},
    buf::{
        buf0checksum::{buf_flush_init_for_writing, buf_page_is_corrupted},
        buf0zip::{
            buf_flush_init_for_writing_zip, buf_page_is_corrupted_zip,
            buf_zip_decompress, zip_image_for_write,
        },
    },
    innodb::innodb0types::{DbErr, Lsn, UNIV_PAGE_SIZE},
    log::{
        log0apply::{RecvRecord, recv_recover_page, recv_recover_page_zip},
        log0block::{
            log_block_checksum_is_ok_or_old_format,
            log_block_convert_lsn_to_no, log_block_get_checkpoint_no,
            log_block_get_data_len, log_block_get_first_rec_group,
            log_block_get_flush_bit, log_block_get_hdr_no,
        },
        log0group::{Checkpoint, LogGroupGeometry, recv_find_max_checkpoint},
        log0log::{Log, LogState},
        log0recv::{
            ParseError, recv_calc_lsn_on_data_add, recv_parse_log_rec,
        },
        log0store::{PageBuf, PageStore, page_buf_zeroed},
        log0types::{
            LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE, LOG_BLOCK_TRL_SIZE,
            LOG_FILE_HDR_SIZE, LogFileHeaderBlock,
        },
    },
    mach::mach0data::mach_get_compressed_size,
    mtr::mtr0types::MlogType,
    os::{
        os0file::CreateMode,
        os0io::{IoBackend, IoFile},
    },
    trx::trx0sys::TRX_SYS_DOUBLEWRITE_BLOCK_SIZE,
    ut::{ut0probe::probe, ut0ut::join_all},
};

/// `RECV_PARSING_BUF_SIZE`: size of the parsing buffer. It grows for a larger
/// mini-transaction; 1.0.6 gives up then.
pub const RECV_PARSING_BUF_SIZE: usize = 2 * 1024 * 1024;
/// `RECV_SCAN_SIZE`: bytes of log read per scan step.
pub const RECV_SCAN_SIZE: usize = 4 * UNIV_PAGE_SIZE;
/// Bookkeeping bytes counted per hashed record, on top of its body, when
/// comparing the hash with [`RecoveryConfig::available_memory`].
const RECV_REC_OVERHEAD: usize = 64;

/// The files of the log group.
#[derive(Debug, Clone)]
pub struct LogFiles {
    files: Vec<Arc<dyn IoFile>>,
    geometry: LogGroupGeometry,
}

impl LogFiles {
    /// Open the `n_files` existing files `ib_logfile0 ..` in `dir`; they
    /// must all have the same size.
    pub async fn open(
        backend: &dyn IoBackend,
        dir: &Path,
        n_files: u64,
    ) -> Result<Self, DbErr> {
        let mut files = Vec::new();
        let mut size = None;
        for i in 0..n_files {
            let f = backend
                .open(
                    dir.join(format!("ib_logfile{i}")),
                    CreateMode::OsFileOpen,
                )
                .await?;
            let s = f.size().await?;
            if *size.get_or_insert(s) != s {
                error!(
                    "log file ib_logfile{i} is of different size {s} bytes than other log files"
                );
                return Err(DbErr::Error);
            }
            files.push(f);
        }
        let size = size.ok_or(DbErr::Error)?;
        if size <= LOG_FILE_HDR_SIZE as u64
            || size % LOG_BLOCK_SIZE as u64 != 0
        {
            error!(
                "log file size {size} is not a multiple of 512 above the header"
            );
            return Err(DbErr::Error);
        }
        Ok(Self::from_files(files, LogGroupGeometry::new(n_files, size)))
    }

    /// [`open`](Self::open) with the default (std) I/O backend.
    pub async fn open_in_dir(dir: &Path, n_files: u64) -> Result<Self, DbErr> {
        Self::open(&*crate::os::os0io::default_backend(), dir, n_files).await
    }

    /// Log files already open.
    pub fn from_files(
        files: Vec<Arc<dyn IoFile>>,
        geometry: LogGroupGeometry,
    ) -> Self {
        assert_eq!(files.len() as u64, geometry.n_files);
        Self { files, geometry }
    }

    /// The group geometry.
    pub fn geometry(&self) -> LogGroupGeometry {
        self.geometry
    }

    /// Read `[start_lsn, end_lsn)` of the log into `buf`, given that
    /// `group_lsn` is at real offset `group_offset`.
    ///
    /// ref: log/log0log.c `log_group_read_log_seg`.
    async fn read_log_seg(
        &self,
        buf: &mut [u8],
        mut start_lsn: Lsn,
        end_lsn: Lsn,
        group_lsn: Lsn,
        group_offset: u64,
    ) -> Result<(), DbErr> {
        let file_size = self.geometry.file_size;
        let mut pos = 0;
        while start_lsn != end_lsn {
            let source = self.geometry.calc_lsn_offset(
                start_lsn,
                group_lsn,
                group_offset,
            );
            let len = (end_lsn - start_lsn).min(file_size - source % file_size)
                as usize;
            let (file, offset) = self.geometry.file_and_offset(source);
            let data = self.files[file as usize]
                .read_exact_at(vec![0; len], offset)
                .await?;
            buf[pos..pos + len].copy_from_slice(&data);
            pos += len;
            start_lsn += len as Lsn;
        }
        Ok(())
    }

    /// Write `buf`, whole blocks of the log from `start_lsn`: the inverse of
    /// [`read_log_seg`](Self::read_log_seg).
    async fn write_log_seg(
        &self,
        mut buf: &[u8],
        mut start_lsn: Lsn,
        group_lsn: Lsn,
        group_offset: u64,
    ) -> Result<(), DbErr> {
        let file_size = self.geometry.file_size;
        while !buf.is_empty() {
            let source = self.geometry.calc_lsn_offset(
                start_lsn,
                group_lsn,
                group_offset,
            );
            let left = file_size - source % file_size;
            let (now, rest) = buf.split_at(buf.len().min(left as usize));
            let (file, offset) = self.geometry.file_and_offset(source);
            self.files[file as usize]
                .write_all_at(now.to_vec(), offset)
                .await?;
            start_lsn += now.len() as Lsn;
            buf = rest;
        }
        Ok(())
    }

    async fn fsync(&self) -> Result<(), DbErr> {
        #[cfg(test)]
        if is_planted(Plant::RecoveryWithoutLogSync) {
            return Ok(());
        }
        for f in &self.files {
            let synced = f.fsync().await;
            #[cfg(test)]
            if is_planted(Plant::RecoveryIgnoresLogSync) {
                continue;
            }
            synced?;
        }
        Ok(())
    }
}

/// Parameters of recovery.
#[derive(Debug, Clone)]
pub struct RecoveryConfig {
    /// `srv_use_checksums`.
    pub use_checksums: bool,
    /// Size of the log buffer of the returned [`Log`] (bytes).
    pub log_buf_size: usize,
    /// Hashed records may use this many bytes before a batch is applied
    /// during the scan (1.0.6: the buffer pool size less 256 pages).
    pub available_memory: usize,
    /// Smallest `FIL_PAGE_FILE_FLUSH_LSN` of the data files.
    pub min_flushed_lsn: Lsn,
    /// Largest `FIL_PAGE_FILE_FLUSH_LSN` of the data files.
    pub max_flushed_lsn: Lsn,
    /// `IB_RECOVERY_IGNORE_CORRUPT`: pages that fail the checks are left as
    /// they are, without the changes in the log, instead of ending the
    /// start.
    pub skip_damaged: bool,
}

impl RecoveryConfig {
    /// A configuration for a database whose data files record
    /// `flushed_lsn` (pass 0 if unknown: recovery then always runs).
    pub fn new(log_buf_size: usize, flushed_lsn: Lsn) -> Self {
        Self {
            use_checksums: true,
            log_buf_size,
            available_memory: 64 << 20,
            min_flushed_lsn: flushed_lsn,
            max_flushed_lsn: flushed_lsn,
            skip_damaged: false,
        }
    }
}

/// What a scan step found.
struct ScanStep {
    finished: bool,
    group_scanned_lsn: Lsn,
    more_data: bool,
    start_crash_recovery: bool,
}

/// `recv_sys_t`, for one log group.
#[derive(Debug)]
pub struct RecvSys {
    /// Parsing buffer (`buf`, `len` = its length).
    buf: Vec<u8>,
    /// Offset of the first unparsed byte in `buf`.
    recovered_offset: usize,
    /// LSN where parsing started.
    parse_start_lsn: Lsn,
    /// The log was scanned up to here.
    scanned_lsn: Lsn,
    /// Checkpoint number of the last scanned block.
    scanned_checkpoint_no: u32,
    /// The log was parsed up to here.
    recovered_lsn: Lsn,
    /// A record could not be parsed: nothing after it is applied.
    found_corrupt_log: bool,
    /// [`RecoveryConfig::skip_damaged`].
    skip_damaged: bool,
    /// `recv_needed_recovery`.
    needed_recovery: bool,
    /// [`RecoveryReport::max_space_id`].
    max_space_id: u32,
    /// Hashed records per `(space, page)`, in log order.
    addrs: BTreeMap<(u32, u32), Vec<RecvRecord>>,
    /// Approximate memory used by `addrs`.
    heap_size: usize,
    /// Pages written so far.
    n_pages_applied: usize,
    /// Apply batches so far.
    n_batches: usize,
}

impl RecvSys {
    /// The recovery system for a scan from `checkpoint_lsn`.
    pub fn new(checkpoint_lsn: Lsn) -> Self {
        Self {
            buf: Vec::with_capacity(RECV_PARSING_BUF_SIZE),
            recovered_offset: 0,
            parse_start_lsn: checkpoint_lsn,
            scanned_lsn: checkpoint_lsn,
            scanned_checkpoint_no: 0,
            recovered_lsn: checkpoint_lsn,
            found_corrupt_log: false,
            skip_damaged: false,
            needed_recovery: false,
            max_space_id: 0,
            addrs: BTreeMap::new(),
            heap_size: 0,
            n_pages_applied: 0,
            n_batches: 0,
        }
    }

    /// LSN after the last complete mtr group parsed.
    pub fn recovered_lsn(&self) -> Lsn {
        self.recovered_lsn
    }

    /// The hashed records, per page.
    pub fn hashed(&self) -> &BTreeMap<(u32, u32), Vec<RecvRecord>> {
        &self.addrs
    }

    /// ref: log/log0recv.c `recv_sys_add_to_parsing_buf`.
    fn add_to_parsing_buf(&mut self, block: &[u8], scanned_lsn: Lsn) -> bool {
        if self.parse_start_lsn == 0 {
            return false;
        }
        let data_len = log_block_get_data_len(block);
        let more_len = if self.parse_start_lsn >= scanned_lsn
            || self.scanned_lsn >= scanned_lsn
        {
            return false;
        } else if self.parse_start_lsn > self.scanned_lsn {
            scanned_lsn - self.parse_start_lsn
        } else {
            scanned_lsn - self.scanned_lsn
        } as usize;
        if more_len == 0 {
            return false;
        }
        let start_offset =
            data_len.saturating_sub(more_len).max(LOG_BLOCK_HDR_SIZE);
        let end_offset = data_len.min(LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE);
        if start_offset < end_offset {
            self.buf.extend_from_slice(&block[start_offset..end_offset]);
        }
        true
    }

    /// ref: log/log0recv.c `recv_sys_justify_left_parsing_buf`.
    fn justify_left_parsing_buf(&mut self) {
        self.buf.drain(..self.recovered_offset);
        self.recovered_offset = 0;
    }

    /// Scan the blocks of `buf`, which holds the log from `start_lsn`.
    ///
    /// ref: log/log0recv.c `recv_scan_log_recs` (up to the parsing).
    fn scan_log_recs(
        &mut self,
        buf: &[u8],
        start_lsn: Lsn,
        contiguous_lsn: &mut Lsn,
    ) -> ScanStep {
        debug_assert!(start_lsn.is_multiple_of(LOG_BLOCK_SIZE as Lsn));
        let mut finished = false;
        let mut more_data = false;
        let mut start_crash_recovery = false;
        let mut scanned_lsn = start_lsn;
        for block in buf.as_chunks::<LOG_BLOCK_SIZE>().0 {
            let no = log_block_get_hdr_no(block);
            if no != log_block_convert_lsn_to_no(scanned_lsn)
                || !log_block_checksum_is_ok_or_old_format(block)
            {
                if no == log_block_convert_lsn_to_no(scanned_lsn) {
                    warn!(
                        "log block at lsn {scanned_lsn} has an invalid checksum"
                    );
                }
                // Garbage or an incompletely written log block.
                finished = true;
                break;
            }
            if log_block_get_flush_bit(block) && scanned_lsn > *contiguous_lsn
            {
                *contiguous_lsn = scanned_lsn;
            }
            let data_len = log_block_get_data_len(block);
            let block_cp_no = log_block_get_checkpoint_no(block);
            if scanned_lsn + data_len as Lsn > self.scanned_lsn
                && self.scanned_checkpoint_no > 0
                && matches!(
                    self.scanned_checkpoint_no.wrapping_sub(block_cp_no),
                    1..0x8000_0000
                )
            {
                // Garbage from a log buffer flush made before the most
                // recent database recovery: the number never gets lower
                // in one log, but can wrap around. (1.0.6 ends only if it
                // is lower by more than 0x80000000.)
                finished = true;
                break;
            }
            if self.parse_start_lsn == 0
                && log_block_get_first_rec_group(block) > 0
            {
                self.parse_start_lsn =
                    scanned_lsn + log_block_get_first_rec_group(block) as Lsn;
                self.scanned_lsn = self.parse_start_lsn;
                self.recovered_lsn = self.parse_start_lsn;
            }
            scanned_lsn += data_len as Lsn;
            if scanned_lsn > self.scanned_lsn {
                if !self.needed_recovery {
                    info!(
                        "log scan progressed past the checkpoint lsn {}",
                        self.scanned_lsn
                    );
                    self.needed_recovery = true;
                    start_crash_recovery = true;
                }
                if !self.found_corrupt_log {
                    more_data = self.add_to_parsing_buf(block, scanned_lsn);
                }
                self.scanned_lsn = scanned_lsn;
                self.scanned_checkpoint_no = block_cp_no;
            }
            if data_len < LOG_BLOCK_SIZE {
                // Log data for this group ends here.
                finished = true;
                break;
            }
        }
        ScanStep {
            finished,
            group_scanned_lsn: scanned_lsn,
            more_data,
            start_crash_recovery,
        }
    }

    fn report_corrupt_log(&mut self, error: &ParseError) {
        self.found_corrupt_log = true;
        error!(
            "corrupt log record at lsn {} ({error:?}); log records after it are not applied",
            self.recovered_lsn
        );
    }

    /// Hash one record, unless its tablespace does not exist.
    ///
    /// ref: log/log0recv.c `recv_add_to_hash_table`.
    fn add_to_hash_table<S: PageStore>(
        &mut self,
        store: &S,
        rec: crate::log::log0recv::MlogRecord,
        len: usize,
        start_lsn: Lsn,
        end_lsn: Lsn,
    ) {
        if !store.space_exists(rec.space) {
            return;
        }
        let body_len = len
            - 1
            - mach_get_compressed_size(rec.space)
            - mach_get_compressed_size(rec.page_no);
        self.heap_size += body_len + RECV_REC_OVERHEAD;
        self.addrs
            .entry((rec.space, rec.page_no))
            .or_default()
            .push(RecvRecord { rec, start_lsn, end_lsn, body_len });
    }

    /// Parse the complete mtr groups in the parsing buffer and hash their
    /// records.
    ///
    /// ref: log/log0recv.c `recv_parse_log_recs`.
    fn parse_log_recs<S: PageStore>(&mut self, store: &S) {
        loop {
            let data = &self.buf[self.recovered_offset..];
            let Some(&first) = data.first() else { return };
            if first & crate::mtr::mtr0types::MLOG_SINGLE_REC_FLAG != 0
                || first == MlogType::MLogDummyRecord as u8
            {
                let old_lsn = self.recovered_lsn;
                let (rec, len) = match recv_parse_log_rec(data) {
                    Ok(r) => r,
                    Err(ParseError::Incomplete) => return,
                    Err(e) => return self.report_corrupt_log(&e),
                };
                let new_recovered_lsn =
                    recv_calc_lsn_on_data_add(old_lsn, len as u64);
                if new_recovered_lsn > self.scanned_lsn {
                    // The record continues in a block not scanned yet.
                    return;
                }
                self.recovered_offset += len;
                self.recovered_lsn = new_recovered_lsn;
                self.max_space_id = self.max_space_id.max(rec.space);
                match rec.ty {
                    MlogType::MLogDummyRecord => {}
                    // In crash recovery file operations are not replayed.
                    MlogType::MLogFileCreate
                    | MlogType::MLogFileCreate2
                    | MlogType::MLogFileRename
                    | MlogType::MLogFileDelete => {}
                    _ => self.add_to_hash_table(
                        store,
                        rec,
                        len,
                        old_lsn,
                        new_recovered_lsn,
                    ),
                }
            } else {
                // Check that the whole group is in the buffer.
                let mut recs = Vec::new();
                let mut total_len = 0;
                loop {
                    match recv_parse_log_rec(&data[total_len..]) {
                        Ok((rec, len)) => {
                            total_len += len;
                            let end = rec.ty == MlogType::MLogMultiRecEnd;
                            if rec.single_rec {
                                return self.report_corrupt_log(&ParseError::Corrupt("single-record flag inside a multi-record group"));
                            }
                            recs.push((rec, len));
                            if end {
                                break;
                            }
                        }
                        Err(ParseError::Incomplete) => return,
                        Err(e) => return self.report_corrupt_log(&e),
                    }
                }
                let new_recovered_lsn = recv_calc_lsn_on_data_add(
                    self.recovered_lsn,
                    total_len as u64,
                );
                if new_recovered_lsn > self.scanned_lsn {
                    return;
                }
                for (rec, len) in recs {
                    let old_lsn = self.recovered_lsn;
                    self.max_space_id = self.max_space_id.max(rec.space);
                    self.recovered_offset += len;
                    self.recovered_lsn =
                        recv_calc_lsn_on_data_add(old_lsn, len as u64);
                    if rec.ty != MlogType::MLogMultiRecEnd {
                        self.add_to_hash_table(
                            store,
                            rec,
                            len,
                            old_lsn,
                            new_recovered_lsn,
                        );
                    }
                }
            }
        }
    }

    /// Apply all hashed records and write their pages (through the
    /// doublewrite buffer if there is one). Returns the number of pages
    /// written. That includes pages that have all the changes already: if
    /// an fsync has failed before the restart, they are in the page cache
    /// only, and count as clean.
    ///
    /// ref: log/log0recv.c `recv_apply_hashed_log_recs`, `recv_recover_page`;
    /// buf/buf0flu.c (the flush of the recovered pages).
    pub async fn apply_hashed_log_recs<S: PageStore>(
        &mut self,
        store: &S,
        dblwr: Option<DblwrArea>,
        use_checksums: bool,
    ) -> Result<usize, DbErr> {
        let addrs = std::mem::take(&mut self.addrs);
        self.heap_size = 0;
        if addrs.is_empty() {
            return Ok(0);
        }
        self.n_batches += 1;
        info!(
            "starting an apply batch of log records to {} pages",
            addrs.len()
        );
        let batch_size = 2 * TRX_SYS_DOUBLEWRITE_BLOCK_SIZE as usize;
        // Nothing is done for a page whose .ibd file is missing.
        let mut addrs =
            addrs.into_iter().filter(|(id, _)| store.space_exists(id.0));
        let mut n_written = 0;
        loop {
            let batch: Vec<_> = addrs.by_ref().take(batch_size).collect();
            if batch.is_empty() {
                break;
            }
            n_written +=
                self.apply_batch(store, dblwr, use_checksums, batch).await?;
        }
        self.n_pages_applied += n_written;
        Ok(n_written)
    }

    /// Reads the pages `addrs` at the same time, applies their records one
    /// page after the other, and writes them. Each page has only its own
    /// records, so the order of the reads and writes doesn't matter.
    async fn apply_batch<S: PageStore>(
        &self,
        store: &S,
        dblwr: Option<DblwrArea>,
        use_checksums: bool,
        addrs: Vec<((u32, u32), Vec<RecvRecord>)>,
    ) -> Result<usize, DbErr> {
        let reads = addrs.iter().map(|((s, p), _)| store.read_page(*s, *p));
        let pages = join_all(reads).await;
        let mut batch: Vec<(u32, u32, PageBuf)> =
            Vec::with_capacity(addrs.len());
        for (((space, page_no), recs), page) in addrs.into_iter().zip(pages) {
            let mut page = page?;
            let zip_size = store.zip_size(space);
            let damaged = match zip_size {
                0 => buf_page_is_corrupted(&page, use_checksums),
                n => {
                    buf_page_is_corrupted_zip(&page[..n], use_checksums)
                        || self.skip_damaged && !decompresses(&page[..n])
                }
            };
            let is_new =
                zip_size == 0 && recs[0].rec.ty == MlogType::MLogInitFilePage;
            if damaged && !is_new && self.skip_damaged {
                // 1.0.6 applies the log to it, and it looks sound then.
                warn!(
                    "force_recovery: space {space} page {page_no} is damaged, \
                     and stays without its changes in the log"
                );
                continue;
            }
            if zip_size != 0 {
                recv_recover_zip_page(
                    &mut page,
                    zip_size,
                    space,
                    page_no,
                    &recs,
                    use_checksums,
                )?;
                batch.push((space, page_no, page));
                continue;
            }
            if damaged && is_new {
                // A new page of which only a part was written, because the
                // disk was full. The log has all of it.
                page.fill(0);
            } else if damaged {
                error!(
                    "database page corruption on disk: space {space} page {page_no}"
                );
                return Err(DbErr::Corruption);
            }
            let result = recv_recover_page(&mut page[..], &recs, 0).map_err(|e| {
                error!("applying the log to space {space} page {page_no} failed: {e}");
                DbErr::Corruption
            })?;
            if let Some((_, end_lsn)) = result.modified {
                buf_flush_init_for_writing(&mut page, end_lsn, use_checksums);
            }
            batch.push((space, page_no, page));
        }
        write_batch(store, dblwr, &mut batch).await
    }
}

/// Whether the compressed page `image` can be decompressed, or was never
/// written.
fn decompresses(image: &[u8]) -> bool {
    let mut zip = crate::page::page0zip::PageZipDes::new(image.len());
    zip.data.copy_from_slice(image);
    image.iter().all(|&b| b == 0)
        || buf_zip_decompress(&mut zip, &mut page_buf_zeroed()[..], false)
}

/// `recv_recover_page` on a page of a compressed tablespace: `page`
/// holds its `zip_size`-byte file image (followed by zeros). The image is
/// checked and decompressed as the buffer pool reads it, the records are
/// applied to the frame and, for a compressed index page, to the
/// compressed page, and `page` is replaced by the image to write (the
/// compressed page, or the frame of a file-space page) when the records
/// changed the page. Returns whether they did.
///
/// ref: log/log0recv.c `recv_recover_page`; buf/buf0buf.c
/// `buf_page_io_complete`, `buf_zip_decompress`; buf/buf0flu.c
/// `buf_flush_init_for_writing`.
pub fn recv_recover_zip_page(
    page: &mut [u8; UNIV_PAGE_SIZE],
    zip_size: usize,
    space: u32,
    page_no: u32,
    recs: &[RecvRecord],
    use_checksums: bool,
) -> Result<bool, DbErr> {
    use crate::page::page0zip::PageZipDes;
    let image = &page[..zip_size];
    // A page never written (past the end of the written part of the
    // file) reads as zeros: it is initialized by the log.
    let never_written = image.iter().all(|&b| b == 0);
    if !never_written && buf_page_is_corrupted_zip(image, use_checksums) {
        error!(
            "database page corruption on disk: space {space} compressed page {page_no}"
        );
        return Err(DbErr::Corruption);
    }
    let mut zip = PageZipDes::new(zip_size);
    zip.data.copy_from_slice(image);
    let mut frame = page_buf_zeroed();
    if !never_written && !buf_zip_decompress(&mut zip, &mut frame[..], false) {
        error!(
            "space {space} compressed page {page_no} cannot be decompressed"
        );
        return Err(DbErr::Corruption);
    }
    let result = recv_recover_page_zip(&mut frame[..], Some(&mut zip), recs, 0)
        .map_err(|e| {
            error!(
                "applying the log to space {space} compressed page {page_no} failed: {e}"
            );
            DbErr::Corruption
        })?;
    let Some((_, end_lsn)) = result.modified else { return Ok(false) };
    page.fill(0);
    zip_image_for_write(&frame[..], &zip, &mut page[..zip_size]);
    buf_flush_init_for_writing_zip(
        &mut page[..zip_size],
        end_lsn,
        use_checksums,
    );
    Ok(true)
}

async fn write_batch<S: PageStore>(
    store: &S,
    dblwr: Option<DblwrArea>,
    batch: &mut Vec<(u32, u32, PageBuf)>,
) -> Result<usize, DbErr> {
    let n = batch.len();
    if n == 0 {
        return Ok(0);
    }
    #[cfg(test)]
    let dblwr = dblwr.filter(|_| !is_planted(Plant::RecoveryWithoutCopies));
    if let Some(d) = dblwr {
        let pages: Vec<_> =
            batch.iter().map(|(s, p, b)| (*s, *p, &**b)).collect();
        d.write_pages(store, &pages).await?;
    } else {
        let writes = batch.iter().map(|(s, p, b)| store.write_page(*s, *p, b));
        join_all(writes).await.into_iter().collect::<Result<(), _>>()?;
        store.flush().await?;
    }
    batch.clear();
    Ok(n)
}

/// Recovery in progress: the log is open, the records not yet applied.
#[derive(Debug)]
pub struct Recovery {
    /// The log, positioned after the last complete mtr group.
    pub log: Log,
    /// The recovery system with the hashed records.
    pub recv_sys: RecvSys,
    /// The doublewrite buffer, if the database has one.
    pub doublewrite: Option<DblwrArea>,
    /// The checkpoint recovery started from.
    pub checkpoint: Checkpoint,
    /// LSN up to which valid log blocks were found.
    pub scanned_lsn: Lsn,
    /// `srv_start_lsn`: the recovered LSN, or the checkpoint LSN if no
    /// recovery was needed.
    pub start_lsn: Lsn,
    use_checksums: bool,
}

/// What recovery did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    /// The checkpoint LSN recovery started from.
    pub checkpoint_lsn: Lsn,
    /// LSN after the last complete mtr group (where the log continues).
    pub recovered_lsn: Lsn,
    /// Whether the database was not shut down normally.
    pub needed_recovery: bool,
    /// Whether a corrupt record stopped parsing early.
    pub found_corrupt_log: bool,
    /// Pages written by the apply batches.
    pub n_pages_applied: usize,
    /// Number of apply batches.
    pub n_batches: usize,
    /// The highest tablespace id in the log since the checkpoint. A new file
    /// must get a higher one, also if the tablespace is gone: until the next
    /// checkpoint, recovery would apply these records to the new file. (1.0.6
    /// doesn't look at them.)
    pub max_space_id: u32,
}

impl Recovery {
    /// Whether the log has records after the checkpoint (the database
    /// was not shut down normally).
    pub fn needed_recovery(&self) -> bool {
        self.recv_sys.needed_recovery
    }

    /// Apply the remaining hashed records and write the pages; returns the
    /// log and a report.
    ///
    /// ref: log/log0recv.c `recv_recovery_from_checkpoint_finish` (up to
    /// the rollback of recovered transactions, which is the caller's).
    pub async fn finish<S: PageStore>(
        mut self,
        store: &S,
    ) -> Result<(Log, RecoveryReport), DbErr> {
        self.recv_sys
            .apply_hashed_log_recs(store, self.doublewrite, self.use_checksums)
            .await?;
        if self.recv_sys.found_corrupt_log {
            warn!(
                "the log file may have been corrupt and it is possible that the log scan or parsing did not proceed far enough in recovery"
            );
        }
        let report = RecoveryReport {
            checkpoint_lsn: self.checkpoint.lsn,
            recovered_lsn: self.recv_sys.recovered_lsn,
            needed_recovery: self.recv_sys.needed_recovery,
            found_corrupt_log: self.recv_sys.found_corrupt_log,
            n_pages_applied: self.recv_sys.n_pages_applied,
            n_batches: self.recv_sys.n_batches,
            max_space_id: self.recv_sys.max_space_id,
        };
        probe!(PagesRecovered { up_to: report.recovered_lsn });
        Ok((self.log, report))
    }
}

/// Start recovery from the newest valid checkpoint of `files`.
///
/// ref: log/log0recv.c `recv_recovery_from_checkpoint_start_func`,
/// `recv_find_max_checkpoint`, `recv_recover_from_ibbackup`,
/// `recv_group_scan_log_recs`, `recv_init_crash_recovery`,
/// `recv_synchronize_groups`.
pub async fn recv_recovery_from_checkpoint_start<S: PageStore>(
    files: LogFiles,
    store: &S,
    cfg: &RecoveryConfig,
) -> Result<Recovery, DbErr> {
    let geometry = files.geometry;
    let file0 = files.files[0].clone();
    let mut header =
        file0.read_exact_at(vec![0; LOG_FILE_HDR_SIZE], 0).await?;
    let Some((cp, field)) = recv_find_max_checkpoint(&header) else {
        error!("no valid checkpoint found in the log");
        return Err(DbErr::Error);
    };
    let checkpoint_block = header[field..field + LOG_BLOCK_SIZE].to_vec();

    // ref: recv_recover_from_ibbackup.
    let created_by = &mut LogFileHeaderBlock::of_mut(&mut header).created_by;
    if created_by.starts_with(b"ibbackup") {
        info!(
            "the log file was created by ibbackup --apply-log; wiping the label"
        );
        created_by[..4].fill(b' ');
        file0.write_all_at(header[..LOG_BLOCK_SIZE].to_vec(), 0).await?;
    }

    let mut recv = RecvSys::new(cp.lsn);
    recv.skip_damaged = cfg.skip_damaged;
    let mut doublewrite = None;
    let mut contiguous_lsn = cp.lsn - cp.lsn % LOG_BLOCK_SIZE as Lsn;

    // ref: recv_group_scan_log_recs.
    let mut buf = vec![0u8; RECV_SCAN_SIZE];
    let mut start_lsn = contiguous_lsn;
    let mut group_scanned_lsn;
    loop {
        let end_lsn = start_lsn + RECV_SCAN_SIZE as Lsn;
        files
            .read_log_seg(
                &mut buf,
                start_lsn,
                end_lsn,
                cp.lsn,
                u64::from(cp.offset),
            )
            .await?;
        let step = recv.scan_log_recs(&buf, start_lsn, &mut contiguous_lsn);
        group_scanned_lsn = step.group_scanned_lsn;
        if step.start_crash_recovery {
            // ref: recv_start_crash_recovery.
            info!(
                "database was not shut down normally; starting crash recovery"
            );
            doublewrite = trx_sys_doublewrite_init_or_restore_pages(
                store,
                true,
                cp.lsn,
                cfg.use_checksums,
            )
            .await?;
        }
        if recv.needed_recovery {
            // If only the process ended, the log may not be durable yet. It
            // must be before a page that is made from it. An fsync alone is
            // not enough: if one has failed, the log is in the page cache
            // only, and counts as clean.
            let len = (group_scanned_lsn - start_lsn) as usize;
            let blocks = &buf[..len.next_multiple_of(LOG_BLOCK_SIZE)];
            files
                .write_log_seg(blocks, start_lsn, cp.lsn, cp.offset.into())
                .await?;
        }
        if step.more_data && !recv.found_corrupt_log {
            recv.parse_log_recs(store);
            if recv.heap_size > cfg.available_memory {
                files.fsync().await?;
                recv.apply_hashed_log_recs(
                    store,
                    doublewrite,
                    cfg.use_checksums,
                )
                .await?;
            }
            if recv.recovered_offset > RECV_PARSING_BUF_SIZE / 4 {
                recv.justify_left_parsing_buf();
            }
        }
        if step.finished {
            break;
        }
        start_lsn = end_lsn;
    }
    if recv.needed_recovery {
        files.fsync().await?;
    }

    // The log is durable up to a checkpoint before the checkpoint is written,
    // so what is missing here was overwritten or damaged. 1.0.6 prints the
    // message and goes on with an empty log, although commits can be lost.
    // Nothing has been written to the data files yet.
    if group_scanned_lsn < cp.lsn {
        error!(
            "the log scan stopped at lsn {group_scanned_lsn}, below the checkpoint lsn {}",
            cp.lsn
        );
        error!(
            "the log that recovery needs is missing, so committed changes \
             can be lost. Restore a backup, or start with \
             force_recovery=6 to save what is left"
        );
        return Err(DbErr::Corruption);
    }

    // The engine would write over the log behind the record. 1.0.6 does, and
    // advises to check the tables.
    if recv.found_corrupt_log && !cfg.skip_damaged {
        error!(
            "the log is damaged at lsn {}, so committed changes behind it \
             can be lost. Restore a backup, or start with \
             force_recovery=1 to go on without them",
            recv.recovered_lsn
        );
        return Err(DbErr::Corruption);
    }

    // ref: recv_init_crash_recovery.
    if cp.lsn != cfg.max_flushed_lsn || cp.lsn != cfg.min_flushed_lsn {
        if cp.lsn < cfg.max_flushed_lsn {
            warn!(
                "the log sequence number {} in the ib_logfiles is lower than the flushed lsn {}..{} in the data files",
                cp.lsn, cfg.min_flushed_lsn, cfg.max_flushed_lsn
            );
        }
        if !recv.needed_recovery {
            info!(
                "the log sequence number in the data files does not match the log; starting crash recovery"
            );
            recv.needed_recovery = true;
            doublewrite = trx_sys_doublewrite_init_or_restore_pages(
                store,
                true,
                cp.lsn,
                cfg.use_checksums,
            )
            .await?;
        }
    }
    if !recv.needed_recovery {
        doublewrite = trx_sys_doublewrite_init_or_restore_pages(
            store,
            false,
            cp.lsn,
            cfg.use_checksums,
        )
        .await?;
    }

    if recv.recovered_lsn < cp.lsn {
        error!(
            "recovered lsn {} is below the checkpoint lsn {}",
            recv.recovered_lsn, cp.lsn
        );
        return Err(DbErr::Error);
    }
    if !recv.needed_recovery && cp.lsn != recv.recovered_lsn {
        error!(
            "no recovery needed, but the log continues past the checkpoint"
        );
        return Err(DbErr::Error);
    }

    // ref: recv_synchronize_groups. Read the last, incomplete block.
    let lsn = recv.recovered_lsn;
    probe!(LogRecovered { checkpoint: cp.lsn, up_to: lsn });
    let block_lsn = lsn - lsn % LOG_BLOCK_SIZE as Lsn;
    let mut last_block = vec![0u8; LOG_BLOCK_SIZE];
    files
        .read_log_seg(
            &mut last_block,
            block_lsn,
            block_lsn + LOG_BLOCK_SIZE as Lsn,
            cp.lsn,
            u64::from(cp.offset),
        )
        .await?;
    let group_lsn_offset =
        geometry.calc_lsn_offset(lsn, cp.lsn, u64::from(cp.offset));

    // Write the checkpoint info again with the next checkpoint number
    // (log_groups_write_checkpoint_info), into the checkpoint buffer as
    // recv_find_max_checkpoint left it.
    let mut state = LogState::recovered(
        cfg.log_buf_size,
        geometry,
        lsn,
        &last_block,
        cp.lsn,
        cp.no + 1,
        group_lsn_offset,
    );
    state.checkpoint_buf.copy_from_slice(&checkpoint_block);
    if let Some((slot, block)) = state.prepare_checkpoint(cp.lsn, true) {
        file0.write_all_at(block.to_vec(), slot as u64).await?;
        file0.fsync().await?;
    }
    // The next number is `cp.no + 2`, which no block in the files has:
    // `scan_log_recs` relies on it. (1.0.6 sets it back to `cp.no + 1`, so
    // that a new block can look like one of before the recovery.)
    state.complete_checkpoint();

    let start_lsn = if recv.needed_recovery { lsn } else { cp.lsn };
    Ok(Recovery {
        log: Log::from_recovered(state, files.files),
        recv_sys: recv,
        doublewrite,
        checkpoint: cp,
        scanned_lsn: group_scanned_lsn,
        start_lsn,
        use_checksums: cfg.use_checksums,
    })
}
