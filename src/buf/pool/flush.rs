//! Dirty tracking, the flush list and the batch write path (design 3.4,
//! 3.5; D8, D9, D19). Shared by every pool implementation: it works on a
//! [`PoolCore`] and descriptor ids.
//!
//! Write path of one batch (at most 128 pages):
//!
//! 1. for each candidate: *try* S (never wait); claim `BEING_WRITTEN`
//!    (at most one write per page in flight); copy the frame into the
//!    staging buffer; remember `copied_newest`; release S right away (D19);
//! 2. WAL: `wal.flush_up_to(max copied_newest)` once;
//! 3. stamp each copy (`buf_flush_init_for_writing`: LSN, new and old
//!    checksums) - never the shared frame (D9);
//! 4. doublewrite (if configured): one block or both, and one fsync of
//!    space 0. If only one is free, 4 to 6 are done for its pages first, and
//!    then for the others;
//! 5. home writes, all at the same time. Once every one has ended, also if
//!    some failed, an fsync of every touched space;
//! 6. completion: a page whose `newest_modification` still equals
//!    `copied_newest` becomes clean and leaves the flush list; a page
//!    re-dirtied meanwhile stays dirty, and `copied_newest` becomes its
//!    `oldest_modification`.
//!
//! No pool-structure lock is held across any `.await` (L-IO).

use std::{
    collections::BTreeSet,
    ptr::NonNull,
    sync::{Arc, atomic::Ordering},
};

#[cfg(all(test, innodb_shuttle))]
use super::shuttle_tests;
use super::{
    core::{Counters, PoolCore},
    dblwr::{DBLWR_BLOCK_SIZE, DoubleWrite},
    meta::{DescId, F_BEING_WRITTEN, F_IN_FLUSH_LIST},
    sync::{LockLevel, OrderToken},
    wal::WalFlush,
    word::TryLock,
};
#[cfg(test)]
use crate::tests::test0rules::{Plant, is_planted};
#[cfg(all(test, innodb_shuttle))]
use crate::tests::test0shuttle::bug_is_planted;
use crate::{
    buf::{
        buf0checksum::buf_flush_init_for_writing_all,
        buf0zip::{
            ZipPageKind, buf_flush_init_for_writing_zip, zip_image_for_write,
        },
        pool::api::FlushReport,
    },
    fil::{fil0fil::Fil, fil0types::FilHeader},
    fsp::fsp0types::fsp_page_size,
    innodb::innodb0types::{DbErr, Lsn, PageId, UNIV_PAGE_SIZE},
    os::os0io::RawBuf,
    ut::{ut0probe::probe, ut0sync::Mutex, ut0ut::join_all},
};

/// The flush list: dirty pages ordered by `oldest_modification` (D8).
///
/// Kept as an ordered set of `(oldest_modification, desc)` rather than the
/// 1.0.6 intrusive list. The intrusive list is sorted only because
/// commits append under the log mutex in LSN order; the set is sorted by
/// construction, so it stays correct while the interim LSN source (and
/// tests) note modifications from many tasks without a log mutex.
#[derive(Debug, Default)]
pub struct FlushList {
    // Not the loom-switchable mutex: only the latch core is model-checked.
    set: Mutex<BTreeSet<(Lsn, DescId)>>,
}

impl FlushList {
    fn lock(
        &self,
    ) -> (
        OrderToken,
        impl std::ops::DerefMut<Target = BTreeSet<(Lsn, DescId)>> + '_,
    ) {
        let t = OrderToken::new(LockLevel::FlushList);
        (t, self.set.lock())
    }

    /// Number of dirty pages.
    pub fn len(&self) -> usize {
        self.lock().1.len()
    }

    /// True if no page is dirty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Smallest `oldest_modification`.
    pub fn oldest(&self) -> Option<Lsn> {
        self.lock().1.first().map(|&(l, _)| l)
    }

    /// `buf_flush_note_modification` for each of `pages`, under one lock. The
    /// caller holds X on them.
    #[inline]
    pub fn note(
        &self,
        core: &PoolCore,
        pages: impl Iterator<Item = DescId>,
        start: Lsn,
        end: Lsn,
    ) {
        let (_t, mut set) = self.lock();
        for b in pages {
            let m = core.meta(b);
            let newest = m.newest().max(end);
            m.newest_modification.store(newest, Ordering::Release);
            m.forget_passed();
            if m.oldest() == 0 {
                m.oldest_modification.store(start, Ordering::Release);
                m.set_flag(F_IN_FLUSH_LIST);
                set.insert((start, b));
            }
            let page = m.page_id().unwrap();
            probe!(locked, PageChanged { page, start, end });
        }
    }

