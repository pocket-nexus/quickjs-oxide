//! `Arena<T>`: a `Vec<T>` with a side live bitmap and a side mark bitmap.
//!
//! The live bitmap is what sweep uses to tell free slots from dead records,
//! and allocation takes the lowest clear bit at or after a cursor, so reuse is
//! lowest index first and deterministic. Only debug and `gc-stress` builds
//! assert liveness on access; release builds check nothing.
//!
//! The record vector grows by [`step_bytes`] and gives back a trailing free
//! run of more than a quarter of its capacity after a sweep.

use alloc::vec::Vec;
use core::mem;

use super::gc::Room;

/// A record stored in an [`Arena`].
pub trait Record {
    /// Whether this arena maintains a 1-byte saturating Perceus side-RC table.
    /// Only `ObjectHeader` sets `true`; all other arenas pay 0 bytes and 0 ops.
    const TRACK_RC: bool = false;

    /// The poison value written over a freed slot. It must own no heap memory.
    fn vacant() -> Self;

    /// Bytes owned outside the arena slot (string contents, tables), counted
    /// toward the heap cap.
    fn extra_bytes(&self) -> usize {
        0
    }
}

const CHECK_LIVE: bool = cfg!(any(debug_assertions, feature = "gc-stress"));

/// Below this many bytes a vector doubles. The allocator keeps such blocks
/// in its heaps, where growing one copies it and leaves the old block
/// resident; a doubling makes that happen once per doubling. Larger blocks
/// are each their own mapping and grow in place (`mremap`), so they grow by
/// [`STEP`] and their slack stays below one step.
pub const DOUBLING_LIMIT: usize = 32 << 20;
pub const STEP: usize = 2 << 20;

/// The bytes a vector of `capacity` bytes grows by.
#[inline]
pub fn step_bytes(capacity: usize, unit: usize) -> usize {
    if capacity < DOUBLING_LIMIT {
        capacity.max(4 * unit)
    } else {
        STEP
    }
}

/// The capacity, in elements of `unit` bytes, after growing from `capacity`
/// until it holds `needed`.
pub fn grown_capacity(mut capacity: usize, needed: usize, unit: usize) -> usize {
    while capacity < needed {
        capacity += step_bytes(capacity * unit, unit).div_ceil(unit);
    }
    capacity
}

/// Saturating reference-count ceiling in an [`Arena`]'s 1-byte Perceus side
/// table: records at `RC_SATURATED` are shared or heap-escaped and reclaimed
/// by mark-sweep rather than eager Perceus drops.
pub const RC_SATURATED: u8 = u8::MAX;
/// Uniquely owned Perceus leaf record with guaranteed zero non-saturated
/// children (`DropReg` and saturation are O(1) without scanning slots).
pub const RC_UNIQUE_LEAF: u8 = 1;
/// Uniquely owned Perceus parent record whose slots/elements may hold
/// non-saturated (`rc < RC_SATURATED`) child values (`DropReg` and saturation
/// cascade into its children).
pub const RC_UNIQUE_PARENT: u8 = 0x81;

/// True when `rc` denotes a uniquely-owned Perceus record (leaf or parent).
#[inline(always)]
pub const fn is_unique_rc(rc: u8) -> bool {
    (rc & 0x7f) == 1
}

/// True when `rc` denotes a uniquely-owned Perceus parent that may own
/// non-saturated child records.
#[inline(always)]
pub const fn has_unique_children_rc(rc: u8) -> bool {
    rc == RC_UNIQUE_PARENT
}

pub struct Arena<T> {
    records: Vec<T>,
    /// 1-byte saturating Perceus reference count per slot when `rc_active` is
    /// `true` (`0` when free, `1..254` while Perceus-tracked, [`RC_SATURATED`]
    /// when shared/escaped); lazily allocated on the first unique object so
    /// non-Perceus workloads pay 0 bytes and 0 cache touches.
    rc: Vec<u8>,
    rc_active: bool,
    /// Count of live slots currently holding a non-saturated Perceus RC (`1..254`),
    /// allowing `O(1)` fast-path skipping of saturation barriers when zero.
    unique_count: u32,
    saturated_count: u64,
    perceus_saturations: u64,
    live: Vec<u64>,
    marks: Vec<u64>,
    /// Slots below `records.len()` that are free and reusable.
    free_count: usize,
    /// No reusable free slot lies below word `cursor` of `live`.
    cursor: usize,
    /// Under `gc-stress`, slots freed by a sweep are reusable only after the
    /// next sweep, so a stale index is not immediately recycled into a live
    /// record and the liveness assertion catches it.
    #[cfg(feature = "gc-stress")]
    quarantine: Vec<u64>,
    live_count: usize,
    extra: usize,
}

