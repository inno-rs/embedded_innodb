//! Pages of compressed tablespaces in the buffer pool: the compressed-page
//! branches of `buf_flush_init_for_writing`, `buf_page_is_corrupted` and
//! `buf_zip_decompress` (Embedded InnoDB 1.0.6, `buf/buf0flu.c`,
//! `buf/buf0buf.c`).
//!
//! A page of a compressed space has two images in the pool: the
//! uncompressed `UNIV_PAGE_SIZE` frame and the `zip_size`-byte compressed
//! image ([`PageZipDes`]). Which one is authoritative depends on the page
//! type ([`zip_page_kind`]):
//!
//! * `FIL_PAGE_INDEX` pages are compressed B-tree pages: the image is the
//!   compressed page and the frame its decompressed form (kept in step by
//!   the page layer).
//! * `FIL_PAGE_TYPE_ZBLOB` / `ZBLOB2` pages are written straight into the
//!   image by the BLOB code; the frame is not used.
//! * File-space pages (`ALLOCATED`, `INODE`, `IBUF_BITMAP`, `FSP_HDR`,
//!   `XDES`) are "essentially uncompressed": the first `zip_size` bytes of
//!   the frame are the page; at write time they are copied into the image.

use crate::{
    buf::buf0checksum::BUF_NO_CHECKSUM_MAGIC,
    fil::fil0types::{
        FIL_PAGE_FILE_FLUSH_LSN, FIL_PAGE_LSN, FIL_PAGE_SPACE_OR_CHKSUM,
        FIL_PAGE_TYPE, FilPageType,
    },
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
    mach::mach0data::{
        mach_read_from_2, mach_read_from_4, mach_write_to_4, mach_write_to_8,
    },
    page::page0zip::{PageZipDes, page_zip_calc_checksum},
};

/// Which image of a compressed-space page holds its contents (module
/// docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipPageKind {
    /// A file-space page: the first `zip_size` bytes of the frame.
    Frame,
    /// A compressed index page or compressed BLOB page: the image.
    Image,
    /// Any other page type: not valid in a compressed space.
    Unknown,
}

/// The [`ZipPageKind`] of a page whose `FIL_PAGE_TYPE` is `page_type`.
///
/// ref: buf/buf0flu.c `buf_flush_init_for_writing` (the switch),
/// buf/buf0buf.c `buf_zip_decompress`.
pub fn zip_page_kind(page_type: u16) -> ZipPageKind {
    const ALLOCATED: u16 = FilPageType::Allocated as u16;
    const INODE: u16 = FilPageType::Inode as u16;
    const IBUF_BITMAP: u16 = FilPageType::IbufBitmap as u16;
    const FSP_HDR: u16 = FilPageType::FspHdr as u16;
    const XDES: u16 = FilPageType::Xdes as u16;
    const ZBLOB: u16 = FilPageType::ZBlob as u16;
    const ZBLOB2: u16 = FilPageType::ZBlob2 as u16;
    const INDEX: u16 = FilPageType::Index as u16;
    match page_type {
        ALLOCATED | INODE | IBUF_BITMAP | FSP_HDR | XDES => ZipPageKind::Frame,
        ZBLOB | ZBLOB2 | INDEX => ZipPageKind::Image,
        _ => ZipPageKind::Unknown,
    }
}

/// `fil_page_get_type` of a page image or frame.
pub fn fil_page_get_type(page: &[u8]) -> u16 {
    mach_read_from_2(&page[FIL_PAGE_TYPE..]) as u16
}

/// The compressed-page branch of `buf_flush_init_for_writing`, on an image
/// that already holds the page (`image.len()` = `zip_size`): stamps
/// `FIL_PAGE_LSN`, zeroes `FIL_PAGE_FILE_FLUSH_LSN` and stores the
/// compressed page checksum (`page_zip_calc_checksum`), or
/// `BUF_NO_CHECKSUM_MAGIC` with checksums off.
///
/// ref: buf/buf0flu.c `buf_flush_init_for_writing` (`page_zip_` branch).
pub fn buf_flush_init_for_writing_zip(
    image: &mut [u8],
    newest_lsn: Lsn,
    use_checksums: bool,
) {
    mach_write_to_8(&mut image[FIL_PAGE_LSN..], newest_lsn);
    image[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8].fill(0);
    let c = if use_checksums {
        page_zip_calc_checksum(image)
    } else {
        BUF_NO_CHECKSUM_MAGIC
    };
    mach_write_to_4(&mut image[FIL_PAGE_SPACE_OR_CHKSUM..], c);
}

