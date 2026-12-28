//! Policies for scans, compared without a pool: each page is only a number.
//!
//! `today` uses the LRU list of the engine ([`Lru`]) with the rules of
//! `buf_page_peek_if_too_old`, and the part `check` runs the same traces
//! through a real pool. The other policies don't exist in the engine.

use std::collections::{HashMap, HashSet, VecDeque};

use innodb::buf::pool::lru::{
    BUF_LRU_OLD_RATIO_DIV, DEFAULT_OLD_BLOCKS_PCT, Lru, old_ratio_for_pct,
};

/// One visit to a page. A visit counts once, however many rows are read.
#[derive(Clone, Copy)]
pub struct Visit {
    pub page: u32,
    /// The number of the scan, or 0 for a search for a single row.
    pub scan: u32,
    /// The pages of the scanned table: from `table.0` to before `table.1`.
    pub table: (u32, u32),
    /// The scan ends with this page.
    pub last: bool,
    /// The scan walks along an index and fetches a row from this page.
    pub lookup: bool,
}

pub struct Trace {
    pub name: &'static str,
    pub visits: Vec<Visit>,
    /// Only the visits from here on are counted.
    pub from: usize,
}

/// When each visit happens, for `lru_block_access_recency`.
#[derive(Clone, Copy)]
pub enum Clock<'a> {
    /// Milliseconds, measured in a real pool.
    Measured(&'a [u32]),
    /// 5 us for each visit, 100 more for a search that reads from the disk,
    /// and 33 more for a scan that does (500 MB/s).
    Disk,
}

/// Who may leave the budget of a scan for the common part.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Admit {
    /// No page because of scans.
    Never,
    /// Pages that were used so often.
    Limit(u8),
    /// Pages that were used more often than the one that has to go.
    Compare,
    /// Pages whose number is still in the ghost queue of [`Common::S3Fifo`].
    Ghost,
}

/// What the counters see.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seen {
    /// Every visit.
    All,
    /// Visits of scans, misses, and the first search that uses a page while
    /// it belongs to a scan. Not the hits of common pages.
    Cheap,
    /// Also that a common page is moved to the head of the LRU list.
    CheapAndYoung,
}

/// What happens when many scans want pages of their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Share {
    /// If the total is used up, the scan with the most gives a page away.
    FromTheMost,
    /// Only as many scans as there is room for have a budget. The others are
    /// like searches.
    FirstCome,
    /// Each has the same part of the total, but not less than this. If that
    /// is more than twice the total for all, further scans have no budget.
    Even { least: usize },
}

/// What happens to a page of a table larger than the pool when a scan of an
/// index fetches a row from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rows {
    /// The same as with a search.
    LikeSearches,
    /// The first use since the page came into the pool doesn't move it.
    SecondUse,
    /// It moves to the middle of the list, if it is in the old part.
    Middle,
    /// The rule of the engine: as with a search while others hardly use the
    /// pool, and otherwise `Middle`.
    MiddleBesideOthers,
}

/// Pages that belong to a scan, which evicts its own oldest one first.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Pages for each scan.
    pub pages: usize,
    /// Pages for all scans together.
    pub total: usize,
    /// Only scans of tables with more pages than this have a budget.
    pub above: usize,
    pub admit: Admit,
    /// A scan reads ahead at most half of what it may have.
    pub fit: bool,
    pub seen: Seen,
    /// A page only moves if it was used so often ([`Admit::Compare`]).
    pub least: u8,
    /// And so many times as often as the one it replaces, and once more.
    pub times: u8,
    /// So many of the pages that have moved can be in the common part. A
    /// page that a search has used doesn't count any more.
    pub moved: usize,
    /// It moves to the head of the LRU list, and not into the middle.
    pub to_head: bool,
    /// A page moves as soon as a search uses it. Otherwise it is counted.
    pub search_moves: bool,
    /// The pages of a scan that has ended are at the end of the LRU list.
    /// Otherwise they are apart until they go, and are compared like others.
    pub ended_at_tail: bool,
    /// Scans move common pages to the head of the LRU list, as today.
    pub scans_touch: bool,
    pub share: Share,
    /// A scan takes a common page of the old part for its own, and one of
    /// its own pages takes the place if it has enough.
    pub adopt: bool,
    /// Pages from which a scan of an index fetches rows also belong to it.
    /// Otherwise they are used like those of a search.
    pub lookups: bool,
}

