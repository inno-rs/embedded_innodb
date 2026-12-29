//! Shuttle tests of the space management: several tasks allocate and free
//! pages of one tablespace. How to run them and replay a failure:
//! book/reference/contributing/testing.md.
//!
//! The pages are on a real buffer pool that only counts LSNs. No latch has a
//! timeout, so a latch order that can deadlock shows up as a deadlock.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use shuttle::{
    future::block_on,
    rand::{Rng, thread_rng},
};
use shuttle_tokio::task::spawn;

use crate::{
    fil::fil0types::{FIL_PAGE_DATA, FILL_NULL},
    fsp::{
        fsp0fsp::*,
        fsp0io::{FspIo, MemSpaces},
        fsp0types::Direction,
    },
    fut::fut0fut::{FilePages, waiting},
    innodb::innodb0types::{PageId, PageNo, SpaceId, UNIV_PAGE_SIZE},
    mtr::{
        mtr0env::{EnvMtr, PageEnv},
        mtr0mtr::set_redo_verify,
        mtr0stop::Stop,
    },
    page::page0types::PageWrite,
    tests::{
        test0shuttle::{assert_bug_is_found, check_n},
        test0shuttle_disk::{memory_env, pause},
    },
};

const SCHEDULES: usize = 200;

const SPACE: SpaceId = 5;
/// Pages of the tablespace.
const PAGES: u32 = 640;

/// Where the header of a segment is on its first page.
const HEADER: usize = 100;
/// Pages of the two segments that all tasks use. The first one is about to
/// get whole extents, which it does from its 33rd page on.
const SEGMENTS: [usize; 2] = [30, 1];

const TWICE: &str = "a page was given twice";

struct Space {
    io: PageEnv,
    segments: Vec<FsegHeaderRef>,
    /// The pages that somebody has. A `std` mutex: this is not part of what
    /// is tested. It is changed while page 0 is latched.
    used: StdMutex<BTreeSet<PageNo>>,
}

/// A page with a number that nobody else writes.
struct Page {
    segment: FsegHeaderRef,
    no: PageNo,
    stamp: u32,
}

impl Page {
    fn id(&self) -> PageId {
        PageId { space_id: SPACE, page_no: self.no }
    }
}

struct NewSpace {
    segments: Vec<FsegHeaderRef>,
    used: BTreeSet<PageNo>,
    pages: Vec<(PageNo, Vec<u8>)>,
}

/// The tablespace before a test, which never changes.
fn new_space() -> &'static NewSpace {
    static SPACES: OnceLock<NewSpace> = OnceLock::new();
    SPACES.get_or_init(|| {
        let mut io = MemSpaces::new();
        io.create_space(SPACE, PAGES);
        let (mut segments, mut used) = (Vec::new(), BTreeSet::new());
        block_on(async {
            waiting(&mut io, |io| fsp_header_init(io, SPACE, PAGES, 0))
                .await
                .unwrap();
            for n in SEGMENTS {
                let page_no =
                    waiting(&mut io, |io| fseg_create(io, SPACE, 0, HEADER))
                        .await;
                let page_no = page_no.unwrap().unwrap();
                used.insert(page_no);
                let segment = FsegHeaderRef { page_no, off: HEADER };
                for _ in 1..n {
                    let dir = Direction::FspNoDir;
                    let page = waiting(&mut io, |io| {
                        fseg_alloc_free_page(io, SPACE, segment, 0, dir)
                    });
                    used.insert(page.await.unwrap());
                }
                segments.push(segment);
            }
            io.commit().await.unwrap();
        });
        let image = io.image(SPACE).unwrap();
        let pages = (0..)
            .zip(image.as_chunks::<UNIV_PAGE_SIZE>().0)
            .filter(|(_, page)| page.iter().any(|&b| b != 0))
            .map(|(no, page)| (no, page.to_vec()))
            .collect();
        NewSpace { segments, used, pages }
    })
}

/// Latches the header page of `segment`. It looks like one of an undo log, which
/// comes before page 0.
fn latch_header(
    m: &mut EnvMtr<'_>,
    segment: FsegHeaderRef,
) -> Result<(), Stop> {
    m.try_page(SPACE, segment.page_no).map(|_| ())
}

impl Space {
    async fn new() -> Arc<Self> {
        set_redo_verify(false);
        let io = memory_env(&[(SPACE, PAGES)], 128, None, None);
        let new = new_space();
        let mut m = io.mtr().await.unwrap();
        for (page_no, bytes) in &new.pages {
            let mut page = m.page_create(SPACE, *page_no).unwrap();
            page.write_bytes(0, bytes);
        }
        m.commit().await.unwrap();
        drop(m);
        Arc::new(Space {
            io,
            segments: new.segments.clone(),
            used: StdMutex::new(new.used.clone()),
        })
    }

    fn take(&self, no: PageNo) {
        assert_ne!(no, FILL_NULL);
        assert!(self.used.lock().unwrap().insert(no), "{TWICE}: {no}");
    }

