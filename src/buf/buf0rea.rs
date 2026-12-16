//! Page reads into the buffer pool.
//!
//! ref: buf/buf0rea.c `buf_read_page_low` and buf/buf0buf.c
//! `buf_page_io_complete` (the corruption check). Read-ahead is not
//! implemented.

use tracing::error;

use crate::{
    buf::buf0checksum::buf_page_check,
    fil::fil0fil::Fil,
    innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
};

/// Read `page_id` from disk into an owned buffer and verify it.
///
/// Returns [`DbErr::Corruption`] if the page fails the 1.0.6 checksum /
/// LSN consistency check. The future is cancellation safe: it owns its
/// buffer and touches no shared state.
pub async fn read_page_verified(
    fil: &Fil,
    page_id: PageId,
    use_checksums: bool,
) -> Result<Vec<u8>, DbErr> {
    let data = fil.read(page_id.space_id, page_id.page_no, 0, UNIV_PAGE_SIZE).await?;
    let frame: &[u8; UNIV_PAGE_SIZE] =
        data.as_slice().try_into().map_err(|_| DbErr::IoError)?;
    if let Err(reason) = buf_page_check(frame, use_checksums) {
        error!("database page corruption in {page_id}: {reason}");
        return Err(DbErr::Corruption);
    }
    Ok(data)
}