    /// Up to `n` dirty pages with `oldest_modification < lsn`, oldest
    /// first, skipping pages already being written.
    pub fn candidates(
        &self,
        core: &PoolCore,
        lsn: Lsn,
        n: usize,
    ) -> Vec<DescId> {
        let (_t, set) = self.lock();
        set.iter()
            .take_while(|&&(l, _)| l < lsn)
            .filter(|&&(_, b)| !core.meta(b).has_flag(F_BEING_WRITTEN))
            .take(n)
            .map(|&(_, b)| b)
            .collect()
    }

    /// Completion of a write of `b` taken at `copied_newest`. If the page was
    /// changed since then, it stays on the list, but only with the changes
    /// that the write didn't have. They all begin at `copied_newest` or later.
    /// With its old place it would be the oldest page forever if it is changed
    /// often: it would be in each batch, and make each of them flush the log.
    ///
    /// The page moves under one lock, so a checkpoint finds it at the old or
    /// at the new place.
    fn complete(
        &self,
        core: &PoolCore,
        b: DescId,
        copied_newest: Lsn,
    ) -> bool {
        let m = core.meta(b);
        #[cfg(all(test, innodb_shuttle))]
        let copied_newest = if bug_is_planted(shuttle_tests::CLEAN_CHANGED) {
            m.newest()
        } else {
            copied_newest
        };
        let clean = {
            let (_t, mut set) = self.lock();
            if m.newest() == copied_newest && m.oldest() != 0 {
                set.remove(&(m.oldest(), b));
                m.oldest_modification.store(0, Ordering::Release);
                m.clear_flag(F_IN_FLUSH_LIST);
                true
            } else {
                if m.oldest() != 0 {
                    let oldest = copied_newest;
                    #[cfg(test)]
                    let oldest = match is_planted(Plant::OldestTooNew) {
                        true => m.newest(),
                        false => oldest,
                    };
                    set.remove(&(m.oldest(), b));
                    #[cfg(all(test, innodb_shuttle))]
                    let (_t, mut set) =
                        match bug_is_planted(shuttle_tests::MOVED_IN_TWO) {
                            true => {
                                drop((set, _t));
                                self.lock()
                            }
                            false => (_t, set),
                        };
                    m.oldest_modification.store(oldest, Ordering::Release);
                    set.insert((oldest, b));
                }
                false
            }
        };
        m.clear_flag(F_BEING_WRITTEN);
        clean
    }

    /// Remove `b` without writing it (`drop_space`, `NoFlush` shutdown).
    /// The caller holds X on `b`.
    pub fn discard(&self, core: &PoolCore, b: DescId) {
        let m = core.meta(b);
        let (_t, mut set) = self.lock();
        if m.oldest() != 0 {
            set.remove(&(m.oldest(), b));
            m.oldest_modification.store(0, Ordering::Release);
            m.clear_flag(F_IN_FLUSH_LIST);
            probe!(locked, PageDropped { page: m.page_id().unwrap() });
        }
    }
}

/// Everything the write path needs besides the core.
pub struct FlushCtx {
    /// The flush list.
    pub list: FlushList,
    /// Data files.
    pub fil: Arc<Fil>,
    /// The log.
    pub wal: Arc<dyn WalFlush>,
    /// Doublewrite area, if in use.
    pub dblwr: Option<DoubleWrite>,
    /// Write 1.0.6 checksums.
    pub use_checksums: bool,
}

impl std::fmt::Debug for FlushCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushCtx")
            .field("list", &self.list)
            .field("wal", &self.wal)
            .field("dblwr", &self.dblwr)
            .field("use_checksums", &self.use_checksums)
            .finish_non_exhaustive()
    }
}

struct Staged {
    b: DescId,
    id: PageId,
    newest: Lsn,
    /// Compressed page size (0: uncompressed). The staging slot then holds
    /// the compressed image followed by zeros, as 1.0.6 posts it to the
    /// doublewrite buffer (`buf_flush_post_to_doublewrite_buf`).
    zip_size: usize,
}

/// Clears `BEING_WRITTEN` of every staged page not completed, so a failed
/// batch leaves its pages dirty and selectable again. Then wakes the tasks
/// that wait for a free frame: no page of the batch was evictable until now.
struct StagedGuard<'a> {
    core: &'a PoolCore,
    pages: Vec<Staged>,
}

impl Drop for StagedGuard<'_> {
    fn drop(&mut self) {
        for s in &self.pages {
            self.core.meta(s.b).clear_flag(F_BEING_WRITTEN);
        }
        self.core.notify_free_waiters();
    }
}

/// The S latch of a page while it is copied.
struct CopyLatch<'a>(&'a PoolCore, DescId);

impl Drop for CopyLatch<'_> {
    fn drop(&mut self) {
        self.0.release(self.1, super::api::LatchMode::Shared);
    }
}