impl Budget {
    pub const fn new(pages: usize, total: usize, admit: Admit) -> Self {
        Self {
            pages,
            total,
            above: 0,
            admit,
            fit: true,
            seen: Seen::All,
            least: 0,
            times: 1,
            moved: usize::MAX,
            to_head: false,
            search_moves: true,
            ended_at_tail: false,
            scans_touch: true,
            share: Share::FromTheMost,
            adopt: false,
            lookups: false,
        }
    }
}

/// The pool, or what the scans leave of it.
#[derive(Clone, Copy, Debug)]
pub enum Common {
    /// The LRU list of 1.0.6 with `lru_block_access_recency` in us.
    Lru { recency_us: u64 },
    /// 2Q (the full version): a quarter of the pool is a queue for new
    /// pages, and the numbers of half a pool of evicted ones are kept.
    TwoQ,
    /// W-TinyLFU: a window for new pages, in 1/1000 of the pool. The rest
    /// is a segmented LRU, 20 % on probation and 80 % protected.
    TinyLfu { window: usize },
    /// S3-FIFO: a tenth of the pool is a queue for new pages, and as many
    /// numbers are kept of pages that it evicts as the main queue has pages.
    /// A visit of a scan counts as `latches` uses.
    S3Fifo { latches: u8 },
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub common: Common,
    pub budget: Option<Budget>,
    /// How many pages a scan reads ahead at once (0: none).
    pub ahead: usize,
    pub sketch: SketchSize,
    pub rows: Rows,
    /// For how many rows a scan of an index reads the pages ahead (0: none).
    pub rows_ahead: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct SketchSize {
    /// Bytes for each page of the pool.
    pub bytes: usize,
    /// The counters are halved after this many visits for each page of it.
    pub period: usize,
}

/// 8 bytes, and 10 visits, as in Caffeine.
pub const SKETCH: SketchSize = SketchSize { bytes: 8, period: 10 };

#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub searches: u64,
    pub search_hits: u64,
    pub scanned: u64,
    pub scan_hits: u64,
    /// Pages that were read ahead for scans.
    pub ahead: u64,
}

/// A count-min sketch: 4 rows of counters up to 15. All are halved after a
/// number of visits.
pub struct Sketch {
    rows: Vec<u8>,
    mask: u64,
    added: usize,
    period: usize,
}

impl Sketch {
    /// `bytes` for each page of the pool; two counters fit into a byte.
    pub fn new(frames: usize, bytes: usize, period: usize) -> Self {
        let width = (frames * bytes * 2 / 4).next_power_of_two();
        let rows = vec![0; 4 * width];
        Self { rows, mask: width as u64 - 1, added: 0, period }
    }

    fn slots(&self, page: u32) -> [usize; 4] {
        const SEEDS: [u64; 4] = [
            0x9e37_79b9_7f4a_7c15,
            0xc2b2_ae3d_27d4_eb4f,
            0xd6e8_feb8_6659_fd93,
            0xa076_1d64_78bd_642f,
        ];
        std::array::from_fn(|i| {
            let h = (u64::from(page) + 1).wrapping_mul(SEEDS[i]);
            let h = (h ^ (h >> 32)).wrapping_mul(SEEDS[(i + 1) % 4]);
            i * (self.mask as usize + 1) + ((h >> 32) & self.mask) as usize
        })
    }

    fn add(&mut self, page: u32) {
        for s in self.slots(page) {
            self.rows[s] = (self.rows[s] + 1).min(15);
        }
        self.added += 1;
        if self.added >= self.period {
            self.rows.iter_mut().for_each(|c| *c /= 2);
            self.added = 0;
        }
    }

