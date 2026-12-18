//! The mini-transaction for the new buffer pool (design 2.3, 2.5, D16;
//! P4 of `docs/design/buffer-pool.md`).
//!
//! **Migration note.** This is the mtr of the new pool (`buf::pool`). It
//! lives next to the legacy [`crate::mtr::mtr0mtr::Mtr`], which the old
//! pool's callers keep using until the P5 cutover; then the legacy type is
//! deleted and this one takes the `Mtr` name. New code that runs on
//! `buf::pool` uses [`PoolMtr`].
//!
//! # Shape
//!
//! ```text
//! let mut mtr = PoolMtr::start(&pool, &log).await?;   // log_free_check + mtr_start
//! let s = mtr.get_x(page_id).await?;                   // X guard kept in the memo
//! let mut p = mtr.page_mut(s);                         // MtrPage: writes AND logs
//! p.write_u32(FIL_PAGE_NEXT, next);                    // MLOG_4BYTES
//! p.logged(rec, |frame| { /* compound change */ });    // any MlogRecord
//! mtr.commit().await?;                                 // log, note LSNs, release
//! ```
//!
//! * The memo owns the guards ([`Slot`] indexes it), so a modified page can
//!   never be unlatched before its modification has an LSN.
//! * [`PoolMtr::get_s`] returns the existing slot if the page is already
//!   latched by this mtr (S or X): recursive S is forbidden (D18).
//! * [`PoolMtr::commit`] closes the record group as `mtr_commit` does
//!   (`MLOG_SINGLE_REC_FLAG` on a single record, `MLOG_MULTI_REC_END`
//!   after several), appends it to the log and, *while the log append is
//!   still serialized* (inside [`MtrLogSink::append_group`]), notes
//!   `(start_lsn, end_lsn)` on every modified X page, then releases the
//!   guards in reverse order (`mtr_memo_pop_all`).
//! * Dropping an mtr without committing releases every latch without
//!   logging. That is only correct if nothing was modified; a modified page
//!   would keep unlogged bytes, so debug builds assert.
//!
//! ref: mtr/mtr0mtr.c, mtr/mtr0log.c, include/mtr0log.ic.

use std::future::Future;

use crate::{
    buf::pool::{
        BufferPool, GetMode, LatchMode, PageGuard, PageReadGuard,
        PageWriteGuard,
        runtime::BoxFuture,
        wal::{LsnSource, RedoWal},
    },
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    log::{
        log0log::{Log, Preflush},
        log0recv::{MlogBody, MlogRecord},
    },
    mtr::mtr0types::{MLOG_SINGLE_REC_FLAG, MlogType, MtrLogMode},
    page::page0types::Page,
};

/// Where a committed mtr's record group goes.
pub trait MtrLogSink: Send + Sync {
    /// Append `group` (a closed mtr record group, possibly empty for
    /// `MTR_LOG_NONE`) and call `f(start_lsn, end_lsn)` while the append is
    /// still serialized against other appends and checkpoints (the 1.0.6
    /// log mutex), so the flush list never misses a modification that a
    /// checkpoint could skip.
    fn append_group<'a, R: Send + 'a>(
        &'a self,
        group: &'a [u8],
        f: impl FnOnce(Lsn, Lsn) -> R + Send + 'a,
    ) -> impl Future<Output = Result<R, DbErr>> + Send + 'a;

    /// `log_free_check()`: called before an mtr that will modify pages
    /// starts, holding no latches, so the log can make room before the mtr
    /// needs it: write the log buffer, flush the pool's oldest pages
    /// through `pool` ([`Preflush`]) and checkpoint at the pool's oldest
    /// modification. The default (sinks without margins) does nothing.
    fn log_free_check<'a>(
        &'a self,
        pool: &'a dyn Preflush,
    ) -> BoxFuture<'a, Result<(), DbErr>> {
        let _ = pool;
        Box::pin(async { Ok(()) })
    }
}

impl MtrLogSink for Log {
    fn append_group<'a, R: Send + 'a>(
        &'a self,
        group: &'a [u8],
        f: impl FnOnce(Lsn, Lsn) -> R + Send + 'a,
    ) -> impl Future<Output = Result<R, DbErr>> + Send + 'a {
        self.append_with(group, move |r| f(r.start_lsn, r.end_lsn))
    }

    fn log_free_check<'a>(
        &'a self,
        pool: &'a dyn Preflush,
    ) -> BoxFuture<'a, Result<(), DbErr>> {
        Box::pin(self.free_check(pool))
    }
}

