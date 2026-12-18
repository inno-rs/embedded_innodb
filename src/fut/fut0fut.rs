//! File-based utilities (`fut/fut0fut.c`): access to pages by
//! `(space, page)` address.
//!
//! [`FilePages`] is the page source the on-disk list code ([`super::fut0lst`])
//! and file-space management (`fsp`) run on. It plays the role of
//! `buf_page_get(.., RW_X_LATCH, mtr)` / `fut_get_ptr` in 1.0.6: the
//! returned slice is the page frame, and writes through it are the page
//! modifications of the current mini-transaction.
//!
//! INTERIM(P4): writes through [`FilePages::page_mut`] are unlogged raw
//! writes (resolved Q14 in `docs/design/buffer-pool.md`). Every write in
//! `fut` and `fsp` goes through `page_mut`, so switching to logged writes is
//! a matter of implementing this trait on the mini-transaction
//! (`mtr.page_mut(slot)`).

use crate::innodb::innodb0types::{DbErr, PageNo, SpaceId};

/// A source of page frames addressed by `(space, page_no)`.
pub trait FilePages {
    /// The frame of page `page_no` of `space`, for reading.
    fn page(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&[u8], DbErr>;

    /// The frame of page `page_no` of `space`, for modification
    /// (x-latched in 1.0.6).
    fn page_mut(
        &mut self,
        space: SpaceId,
        page_no: PageNo,
    ) -> Result<&mut [u8], DbErr>;
}