    fn count(&self, page: u32) -> u8 {
        self.slots(page).map(|s| self.rows[s]).into_iter().min().unwrap()
    }
}

/// A list of pages from which any page can be taken out.
#[derive(Default)]
struct Queue {
    /// Pages with the number of their entry; old entries are skipped.
    q: VecDeque<(u32, u64)>,
    of: HashMap<u32, u64>,
    n: u64,
}

impl Queue {
    fn len(&self) -> usize {
        self.of.len()
    }
    fn has(&self, page: u32) -> bool {
        self.of.contains_key(&page)
    }
    /// To the end that leaves last.
    fn push(&mut self, page: u32) {
        self.n += 1;
        self.of.insert(page, self.n);
        self.q.push_back((page, self.n));
        if self.q.len() > 64 + 4 * self.of.len() {
            self.q.retain(|(p, n)| self.of.get(p) == Some(n));
        }
    }
    /// Back to the end that leaves first.
    fn push_front(&mut self, page: u32) {
        self.n += 1;
        self.of.insert(page, self.n);
        self.q.push_front((page, self.n));
    }
    fn take(&mut self, page: u32) -> bool {
        self.of.remove(&page).is_some()
    }
    fn first(&mut self) -> Option<u32> {
        while let Some((p, n)) = self.q.front() {
            if self.of.get(p) == Some(n) {
                return Some(*p);
            }
            self.q.pop_front();
        }
        None
    }
    fn pop(&mut self) -> Option<u32> {
        let p = self.first()?;
        self.take(p);
        Some(p)
    }
}

/// Runs `trace` in a pool of `frames` pages.
pub fn run(
    frames: usize,
    policy: &Policy,
    trace: &Trace,
    clock: Clock<'_>,
) -> Counts {
    let pages = trace.visits.iter().map(|v| v.page.max(v.table.1)).max();
    let mut sim = Sim::new(frames, pages.unwrap() as usize + 1, policy);
    let mut c = Counts::default();
    let mut us = 1000;
    let mut rows = RowsAhead::default();
    for (i, v) in trace.visits.iter().enumerate() {
        if i == trace.from {
            sim.read_ahead = 0;
        }
        if let Clock::Measured(ms) = clock {
            us = u64::from(ms[i]) * 1000;
        }
        if v.lookup && policy.rows_ahead > 0 {
            rows.look(&mut sim, trace, i);
        }
        let hit = sim.visit(v, us);
        us += match (hit, v.scan) {
            (true, _) => 5,
            (false, 0) => 105,
            (false, _) => 38,
        };
        if i >= trace.from {
            let (n, hits) = if v.scan == 0 {
                (&mut c.searches, &mut c.search_hits)
            } else {
                (&mut c.scanned, &mut c.scan_hits)
            };
            *n += 1;
            *hits += u64::from(hit);
        }
    }
    c.ahead = sim.read_ahead;
    c
}

/// The read-ahead of one scan of an index that fetches rows.
#[derive(Default)]
struct RowsAhead {
    /// The next visit to look at, and how many of the rows before it are
    /// still to come.
    next: usize,
    left: usize,
}

impl RowsAhead {
    /// Before the visit `i`, which fetches a row.
    fn look(&mut self, sim: &mut Sim, trace: &Trace, i: usize) {
        self.next = self.next.max(i);
        if self.left > sim.policy.rows_ahead / 2 {
            self.left -= 1;
            return;
        }
        while self.left < sim.policy.rows_ahead
            && let Some(v) = trace.visits.get(self.next)
        {
            if v.lookup {
                sim.fetch(v);
                self.left += 1;
            }
            self.next += 1;
        }
        self.left -= 1;
    }
}

/// The pages of scans that have ended. They are the first to go.
const ENDED: u32 = u32::MAX;