impl MtrLogSink for RedoWal {
    fn append_group<'a, R: Send + 'a>(
        &'a self,
        group: &'a [u8],
        f: impl FnOnce(Lsn, Lsn) -> R + Send + 'a,
    ) -> impl Future<Output = Result<R, DbErr>> + Send + 'a {
        self.0.append_group(group, f)
    }

    fn log_free_check<'a>(
        &'a self,
        pool: &'a dyn Preflush,
    ) -> BoxFuture<'a, Result<(), DbErr>> {
        self.0.log_free_check(pool)
    }
}

/// Interim sink without redo (design 3.4): LSNs come from the in-memory
/// [`LsnSource`]; the bytes are dropped.
impl MtrLogSink for LsnSource {
    fn append_group<'a, R: Send + 'a>(
        &'a self,
        group: &'a [u8],
        f: impl FnOnce(Lsn, Lsn) -> R + Send + 'a,
    ) -> impl Future<Output = Result<R, DbErr>> + Send + 'a {
        let (s, e) = if group.is_empty() {
            let c = self.current();
            (c, c)
        } else {
            self.alloc(group.len() as u64)
        };
        let r = f(s, e);
        async move { Ok(r) }
    }
}

/// Index of a page latched by an mtr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot(usize);

enum MemoEntry<'p> {
    S(PageReadGuard<'p>),
    X { g: PageWriteGuard<'p>, modified: bool },
    Released,
}

impl MemoEntry<'_> {
    fn page_id(&self) -> Option<PageId> {
        match self {
            MemoEntry::S(g) => Some(g.page_id()),
            MemoEntry::X { g, .. } => Some(g.page_id()),
            MemoEntry::Released => None,
        }
    }
}

/// Redo bytes of an mtr being built (`mtr->log` + `n_log_recs`).
#[derive(Debug, Default)]
struct LogBuf {
    bytes: Vec<u8>,
    n_recs: usize,
    mode: Option<MtrLogMode>,
}

impl LogBuf {
    fn push(&mut self, rec: &MlogRecord) {
        if matches!(self.mode, Some(MtrLogMode::MtrLogNone)) {
            return;
        }
        debug_assert!(!rec.single_rec, "the mtr sets the single-record flag");
        rec.encode(&mut self.bytes);
        self.n_recs += 1;
    }

    /// Close the group as `mtr_log_reserve_and_write` does.
    fn close(&mut self) {
        match self.n_recs {
            0 => {}
            1 => self.bytes[0] |= MLOG_SINGLE_REC_FLAG,
            _ => MlogRecord::multi_rec_end().encode(&mut self.bytes),
        }
    }
}

/// A mini-transaction over a [`BufferPool`] (module docs).
pub struct PoolMtr<'p, P: BufferPool, L: MtrLogSink> {
    pool: &'p P,
    log: &'p L,
    memo: Vec<MemoEntry<'p>>,
    buf: LogBuf,
    committed: bool,
}

impl<'p, P: BufferPool, L: MtrLogSink> PoolMtr<'p, P, L> {
    /// `mtr_start` without `log_free_check` (read-only mtrs, or callers
    /// that already ran it).
    pub fn new(pool: &'p P, log: &'p L) -> Self {
        Self {
            pool,
            log,
            memo: Vec::new(),
            buf: LogBuf {
                mode: Some(MtrLogMode::MtrLogModeAll),
                ..Default::default()
            },
            committed: false,
        }
    }

    /// `log_free_check(); mtr_start()`: for mtrs that will modify pages.
    /// The log's margins are kept through the pool's [`Preflush`]
    /// (`HashPool` and `BufPool` implement it).
    pub async fn start(pool: &'p P, log: &'p L) -> Result<Self, DbErr>
    where
        P: Preflush,
    {
        log.log_free_check(pool).await?;
        Ok(Self::new(pool, log))
    }

