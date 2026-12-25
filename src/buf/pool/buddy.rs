//! A binary buddy allocator for compressed page images
//! (`buf/buf0buddy.c` of Embedded InnoDB 1.0.6).
//!
//! Blocks of 1, 2, 4, 8 and 16 KiB (the compressed page sizes) are carved
//! from 16 KiB chunks. `alloc` takes the lowest free block of the size
//! class, splitting a larger free block when the class is empty (the upper
//! half of each split goes to the free list of the smaller class, as
//! `buf_buddy_alloc_from` does); `free` merges a block with its buddy (the
//! other half of the block it was split from) while the buddy is free, and
//! a chunk that becomes entirely free is handed back to the caller
//! (`buf_buddy_free_low` returning the block to the free list of the pool).
//!
//! The allocator works on offsets only. It does not own memory: a chunk is
//! identified by a caller-chosen id (the pools use the descriptor of the
//! frame they took out of circulation for it), so the chunks are
//! accounted against the pool's frames exactly like 1.0.6, which takes
//! them from `buf_LRU_get_free_block` (design doc, "Compressed pages").
//! `buf_buddy_relocate` (moving a block to merge fragmented chunks) is not
//! ported.

use std::collections::BTreeSet;

use crate::page::page0zip::PAGE_ZIP_MIN_SIZE;

/// Size of a chunk (`UNIV_PAGE_SIZE`).
pub const BUDDY_CHUNK_SIZE: usize =
    crate::innodb::innodb0types::UNIV_PAGE_SIZE;
/// Smallest block (`PAGE_ZIP_MIN_SIZE`, 1 KiB).
pub const BUDDY_LOW: usize = PAGE_ZIP_MIN_SIZE;
/// Number of size classes: 1, 2, 4, 8 and 16 KiB.
pub const BUDDY_SIZES: usize =
    (BUDDY_CHUNK_SIZE / BUDDY_LOW).trailing_zeros() as usize + 1;

/// The size class of a block of `size` bytes (`buf_buddy_get_slot`):
/// the smallest class whose blocks hold `size` bytes. `None` if `size` is
/// 0 or larger than a chunk.
pub fn buddy_class(size: usize) -> Option<usize> {
    if size == 0 || size > BUDDY_CHUNK_SIZE {
        return None;
    }
    let units = size.div_ceil(BUDDY_LOW).next_power_of_two();
    Some(units.trailing_zeros() as usize)
}

/// Bytes in a block of class `class`.
pub const fn buddy_class_size(class: usize) -> usize {
    BUDDY_LOW << class
}

/// An allocated block: chunk slot, offset in the chunk and size class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BuddyBlock {
    slot: u32,
    off: u32,
    class: u8,
}

impl BuddyBlock {
    /// The chunk slot (index into the allocator's chunk table).
    pub fn slot(&self) -> usize {
        self.slot as usize
    }

    /// Byte offset of the block in its chunk.
    pub fn offset(&self) -> usize {
        self.off as usize
    }

    /// Size in bytes.
    pub fn size(&self) -> usize {
        buddy_class_size(self.class as usize)
    }

    /// Size class.
    pub fn class(&self) -> usize {
        self.class as usize
    }
}

/// The allocator. `C` identifies a chunk to its owner.
#[derive(Debug)]
pub struct BuddyAlloc<C> {
    /// Free blocks per class, as `(slot, offset)`, lowest first.
    free: [BTreeSet<(u32, u32)>; BUDDY_SIZES],
    /// Chunk ids by slot; `None` for a slot whose chunk was returned.
    chunks: Vec<Option<C>>,
    /// Reusable slots.
    free_slots: Vec<u32>,
    /// Bytes allocated per slot.
    used: Vec<usize>,
    /// Blocks allocated, per class (status counters, `buf_buddy_stat`).
    n_used: [usize; BUDDY_SIZES],
}

