use std::sync::Arc;

use strum_macros::Display;

/// # Transaction Undo Log Management
///
/// This module implements the transaction undo log functionality for the embedded InnoDB database.
/// Undo logs are used to store information about database modifications that allow the system to:
///
/// - Roll back transactions that are explicitly rolled back by the user
/// - Maintain ACID properties by providing atomicity and durability
/// - Support multi-version concurrency control (MVCC) by maintaining old versions of records
///
/// The undo log is organized as a set of pages that contain undo records. Each undo record
/// contains information about a specific modification (insert, update, or delete) that can
/// be used to reverse the operation if needed.
///
/// There are two types of undo logs:
/// - Insert undo logs: Used for rolling back inserts
/// - Update undo logs: Used for rolling back updates and deletes
///
/// The undo log pages are managed within rollback segments, which are allocated from tablespaces.
use crate::fil::fil0types::{FSEG_PAGE_DATA, FilPageType};
use crate::{
    data::data0types::DTuple,
    dict::dict0types::Index,
    fsp::fsp0fsp::FLST_NODE_SIZE,
    innodb::innodb0types::{PageNo, SpaceId, TrxId, UNIV_PAGE_SIZE},
    mach::mach0data::{
        mach_dulint_write_much_compressed, mach_write_compressed,
        mach_write_to_2,
    },
    mtr::{
        mtr0mtr::Mtr,
        mtr0types::{
            MlogType::{MLogUndoInit, MLogUndoInsert},
            MtrLogMode::{MtrLogModeAll, MtrLogShortInserts},
        },
    },
    page::page0types::{Page, be},
    trx::{trx0rec::TRX_UNDO_INSERT_REC, trx0trx::Trx, trx0types::UndoRecord},
    ut::ut0dbg::ut_ad,
};

/// Type of undo log segment
/// Undo entries for insert.
const TRX_UNDO_INSERT: usize = 1;

/// Undo entries for updates and deletion markings.
const TRX_UNDO_UPDATE: usize = 2;

/// States of UndoLogSegment
/// Contains an undo log of an active transaction.
const TRX_UNDO_ACTIVE: usize = 1;

/// Cached for quick reuse.
const TRX_UNDO_CACHED: usize = 2;

/// Insert undo segment can be freed.
const TRX_UNDO_TO_FREE: usize = 3;

/// Update undo segment will not be reused. It can be freed in purge when all undo data in it has been removed.
const TRX_UNDO_TO_PURGE: usize = 4;

/// Contains an undo log segment of a prepared transaction.
const TRX_UNDO_PREPARED: usize = 5;

/// The offset of the undo log on pages of the undo log.
const TRX_UNDO_PAGE_HDR: usize = FSEG_PAGE_DATA;

/// Transaction undo log page headers.
/// TRX_UNDO_INSERT or TRX_UNDO_UPDATE
pub const TRX_UNDO_PAGE_TYPE: usize = 0;

/// Byte offset where the undo log records for the latest transaction start on this page. The first page for undo update log can contain several undo logs.
pub const TRX_UNDO_PAGE_START: usize = 2;

/// Byte offset of the first free byte on each undo log page.
pub const TRX_UNDO_PAGE_FREE: usize = 4;

/// The file list node in the chain of undo log pages.
pub const TRX_UNDO_PAGE_NODE: usize = 6;

/// Size of the Transaction Undo log header size in bytes.
pub const TRX_UNDO_PAGE_HDR_SIZE: usize = 6 + FLST_NODE_SIZE;

/// Undo log header
/// Transaction Id
pub const TRX_UNDO_TRX_ID: usize = 0;

/// Transaction number of the transaction. It is only defined if the log in a history list.
pub const TRX_UNDO_TRX_NO: usize = 8;

/// True if the transaction may have done some delete markings of the records, and thus a purge is necessary. This is only defined in the update log.
pub const TRX_UNDO_DEL_MARKS: usize = 16;

/// Offset of the first undo log record of the header page. Purge operation may remove undo log record from the log start, and therefore this is not necessarily the same as this log header end offset.
pub const TRX_UNDO_LOG_START: usize = 18;

/// True if undo log header includes X/Open XA transaction idenitifier.
pub const TRX_UNDO_XID_EXISTS: usize = 20;