#[inline]
fn bit(index: u32) -> (usize, u64) {
    ((index / 64) as usize, 1u64 << (index % 64))
}

impl<T: Record> Default for Arena<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Record> Arena<T> {
    pub fn new() -> Self {
        Arena {
            records: Vec::new(),
            rc: Vec::new(),
            rc_active: false,
            unique_count: 0,
            saturated_count: 0,
            perceus_saturations: 0,
            live: Vec::new(),
            marks: Vec::new(),
            free_count: 0,
            cursor: 0,
            #[cfg(feature = "gc-stress")]
            quarantine: Vec::new(),
            live_count: 0,
            extra: 0,
        }
    }

    /// Stores `value` in the lowest free slot, or past the last one, with
    /// [`RC_SATURATED`] (GC-managed). Returns its index. A growth step is
    /// charged to `room`.
    #[inline(always)]
    pub fn alloc(&mut self, value: T, room: &mut Room) -> u32 {
        self.alloc_with_rc(value, RC_SATURATED, room)
    }

    #[inline(always)]
    fn alloc_with_rc(&mut self, value: T, initial_rc: u8, room: &mut Room) -> u32 {
        debug_assert!(initial_rc != 0);
        if T::TRACK_RC && initial_rc < RC_SATURATED && !self.rc_active {
            self.activate_rc();
        }
        self.extra += value.extra_bytes();
        self.live_count += 1;
        if T::TRACK_RC {
            if initial_rc < RC_SATURATED {
                self.unique_count += 1;
            } else {
                self.saturated_count += 1;
            }
        }
        if self.free_count != 0 {
            let index = self.take_free();
            self.records[index as usize] = value;
            if T::TRACK_RC && self.rc_active {
                self.rc[index as usize] = initial_rc;
            }
            return index;
        }
        self.push(value, initial_rc, room)
    }

    /// The slots of word `word` that are not reusable: live, or quarantined.
    #[inline(always)]
    fn taken(&self, word: usize) -> u64 {
        #[cfg(feature = "gc-stress")]
        return self.live[word] | self.quarantine[word];
        #[cfg(not(feature = "gc-stress"))]
        self.live[word]
    }

    /// The lowest free slot at or after the cursor, marked live.
    #[inline(always)]
    fn take_free(&mut self) -> u32 {
        let mut word = self.cursor;
        loop {
            let taken = self.taken(word);
            if taken != u64::MAX {
                let low = (!taken).trailing_zeros();
                self.live[word] |= 1 << low;
                self.cursor = word;
                self.free_count -= 1;
                let index = word as u32 * 64 + low;
                debug_assert!((index as usize) < self.records.len());
                return index;
            }
            word += 1;
        }
    }

    #[inline(never)]
    fn push(&mut self, value: T, initial_rc: u8, room: &mut Room) -> u32 {
        let index = u32::try_from(self.records.len()).expect("arena index overflow");
        if self.records.len() == self.records.capacity() {
            let before = self.bytes_without_extra();
            let unit = mem::size_of::<T>().max(1);
            let old = self.records.capacity();
            let capacity = grown_capacity(old, old + 1, unit);
            self.records.reserve_exact(capacity - old);
            let new_cap = self.records.capacity();
            if T::TRACK_RC && self.rc_active && self.rc.capacity() < new_cap {
                self.rc.reserve_exact(new_cap - self.rc.len());
            }
            let words = new_cap.div_ceil(64);
            self.live.reserve_exact(words - self.live.len());
            self.marks.reserve_exact(words - self.marks.len());
            #[cfg(feature = "gc-stress")]
            self.quarantine.reserve_exact(words - self.quarantine.len());
            room.take(self.bytes_without_extra() - before);
        }
        self.records.push(value);
        if T::TRACK_RC && self.rc_active {
            self.rc.push(initial_rc);
        }
        let (word, mask) = bit(index);
        if word == self.live.len() {
            self.live.push(0);
            self.marks.push(0);
            #[cfg(feature = "gc-stress")]
            self.quarantine.push(0);
        }
        self.live[word] |= mask;
        index
    }

