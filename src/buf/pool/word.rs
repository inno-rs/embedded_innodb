//! The 64-bit page state word (design 3.1, D4).
//!
//! ```text
//!  63              48 47 46 45                                          0
//! +------------------+--+--+---------------------------------------------+
//! |   lock field L   |W |XW|               version (46 bits)              |
//! +------------------+--+--+---------------------------------------------+
//! L = 0x0000          EVICTED   (not resident / frame free)  <- all-zero word
//! L = 0x0001          UNLOCKED
//! L = 0x0002..0xFFFB  SHARED(n), n = L-1  (1 ..= 65_530 holders)
//! L = 0xFFFC          MARKED    (unlocked, clock eviction candidate)
//! L = 0xFFFD          EXCLUSIVE
//! L = 0xFFFE..0xFFFF  reserved (debug poison)
//! W                   WAITERS: the parking lot may hold waiters for this word
//! XW                  X_WAITING: an X waiter is parked; new S must wait (D18)
//! ```
//!
//! The word is the page latch, the residency state and (from P8) the
//! optimistic-read version. Every transition is a CAS on the whole word:
//! acquisitions use `Acquire`, releases `Release`. `W` and `XW` are owned
//! by the parking lot ([`super::park`]): they are set by a parking waiter
//! and cleared only under the bucket lock, and the transitions below
//! preserve them.

use super::{
    LatchMode,
    sync::{AtomicU64, Ordering},
};

const LOCK_SHIFT: u32 = 48;
/// `W`: someone may be parked on this word.
pub(crate) const W_BIT: u64 = 1 << 47;
/// `XW`: an exclusive waiter is parked; new shared acquisitions must park.
pub(crate) const XW_BIT: u64 = 1 << 46;
/// Mask of the 46-bit version.
pub const VERSION_MASK: u64 = (1 << 46) - 1;
const LOW_MASK: u64 = (1 << LOCK_SHIFT) - 1;

/// Lock field: not resident.
pub(crate) const L_EVICTED: u16 = 0;
/// Lock field: resident, unlocked.
pub(crate) const L_UNLOCKED: u16 = 1;
/// Lock field: the largest `SHARED(n)` value, `SHARED(65_530)`.
pub(crate) const L_SHARED_MAX: u16 = 0xFFFB;
/// Lock field: unlocked and marked as a clock eviction candidate.
pub(crate) const L_MARKED: u16 = 0xFFFC;
/// Lock field: exclusively latched.
pub(crate) const L_EXCLUSIVE: u16 = 0xFFFD;

/// Maximum number of simultaneous shared holders.
pub const MAX_SHARED: u32 = (L_SHARED_MAX - 1) as u32;

/// Decoded lock field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// Not resident (frame free or page evicted).
    Evicted,
    /// Resident and unlocked.
    Unlocked,
    /// `n` shared holders.
    Shared(u32),
    /// Unlocked, marked for clock eviction (`VmPool`).
    Marked,
    /// Exclusively latched.
    Exclusive,
    /// A reserved value (never produced; debug poison).
    Reserved(u16),
}

/// A snapshot of a state word.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WordState(pub(crate) u64);

impl std::fmt::Debug for WordState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WordState")
            .field("state", &self.state())
            .field("W", &self.waiters())
            .field("XW", &self.x_waiting())
            .field("version", &self.version())
            .finish()
    }
}

impl WordState {
    /// The raw 64-bit value.
    pub fn raw(self) -> u64 {
        self.0
    }

    /// The 16-bit lock field.
    pub fn lock_field(self) -> u16 {
        (self.0 >> LOCK_SHIFT) as u16
    }

    /// The decoded lock field.
    pub fn state(self) -> LockState {
        match self.lock_field() {
            L_EVICTED => LockState::Evicted,
            L_UNLOCKED => LockState::Unlocked,
            l @ 2..=L_SHARED_MAX => LockState::Shared(u32::from(l) - 1),
            L_MARKED => LockState::Marked,
            L_EXCLUSIVE => LockState::Exclusive,
            l => LockState::Reserved(l),
        }
    }

    /// `W`: the parking lot may hold waiters for this word.
    pub fn waiters(self) -> bool {
        self.0 & W_BIT != 0
    }