    /// `mtr_set_log_mode`. Only `MtrLogModeAll` and `MtrLogNone` change
    /// what this mtr writes (`MtrLogShortInserts` / `MtrLogSpace` are
    /// interpreted by the record emitters, as in 1.0.6). Returns the old
    /// mode.
    pub fn set_log_mode(&mut self, mode: MtrLogMode) -> MtrLogMode {
        self.buf.mode.replace(mode).unwrap_or(MtrLogMode::MtrLogModeAll)
    }

    /// The current log mode.
    pub fn log_mode(&self) -> MtrLogMode {
        self.buf.mode.unwrap_or(MtrLogMode::MtrLogModeAll)
    }

    fn find(&self, id: PageId) -> Option<Slot> {
        self.memo.iter().position(|e| e.page_id() == Some(id)).map(Slot)
    }

    fn push(&mut self, g: PageGuard<'p>) -> Slot {
        let e = match g {
            PageGuard::Read(g) => MemoEntry::S(g),
            PageGuard::Write(g) => MemoEntry::X { g, modified: false },
        };
        self.memo.push(e);
        Slot(self.memo.len() - 1)
    }

    /// The slot of `id` if this mtr holds it (`mtr_memo_contains`).
    pub fn slot_of(&self, id: PageId) -> Option<Slot> {
        self.find(id)
    }