/// Identifier of the table if the preceding field is true.
pub const TRX_UNDO_TABLE_ID: usize = 22;

/// Offset of the next undo log header on the page. 0, if none.
pub const TRX_UNDO_NEXT_LOG: usize = 30;

/// Offset of the prev undo log header on the page. 0, if none.
pub const TRX_UNDO_PREV_LOG: usize = 32;

/// If the log is put to the history list, the file list node is here.
pub const TRX_UNDO_HISTORY_NODE: usize = 34;

/// A typed view of an undo log page (`FIL_PAGE_UNDO_LOG`).
///
/// `B` is the whole page; reads work on any `B: AsRef<[u8]>`, writes need
/// `B: AsMut<[u8]>`.
pub struct UndoPage<B> {
    page: Page<B>,
}

impl<B: AsRef<[u8]>> UndoPage<B> {
    /// Wraps a page view.
    pub fn new(page: Page<B>) -> Self {
        Self { page }
    }

    /// The page number in the FIL header.
    pub fn page_get_page_no(&self) -> PageNo {
        self.page.page_no()
    }

    /// The page bytes.
    pub fn page_bytes(&self) -> &[u8] {
        self.page.as_bytes()
    }

    /// `TRX_UNDO_PAGE_TYPE`.
    pub fn page_get_undo_type(&self) -> TrxUndoType {
        let val = self
            .page
            .u16_at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE)
            .expect("constant offset inside the page");
        match val as usize {
            TRX_UNDO_INSERT => TrxUndoType::UndoInsert,
            TRX_UNDO_UPDATE => TrxUndoType::UndoUpdate,
            _ => TrxUndoType::Unknown,
        }
    }

    /// `TRX_UNDO_PAGE_FREE`.
    pub fn page_get_first_free(&self) -> usize {
        self.page
            .u16_at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE)
            .expect("constant offset inside the page") as usize
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> UndoPage<B> {
    /// The page bytes, mutably. INTERIM(P4): raw access.
    pub(crate) fn page_bytes_mut(&mut self) -> &mut [u8] {
        self.page.as_bytes_mut()
    }

    /// Sets `TRX_UNDO_PAGE_FREE`. INTERIM(P4): unlogged.
    pub fn page_set_first_free(&mut self, val: usize) {
        self.page
            .write_u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, val as u16)
            .expect("constant offset inside the page");
    }

    pub fn trx_undo_page_init(
        &mut self,
        undo_type: TrxUndoType,
        mtr: &mut Mtr,
    ) {
        let hdr_end = (TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE) as u16;
        let page = &mut self.page;
        // Constant offsets inside the page: these writes cannot fail.
        // Set the undo page type (insert or update)
        let _ = page.write_u16(
            TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE,
            undo_type.clone() as u16,
        );
        // Initialize the start and free pointers to point after the header
        let _ =
            page.write_u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START, hdr_end);
        let _ =
            page.write_u16(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, hdr_end);
        // Set the page type to UndoLog
        page.set_page_type(FilPageType::UndoLog as u16);

        // Log the initialization in the mini-transaction log
        mtr.write_initial_log_record(&self.page, MLogUndoInit, MtrLogModeAll);

        // Log the undo type
        // ref: trx/trx0undo.c `trx_undo_page_init_log`.
        mtr.catenate_ulint_compressed(undo_type as u32);
    }

    pub fn trx_undo_page_report_insert(
        &mut self,
        trx: Arc<Trx>,
        index: Arc<Index>,
        dtuple: &DTuple,
        mtr: &mut Mtr,
    ) {
        ut_ad!(index.is_clustered());
        ut_ad!(self.page_get_undo_type() == TrxUndoType::UndoInsert);

        let free_location = self.page_get_first_free();
        ut_ad!(free_location < UNIV_PAGE_SIZE);

        // The record is written into rec[..]; a free pointer read from a
        // corrupt page that leaves no room is reported, not a panic.
        let Some(rec) = self.page.as_bytes_mut().get_mut(free_location..)
        else {
            tracing::error!(
                "undo page free pointer {free_location} is corrupt"
            );
            return;
        };
        let written = write_insert_undo_rec(rec, &trx, &index, dtuple);
        let Some(next_free_location) = written else {
            tracing::error!("undo record does not fit on the page");
            return;
        };

        // 6. Update the value of the free location.
        self.page_set_first_free(next_free_location);

        // 7. Write the log entry to the log.
        self.trx_undo_page_add_undo_rec_log(
            free_location,
            next_free_location,
            mtr,
        );
    }

    pub fn trx_undo_page_add_undo_rec_log(
        &mut self,
        old_free: usize,
        new_free: usize,
        mtr: &mut Mtr,
    ) {
        mtr.write_initial_log_record(
            &self.page,
            MLogUndoInsert,
            MtrLogShortInserts,
        );

        // Write the newly created page contents to the log.
        mtr.catenate_string(&self.page, old_free + 2, new_free - old_free - 4);
    }
}