    /// `XW`: an exclusive waiter is parked.
    pub fn x_waiting(self) -> bool {
        self.0 & XW_BIT != 0
    }

    /// The 46-bit version.
    pub fn version(self) -> u64 {
        self.0 & VERSION_MASK
    }

    /// True if the page is not resident.
    pub fn is_evicted(self) -> bool {
        self.lock_field() == L_EVICTED
    }

    fn with_lock(self, l: u16) -> u64 {
        (self.0 & LOW_MASK) | (u64::from(l) << LOCK_SHIFT)
    }

    fn bumped(self, l: u16) -> u64 {
        let bits = self.0 & (W_BIT | XW_BIT);
        let v = (self.version() + 1) & VERSION_MASK;
        (u64::from(l) << LOCK_SHIFT) | bits | v
    }

    /// Lock field after one more shared acquisition, if the lock field
    /// allows it (ignoring `XW`).
    fn s_successor(self) -> Option<u16> {
        match self.lock_field() {
            L_UNLOCKED | L_MARKED => Some(2),
            l if (2..L_SHARED_MAX).contains(&l) => Some(l + 1),
            _ => None,
        }
    }
}

/// Result of a non-blocking acquisition attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryLock {
    /// The latch was acquired.
    Acquired,
    /// The latch is held incompatibly (or `XW` blocks a new S).
    Busy,
    /// The page is not resident.
    Evicted,
}

/// The per-page state word.
#[derive(Debug)]
#[repr(transparent)]
pub struct PageWord(AtomicU64);

impl Default for PageWord {
    fn default() -> Self {
        Self::new()
    }
}

impl PageWord {
    /// A new, evicted word (all zero, version 0).
    pub fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// A new word that nobody holds. It is made without an atomic operation, so
    /// Shuttle doesn't switch here.
    pub(crate) fn unlocked() -> Self {
        Self(AtomicU64::new(WordState(0).with_lock(L_UNLOCKED)))
    }

    /// Construct from a raw value (tests).
    #[cfg(test)]
    pub(crate) fn from_raw(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }

    /// Load the current state (`Acquire`).
    #[inline]
    pub fn load(&self) -> WordState {
        WordState(self.0.load(Ordering::Acquire))
    }

    /// CAS the whole word. Acquire on success so that a successful
    /// acquisition synchronizes with the previous release.
    pub(crate) fn cas(
        &self,
        cur: WordState,
        new: u64,
        success: Ordering,
    ) -> Result<(), WordState> {
        self.0
            .compare_exchange_weak(cur.0, new, success, Ordering::Acquire)
            .map(|_| ())
            .map_err(WordState)
    }

    /// Try to take a shared latch. New shared acquisitions are refused
    /// while `XW` is set (writer priority, D18), unless `granted` (a waiter
    /// the parking lot has handed the latch to, now or right before this).
    #[inline]
    pub(crate) fn try_lock_s_inner(&self, granted: bool) -> TryLock {
        let mut cur = self.load();
        loop {
            if cur.is_evicted() {
                return TryLock::Evicted;
            }
            if cur.x_waiting() && !granted {
                return TryLock::Busy;
            }
            let Some(l) = cur.s_successor() else {
                return TryLock::Busy;
            };
            match self.cas(cur, cur.with_lock(l), Ordering::Acquire) {
                Ok(()) => return TryLock::Acquired,
                Err(now) => cur = now,
            }
        }
    }

    /// Try to take a shared latch (never waits). Fails while an X waiter
    /// is parked (D18).
    #[inline]
    pub fn try_lock_s(&self) -> TryLock {
        self.try_lock_s_inner(false)
    }

    /// Try to take the exclusive latch (never waits). `MARKED` counts as
    /// unlocked.
    #[inline]
    pub fn try_lock_x(&self) -> TryLock {
        let mut cur = self.load();
        loop {
            match cur.lock_field() {
                L_EVICTED => return TryLock::Evicted,
                L_UNLOCKED | L_MARKED => {}
                _ => return TryLock::Busy,
            }
            match self.cas(cur, cur.with_lock(L_EXCLUSIVE), Ordering::Acquire)
            {
                Ok(()) => return TryLock::Acquired,
                Err(now) => cur = now,
            }
        }
    }

