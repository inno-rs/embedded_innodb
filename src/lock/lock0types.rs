//! Lock modes, `type_mode` flag bits and the mode matrices.
//!
//! ref: include/lock0types.h, include/lock0lock.h, lock/lock0lock.c
//! (`LOCK_MODE_COMPATIBILITY`, `LOCK_MODE_STRONGER_OR_EQ`).

use std::fmt::{Display, Formatter};

use crate::innodb::innodb0types::PageId;

/// The `type_mode` word of a lock: a [`LockMode`] in the low 4 bits,
/// `LOCK_TABLE`/`LOCK_REC` in bits 4..8, and the flag bits above.
pub type TypeMode = u32;

/// Mask used to extract the mode from `type_mode`.
pub const LOCK_MODE_MASK: TypeMode = 0xF;

/// Table lock.
pub const LOCK_TABLE: TypeMode = 16;

/// Record lock.
pub const LOCK_REC: TypeMode = 32;

/// Mask used to extract the type (table or record) from `type_mode`.
pub const LOCK_TYPE_MASK: TypeMode = 0xF0;

/// The lock is waiting to be granted.
pub const LOCK_WAIT: TypeMode = 256;

/// An ordinary next-key lock: the record and the gap before it. This is
/// the absence of `LOCK_GAP` and `LOCK_REC_NOT_GAP`.
pub const LOCK_ORDINARY: TypeMode = 0;

/// The lock holds only on the gap before the record.
pub const LOCK_GAP: TypeMode = 512;

/// The lock holds only on the record, not on the gap before it.
pub const LOCK_REC_NOT_GAP: TypeMode = 1024;

/// A gap lock requested by an insert that has to wait for conflicting
/// gap locks of other transactions. Only meaningful with `LOCK_GAP`.
pub const LOCK_INSERT_INTENTION: TypeMode = 2048;

/// Number of real lock modes (`LOCK_NUM`).
pub const LOCK_NUM: usize = 5;

/// Basic lock mode (`enum lock_mode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum LockMode {
    /// `LOCK_IS`: intention shared.
    IS = 0,
    /// `LOCK_IX`: intention exclusive.
    IX = 1,
    /// `LOCK_S`: shared.
    S = 2,
    /// `LOCK_X`: exclusive.
    X = 3,
    /// `LOCK_AUTO_INC`: the table's auto-increment counter, exclusive.
    AutoInc = 4,
    /// `LOCK_NONE`: consistent read, no lock.
    None = 5,
}

impl LockMode {
    /// Decodes the mode bits of a `type_mode` word.
    pub fn from_type_mode(type_mode: TypeMode) -> LockMode {
        match type_mode & LOCK_MODE_MASK {
            0 => LockMode::IS,
            1 => LockMode::IX,
            2 => LockMode::S,
            3 => LockMode::X,
            4 => LockMode::AutoInc,
            _ => LockMode::None,
        }
    }

    /// The mode as `type_mode` bits.
    pub const fn bits(self) -> TypeMode {
        self as TypeMode
    }

    /// `lock_get_mode_str`.
    pub fn as_str(self) -> &'static str {
        match self {
            LockMode::IS => "IS",
            LockMode::IX => "IX",
            LockMode::S => "S",
            LockMode::X => "X",
            LockMode::AutoInc => "AUTO_INC",
            LockMode::None => "NONE",
        }
    }

    /// A mode a record lock can have: S or X, or IS or IX when a client
    /// selects with them (`ib_cursor_set_lock_mode`, as 1.0.6 allows).
    pub fn is_rec_mode(self) -> bool {
        !matches!(self, LockMode::AutoInc | LockMode::None)
    }

    /// `lock_mode_compatible`: can `self` and `other` be granted to two
    /// different transactions at the same time?
    ///
    /// `LOCK_NONE` (which `ib_cursor_lock` and `ib_cursor_set_lock_mode`
    /// let through) gets what 1.0.6's bit test `LK(mode1, mode2)` gives
    /// it, see [`lk`].
    pub fn compatible(self, other: LockMode) -> bool {
        lk(&LOCK_COMPATIBILITY_MATRIX, self, other)
    }

    /// `lock_mode_stronger_or_eq`, with `LOCK_NONE` as [`Self::compatible`].
    pub fn stronger_or_eq(self, other: LockMode) -> bool {
        lk(&LOCK_STRENGTH_MATRIX, self, other)
    }
}

impl Display for LockMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `matrix & LK(a, b)` as 1.0.6 computes it: the matrices are bit sets
/// indexed `a * LOCK_NUM + b`, so for `LOCK_NONE` (5) as `b` the bit read
/// is that of `(a + 1, LOCK_IS)`, and as `a` (or for `(AUTO_INC, NONE)`)
/// a bit past the matrix, which is 0. Release builds of 1.0.6 do this
/// when a client passes `IB_LOCK_NONE` to `ib_cursor_lock` (only debug
/// builds assert); it is kept for identical lock behaviour.
fn lk(
    matrix: &[[bool; LOCK_NUM]; LOCK_NUM],
    a: LockMode,
    b: LockMode,
) -> bool {
    let bit = a as usize * LOCK_NUM + b as usize;
    bit < LOCK_NUM * LOCK_NUM && matrix[bit / LOCK_NUM][bit % LOCK_NUM]
}

/// Lock compatibility matrix (`LOCK_MODE_COMPATIBILITY`).
#[rustfmt::skip]
pub const LOCK_COMPATIBILITY_MATRIX: [[bool; LOCK_NUM]; LOCK_NUM] = [
    /*          IS     IX     S      X      AI    */
    /* IS */ [  true,  true,  true,  false, true  ],
    /* IX */ [  true,  true,  false, false, true  ],
    /* S  */ [  true,  false, true,  false, false ],
    /* X  */ [  false, false, false, false, false ],
    /* AI */ [  true,  true,  false, false, false ],
];

/// Stronger-or-equal relation (`LOCK_MODE_STRONGER_OR_EQ`); row = mode1,
/// column = mode2.
#[rustfmt::skip]
pub const LOCK_STRENGTH_MATRIX: [[bool; LOCK_NUM]; LOCK_NUM] = [
    /*          IS     IX     S      X      AI    */
    /* IS */ [  true,  false, false, false, false ],
    /* IX */ [  true,  true,  false, false, false ],
    /* S  */ [  true,  false, true,  false, false ],
    /* X  */ [  true,  true,  true,  true,  true  ],
    /* AI */ [  false, false, false, false, true  ],
];

/// Identifier of a lock struct inside one [`LockSys`].
///
/// [`LockSys`]: crate::lock::lock0lock::LockSys
#[derive(Copy, Clone, Eq, PartialEq, Debug, Hash, PartialOrd, Ord)]
pub struct LockId(pub u64);

impl Display for LockId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The index (and its table) a record lock belongs to (`lock->index`).
/// Plain ids so the lock system does not depend on dictionary objects.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Hash, Default)]
pub struct LockIndex {
    /// Id of the table the index belongs to.
    pub table_id: u64,
    /// Id of the index.
    pub index_id: u64,
}

/// A page as the lock system sees it: its id and the number of records
/// in its heap (`page_dir_get_n_heap`), which sizes new lock bitmaps.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Hash)]
pub struct PageRef {
    /// Page id.
    pub page_id: PageId,
    /// `PAGE_N_HEAP` of the page (without the compact-format flag).
    pub n_heap: usize,
}

impl PageRef {
    /// A page reference.
    pub fn new(page_id: PageId, n_heap: usize) -> Self {
        PageRef { page_id, n_heap }
    }
}