impl<C> Default for BuddyAlloc<C> {
    fn default() -> Self {
        Self {
            free: Default::default(),
            chunks: Vec::new(),
            free_slots: Vec::new(),
            used: Vec::new(),
            n_used: [0; BUDDY_SIZES],
        }
    }
}

impl<C: Copy> BuddyAlloc<C> {
    /// No chunks.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of chunks held.
    pub fn n_chunks(&self) -> usize {
        self.chunks.iter().filter(|c| c.is_some()).count()
    }

    /// Whether a chunk has no block. [`BuddyAlloc::free`] returns those.
    pub fn has_empty_chunk(&self) -> bool {
        !self.free[BUDDY_SIZES - 1].is_empty()
    }

    /// The chunk ids held.
    pub fn chunk_ids(&self) -> impl Iterator<Item = C> + '_ {
        self.chunks.iter().flatten().copied()
    }

    /// The chunk id of `slot`.
    pub fn chunk(&self, slot: usize) -> Option<C> {
        self.chunks.get(slot).copied().flatten()
    }

    /// Blocks allocated in class `class`.
    pub fn n_used(&self, class: usize) -> usize {
        self.n_used[class]
    }

    /// Bytes allocated in all chunks.
    pub fn bytes_used(&self) -> usize {
        self.used.iter().sum()
    }

    /// Free bytes in all chunks.
    pub fn bytes_free(&self) -> usize {
        self.n_chunks() * BUDDY_CHUNK_SIZE - self.bytes_used()
    }

    /// `buf_buddy_alloc` without taking a new chunk: a block of `size`
    /// bytes, or `None` if no free block of that size or larger exists
    /// (the caller then adds a chunk with [`BuddyAlloc::add_chunk`]).
    /// Panics if `size` is not 1..=16 KiB.
    pub fn alloc(&mut self, size: usize) -> Option<BuddyBlock> {
        let class = buddy_class(size).expect("buddy block size");
        // The smallest non-empty class at or above `class`.
        let from = (class..BUDDY_SIZES).find(|&c| !self.free[c].is_empty())?;
        let (slot, off) = self.free[from].pop_first().expect("non-empty");
        // Split down to `class`: keep the lower half, free the upper one
        // (buf_buddy_alloc_from).
        for c in (class..from).rev() {
            self.free[c].insert((slot, off + buddy_class_size(c) as u32));
        }
        self.used[slot as usize] += buddy_class_size(class);
        self.n_used[class] += 1;
        Some(BuddyBlock { slot, off, class: class as u8 })
    }

    /// Add chunk `id` (a free 16 KiB block). Returns its slot.
    pub fn add_chunk(&mut self, id: C) -> usize {
        let slot = match self.free_slots.pop() {
            Some(s) => {
                self.chunks[s as usize] = Some(id);
                self.used[s as usize] = 0;
                s
            }
            None => {
                self.chunks.push(Some(id));
                self.used.push(0);
                (self.chunks.len() - 1) as u32
            }
        };
        self.free[BUDDY_SIZES - 1].insert((slot, 0));
        slot as usize
    }

    /// [`BuddyAlloc::alloc`], adding chunk `new_chunk()` first if needed.
    pub fn alloc_with(
        &mut self,
        size: usize,
        new_chunk: impl FnOnce() -> Option<C>,
    ) -> Option<BuddyBlock> {
        if let Some(b) = self.alloc(size) {
            return Some(b);
        }
        self.add_chunk(new_chunk()?);
        self.alloc(size)
    }

    /// `buf_buddy_free`: return `b`, merging it with its free buddies.
    /// If its chunk becomes entirely free, the chunk is removed and its id
    /// returned. Panics on a block that is not allocated (double free).
    pub fn free(&mut self, b: BuddyBlock) -> Option<C> {
        let (slot, mut off, mut class) = (b.slot, b.off, b.class as usize);
        assert!(
            self.chunks.get(slot as usize).is_some_and(|c| c.is_some()),
            "buddy free of a block of a returned chunk"
        );
        let size = buddy_class_size(class);
        assert!(
            self.used[slot as usize] >= size && self.n_used[class] > 0,
            "buddy double free"
        );
        debug_assert!(
            !self.is_free_overlapping(slot, off, size),
            "buddy double free"
        );
        self.used[slot as usize] -= size;
        self.n_used[class] -= 1;
        while class + 1 < BUDDY_SIZES {
            let buddy = off ^ buddy_class_size(class) as u32;
            if !self.free[class].remove(&(slot, buddy)) {
                break;
            }
            off = off.min(buddy);
            class += 1;
        }
        if class == BUDDY_SIZES - 1 {
            debug_assert_eq!(off, 0);
            debug_assert_eq!(self.used[slot as usize], 0);
            let id = self.chunks[slot as usize].take();
            self.free_slots.push(slot);
            return id;
        }
        self.free[class].insert((slot, off));
        None
    }

    /// Whether any free block of `slot` overlaps `[off, off + size)`.
    fn is_free_overlapping(&self, slot: u32, off: u32, size: usize) -> bool {
        let end = off + size as u32;
        self.free.iter().enumerate().any(|(c, set)| {
            let s = buddy_class_size(c) as u32;
            set.range((slot, 0)..(slot + 1, 0))
                .any(|&(_, o)| o < end && off < o + s)
        })
    }

    /// Consistency check (tests): free blocks are aligned, inside their
    /// chunk, disjoint, never two free buddies, and free + used bytes add
    /// up per chunk.
    pub fn validate(&self) -> Result<(), String> {
        let mut free_bytes = vec![0usize; self.chunks.len()];
        let mut seen: Vec<(u32, u32, u32)> = Vec::new();
        for (c, set) in self.free.iter().enumerate() {
            let s = buddy_class_size(c) as u32;
            for &(slot, off) in set {
                if self.chunks.get(slot as usize).is_none_or(|c| c.is_none()) {
                    return Err(format!("free block in empty slot {slot}"));
                }
                if off % s != 0 || off + s > BUDDY_CHUNK_SIZE as u32 {
                    return Err(format!("misaligned free block {slot}:{off}"));
                }
                if c + 1 < BUDDY_SIZES && set.contains(&(slot, off ^ s)) {
                    return Err(format!("unmerged buddies {slot}:{off}/{s}"));
                }
                seen.push((slot, off, off + s));
                free_bytes[slot as usize] += s as usize;
            }
        }
        seen.sort();
        for w in seen.windows(2) {
            if w[0].0 == w[1].0 && w[0].2 > w[1].1 {
                return Err(format!("overlapping free blocks {w:?}"));
            }
        }
        for (slot, c) in self.chunks.iter().enumerate() {
            let total = free_bytes[slot] + self.used[slot];
            if c.is_some() && total != BUDDY_CHUNK_SIZE {
                return Err(format!("chunk {slot}: {total} bytes accounted"));
            }
            if c.is_none() && total != 0 {
                return Err(format!("returned slot {slot} has blocks"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn classes() {
        assert_eq!(BUDDY_SIZES, 5);
        assert_eq!(buddy_class(1024), Some(0));
        assert_eq!(buddy_class(1), Some(0));
        assert_eq!(buddy_class(1025), Some(1));
        assert_eq!(buddy_class(2048), Some(1));
        assert_eq!(buddy_class(4096), Some(2));
        assert_eq!(buddy_class(8192), Some(3));
        assert_eq!(buddy_class(16384), Some(4));
        assert_eq!(buddy_class(0), None);
        assert_eq!(buddy_class(16385), None);
    }

    #[test]
    fn split_and_merge() {
        let mut a: BuddyAlloc<u32> = BuddyAlloc::new();
        assert_eq!(a.alloc(1024), None);
        a.add_chunk(7);
        let b1 = a.alloc(1024).unwrap();
        assert_eq!((b1.slot(), b1.offset(), b1.size()), (0, 0, 1024));
        // The split left free blocks 1K@1K, 2K@2K, 4K@4K, 8K@8K.
        let b2 = a.alloc(2048).unwrap();
        assert_eq!(b2.offset(), 2048);
        let b3 = a.alloc(1024).unwrap();
        assert_eq!(b3.offset(), 1024);
        let b4 = a.alloc(8192).unwrap();
        assert_eq!(b4.offset(), 8192);
        let b5 = a.alloc(4096).unwrap();
        assert_eq!(b5.offset(), 4096);
        assert_eq!(a.bytes_free(), 0);
        assert_eq!(a.alloc(1024), None);
        a.validate().unwrap();
        for b in [b1, b4, b3, b5] {
            assert_eq!(a.free(b), None);
            a.validate().unwrap();
        }
        // The last free merges everything and returns the chunk.
        assert_eq!(a.free(b2), Some(7));
        assert_eq!(a.n_chunks(), 0);
        a.validate().unwrap();
        // The slot is reused.
        assert_eq!(a.add_chunk(9), 0);
        assert_eq!(a.alloc(16384).unwrap().offset(), 0);
    }

    #[test]
    fn alloc_with_takes_a_chunk_only_when_needed() {
        let mut a: BuddyAlloc<u32> = BuddyAlloc::new();
        let mut next = 100;
        let mut chunk = || {
            next += 1;
            Some(next)
        };
        let bs: Vec<_> =
            (0..32).map(|_| a.alloc_with(1024, &mut chunk).unwrap()).collect();
        assert_eq!(a.n_chunks(), 2);
        assert_eq!(a.alloc_with(1024, || None), None);
        let mut returned = Vec::new();
        for b in bs {
            returned.extend(a.free(b));
        }
        assert_eq!(returned, vec![101, 102]);
    }

    #[test]
    #[should_panic(expected = "double free")]
    fn double_free_panics() {
        let mut a: BuddyAlloc<u32> = BuddyAlloc::new();
        a.add_chunk(1);
        let b = a.alloc(1024).unwrap();
        let _keep = a.alloc(1024).unwrap();
        a.free(b);
        a.free(b);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]
        #[test]
        fn random_sequences(ops in prop::collection::vec((0u8..5, any::<bool>(), any::<u16>()), 1..300)) {
            let mut a: BuddyAlloc<u32> = BuddyAlloc::new();
            let mut next = 0u32;
            let mut live: Vec<BuddyBlock> = Vec::new();
            let mut chunks_out = 0usize;
            for (class, is_alloc, pick) in ops {
                if is_alloc || live.is_empty() {
                    let size = buddy_class_size(class as usize);
                    let b = a.alloc_with(size, || { next += 1; chunks_out += 1; Some(next) }).unwrap();
                    prop_assert_eq!(b.size(), size);
                    prop_assert_eq!(b.offset() % size, 0);
                    // No overlap with a live block of the same chunk.
                    for o in &live {
                        if o.slot() == b.slot() {
                            prop_assert!(o.offset() + o.size() <= b.offset() || b.offset() + b.size() <= o.offset());
                        }
                    }
                    live.push(b);
                } else {
                    let b = live.swap_remove(pick as usize % live.len());
                    if a.free(b).is_some() {
                        chunks_out -= 1;
                    }
                }
                a.validate().map_err(TestCaseError::fail)?;
                prop_assert_eq!(a.n_chunks(), chunks_out);
                prop_assert_eq!(a.bytes_used(), live.iter().map(|b| b.size()).sum::<usize>());
            }
            for b in live.drain(..) {
                a.free(b);
            }
            prop_assert_eq!(a.n_chunks(), 0);
            a.validate().map_err(TestCaseError::fail)?;
        }
    }
}