struct Sim {
    frames: usize,
    policy: Policy,
    common: Box<dyn Pages>,
    /// Which scan a page belongs to, 0 for the common part.
    owner: Vec<u32>,
    scans: HashMap<u32, Queue>,
    n_owned: usize,
    /// Up to where each scan has read ahead.
    until: HashMap<u32, u32>,
    read_ahead: u64,
    /// The pages that were read ahead and not visited yet.
    unused: HashSet<u32>,
    /// The pages of scans that a search has used.
    shared: HashSet<u32>,
    /// The scans that have a budget, if not all of them do.
    granted: HashSet<u32>,
    /// The common pages that have moved there from a scan.
    moved: HashSet<u32>,
    sketch: Sketch,
}

impl Sim {
    fn new(frames: usize, pages: usize, policy: &Policy) -> Self {
        let SketchSize { bytes, period } = policy.sketch;
        let sketch = || Sketch::new(frames, bytes, period * frames);
        let common: Box<dyn Pages> = match policy.common {
            Common::Lru { recency_us } => {
                Box::new(List::new(frames, pages, recency_us))
            }
            Common::TwoQ => Box::new(TwoQ { frames, ..TwoQ::default() }),
            Common::TinyLfu { window } => Box::new(TinyLfu {
                window: (frames * window / 1000).max(1),
                sketch: sketch(),
                queues: Default::default(),
            }),
            Common::S3Fifo { latches } => {
                Box::new(S3Fifo { frames, latches, ..S3Fifo::default() })
            }
        };
        Self {
            frames,
            policy: *policy,
            common,
            owner: vec![0; pages],
            scans: HashMap::new(),
            n_owned: 0,
            until: HashMap::new(),
            read_ahead: 0,
            unused: HashSet::new(),
            shared: HashSet::new(),
            granted: HashSet::new(),
            moved: HashSet::new(),
            sketch: sketch(),
        }
    }

    /// Reads the page of `v` ahead.
    fn fetch(&mut self, v: &Visit) {
        let p = v.page;
        if self.owner[p as usize] != 0
            || self.common.has(p)
            || self.unused.len() >= self.frames / 4
        {
            return;
        }
        let table = (v.table.1 - v.table.0) as usize;
        let budget =
            self.policy.budget.filter(|b| b.lookups && table > b.above);
        let budget = budget.filter(|b| self.grant(v.scan, b));
        self.bring(p, v.scan, budget);
        self.unused.insert(p);
        self.read_ahead += 1;
    }

    /// Whether the page was in the pool.
    fn visit(&mut self, v: &Visit, us: u64) -> bool {
        let p = v.page;
        let table = (v.table.1 - v.table.0) as usize;
        let by_scan = v.scan != 0
            && (!v.lookup || self.policy.budget.is_some_and(|b| b.lookups));
        let budget = self.policy.budget.filter(|b| by_scan && table > b.above);
        let budget = budget.filter(|b| self.grant(v.scan, b));
        if v.scan != 0 && !v.lookup && self.policy.ahead > 0 {
            self.look_ahead(v, budget);
        }
        let hit = self.owner[p as usize] != 0 || self.common.has(p);
        if !hit {
            self.bring(p, v.scan, budget);
        } else if let Some(b) = budget.filter(|b| b.adopt)
            && self.owner[p as usize] == 0
            && self.common.is_old(p)
        {
            self.adopt(p, v.scan, b);
        }
        self.unused.remove(&p);
        if !by_scan {
            self.moved.remove(&p);
        }
        let owner = self.owner[p as usize];
        if let Some(b) = self.policy.budget {
            let first = owner != 0 && !by_scan && self.shared.insert(p);
            if b.seen == Seen::All || by_scan || !hit || first {
                self.sketch.add(p);
            }
        }
        let moves = owner != 0
            && self.policy.budget.is_some_and(|b| {
                owner == ENDED && b.ended_at_tail
                    || !by_scan && b.search_moves
                    || matches!(b.admit, Admit::Limit(n)
                        if self.sketch.count(p) >= n)
            });
        if moves {
            self.give_up(p);
            self.common.add(p);
        }
        let touch = !by_scan || budget.is_none_or(|b| b.scans_touch || !hit);
        let stays = v.lookup
            && table > self.frames
            && owner == 0
            && self.common.stays(p, self.policy.rows, us);
        if (owner == 0 || moves) && touch && !stays {
            let young = self.common.used(p, by_scan || v.lookup, us);
            let seen = self.policy.budget.map(|b| b.seen);
            if young && seen == Some(Seen::CheapAndYoung) {
                self.sketch.add(p);
            }
        }
        if v.last {
            self.end(v.scan);
        }
        hit
    }

