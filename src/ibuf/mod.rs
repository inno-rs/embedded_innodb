//! The insert buffer (`ibuf/ibuf0ibuf.c`).
//!
//! Inserts into non-unique secondary index leaves that are not in the
//! buffer pool are buffered in a B-tree of the system tablespace (the
//! ibuf tree, root page 4, header page 3) and merged into the leaf when
//! it is next read. Bitmap pages track, per page, its free space, whether
//! entries are buffered for it and whether it belongs to the ibuf tree.

pub mod ibuf0bitmap;
pub mod ibuf0rec;
pub mod ibuf0types;

#[cfg(test)]
mod ibuf0bitmap_tests;
#[cfg(test)]
mod ibuf0rec_tests;