/// Writes an insert undo record at the start of `rec` and returns the
/// value the port stores as the next free offset (the record length; see
/// ON_DISK.md section 10 row 31), or `None` if it does not fit.
fn write_insert_undo_rec(
    rec: &mut [u8],
    trx: &Trx,
    index: &Index,
    dtuple: &DTuple,
) -> Option<usize> {
    // Worst-case encodings: compressed u32 5 bytes, much-compressed u64 11
    // bytes.
    let mut offset = 0usize;
    // 0. Leave 2 bytes for storing the offset to the next log record.
    // It can only be calculated if we know the size of the current record.
    offset += 2;

    // 1. Write general parameters of the undo record.
    *rec.get_mut(offset)? = TRX_UNDO_INSERT_REC as u8;
    offset += 1;

    // 2. Write undo no
    // ref: trx/trx0rec.c `trx_undo_page_report_insert`.
    offset += mach_dulint_write_much_compressed(
        rec.get_mut(offset..offset + 11)?,
        trx.get_undo_no(),
    );

    // 3. Write table id.
    let table_id = index.get_table().get_id();
    offset += mach_dulint_write_much_compressed(
        rec.get_mut(offset..offset + 11)?,
        table_id.0,
    );

    // 4. Store the fields required to uniquely determine the record to be
    // inserted in the clustered index.
    for i in 0..index.get_n_unique_in_tree() {
        let dfield = dtuple.dtuple_get_nth_field(i);
        let field_length = dfield.dfield_get_len();

        let field_length_val = match dfield.dfield_is_null() {
            true => u32::MAX,
            false => field_length as u32,
        };

        offset += mach_write_compressed(
            rec.get_mut(offset..offset + 5)?,
            field_length_val,
        );

        // Write the data.
        if !dfield.dfield_is_null() {
            let data = dfield.dfield_get_data();
            rec.get_mut(offset..offset + data.len())?.copy_from_slice(data);
            offset += data.len();
        }
    }

    // 5. Set the previous ptr for the next log record.
    mach_write_to_2(rec.get_mut(..2)?, offset as u16);
    Some(offset)
}

#[repr(u16)]
#[derive(Display, Clone, Debug, Eq, PartialEq)]
pub enum TrxUndoType {
    /// Undo log for insert operations
    UndoInsert = TRX_UNDO_INSERT as u16,
    /// Undo log for update and delete operations
    UndoUpdate = TRX_UNDO_UPDATE as u16,
    /// Unknown type of undo type.
    Unknown = u16::MAX,
}

/// Represents the state of an undo log.
///
/// The undo log can be in different states depending on the transaction's
/// progress and the system's management of undo logs.
#[repr(u16)]
#[derive(Display)]
// Variant names mirror the original InnoDB constants.
#[allow(clippy::enum_variant_names)]
pub enum TrxUndoState {
    /// The undo log is being used by an active transaction
    UndoActive = TRX_UNDO_ACTIVE as u16,
    /// The undo log is cached for quick reuse
    UndoCached = TRX_UNDO_CACHED as u16,
    /// The insert undo log can be freed
    UndoToFree = TRX_UNDO_TO_FREE as u16,
    /// The update undo log will not be reused and can be purged when all data is removed
    UndoToPurge = TRX_UNDO_TO_PURGE as u16,
    /// The undo log belongs to a prepared transaction (in two-phase commit)
    UndoPrepared = TRX_UNDO_PREPARED as u16,
}