    /// Whether `scan` may have pages of its own.
    fn grant(&mut self, scan: u32, b: &Budget) -> bool {
        if b.share == Share::FromTheMost || self.granted.contains(&scan) {
            return true;
        }
        let n = self.granted.len() + 1;
        let room = match b.share {
            Share::Even { least } => n * least <= 2 * b.total,
            _ => n * b.pages <= b.total,
        };
        room && self.granted.insert(scan)
    }

    /// How many pages a scan may have now.
    fn limit(&self, b: &Budget) -> usize {
        match b.share {
            Share::Even { least } => {
                let part = b.total / self.granted.len().max(1);
                b.pages.min(part.max(least))
            }
            _ => b.pages,
        }
    }

    /// Reads page `p`, for the scan `scan` if it has a budget.
    fn bring(&mut self, p: u32, scan: u32, budget: Option<Budget>) {
        let full = self.common.len() + self.n_owned >= self.frames;
        // While there is room, a scan is like everybody else.
        let budget = budget.filter(|_| full).filter(|b| match b.admit {
            Admit::Limit(n) => self.sketch.count(p) < n,
            Admit::Ghost => !self.common.remembers(p),
            _ => true,
        });
        let Some(b) = budget else {
            if full && !self.evict_ended() {
                self.evict_common();
            }
            self.common.add(p);
            return;
        };
        let own = self.scans.get(&scan).map_or(0, Queue::len);
        let limit = self.limit(&b);
        // Others have come, so the scan has too many. They are the next to go.
        for _ in limit..own {
            let q = self.scans.get_mut(&scan).unwrap().first().unwrap();
            self.give_up(q);
            self.owner[q as usize] = ENDED;
            self.n_owned += 1;
            self.scans.entry(ENDED).or_default().push(q);
        }
        if own >= limit {
            self.evict_owned(scan);
        } else if self.evict_ended() {
        } else if self.n_owned >= b.total && b.share == Share::FromTheMost {
            // A page of the scan that has the most.
            let most = self.scans.iter().map(|(s, q)| (q.len(), *s)).max();
            self.evict_owned(most.unwrap().1);
        } else {
            self.evict_common();
        }
        self.owner[p as usize] = scan;
        self.n_owned += 1;
        self.scans.entry(scan).or_default().push(p);
    }

    fn adopt(&mut self, p: u32, scan: u32, b: Budget) {
        let own = self.scans.get(&scan).map_or(0, Queue::len);
        if own >= b.pages || self.n_owned >= b.total && own > 0 {
            let q = self.scans.get_mut(&scan).unwrap().first().unwrap();
            self.give_up(q);
            self.common.add(q);
        } else if self.n_owned >= b.total {
            return;
        }
        self.common.take(p);
        self.moved.remove(&p);
        self.owner[p as usize] = scan;
        self.n_owned += 1;
        self.scans.entry(scan).or_default().push(p);
    }

    fn evict_common(&mut self) {
        let p = self.common.evict();
        self.unused.remove(&p);
        self.moved.remove(&p);
    }

    fn evict_ended(&mut self) -> bool {
        let any = self.scans.get(&ENDED).is_some_and(|q| q.len() > 0);
        if any {
            self.evict_owned(ENDED);
        }
        any
    }

    /// The oldest page of `scan` leaves, or takes the place of a common one.
    fn evict_owned(&mut self, scan: u32) {
        let p = self.scans.get_mut(&scan).unwrap().first().unwrap();
        self.give_up(p);
        let b = self.policy.budget.unwrap();
        let compare =
            b.admit == Admit::Compare && !(scan == ENDED && b.ended_at_tail);
        if compare
            && self.sketch.count(p) >= b.least
            && self.moved.len() < b.moved
        {
            let other = self.common.next_out();
            if self.sketch.count(p) > b.times * self.sketch.count(other) {
                self.evict_common();
                self.moved.insert(p);
                if b.to_head {
                    self.common.add_first(p);
                } else {
                    self.common.add(p);
                }
                return;
            }
        }
        self.unused.remove(&p);
        self.common.evicted_elsewhere(p, b.admit == Admit::Ghost);
    }