    /// Bytes the arena's record vector grows by if `count` records are
    /// allocated now (zero when its free slots and capacity cover them).
    pub fn growth_bytes(&self, count: usize) -> usize {
        // Quarantined slots do not count: they are not reusable yet.
        let needed = self.records.len() + count.saturating_sub(self.free_count);
        let old = self.records.capacity();
        let unit = mem::size_of::<T>().max(1);
        (grown_capacity(old, needed, unit) - old) * unit
    }

    #[inline]
    pub fn is_live(&self, index: u32) -> bool {
        let (word, mask) = bit(index);
        self.live.get(word).is_some_and(|bits| bits & mask != 0)
    }

    #[inline]
    #[track_caller]
    fn check(&self, index: u32) {
        if CHECK_LIVE {
            assert!(
                self.is_live(index),
                "stale {} index {index}",
                core::any::type_name::<T>()
            );
        }
    }

    #[inline]
    #[track_caller]
    pub fn get(&self, index: u32) -> &T {
        self.check(index);
        &self.records[index as usize]
    }

    /// Panic-free lookup in release builds for register-only leaf VM helpers.
    #[inline(always)]
    pub(crate) fn try_get(&self, index: u32) -> Option<&T> {
        self.check(index);
        self.records.get(index as usize)
    }

    #[inline]
    #[track_caller]
    pub fn get_mut(&mut self, index: u32) -> &mut T {
        self.check(index);
        &mut self.records[index as usize]
    }

    /// Frees one record: poisons it, clears its live bit and `rc`, and returns
    /// it for lowest-index-first reuse.
    #[track_caller]
    pub fn free(&mut self, index: u32) -> T {
        assert!(self.is_live(index), "double free of index {index}");
        let record = mem::replace(&mut self.records[index as usize], T::vacant());
        if T::TRACK_RC && self.rc_active {
            let old = self.rc[index as usize];
            if old > 0 && old < RC_SATURATED {
                self.unique_count -= 1;
            }
            self.rc[index as usize] = 0;
        }
        self.extra -= record.extra_bytes();
        self.live_count -= 1;
        let (word, mask) = bit(index);
        self.live[word] &= !mask;
        #[cfg(feature = "gc-stress")]
        {
            self.quarantine[word] &= !mask;
        }
        self.free_count += 1;
        self.cursor = self.cursor.min(word);
        record
    }

    /// Frees one Perceus-tracked record eagerly (`DropReg`). Under `gc-stress`,
    /// the slot is quarantined until the next sweep so any Perceus UAF hits the
    /// liveness assertion instead of silently observing a recycled record.
    #[track_caller]
    pub fn free_perceus(&mut self, index: u32) -> T {
        assert!(self.is_live(index), "double free of index {index}");
        let record = mem::replace(&mut self.records[index as usize], T::vacant());
        if T::TRACK_RC && self.rc_active {
            let old = self.rc[index as usize];
            if old > 0 && old < RC_SATURATED {
                self.unique_count -= 1;
            }
            self.rc[index as usize] = 0;
        }
        self.extra -= record.extra_bytes();
        self.live_count -= 1;
        let (word, mask) = bit(index);
        self.live[word] &= !mask;
        #[cfg(feature = "gc-stress")]
        {
            self.quarantine[word] |= mask;
        }
        #[cfg(not(feature = "gc-stress"))]
        {
            self.free_count += 1;
            self.cursor = self.cursor.min(word);
        }
        record
    }

    /// Number of live slots currently holding a non-saturated Perceus RC.
    #[inline(always)]
    pub fn unique_count(&self) -> u32 {
        self.unique_count
    }

    /// Records whose extra bytes change in place report it here.
    pub fn adjust_extra(&mut self, old: usize, new: usize) {
        self.extra = self.extra - old + new;
    }

    pub fn live_count(&self) -> usize {
        self.live_count
    }

    /// Number of slots, live or free.
    pub fn slot_count(&self) -> usize {
        self.records.len()
    }

    /// Bytes of record storage, Perceus side-RC table, and bitmaps.
    fn bytes_without_extra(&self) -> usize {
        #[allow(unused_mut)]
        let mut words = self.live.capacity() + self.marks.capacity();
        #[cfg(feature = "gc-stress")]
        {
            words += self.quarantine.capacity();
        }
        self.records.capacity() * mem::size_of::<T>() + self.rc.capacity() + words * 8
    }