    /// Whether the latch could be had at this moment, by the rules of
    /// [`Self::try_lock_x`] or [`Self::try_lock_s_inner`]. An evicted page counts
    /// as free: nobody has to wait for it here. It only looks, so it doesn't
    /// take the cache line from those who change the word.
    pub(crate) fn looks_free(&self, latch: LatchMode, granted: bool) -> bool {
        let cur = self.load();
        cur.is_evicted()
            || match latch {
                LatchMode::Exclusive => {
                    matches!(cur.lock_field(), L_UNLOCKED | L_MARKED)
                }
                LatchMode::Shared => {
                    (granted || !cur.x_waiting())
                        && cur.s_successor().is_some()
                }
            }
    }

    /// Release one shared latch. Returns the word *before* the release so
    /// the caller can see `W` (and whether the reader count was
    /// saturated).
    pub fn unlock_s(&self) -> WordState {
        let mut cur = self.load();
        loop {
            let l = cur.lock_field();
            assert!(
                (2..=L_SHARED_MAX).contains(&l),
                "unlock_s on a word not held shared: {cur:?}"
            );
            match self.cas(cur, cur.with_lock(l - 1), Ordering::Release) {
                Ok(()) => return cur,
                Err(now) => cur = now,
            }
        }
    }

    /// Release the exclusive latch: `UNLOCKED`, version + 1. Returns the
    /// word before the release.
    pub fn unlock_x(&self) -> WordState {
        let mut cur = self.load();
        loop {
            assert_eq!(
                cur.lock_field(),
                L_EXCLUSIVE,
                "unlock_x on a word not held exclusively: {cur:?}"
            );
            match self.cas(cur, cur.bumped(L_UNLOCKED), Ordering::Release) {
                Ok(()) => return cur,
                Err(now) => cur = now,
            }
        }
    }

    /// Miss claim: `EVICTED` → `EXCLUSIVE` (version unchanged). Returns
    /// false if the word is not evicted.
    pub fn claim(&self) -> bool {
        let mut cur = self.load();
        loop {
            if !cur.is_evicted() {
                return false;
            }
            match self.cas(cur, cur.with_lock(L_EXCLUSIVE), Ordering::Acquire)
            {
                Ok(()) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// Evict: `EXCLUSIVE` → `EVICTED`, version + 1. Returns the word before
    /// the transition (the caller wakes every waiter if `W` was set).
    pub fn evict(&self) -> WordState {
        let mut cur = self.load();
        loop {
            assert_eq!(
                cur.lock_field(),
                L_EXCLUSIVE,
                "evict on a word not held exclusively: {cur:?}"
            );
            match self.cas(cur, cur.bumped(L_EVICTED), Ordering::Release) {
                Ok(()) => return cur,
                Err(now) => cur = now,
            }
        }
    }

    /// Clock mark: `UNLOCKED` → `MARKED`. Returns false otherwise.
    pub fn mark(&self) -> bool {
        let mut cur = self.load();
        loop {
            if cur.lock_field() != L_UNLOCKED {
                return false;
            }
            match self.cas(cur, cur.with_lock(L_MARKED), Ordering::Relaxed) {
                Ok(()) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// Set `W` (and `XW` if `x`) unless the word became acquirable, in
    /// which case nothing changes and `Err(state)` is returned. Called by a
    /// parking waiter under its bucket lock.
    pub(crate) fn set_waiting(
        &self,
        cur: WordState,
        x: bool,
    ) -> Result<(), WordState> {
        let bits = W_BIT | if x { XW_BIT } else { 0 };
        if cur.0 & bits == bits {
            return Ok(());
        }
        self.cas(cur, cur.0 | bits, Ordering::Relaxed)
    }

    /// Make `W`/`XW` equal to `(w, xw)`. Called only under the bucket lock,
    /// which serializes all waiter-bit changes for this word.
    pub(crate) fn set_waiter_bits(&self, w: bool, xw: bool) {
        let want = if w { W_BIT } else { 0 } | if xw { XW_BIT } else { 0 };
        let mut cur = self.load();
        loop {
            if cur.0 & (W_BIT | XW_BIT) == want {
                return;
            }
            let new = (cur.0 & !(W_BIT | XW_BIT)) | want;
            match self.cas(cur, new, Ordering::Relaxed) {
                Ok(()) => return,
                Err(now) => cur = now,
            }
        }
    }
}