    /// S-latch `id` (`buf_page_get(.., RW_S_LATCH, ..)`). If this mtr
    /// already holds the page (S or X), returns that slot.
    pub async fn get_s(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return Ok(s);
        }
        let g = self
            .pool
            .get(id, LatchMode::Shared, GetMode::Always)
            .await?
            .ok_or(DbErr::Error)?;
        Ok(self.push(g))
    }

    /// X-latch `id`. Returns the slot if already held X; asking for X on a
    /// page this mtr holds S is an error (the upgrade would deadlock).
    pub async fn get_x(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if let Some(s) = self.find(id) {
            return match self.memo[s.0] {
                MemoEntry::X { .. } => Ok(s),
                _ => {
                    debug_assert!(false, "S -> X upgrade of {id} in one mtr");
                    Err(DbErr::Error)
                }
            };
        }
        let g = self
            .pool
            .get(id, LatchMode::Exclusive, GetMode::Always)
            .await?
            .ok_or(DbErr::Error)?;
        Ok(self.push(g))
    }

    /// `BUF_GET_IF_IN_POOL` in `latch` mode: `None` if not resident.
    pub async fn get_if_in_pool(
        &mut self,
        id: PageId,
        latch: LatchMode,
    ) -> Result<Option<Slot>, DbErr> {
        if let Some(s) = self.find(id) {
            return Ok(Some(s));
        }
        Ok(self
            .pool
            .get(id, latch, GetMode::IfInPool)
            .await?
            .map(|g| self.push(g)))
    }

    /// `buf_page_create`: X-latch `id` without reading it (frame
    /// initialized per `BufferPool::create`). The caller then initializes
    /// the page through [`PoolMtr::page_mut`] with logged records (e.g.
    /// `MLOG_INIT_FILE_PAGE`).
    pub async fn create(&mut self, id: PageId) -> Result<Slot, DbErr> {
        if self.find(id).is_some() {
            debug_assert!(
                false,
                "create of {id}, already latched by this mtr"
            );
            return Err(DbErr::Error);
        }
        let g = self.pool.create(id).await?;
        self.memo.push(MemoEntry::X { g, modified: false });
        Ok(Slot(self.memo.len() - 1))
    }

    /// Bring a guard acquired elsewhere into the memo. If this mtr already
    /// holds the page, the guard is dropped (released) and the existing
    /// slot is returned.
    pub fn adopt(&mut self, g: PageGuard<'p>) -> Slot {
        if let Some(s) = self.find(g.page_id()) {
            drop(g);
            return s;
        }
        self.push(g)
    }

    /// Release an S latch before commit (latch coupling,
    /// `mtr_release_s_latch_at_savepoint`). X latches stay until commit.
    pub fn release_s(&mut self, s: Slot) {
        match &self.memo[s.0] {
            MemoEntry::S(_) => self.memo[s.0] = MemoEntry::Released,
            MemoEntry::X { .. } => panic!("release_s on an X slot"),
            MemoEntry::Released => panic!("slot released twice"),
        }
    }

    /// Read access to a latched page.
    pub fn page(&self, s: Slot) -> Page<&[u8]> {
        let b: &[u8] = match &self.memo[s.0] {
            MemoEntry::S(g) => g.as_ref(),
            MemoEntry::X { g, .. } => g.as_ref(),
            MemoEntry::Released => panic!("slot was released"),
        };
        Page::new_checked(b).expect("frames are page sized")
    }

    /// The page id of a slot.
    pub fn page_id(&self, s: Slot) -> PageId {
        self.memo[s.0].page_id().expect("slot was released")
    }

    /// Logged write access to an X-latched page. Panics on an S slot.
    pub fn page_mut(&mut self, s: Slot) -> MtrPage<'_> {
        let (bytes, modified, id) = match &mut self.memo[s.0] {
            MemoEntry::X { g, modified } => {
                let id = g.page_id();
                // Not `as_mut`: the guard's dirty flag would demand a
                // note_modification even if nothing is written; the memo's
                // `modified` flag tracks writes instead.
                (g.bytes_mut_internal(), modified, id)
            }
            MemoEntry::S(_) => panic!("page_mut on an S-latched slot"),
            MemoEntry::Released => panic!("slot was released"),
        };
        MtrPage { bytes, log: &mut self.buf, modified, id }
    }

    /// Append a record that is not tied to a page modification through
    /// [`MtrPage`] (file operations, `MLOG_DUMMY_RECORD`). Page records
    /// belong in [`MtrPage::logged`], so the page gets its LSN.
    pub fn log_record(&mut self, rec: MlogRecord) {
        debug_assert!(
            !matches!(
                rec.body,
                MlogBody::NBytes { .. } | MlogBody::EightBytes { .. }
            ),
            "page writes go through page_mut"
        );
        self.buf.push(&rec);
    }

    /// Number of records logged so far (`mtr->n_log_recs`).
    pub fn n_log_recs(&self) -> usize {
        self.buf.n_recs
    }

    /// True if a page was modified (`mtr->modifications`).
    pub fn has_modifications(&self) -> bool {
        self.memo
            .iter()
            .any(|e| matches!(e, MemoEntry::X { modified: true, .. }))
    }

    /// The record bytes written so far (before the group is closed).
    pub fn log_bytes(&self) -> &[u8] {
        &self.buf.bytes
    }

    /// `mtr_commit`. Returns `(start_lsn, end_lsn)` of the group, or
    /// `None` if nothing was modified or logged (no log write, latches
    /// released).
    pub async fn commit(mut self) -> Result<Option<(Lsn, Lsn)>, DbErr> {
        let modified = self.has_modifications();
        let logged = self.buf.n_recs > 0;
        if !modified && !logged {
            self.committed = true;
            self.release_all();
            return Ok(None);
        }
        self.buf.close();
        let group = std::mem::take(&mut self.buf.bytes);
        let pool = self.pool;
        let memo = &mut self.memo;
        let lsns = self
            .log
            .append_group(&group, move |start, end| {
                // Still serialized with other appends: note every modified
                // page (buf_flush_note_modification under the log mutex).
                for e in memo.iter_mut() {
                    if let MemoEntry::X { g, modified: true } = e {
                        pool.note_modification(g, start, end);
                    }
                }
                (start, end)
            })
            .await?;
        self.committed = true;
        self.release_all();
        Ok(Some(lsns))
    }

    /// Release every latch, last acquired first.
    fn release_all(&mut self) {
        while let Some(e) = self.memo.pop() {
            drop(e);
        }
    }
}

impl<P: BufferPool, L: MtrLogSink> Drop for PoolMtr<'_, P, L> {
    fn drop(&mut self) {
        if !self.committed && self.has_modifications() {
            // Unlogged changes stay in the frames: the caller lost data.
            let ids: Vec<PageId> = self
                .memo
                .iter()
                .filter_map(|e| match e {
                    MemoEntry::X { g, modified: true } => Some(g.page_id()),
                    _ => None,
                })
                .collect();
            tracing::error!(
                ?ids,
                "mtr dropped without commit after modifying pages"
            );
            if !std::thread::panicking() {
                debug_assert!(
                    false,
                    "mtr dropped without commit after modifying {ids:?}"
                );
            }
        }
        self.release_all();
    }
}