/// The image to write for a compressed-space page, built into `out`
/// (`zip_size` bytes): the first `zip_size` bytes of `frame` for a
/// file-space page, else the compressed image `zip`. The page type is read
/// from the frame, as 1.0.6 does. Returns the kind; for
/// [`ZipPageKind::Unknown`] (1.0.6: `ut_error`, "the compressed page to be
/// written seems corrupt") `out` holds the compressed image.
pub fn zip_image_for_write(
    frame: &[u8],
    zip: &PageZipDes,
    out: &mut [u8],
) -> ZipPageKind {
    let n = zip.data.len();
    debug_assert_eq!(out.len(), n);
    let kind = zip_page_kind(fil_page_get_type(frame));
    match kind {
        ZipPageKind::Frame => out.copy_from_slice(&frame[..n]),
        ZipPageKind::Image | ZipPageKind::Unknown => {
            out.copy_from_slice(&zip.data)
        }
    }
    kind
}

/// The compressed-page branch of `buf_page_is_corrupted`: with checksums
/// on, a stored checksum that is neither `BUF_NO_CHECKSUM_MAGIC` nor the
/// compressed page checksum. (There is no LSN trailer on a compressed
/// page, so with checksums off nothing is checked.)
///
/// ref: buf/buf0buf.c `buf_page_is_corrupted` with `zip_size != 0`.
pub fn buf_page_is_corrupted_zip(image: &[u8], use_checksums: bool) -> bool {
    if !use_checksums {
        return false;
    }
    let stored = mach_read_from_4(&image[FIL_PAGE_SPACE_OR_CHKSUM..]);
    stored != BUF_NO_CHECKSUM_MAGIC && stored != page_zip_calc_checksum(image)
}

/// Decompress a compressed index page into `frame`.
///
/// The codec lands in phase A (`page_zip_decompress` in
/// `src/page/page0zip.rs`); until then a compressed index page cannot be
/// read and this reports "cannot decompress" (false), which the read paths
/// treat as a corrupt page.
fn decompress_index(zip: &mut PageZipDes, frame: &mut [u8]) -> bool {
    // codec lands in phase A
    let _ = (zip, frame);
    false
}

/// `buf_zip_decompress`: fill the uncompressed frame of a page of a
/// compressed space from its image `zip` (optionally verifying the
/// compressed page checksum first, as `check` asks). Index pages are
/// decompressed; file-space and compressed BLOB pages are copied into the
/// first `zip_size` bytes of the frame (the rest is zeroed). Returns false
/// for a checksum mismatch, a page that does not decompress or an unknown
/// page type.
///
/// ref: buf/buf0buf.c `buf_zip_decompress`.
pub fn buf_zip_decompress(
    zip: &mut PageZipDes,
    frame: &mut [u8],
    check: bool,
) -> bool {
    debug_assert_eq!(frame.len(), UNIV_PAGE_SIZE);
    if check {
        let stored = mach_read_from_4(&zip.data[FIL_PAGE_SPACE_OR_CHKSUM..]);
        let calc = page_zip_calc_checksum(&zip.data);
        if stored != calc {
            tracing::error!(
                "compressed page checksum mismatch: {stored} != {calc}"
            );
            return false;
        }
    }
    let ty = fil_page_get_type(&zip.data);
    if ty == FilPageType::Index as u16 {
        if decompress_index(zip, frame) {
            return true;
        }
        tracing::error!("unable to decompress a compressed index page");
        return false;
    }
    match zip_page_kind(ty) {
        ZipPageKind::Frame | ZipPageKind::Image => {
            let n = zip.data.len();
            frame[..n].copy_from_slice(&zip.data);
            frame[n..].fill(0);
            zip.reset_log();
            true
        }
        ZipPageKind::Unknown => {
            tracing::error!("unknown compressed page type {ty}");
            false
        }
    }
}

/// The read completion of a page of a compressed space whose
/// `zip_size`-byte image was read into `zip`: the corruption check
/// (`buf_page_is_corrupted` with `zip_size`), then `buf_zip_decompress`
/// into `frame`. A page whose header names another page is only warned
/// about, as in 1.0.6.
///
/// ref: buf/buf0buf.c `buf_page_io_complete` (`BUF_IO_READ`).
pub fn buf_zip_read_complete(
    id: crate::innodb::innodb0types::PageId,
    zip: &mut PageZipDes,
    frame: &mut [u8],
    use_checksums: bool,
) -> Result<(), crate::innodb::innodb0types::DbErr> {
    use crate::{
        fil::fil0types::{FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID, FIL_PAGE_OFFSET},
        innodb::innodb0types::DbErr,
    };
    if buf_page_is_corrupted_zip(&zip.data, use_checksums) {
        tracing::error!(%id, "compressed page failed the checksum check on read");
        return Err(DbErr::Corruption);
    }
    let space =
        mach_read_from_4(&zip.data[FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID..]);
    let page_no = mach_read_from_4(&zip.data[FIL_PAGE_OFFSET..]);
    if (space, page_no) != (id.space_id, id.page_no)
        && (space, page_no) != (0, 0)
    {
        tracing::warn!(%id, space, page_no, "page header names another page");
    }
    if !buf_zip_decompress(zip, frame, false) {
        tracing::error!(%id, "compressed page cannot be decompressed");
        return Err(DbErr::Corruption);
    }
    Ok(())
}