    fn give_up(&mut self, p: u32) {
        let scan = std::mem::take(&mut self.owner[p as usize]);
        self.scans.get_mut(&scan).unwrap().take(p);
        self.shared.remove(&p);
        self.n_owned -= 1;
    }

    fn end(&mut self, scan: u32) {
        self.until.remove(&scan);
        self.granted.remove(&scan);
        let Some(mut q) = self.scans.remove(&scan) else { return };
        while let Some(p) = q.pop() {
            self.owner[p as usize] = ENDED;
            self.scans.entry(ENDED).or_default().push(p);
        }
    }

    /// The next pages are read once half of the last ones are used. As in the
    /// engine, no more than a quarter of the pool is read ahead and unused.
    fn look_ahead(&mut self, v: &Visit, budget: Option<Budget>) {
        let mut ahead = self.policy.ahead;
        if let Some(b) = budget.filter(|b| b.fit) {
            let scans = self.scans.keys().filter(|s| **s != ENDED).count();
            let share = match b.share {
                Share::FromTheMost => b.total / scans.max(1),
                _ => self.limit(&b),
            };
            ahead = ahead.min(b.pages.min(share) / 2);
        }
        let mut until = self.until.get(&v.scan).copied().unwrap_or(v.page + 1);
        until = until.max(v.page + 1);
        if v.page + (ahead / 2) as u32 >= until || until == v.page + 1 {
            let to = (until + ahead as u32).min(v.table.1);
            while until < to && self.unused.len() < self.frames / 4 {
                if self.owner[until as usize] == 0 && !self.common.has(until) {
                    self.bring(until, v.scan, budget);
                    self.unused.insert(until);
                    self.read_ahead += 1;
                }
                until += 1;
            }
        }
        self.until.insert(v.scan, until);
    }
}

/// What decides which page leaves the common part.
trait Pages {
    fn has(&self, p: u32) -> bool;
    fn len(&self) -> usize;
    /// `p` comes in. There is room for it.
    fn add(&mut self, p: u32);
    /// `p` comes in as the last one to go.
    fn add_first(&mut self, _p: u32) {
        unimplemented!()
    }
    /// `p` is visited, also for the first time. Returns whether it has moved.
    fn used(&mut self, p: u32, by_scan: bool, us: u64) -> bool;
    /// Whether a scan that fetches a row from `p` leaves it where it is.
    fn stays(&mut self, _p: u32, _rows: Rows, _us: u64) -> bool {
        false
    }
    /// Takes a page out.
    fn evict(&mut self) -> u32;
    /// The page that would leave next.
    fn next_out(&self) -> u32 {
        unimplemented!()
    }
    /// Whether `p` is in the old part of the list.
    fn is_old(&self, _p: u32) -> bool {
        unimplemented!()
    }
    /// `p` leaves, but stays in the pool.
    fn take(&mut self, _p: u32) {
        unimplemented!()
    }
    /// A scan has evicted its own page `p`.
    fn evicted_elsewhere(&mut self, _p: u32, _remember: bool) {}
    fn remembers(&self, _p: u32) -> bool {
        unimplemented!()
    }
}

/// `MidpointLru` of the engine.
struct List {
    frames: usize,
    lru: Lru,
    recency_us: u64,
    /// Evictions so far, and when a page was last put at the head.
    freed: u64,
    at_head: Vec<u64>,
    /// The first access of each page in the pool, 0 before it.
    first: Vec<u64>,
    /// The pages that others have made young since `freed` was `since`.
    by_others: u64,
    since: u64,
    is_alone: bool,
}

