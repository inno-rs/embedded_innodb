//! Support for the buffer-pool benchmarks (`benches/buf_pool.rs`): the
//! crate-internal types a bench needs, and a data file to read through a
//! pool. Not a stable API.

use std::sync::Arc;

pub use crate::{
    fil::{fil0fil::Fil, fil0types::FilType},
    innodb::innodb0types::{PageId, UNIV_PAGE_SIZE},
};

/// A temp dir holding space 1 with `pages` zero-filled pages (valid with
/// checksums off), registered in a fresh `Fil`.
pub struct BenchSpace {
    _dir: tempfile::TempDir,
    /// The data files.
    pub fil: Arc<Fil>,
    /// The space id.
    pub space: u32,
}

impl BenchSpace {
    /// Create the space. The file is written once, so it starts in the OS
    /// page cache and misses measure the pool rather than the device.
    pub fn new(pages: u32) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("t1.ibd");
        std::fs::write(&path, vec![0u8; pages as usize * UNIV_PAGE_SIZE])
            .expect("write data file");
        let fil = Arc::new(Fil::new(100));
        let space = 1;
        assert!(fil.space_create("t1", space, 0, FilType::FilTablespace));
        assert!(fil.node_create(
            path.to_str().expect("utf-8 path"),
            pages as usize,
            space,
            false
        ));
        Self { _dir: dir, fil, space }
    }

    /// Page `n` of the space.
    pub fn page(&self, n: u32) -> PageId {
        PageId { space_id: self.space, page_no: n }
    }
}

impl std::fmt::Debug for BenchSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BenchSpace").field("space", &self.space).finish()
    }
}