/// Logged write access to one X-latched page of an mtr (design 2.5). Every
/// setter writes the page *and* appends the matching redo record.
pub struct MtrPage<'m> {
    bytes: &'m mut [u8],
    log: &'m mut LogBuf,
    modified: &'m mut bool,
    id: PageId,
}

impl MtrPage<'_> {
    fn check(&self, off: usize, len: usize) {
        assert!(
            off.checked_add(len).is_some_and(|e| e <= UNIV_PAGE_SIZE),
            "write of {len} bytes at {off} outside the page"
        );
    }

    fn record(&mut self, ty: MlogType, body: MlogBody) {
        *self.modified = true;
        self.log.push(&MlogRecord::new(
            ty,
            self.id.space_id,
            self.id.page_no,
            body,
        ));
    }

    /// The page id.
    pub fn page_id(&self) -> PageId {
        self.id
    }

    /// `mlog_write_ulint(.., MLOG_1BYTE)`.
    pub fn write_u8(&mut self, off: usize, v: u8) {
        self.check(off, 1);
        self.bytes[off] = v;
        self.record(
            MlogType::MLog1Byte,
            MlogBody::NBytes { offset: off as u16, value: v.into() },
        );
    }

    /// `mlog_write_ulint(.., MLOG_2BYTES)`.
    pub fn write_u16(&mut self, off: usize, v: u16) {
        self.check(off, 2);
        self.bytes[off..off + 2].copy_from_slice(&v.to_be_bytes());
        self.record(
            MlogType::MLog2Bytes,
            MlogBody::NBytes { offset: off as u16, value: v.into() },
        );
    }

    /// `mlog_write_ulint(.., MLOG_4BYTES)`.
    pub fn write_u32(&mut self, off: usize, v: u32) {
        self.check(off, 4);
        self.bytes[off..off + 4].copy_from_slice(&v.to_be_bytes());
        self.record(
            MlogType::MLog4Bytes,
            MlogBody::NBytes { offset: off as u16, value: v },
        );
    }

    /// `mlog_write_dulint` (`MLOG_8BYTES`).
    pub fn write_u64(&mut self, off: usize, v: u64) {
        self.check(off, 8);
        self.bytes[off..off + 8].copy_from_slice(&v.to_be_bytes());
        self.record(
            MlogType::MLog8Bytes,
            MlogBody::EightBytes { offset: off as u16, value: v },
        );
    }

    /// `mlog_write_string` (`MLOG_WRITE_STRING`).
    pub fn write_bytes(&mut self, off: usize, b: &[u8]) {
        self.check(off, b.len());
        self.bytes[off..off + b.len()].copy_from_slice(b);
        self.record(
            MlogType::MLogWriteString,
            MlogBody::WriteString { offset: off as u16, data: b.to_vec() },
        );
    }

    /// A read view of the page.
    pub fn view(&self) -> Page<&[u8]> {
        Page::new_checked(&*self.bytes).expect("frames are page sized")
    }

    /// A compound change described by `rec` (record insert/delete, page
    /// create, undo records, ...): `f` performs the physical change and
    /// `rec` is appended. `rec` must name this page (its space and page
    /// number are checked).
    pub fn logged<R>(
        &mut self,
        rec: MlogRecord,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> R {
        assert_eq!(
            (rec.space, rec.page_no),
            (self.id.space_id, self.id.page_no),
            "record for another page"
        );
        let r = f(self.bytes);
        *self.modified = true;
        self.log.push(&rec);
        r
    }

    /// Raw, *unlogged* access for the cases 2.5 allows (page init whose
    /// record is logged separately via [`MtrPage::log_only`], redo apply,
    /// tests). Marks the page modified.
    pub fn raw_mut(&mut self) -> &mut [u8] {
        *self.modified = true;
        self.bytes
    }

    /// Append `rec` for this page without changing it (the change was
    /// made through [`MtrPage::raw_mut`], e.g. by a 1.0.6 function that
    /// writes then logs).
    pub fn log_only(&mut self, rec: MlogRecord) {
        assert_eq!(
            (rec.space, rec.page_no),
            (self.id.space_id, self.id.page_no)
        );
        *self.modified = true;
        self.log.push(&rec);
    }
}