    /// Bytes reserved by the arena: record storage, bitmaps and the records'
    /// extra bytes.
    pub fn bytes(&self) -> usize {
        self.bytes_without_extra() + self.extra
    }

    /// Bytes held by live records.
    pub fn used_bytes(&self) -> usize {
        self.live_count * mem::size_of::<T>() + self.extra
    }

    /// Sets the mark bit; returns true if it was clear.
    #[inline]
    #[track_caller]
    pub fn mark(&mut self, index: u32) -> bool {
        self.check(index);
        let (word, mask) = bit(index);
        let bits = &mut self.marks[word];
        let fresh = *bits & mask == 0;
        *bits |= mask;
        fresh
    }

    #[inline]
    pub fn is_marked(&self, index: u32) -> bool {
        let (word, mask) = bit(index);
        self.marks.get(word).is_some_and(|bits| bits & mask != 0)
    }

    pub fn clear_marks(&mut self) {
        self.marks.fill(0);
    }

    /// Frees every live, unmarked record, highest index first, passing each to
    /// `dead`, then gives back a long trailing free run. Returns the number
    /// freed.
    pub fn sweep(&mut self, mut dead: impl FnMut(u32, T)) -> usize {
        #[cfg(feature = "gc-stress")]
        self.release_quarantine();
        let mut freed = 0;
        let mut lowest = self.live.len();
        for word in (0..self.live.len()).rev() {
            let mut garbage = self.live[word] & !self.marks[word];
            if garbage == 0 {
                continue;
            }
            lowest = word;
            self.live[word] &= !garbage;
            #[cfg(feature = "gc-stress")]
            {
                // Keep any slots freed eagerly by `Arena::free` since the last
                // sweep quarantined too (`|=`).
                self.quarantine[word] |= garbage;
            }
            while garbage != 0 {
                let high = 63 - garbage.leading_zeros();
                garbage &= !(1u64 << high);
                let index = word as u32 * 64 + high;
                let record = mem::replace(&mut self.records[index as usize], T::vacant());
                if T::TRACK_RC && self.rc_active {
                    let old = self.rc[index as usize];
                    if old > 0 && old < RC_SATURATED {
                        self.unique_count -= 1;
                    }
                    self.rc[index as usize] = 0;
                }
                self.extra -= record.extra_bytes();
                freed += 1;
                dead(index, record);
            }
        }
        self.live_count -= freed;
        if !cfg!(feature = "gc-stress") {
            self.free_count += freed;
            self.cursor = self.cursor.min(lowest);
        }
        self.shrink();
        freed
    }

    /// Makes the slots the last sweep freed reusable.
    #[cfg(feature = "gc-stress")]
    fn release_quarantine(&mut self) {
        for (word, bits) in self.quarantine.iter_mut().enumerate() {
            if *bits != 0 {
                self.free_count += bits.count_ones() as usize;
                self.cursor = self.cursor.min(word);
                *bits = 0;
            }
        }
    }

    /// Truncates a trailing free run of more than a quarter of the capacity
    /// and returns the memory past one growth step above the rest.
    /// Quarantined slots stay, so a stale index is not reused at once.
    fn shrink(&mut self) {
        let capacity = self.records.capacity();
        let end = match (0..self.live.len())
            .rev()
            .find(|&word| self.taken(word) != 0)
        {
            Some(word) => word * 64 + 64 - self.taken(word).leading_zeros() as usize,
            None => 0,
        };
        if (capacity - end) * 4 <= capacity {
            return;
        }
        // Every slot past `end` is free and reusable.
        self.free_count -= self.records.len() - end;
        let words = end.div_ceil(64);
        self.records.truncate(end);
        if T::TRACK_RC && self.rc_active {
            self.rc.truncate(end);
        }
        self.live.truncate(words);
        self.marks.truncate(words);
        #[cfg(feature = "gc-stress")]
        self.quarantine.truncate(words);
        self.cursor = self.cursor.min(words);
        let unit = mem::size_of::<T>().max(1);
        self.records
            .shrink_to(end + step_bytes(end * unit, unit).div_ceil(unit));
        let new_cap = self.records.capacity();
        if T::TRACK_RC && self.rc_active {
            self.rc.shrink_to(new_cap);
        }
        let words = new_cap.div_ceil(64);
        self.live.shrink_to(words);
        self.marks.shrink_to(words);
        #[cfg(feature = "gc-stress")]
        self.quarantine.shrink_to(words);
    }