impl List {
    fn new(frames: usize, pages: usize, recency_us: u64) -> Self {
        Self {
            frames,
            lru: Lru::new(pages),
            recency_us,
            freed: 0,
            at_head: vec![0; pages],
            first: vec![0; pages],
            by_others: 0,
            since: 0,
            is_alone: false,
        }
    }

    /// `buf_page_peek_if_too_old`.
    fn too_old(&self, p: u32, first: u64, us: u64) -> bool {
        if self.freed == 0 {
            return false;
        }
        if self.recency_us != 0 && self.lru.is_old(p) {
            return first > 0 && us - first >= self.recency_us;
        }
        let young = BUF_LRU_OLD_RATIO_DIV
            - old_ratio_for_pct(DEFAULT_OLD_BLOCKS_PCT).0;
        let window = self.frames * young / (BUF_LRU_OLD_RATIO_DIV * 4);
        self.freed > self.at_head[p as usize] + window as u64
    }
}

impl Pages for List {
    fn has(&self, p: u32) -> bool {
        self.lru.contains(p)
    }
    fn len(&self) -> usize {
        self.lru.len()
    }
    /// To the middle of the list.
    fn add(&mut self, p: u32) {
        let at_head = self.lru.insert_old(p);
        self.at_head[p as usize] = if at_head { self.freed } else { 0 };
        self.first[p as usize] = 0;
    }
    fn add_first(&mut self, p: u32) {
        self.lru.insert_young(p);
        self.at_head[p as usize] = self.freed;
        self.first[p as usize] = 0;
    }
    /// `buf_page_set_accessed_make_young`.
    fn used(&mut self, p: u32, by_scan: bool, us: u64) -> bool {
        let i = p as usize;
        let first = self.first[i];
        if self.too_old(p, first, us) {
            self.lru.make_young(p);
            self.at_head[i] = self.freed;
            self.by_others += u64::from(!by_scan);
            return true;
        } else if first == 0 {
            self.first[i] = us;
        }
        false
    }
    fn stays(&mut self, p: u32, rows: Rows, us: u64) -> bool {
        let first = self.first[p as usize];
        let stays = match rows {
            Rows::LikeSearches => false,
            Rows::SecondUse => first == 0,
            Rows::Middle => true,
            Rows::MiddleBesideOthers => {
                // `OTHERS_PERIOD` and `OTHERS_LEAST` in `scan.rs`.
                let evicted = self.freed - self.since;
                if evicted >= self.frames as u64 / 4 {
                    self.is_alone = self.by_others * 64 < evicted;
                    (self.by_others, self.since) = (0, self.freed);
                }
                !self.is_alone
            }
        };
        if stays && first == 0 {
            self.first[p as usize] = us;
        }
        if stays && rows != Rows::SecondUse && self.lru.is_old(p) {
            self.lru.remove(p);
            self.lru.insert_old(p);
        }
        stays
    }
    fn evict(&mut self) -> u32 {
        let p = self.next_out();
        self.lru.remove(p);
        self.freed += 1;
        p
    }
    fn next_out(&self) -> u32 {
        self.lru.iter_from_tail().next().unwrap()
    }
    fn is_old(&self, p: u32) -> bool {
        self.lru.is_old(p)
    }
    fn take(&mut self, p: u32) {
        self.lru.remove(p);
    }
    fn evicted_elsewhere(&mut self, _p: u32, _remember: bool) {
        self.freed += 1;
    }
}

#[derive(Default)]
struct TwoQ {
    frames: usize,
    new: Queue,
    /// Pages that were used again after they had left `new`.
    main: Queue,
    /// Numbers of pages that have left `new`.
    gone: Queue,
}

impl Pages for TwoQ {
    fn has(&self, p: u32) -> bool {
        self.main.has(p) || self.new.has(p)
    }
    fn len(&self) -> usize {
        self.main.len() + self.new.len()
    }
    fn add(&mut self, p: u32) {
        if self.gone.take(p) { &mut self.main } else { &mut self.new }.push(p);
    }
    fn used(&mut self, p: u32, _by_scan: bool, _us: u64) -> bool {
        if self.main.take(p) {
            self.main.push(p);
        }
        false
    }
    fn evict(&mut self) -> u32 {
        if self.new.len() <= self.frames / 4 && self.main.len() > 0 {
            return self.main.pop().unwrap();
        }
        let p = self.new.pop().unwrap();
        self.gone.push(p);
        if self.gone.len() > self.frames / 2 {
            self.gone.pop();
        }
        p
    }
}