/// Represents a transaction undo log.
///
/// An undo log is a sequence of undo records that describe how to undo
/// the changes made by a transaction. Each transaction has its own undo log,
/// which is used for rollback operations and for maintaining MVCC.
pub struct TrxUndo {
    /// Undo log slot number within a rollback segment.
    id: usize,

    /// Transaction undo type (insert or update).
    undo_type: TrxUndoType,

    /// State of the undo log (active, cached, to free, etc.).
    undo_state: TrxUndoState,

    /// Relevant only in the undo update log. This is true if the transaction may have deleted records because of a delete of a row or update of an indexed field. Purge is necessary. This is also true if the transaction has updated an externally stored field.
    del_marks: bool,

    /// Id of the transaction assigned to the undo log.
    trx_id: TrxId,

    /// SpaceId of the undo log.
    space_id: SpaceId,

    /// Page number of the header page in the undo log.
    hdr_page_no: PageNo,
}

impl TrxUndo {
    /// Creates a new transaction undo log with default values.
    ///
    /// # Returns
    ///
    /// A new TrxUndo instance initialized with default values
    pub fn new() -> Self {
        Self {
            id: 0,
            undo_type: TrxUndoType::UndoInsert,
            undo_state: TrxUndoState::UndoActive,
            del_marks: false,
            trx_id: TrxId(0),
            space_id: 0,
            hdr_page_no: 0,
        }
    }

    /// Get the next record in the undo log.
    ///
    /// This method retrieves the next undo record in the sequence from the current one.
    ///
    /// # Arguments
    ///
    /// * `rec` - The current undo record
    /// * `page_no` - The page number where the record is located
    /// * `offset` - The offset within the page
    /// * `mtr` - The mini-transaction for logging
    ///
    /// # Returns
    ///
    /// The next undo record in the sequence
    pub fn get_next_rec(
        &self,
        rec: &UndoRecord,
        page_no: PageNo,
        offset: usize,
        mtr: &mut Mtr,
    ) -> UndoRecord {
        UndoRecord {}
    }

    /// Return the end offset of the undo log record of the specified undo log on the page.
    ///
    /// This method determines where an undo record ends on a page, which is necessary
    /// for traversing the undo log.
    ///
    /// # Arguments
    ///
    /// * `undo_page` - The undo page containing the record
    /// * `page_no` - The page number to check
    /// * `offset` - The offset of the undo record
    ///
    /// # Returns
    ///
    /// The end offset of the undo record on the page
    pub fn trx_undo_page_get_end(
        &self,
        undo_page: &UndoPage<impl AsRef<[u8]>>,
        page_no: PageNo,
        offset: usize,
    ) -> usize {
        if page_no == undo_page.page_get_page_no() {
            let end = match be::u16_at(undo_page.page_bytes(), offset) {
                Ok(end) => end,
                Err(_) => return undo_page.page_get_first_free(),
            };
            if end == 0 {
                // If the end offset is 0, use the free space pointer
                undo_page.page_get_first_free()
            } else {
                end as usize
            }
        } else {
            // If we're checking a different page, use the free space pointer
            undo_page.page_get_first_free()
        }
    }

    /// Get the start offset of the undo log records of the specified undo log on the page.
    ///
    /// This method determines where undo records start on a page, which is necessary
    /// for traversing the undo log.
    ///
    /// # Arguments
    ///
    /// * `undo_page` - The undo page to check
    /// * `page_no` - The page number to check
    /// * `offset` - The offset within the page
    ///
    /// # Returns
    ///
    /// The start offset of the undo records on the page
    pub fn trx_undo_page_get_start(
        &self,
        undo_page: &UndoPage<impl AsRef<[u8]>>,
        page_no: PageNo,
        offset: usize,
    ) -> usize {
        if page_no == undo_page.page_get_page_no() {
            // If we're checking the same page, read the start offset from the header
            offset
                .checked_add(TRX_UNDO_LOG_START)
                .and_then(|o| be::u16_at(undo_page.page_bytes(), o).ok())
                .map_or(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE, |v| {
                    v as usize
                })
        } else {
            // If we're checking a different page, use the default start position
            TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE
        }
    }
}
