//! Consistent read views (`read/`, `row/row0vers.c`).
//!
//! * [`read0read`]: read views: which transactions' changes a consistent
//!   read sees, the view list, cursor views and the purge view.
//! * [`row0vers`]: building the version of a clustered index record that
//!   a read view sees, from the undo logs, through the
//!   [`VersionBuilder`](row0vers::VersionBuilder) hook of the row layer.

pub mod read0read;
pub(crate) mod read0read_tests;
pub mod row0vers;