struct TinyLfu {
    window: usize,
    sketch: Sketch,
    /// The window, the probation and the protected part.
    queues: [Queue; 3],
}

impl Pages for TinyLfu {
    fn has(&self, p: u32) -> bool {
        self.queues.iter().any(|q| q.has(p))
    }
    fn len(&self) -> usize {
        self.queues.iter().map(Queue::len).sum()
    }
    fn add(&mut self, p: u32) {
        let [window, probation, _] = &mut self.queues;
        window.push(p);
        if window.len() > self.window {
            probation.push(window.pop().unwrap());
        }
    }
    fn used(&mut self, p: u32, _by_scan: bool, _us: u64) -> bool {
        self.sketch.add(p);
        let [window, probation, protected] = &mut self.queues;
        if window.take(p) {
            window.push(p);
        } else if protected.take(p) || probation.take(p) {
            protected.push(p);
            if protected.len() > (probation.len() + protected.len()) * 4 / 5 {
                probation.push(protected.pop().unwrap());
            }
        }
        false
    }
    /// The oldest page of the window against the oldest one of the rest.
    fn evict(&mut self) -> u32 {
        let [window, probation, protected] = &mut self.queues;
        let old = probation.pop().or_else(|| protected.pop());
        if window.len() < self.window {
            return old.unwrap();
        }
        let new = window.pop().unwrap();
        let Some(old) = old else { return new };
        if self.sketch.count(new) > self.sketch.count(old) {
            probation.push(new);
            return old;
        }
        // It stays the next one to go.
        probation.push_front(old);
        new
    }
}

#[derive(Default)]
struct S3Fifo {
    frames: usize,
    latches: u8,
    small: Queue,
    main: Queue,
    ghost: Queue,
    /// The counter of each page, up to 3. None before the first visit, which
    /// isn't counted, because it is the one that the page was read for.
    uses: HashMap<u32, Option<u8>>,
}

impl S3Fifo {
    fn remember(&mut self, p: u32) {
        self.ghost.push(p);
        if self.ghost.len() > self.frames * 9 / 10 {
            self.ghost.pop();
        }
    }
}

impl Pages for S3Fifo {
    fn has(&self, p: u32) -> bool {
        self.uses.contains_key(&p)
    }
    fn len(&self) -> usize {
        self.uses.len()
    }
    fn add(&mut self, p: u32) {
        let known = self.ghost.take(p);
        if known { &mut self.main } else { &mut self.small }.push(p);
        self.uses.insert(p, None);
    }
    fn used(&mut self, p: u32, by_scan: bool, _us: u64) -> bool {
        let n = if by_scan { self.latches } else { 1 };
        let uses = self.uses.get_mut(&p).unwrap();
        *uses = Some(uses.map_or(n - 1, |u| u.saturating_add(n)).min(3));
        false
    }
    fn evict(&mut self) -> u32 {
        loop {
            if self.small.len() >= self.frames / 10 || self.main.len() == 0 {
                let p = self.small.pop().unwrap();
                if self.uses[&p].unwrap_or(0) > 1 {
                    self.uses.insert(p, Some(0));
                    self.main.push(p);
                    continue;
                }
                self.uses.remove(&p);
                self.remember(p);
                return p;
            }
            let p = self.main.pop().unwrap();
            match self.uses[&p] {
                None | Some(0) => {
                    self.uses.remove(&p);
                    return p;
                }
                Some(u) => {
                    self.uses.insert(p, Some(u - 1));
                    self.main.push(p);
                }
            }
        }
    }
    fn evicted_elsewhere(&mut self, p: u32, remember: bool) {
        if remember {
            self.remember(p);
        }
    }
    fn remembers(&self, p: u32) -> bool {
        self.ghost.has(p)
    }
}
