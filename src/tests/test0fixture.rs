use std::sync::{Arc, Mutex};

use crate::{
    buf::{
        buf0buf::BufPool,
        buf0dblwr::{
            DOUBLE_WRITE_BUFFER_SIZE, DoubleWriteBuffer, WriteBuffer,
        },
        buf0flu::BufFlush,
        buf0lru::BufLRU,
        buf0rea::BufRea,
    },
    dict::dict0dict::Dict,
    fil::fil0fil::Fil,
    fsp::fsp0fsp::Fsp,
    innodb::innodb0types::UNIV_PAGE_SIZE,
    log::log0log::Log,
};

/// Common fixture for tests.
pub struct CommonFixture {
    pub fil: Arc<Fil>,
    pub buf_rea: Arc<Mutex<BufRea>>,
    pub buf_lru: Arc<Mutex<BufLRU>>,
    pub buf_pool: Arc<BufPool>,
    pub buf_pool_mut: Arc<Mutex<BufPool>>,
    pub fsp: Arc<Mutex<Fsp>>,
    pub dict: Arc<Dict>,
}

impl CommonFixture {
    // TODO(buf-rewrite): buffer pool types are shared via Arc but are not
    // Send/Sync; revisit when the buf layer is rewritten.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new() -> Self {
        let fil = Arc::new(Fil::new(1));
        let block = Box::new(WriteBuffer([0u8; DOUBLE_WRITE_BUFFER_SIZE]));
        let dblwr_buf = Arc::new(Mutex::new(DoubleWriteBuffer::new(
            block,
            fil.clone(),
            UNIV_PAGE_SIZE,
        )));
        let redo_log = Arc::new(Mutex::new(Log::new(
            UNIV_PAGE_SIZE,
            fil.clone(),
            Default::default(),
        )));
        let flusher = Arc::new(Mutex::new(BufFlush::new(
            dblwr_buf.clone(),
            fil.clone(),
            redo_log.clone(),
        )));
        let buf_rea = Arc::new(Mutex::new(BufRea::new(fil.clone())));
        let buf_lru = Arc::new(Mutex::new(BufLRU::new()));
        let buf_pool = Arc::new(BufPool::new(
            fil.clone(),
            buf_lru.clone(),
            buf_rea.clone(),
            flusher.clone(),
        ));
        let buf_pool_mut = Arc::new(Mutex::new(BufPool::new(
            fil.clone(),
            buf_lru.clone(),
            buf_rea.clone(),
            flusher.clone(),
        )));

        let fsp =
            Arc::new(Mutex::new(Fsp::new(buf_pool.clone(), fil.clone())));

        let dict = Arc::new(Dict::new(fsp.clone()));

        Self { fil, buf_rea, buf_lru, buf_pool, buf_pool_mut, fsp, dict }
    }
}

impl Default for CommonFixture {
    fn default() -> Self {
        CommonFixture::new()
    }
}