impl FlushCtx {
    /// Write one batch of at most 128 candidate pages (module docs).
    /// Candidates that are latched X, already being written, clean or
    /// evicted are skipped. Must not be dropped before it ends, because a
    /// write goes on without its future: the pool runs it in a task.
    pub async fn write_batch(
        &self,
        core: &PoolCore,
        cands: &[DescId],
    ) -> Result<FlushReport, DbErr> {
        self.write(core, cands, false).await
    }

    /// Writes the page in `b`, which the caller has latched X and keeps
    /// latched. As [`Self::write_batch`] it must not be dropped.
    pub async fn write_latched(
        &self,
        core: &PoolCore,
        b: DescId,
    ) -> Result<(), DbErr> {
        self.write(core, &[b], true).await.map(|_| ())
    }

    async fn write(
        &self,
        core: &PoolCore,
        cands: &[DescId],
        latched: bool,
    ) -> Result<FlushReport, DbErr> {
        let cands = &cands[..cands.len().min(2 * DBLWR_BLOCK_SIZE)];
        // Neighbours in a file are written together (step 5). Each place is read
        // once, because a page can go while they are sorted.
        let mut cands = cands.to_vec();
        cands.sort_by_cached_key(|&b| {
            core.meta(b).page_id().map(|id| (id.space_id, id.page_no))
        });
        let mut report = FlushReport::default();
        let mut staging = vec![0u8; cands.len() * UNIV_PAGE_SIZE];
        let mut guard =
            StagedGuard { core, pages: Vec::with_capacity(cands.len()) };

        // 1. Copy under a try-S latch; release S right after (D19).
        for b in cands {
            let m = core.meta(b);
            if !latched
                && core.try_lock(b, super::api::LatchMode::Shared)
                    != TryLock::Acquired
            {
                report.pages_skipped += 1;
                continue;
            }
            let _latch = (!latched).then(|| CopyLatch(core, b));
            let id = m.page_id();
            let claimed = m.flags.fetch_or(F_BEING_WRITTEN, Ordering::AcqRel)
                & F_BEING_WRITTEN
                == 0;
            #[cfg(all(test, innodb_shuttle))]
            let claimed =
                claimed || bug_is_planted(shuttle_tests::WRITTEN_TWICE);
            match id {
                Some(id) if claimed && m.oldest() != 0 => {
                    // SAFETY: U2: S is held on `b`.
                    let zip = unsafe { core.zip(b) };
                    let zip_size = zip.map_or(0, |zip| zip.data.len());
                    let i = guard.pages.len();
                    guard.pages.push(Staged {
                        b,
                        id,
                        newest: m.newest(),
                        zip_size,
                    });
                    let slot = &mut staging
                        [i * UNIV_PAGE_SIZE..(i + 1) * UNIV_PAGE_SIZE];
                    // SAFETY: U2/U5: S is held on `b` for the copy.
                    let frame = unsafe { core.frame(b) };
                    match zip {
                        None => slot.copy_from_slice(frame),
                        Some(zip) => {
                            let n = zip_size;
                            let kind = zip_image_for_write(
                                frame,
                                zip,
                                &mut slot[..n],
                            );
                            if kind == ZipPageKind::Unknown {
                                tracing::error!(
                                    %id,
                                    "the compressed page to be written seems \
                                     corrupt (unknown page type)"
                                );
                            }
                            slot[n..].fill(0);
                        }
                    }
                }
                _ => {
                    if claimed {
                        m.clear_flag(F_BEING_WRITTEN);
                    }
                    report.pages_skipped += 1;
                }
            }
        }
        let n = guard.pages.len();
        if n == 0 {
            return Ok(report);
        }
        staging.truncate(n * UNIV_PAGE_SIZE);

        // 2. WAL rule: the log covers every page image before it is written.
        let max_newest =
            guard.pages.iter().map(|s| s.newest).max().unwrap_or(0);
        self.wal.flush_up_to(max_newest).await?;
        debug_assert!(
            guard.pages.iter().all(|s| s.newest <= self.wal.flushed_lsn()),
            "WAL rule violated: page newer than the durable log"
        );

        // 3. Stamp the copies (D9).
        let (images, _) = staging.as_chunks_mut::<UNIV_PAGE_SIZE>();
        let mut uncompressed = Vec::with_capacity(n);
        for (page, s) in images.iter_mut().zip(&guard.pages) {
            if s.zip_size != 0 {
                buf_flush_init_for_writing_zip(
                    &mut page[..s.zip_size],
                    s.newest,
                    self.use_checksums,
                );
                continue;
            }
            debug_assert!(FilHeader::of(page).lsn.get() <= s.newest);
            uncompressed.push((page, s.newest));
        }
        buf_flush_init_for_writing_all(&mut uncompressed, self.use_checksums);

        let mut staging = &staging[..];
        while !guard.pages.is_empty() {
            let pages = &guard.pages;
            let written =
                self.write_staged(core, pages, staging, &mut report).await?;
            staging = &staging[written * UNIV_PAGE_SIZE..];

            // 6. Completion.
            for s in guard.pages.drain(..written) {
                if !self.list.complete(core, s.b, s.newest) {
                    report.pages_redirtied += 1;
                }
                report.pages_written += 1;
            }
            Counters::add(&core.counters.mine().written, written as u64);
        }
        Ok(report)
    }