    /// Live indices in ascending order.
    pub fn live_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.live.iter().enumerate().flat_map(|(word, &bits)| {
            let mut bits = bits;
            core::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let low = bits.trailing_zeros();
                bits &= bits - 1;
                Some(word as u32 * 64 + low)
            })
        })
    }

    /// Free indices below the last slot, including quarantined ones.
    pub fn free_indices(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.records.len() as u32).filter(|&index| !self.is_live(index))
    }

    /// Debug check: the free count and the cursor agree with the bitmap.
    pub fn free_count_matches(&self) -> bool {
        #[allow(unused_mut)]
        let mut reusable = self.records.len() - self.live_count;
        #[cfg(feature = "gc-stress")]
        {
            reusable -= self
                .quarantine
                .iter()
                .map(|bits| bits.count_ones() as usize)
                .sum::<usize>();
        }
        let below_cursor = (0..(self.cursor * 64).min(self.records.len()) as u32)
            .filter(|&index| !self.is_live(index))
            .count();
        #[cfg(feature = "gc-stress")]
        let below_cursor = below_cursor
            - (0..self.cursor.min(self.quarantine.len()))
                .map(|word| self.quarantine[word].count_ones() as usize)
                .sum::<usize>();
        reusable == self.free_count && below_cursor == 0
    }

    /// Debug check: the live and mark bitmaps agree.
    pub fn marks_equal_live(&self) -> Option<u32> {
        self.live
            .iter()
            .zip(&self.marks)
            .enumerate()
            .find_map(|(word, (live, marks))| {
                let diff = live ^ marks;
                (diff != 0).then(|| word as u32 * 64 + diff.trailing_zeros())
            })
    }

    #[cold]
    #[inline(never)]
    fn activate_rc(&mut self) {
        debug_assert!(T::TRACK_RC && !self.rc_active);
        self.rc_active = true;
        let len = self.records.len();
        let cap = self.records.capacity();
        self.rc.reserve_exact(cap);
        for i in 0..len as u32 {
            self.rc.push(if self.is_live(i) { RC_SATURATED } else { 0 });
        }
    }

    /// True while at least one live slot holds a non-saturated Perceus RC (`1..254`).
    #[inline(always)]
    pub fn has_unique(&self) -> bool {
        self.unique_count != 0
    }

    /// Stores `value` as a uniquely-owned Perceus record (`rc = 1`).
    #[inline(always)]
    pub fn alloc_unique(&mut self, value: T, room: &mut Room) -> u32 {
        debug_assert!(T::TRACK_RC);
        self.alloc_with_rc(value, 1, room)
    }

    /// The slot's current 1-byte saturating Perceus reference count.
    #[inline]
    #[track_caller]
    pub fn rc(&self, index: u32) -> u8 {
        debug_assert!(T::TRACK_RC);
        self.check(index);
        if !self.rc_active {
            return RC_SATURATED;
        }
        self.rc[index as usize]
    }

    /// Marks a freshly allocated record as uniquely owned leaf (`rc = 1`).
    #[inline]
    #[track_caller]
    pub fn set_unique_rc(&mut self, index: u32) {
        debug_assert!(T::TRACK_RC);
        self.check(index);
        if !self.rc_active {
            self.activate_rc();
        }
        let c = &mut self.rc[index as usize];
        if *c == RC_SATURATED {
            self.unique_count += 1;
            self.saturated_count = self.saturated_count.saturating_sub(1);
        } else if *c == 0 {
            self.unique_count += 1;
        }
        *c = RC_UNIQUE_LEAF;
    }

    /// Upgrades a unique leaf record (`RC_UNIQUE_LEAF`) to `RC_UNIQUE_PARENT`
    /// when a non-saturated child value is stored into one of its slots.
    #[inline]
    #[track_caller]
    pub fn mark_unique_parent(&mut self, index: u32) {
        debug_assert!(T::TRACK_RC);
        self.check(index);
        if self.rc_active && self.rc[index as usize] == RC_UNIQUE_LEAF {
            self.rc[index as usize] = RC_UNIQUE_PARENT;
        }
    }

    /// Saturating Perceus increment (`1..254 -> +1`, `255 -> 255`).
    #[inline]
    #[track_caller]
    pub fn inc_rc(&mut self, index: u32) {
        debug_assert!(T::TRACK_RC);
        self.check(index);
        if !self.rc_active {
            return;
        }
        let c = &mut self.rc[index as usize];
        if *c < RC_SATURATED {
            *c += 1;
            if *c == RC_SATURATED {
                self.unique_count -= 1;
                self.saturated_count += 1;
                self.perceus_saturations += 1;
            }
        }
    }

    /// Saturating Perceus decrement: decrements `1..254` and returns the new
    /// count (`0` when the last Perceus owner dropped); leaves [`RC_SATURATED`]
    /// unchanged.
    #[inline]
    #[track_caller]
    pub fn dec_rc(&mut self, index: u32) -> u8 {
        debug_assert!(T::TRACK_RC);
        self.check(index);
        if !self.rc_active {
            return RC_SATURATED;
        }
        let c = &mut self.rc[index as usize];
        if *c > 0 && *c < RC_SATURATED {
            *c -= 1;
            if *c == 0 {
                self.unique_count -= 1;
            }
        }
        *c
    }

    /// Transitions `index` to [`RC_SATURATED`] (`255`) when it escapes to the
    /// heap or an untracked alias.
    #[inline]
    pub fn saturate_rc(&mut self, index: u32) {
        debug_assert!(T::TRACK_RC);
        if self.unique_count != 0 && self.is_live(index) {
            let c = &mut self.rc[index as usize];
            if *c > 0 && *c < RC_SATURATED {
                self.unique_count -= 1;
                self.saturated_count += 1;
                self.perceus_saturations += 1;
                *c = RC_SATURATED;
            }
        }
    }

    #[inline]
    pub fn saturated_count(&self) -> u64 {
        self.saturated_count
    }

    #[inline]
    pub fn perceus_saturations(&self) -> u64 {
        self.perceus_saturations
    }

    #[inline]
    pub fn reset_telemetry(&mut self) {
        self.saturated_count = 0;
        self.perceus_saturations = 0;
    }

    /// Live bitmap words, for heap snapshot serialization.
    #[cfg(feature = "snapshot-encode")]
    pub(crate) fn live_words(&self) -> &[u64] {
        &self.live
    }

    /// Rebuilds an arena from a validated snapshot's slot count, live bitmap,
    /// and live records (in ascending index order).
    pub(crate) fn from_snapshot(
        slot_count: usize,
        live: Vec<u64>,
        live_records: Vec<(u32, T)>,
    ) -> Self {
        let words = slot_count.div_ceil(64);
        let mut records = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            records.push(T::vacant());
        }
        let mut extra = 0usize;
        let live_count = live_records.len();
        for (index, record) in live_records {
            extra += record.extra_bytes();
            records[index as usize] = record;
        }
        let free_count = slot_count.saturating_sub(live_count);
        Arena {
            records,
            rc: Vec::new(),
            rc_active: false,
            unique_count: 0,
            saturated_count: 0,
            perceus_saturations: 0,
            live,
            marks: alloc::vec![0; words],
            free_count,
            cursor: 0,
            #[cfg(feature = "gc-stress")]
            quarantine: alloc::vec![0; words],
            live_count,
            extra,
        }
    }

    /// Debug check: every live slot has `rc > 0`, every free slot has `rc == 0`,
    /// and `unique_count` equals the exact count of `1..254` slots.
    pub fn rc_invariants_match(&self) -> bool {
        if !T::TRACK_RC || !self.rc_active {
            return self.rc.is_empty() && self.unique_count == 0;
        }
        let counted = self
            .rc
            .iter()
            .filter(|&&c| c > 0 && c < RC_SATURATED)
            .count();
        self.rc.len() == self.records.len()
            && counted == self.unique_count as usize
            && (0..self.records.len() as u32).all(|index| {
                if self.is_live(index) {
                    self.rc[index as usize] > 0
                } else {
                    self.rc[index as usize] == 0
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Item(u32);

    impl Record for Item {
        fn vacant() -> Self {
            Item(u32::MAX)
        }
    }

    #[test]
    fn reuse_is_lowest_first_after_sweep() {
        let mut room = Room::unbounded();
        let mut arena = Arena::new();
        for value in 0..10 {
            assert_eq!(arena.alloc(Item(value), &mut room), value);
        }
        for keep in [0, 3, 9] {
            arena.mark(keep);
        }
        let mut dead = Vec::new();
        assert_eq!(arena.sweep(|index, item| dead.push((index, item.0))), 7);
        assert_eq!(dead.first(), Some(&(8, 8)));
        assert_eq!(arena.live_count(), 3);
        assert_eq!(arena.live_indices().collect::<Vec<_>>(), [0, 3, 9]);
        arena.clear_marks();
        #[cfg(feature = "gc-stress")]
        {
            // A second sweep releases the quarantine.
            for keep in [0, 3, 9] {
                arena.mark(keep);
            }
            assert_eq!(arena.sweep(|_, _| {}), 0);
        }
        assert!(arena.free_count_matches());
        let reused = (0..7)
            .map(|value| arena.alloc(Item(100 + value), &mut room))
            .collect::<Vec<_>>();
        assert_eq!(reused, [1, 2, 4, 5, 6, 7, 8]);
        assert_eq!(arena.alloc(Item(200), &mut room), 10);
        arena.free(4);
        arena.free(2);
        assert_eq!(arena.alloc(Item(300), &mut room), 2);
        assert_eq!(arena.alloc(Item(301), &mut room), 4);
        assert!(arena.free_count_matches());
    }

    #[test]
    fn free_poisons_and_growth_is_reported() {
        let mut room = Room::new(1 << 20, 1 << 20);
        let mut arena = Arena::new();
        assert_eq!(arena.growth_bytes(1), 4 * size_of::<Item>());
        let index = arena.alloc(Item(7), &mut room);
        assert_eq!(room.threshold(), 1 << 20);
        assert_eq!(arena.growth_bytes(3), 0);
        assert_eq!(arena.free(index), Item(7));
        assert!(!arena.is_live(index));
        assert_eq!(arena.growth_bytes(4), 0);
        assert_eq!(arena.growth_bytes(5), 4 * size_of::<Item>());
    }

    #[test]
    fn growth_steps_are_bounded() {
        assert_eq!(step_bytes(0, 24), 96);
        assert_eq!(step_bytes(4 << 20, 24), 4 << 20);
        assert_eq!(step_bytes(64 << 20, 24), STEP);
        let mut room = Room::unbounded();
        let mut arena = Arena::new();
        for value in 0..10_000_000 {
            arena.alloc(Item(value), &mut room);
        }
        let capacity = arena.records.capacity() * size_of::<Item>();
        let used = arena.records.len() * size_of::<Item>();
        assert!(capacity - used < STEP, "{capacity} for {used}");
    }

    #[test]
    fn a_trailing_free_run_is_given_back() {
        let mut room = Room::unbounded();
        let mut arena = Arena::new();
        for value in 0..100_000 {
            arena.alloc(Item(value), &mut room);
        }
        let before = arena.bytes();
        for keep in 0..1000 {
            arena.mark(keep);
        }
        arena.sweep(|_, _| {});
        #[cfg(feature = "gc-stress")]
        {
            // The quarantined slots stay until the next sweep releases them.
            assert_eq!(arena.slot_count(), 100_000);
            arena.clear_marks();
            for keep in 0..1000 {
                arena.mark(keep);
            }
            arena.sweep(|_, _| {});
        }
        assert_eq!(arena.slot_count(), 1000);
        assert!(arena.bytes() < before / 4);
        assert_eq!(arena.alloc(Item(5), &mut room), 1000);
    }

    #[test]
    fn a_step_past_the_budget_zeroes_the_threshold() {
        let mut room = Room::new(1 << 10, usize::MAX);
        let mut arena = Arena::new();
        let mut value = 0;
        while room.threshold() != 0 {
            assert!(arena.bytes() <= 1 << 10);
            arena.alloc(Item(value), &mut room);
            value += 1;
        }
        assert!(arena.bytes() > 1 << 10);
    }

    #[test]
    #[cfg(any(debug_assertions, feature = "gc-stress"))]
    #[should_panic(expected = "stale")]
    fn stale_access_panics() {
        let mut arena = Arena::new();
        let index = arena.alloc(Item(1), &mut Room::unbounded());
        arena.free(index);
        let _ = arena.get(index);
    }
}