    /// Allocates a page of `segment`, as a split does: with a page latched
    /// that the task has.
    async fn alloc(
        &self,
        segment: FsegHeaderRef,
        mine: Option<&Page>,
        stamp: u32,
    ) -> Page {
        let mut m = self.io.mtr().await.unwrap();
        let hint = mine.map_or(0, |page| page.no + 1);
        let dir = match thread_rng().gen_bool(0.5) {
            true => Direction::FspUp,
            false => Direction::FspNoDir,
        };
        let no = waiting(&mut m, |io| {
            if let Some(page) = mine {
                io.try_page(SPACE, page.no)?;
            }
            latch_header(io, segment)?;
            fseg_alloc_free_page(io, SPACE, segment, hint, dir)
        });
        let no = no.await.unwrap();
        self.take(no);
        let mut page = m.page_mut(SPACE, no).await.unwrap();
        page.write_u32(FIL_PAGE_DATA, stamp);
        m.commit().await.unwrap();
        Page { segment, no, stamp }
    }

    async fn free(&self, page: Page) {
        let mut m = self.io.mtr().await.unwrap();
        waiting(&mut m, |io| {
            let bytes = io.try_page(SPACE, page.no)?;
            let stamp = bytes[FIL_PAGE_DATA..].first_chunk().unwrap();
            assert_eq!(u32::from_be_bytes(*stamp), page.stamp, "{TWICE}");
            latch_header(io, page.segment)?;
            fsp_lock_space(io, SPACE)?;
            fseg_free_page(io, SPACE, page.segment, page.no)
        })
        .await
        .unwrap();
        // Page 0 is still latched.
        assert!(self.used.lock().unwrap().remove(&page.no));
        m.commit().await.unwrap();
    }

    /// Allocates and frees pages in the segments of all, and in one that
    /// comes and goes.
    async fn work(self: Arc<Self>, id: u32) {
        let mut m = self.io.mtr().await.unwrap();
        let own = waiting(&mut m, |io| fseg_create(io, SPACE, 0, HEADER))
            .await
            .unwrap();
        let own = FsegHeaderRef { page_no: own.unwrap(), off: HEADER };
        self.take(own.page_no);
        m.commit().await.unwrap();
        drop(m);
        let mut mine: Vec<Page> = Vec::new();
        for i in 0..6 {
            pause(30).await;
            if !mine.is_empty() && thread_rng().gen_bool(0.4) {
                let page = thread_rng().gen_range(0..mine.len());
                self.free(mine.swap_remove(page)).await;
            } else {
                let segment = match thread_rng().gen_range(0..4) {
                    0 => own,
                    1 => self.segments[1],
                    _ => self.segments[0],
                };
                let page = self.alloc(segment, mine.last(), 100 * id + i);
                mine.push(page.await);
            }
        }
        for page in mine {
            self.free(page).await;
        }
        loop {
            let mut m = self.io.mtr().await.unwrap();
            let done = waiting(&mut m, |io| {
                latch_header(io, own)?;
                fsp_lock_space(io, SPACE)?;
                fseg_free_step(io, SPACE, own)
            })
            .await
            .unwrap();
            // Only the page with the header is left. Page 0 is still latched.
            self.used.lock().unwrap().remove(&own.page_no);
            m.commit().await.unwrap();
            if done {
                break;
            }
        }
    }

    /// The space is as it was before.
    async fn check_end(&self) {
        let mut m = self.io.mtr().await.unwrap();
        let n_used = waiting(&mut m, |io| {
            for segment in &self.segments {
                latch_header(io, *segment)?;
            }
            fsp_validate(io, SPACE)?;
            let mut n_used = Vec::new();
            for segment in &self.segments {
                let n = fseg_n_reserved_pages(io, SPACE, *segment)?;
                n_used.push(n.1 as usize);
            }
            Ok(n_used)
        })
        .await
        .unwrap();
        m.commit().await.unwrap();
        assert_eq!(n_used, SEGMENTS);
        assert_eq!(*self.used.lock().unwrap(), new_space().used);
    }
}

/// Three tasks allocate and free pages. Nobody gets a page that another one
/// has.
#[test]
fn tasks_allocate_pages_in_one_space() {
    check_n(SCHEDULES, || {
        block_on(async {
            let space = Space::new().await;
            let tasks: Vec<_> =
                (1..4).map(|id| spawn(space.clone().work(id))).collect();
            for t in tasks {
                t.await.unwrap();
            }
            space.check_end().await;
        })
    });
}

// -------------------------------------------------------------------
// Bugs planted on purpose, to show that Shuttle finds such things.
// -------------------------------------------------------------------

/// An operation doesn't latch page 0 before all other pages.
pub(super) const SPACE_NOT_LOCKED: &str = "space_not_locked";
/// A page of an extent that was given away still counts as free.
pub(super) const PAGE_NOT_MARKED: &str = "page_not_marked";

fn finds(bug: &str, message: &str) {
    let test = concat!(module_path!(), "::tasks_allocate_pages_in_one_space");
    assert_bug_is_found(test, bug, message);
}

#[test]
fn planted_late_latch_of_page_0_is_found() {
    finds(SPACE_NOT_LOCKED, "deadlock!");
}

#[test]
fn planted_page_that_is_not_marked_is_found() {
    // Whoever gets it then can also wait for the one who has it.
    finds(PAGE_NOT_MARKED, "panicked at");
}