    /// Steps 4 and 5 for `pages`, whose images are in `staging`, or for as many
    /// of them as the free blocks have room for. Returns how many.
    async fn write_staged(
        &self,
        core: &PoolCore,
        pages: &[Staged],
        staging: &[u8],
        report: &mut FlushReport,
    ) -> Result<usize, DbErr> {
        // 4. Doublewrite.
        let mut n = pages.len();
        let slots = match &self.dblwr {
            Some(d) => {
                let slots = d.write_blocks(&self.fil, staging).await?;
                n = n.min(slots.len() * DBLWR_BLOCK_SIZE);
                report.dblwr_pages += n;
                report.dblwr_writes += 1;
                Counters::add(&core.counters.mine().dblwr_pages, n as u64);
                Counters::inc(&core.counters.mine().dblwr_writes);
                slots
            }
            None => vec![],
        };
        let pages = &pages[..n];
        #[cfg(all(test, innodb_shuttle))]
        let mut slots = slots;
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::SLOT_EARLY) {
            slots.clear();
        }

        // If the runtime ends now, nobody learns which pages are whole. This is
        // dropped before `slots`, so nobody replaces their copies.
        let unfinished = self.fil.fail_if_dropped();

        // 5. Home writes, then fsync every touched space.
        let image = |i: usize| {
            let start = i * UNIV_PAGE_SIZE;
            &staging[start..start + fsp_page_size(pages[i].zip_size)]
        };
        // One write for pages that are neighbours in the same file.
        let joined = |a: &Staged, b: &Staged| {
            let space = a.id.space_id;
            let next = PageId { page_no: a.id.page_no + 1, ..a.id };
            (a.zip_size, b.zip_size, b.id) == (0, 0, next)
                && self.fil.space_get_file_node_count(space) == 1
        };
        let mut start = 0;
        let writes = pages.chunk_by(joined).map(|run| {
            let len = (run.len() - 1) * UNIV_PAGE_SIZE + image(start).len();
            let images = &staging[start * UNIV_PAGE_SIZE..][..len];
            start += run.len();
            async move {
                let buf = RawBuf::new(NonNull::from(images).cast(), len);
                let PageId { space_id, page_no } = run[0].id;
                // SAFETY: `staging` is borrowed until this future has ended or
                // is dropped, which waits for the operation, and nobody forgets
                // it. The operation only reads the images.
                let r =
                    unsafe { self.fil.write_raw(space_id, page_no, 0, buf) };
                let r = r.await;
                if r.is_ok() {
                    for s in run {
                        probe!(PageWritten { page: s.id, lsn: s.newest });
                    }
                }
                // After an error, any page of them can be torn.
                vec![r; run.len()]
            }
        });
        let results = join_all(writes).await.concat();
        #[cfg(all(test, innodb_shuttle))]
        if bug_is_planted(shuttle_tests::CLEAN_EARLY) {
            for s in pages {
                self.list.complete(core, s.b, s.newest);
            }
        }
        let mut spaces = BTreeSet::new();
        let mut torn = Vec::new();
        let mut result = Ok(());
        for (i, (s, r)) in pages.iter().zip(results).enumerate() {
            if r.is_ok() {
                spaces.insert(s.id.space_id);
                continue;
            }
            torn.push((i / DBLWR_BLOCK_SIZE, (s.id, image(i).to_vec())));
            // A full disk is the lesser error: it can have space again.
            if matches!(result, Ok(()) | Err(DbErr::OutOfFileSpace)) {
                result = r;
            }
        }
        // Also after an error, before another batch gets the blocks: these
        // pages would have no copy then.
        let mut flushed = Ok(());
        for space in spaces {
            flushed = flushed.and(self.fil.flush(space).await);
        }
        std::mem::forget(unfinished);
        // Each block keeps the pages whose copies it has. Only it can't be used
        // before they are whole.
        for (block, slot) in slots.into_iter().enumerate() {
            #[cfg(all(test, innodb_shuttle))]
            let block = match bug_is_planted(shuttle_tests::KEPT_ELSEWHERE) {
                true => 1 - block,
                false => block,
            };
            let its = torn.extract_if(.., |t| t.0 == block);
            slot.keep(its.map(|t| t.1).collect());
        }
        flushed.and(result).map(|()| n)
    }
}
