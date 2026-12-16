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
#[cfg(feature = "rom-realm")]
use super::hash::FxHashMap;

/// A record stored in an [`Arena`].
pub trait Record {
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

pub struct Arena<T> {
    /// Starting global index of dynamic RAM slots (0 when no ROM prefix).
    #[cfg(feature = "rom-realm")]
    base: u32,
    records: Vec<T>,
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
            #[cfg(feature = "rom-realm")]
            base: 0,
            records: Vec::new(),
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

    /// Creates a dynamic RAM arena whose indices start after `base` ROM slots.
    #[cfg(feature = "rom-realm")]
    pub fn with_base(base: u32) -> Self {
        Arena {
            base,
            ..Self::new()
        }
    }

    #[inline(always)]
    pub const fn base(&self) -> u32 {
        #[cfg(feature = "rom-realm")]
        {
            self.base
        }
        #[cfg(not(feature = "rom-realm"))]
        {
            0
        }
    }

    #[inline(always)]
    pub const fn is_rom(&self, index: u32) -> bool {
        #[cfg(feature = "rom-realm")]
        {
            index < self.base
        }
        #[cfg(not(feature = "rom-realm"))]
        {
            let _ = index;
            false
        }
    }

    #[inline(always)]
    pub const fn is_rom_unmodified(&self, _index: u32) -> bool {
        false
    }

    #[inline(always)]
    pub const fn rom_len(&self) -> usize {
        self.base() as usize
    }

    #[inline(always)]
    pub const fn cow_count(&self) -> usize {
        0
    }

    /// Stores `value` in the lowest free slot, or past the last one. Returns
    /// its global index. A growth step is charged to `room`.
    #[inline(always)]
    pub fn alloc(&mut self, value: T, room: &mut Room) -> u32 {
        self.extra += value.extra_bytes();
        self.live_count += 1;
        if self.free_count != 0 {
            let local = self.take_free();
            self.records[local as usize] = value;
            return self.base() + local;
        }
        self.base() + self.push(value, room)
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
    fn push(&mut self, value: T, room: &mut Room) -> u32 {
        let index = u32::try_from(self.records.len()).expect("arena index overflow");
        if self.records.len() == self.records.capacity() {
            let before = self.bytes_without_extra();
            let unit = mem::size_of::<T>().max(1);
            let old = self.records.capacity();
            let capacity = grown_capacity(old, old + 1, unit);
            self.records.reserve_exact(capacity - old);
            let words = self.records.capacity().div_ceil(64);
            self.live.reserve_exact(words - self.live.len());
            self.marks.reserve_exact(words - self.marks.len());
            #[cfg(feature = "gc-stress")]
            self.quarantine.reserve_exact(words - self.quarantine.len());
            room.take(self.bytes_without_extra() - before);
        }
        self.records.push(value);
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
        #[cfg(feature = "rom-realm")]
        if index < self.base {
            return true;
        }
        let local = index - self.base();
        let (word, mask) = bit(local);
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
        &self.records[(index - self.base()) as usize]
    }

    #[inline]
    #[track_caller]
    pub fn get_mut(&mut self, index: u32) -> &mut T {
        self.check(index);
        let local = (index - self.base()) as usize;
        &mut self.records[local]
    }

    /// Frees one record: poisons it, clears its live bit and returns it.
    #[track_caller]
    pub fn free(&mut self, index: u32) -> T {
        assert!(index >= self.base(), "cannot free ROM index {index}");
        assert!(self.is_live(index), "double free of index {index}");
        let local = index - self.base();
        let record = mem::replace(&mut self.records[local as usize], T::vacant());
        self.extra -= record.extra_bytes();
        self.live_count -= 1;
        let (word, mask) = bit(local);
        self.live[word] &= !mask;
        self.free_count += 1;
        self.cursor = self.cursor.min(word);
        record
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

    /// Bytes of record storage and bitmaps.
    fn bytes_without_extra(&self) -> usize {
        #[allow(unused_mut)]
        let mut words = self.live.capacity() + self.marks.capacity();
        #[cfg(feature = "gc-stress")]
        {
            words += self.quarantine.capacity();
        }
        self.records.capacity() * mem::size_of::<T>() + words * 8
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
        #[cfg(feature = "rom-realm")]
        if index < self.base {
            return false;
        }
        self.check(index);
        let local = index - self.base();
        let (word, mask) = bit(local);
        let bits = &mut self.marks[word];
        let fresh = *bits & mask == 0;
        *bits |= mask;
        fresh
    }

    #[inline]
    pub fn is_marked(&self, index: u32) -> bool {
        #[cfg(feature = "rom-realm")]
        if index < self.base {
            return true;
        }
        let local = index - self.base();
        let (word, mask) = bit(local);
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
                self.quarantine[word] = garbage;
            }
            while garbage != 0 {
                let high = 63 - garbage.leading_zeros();
                garbage &= !(1u64 << high);
                let local = word as u32 * 64 + high;
                let record = mem::replace(&mut self.records[local as usize], T::vacant());
                self.extra -= record.extra_bytes();
                freed += 1;
                dead(self.base() + local, record);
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
        self.live.truncate(words);
        self.marks.truncate(words);
        #[cfg(feature = "gc-stress")]
        self.quarantine.truncate(words);
        self.cursor = self.cursor.min(words);
        let unit = mem::size_of::<T>().max(1);
        self.records
            .shrink_to(end + step_bytes(end * unit, unit).div_ceil(unit));
        let words = self.records.capacity().div_ceil(64);
        self.live.shrink_to(words);
        self.marks.shrink_to(words);
        #[cfg(feature = "gc-stress")]
        self.quarantine.shrink_to(words);
    }

    /// Live RAM indices in ascending order.
    pub fn live_indices(&self) -> impl Iterator<Item = u32> + '_ {
        let base = self.base();
        self.live.iter().enumerate().flat_map(move |(word, &bits)| {
            let mut bits = bits;
            core::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let low = bits.trailing_zeros();
                bits &= bits - 1;
                Some(base + word as u32 * 64 + low)
            })
        })
    }

    /// Free RAM indices below the last slot, including quarantined ones.
    pub fn free_indices(&self) -> impl Iterator<Item = u32> + '_ {
        let base = self.base();
        (0..self.records.len() as u32)
            .map(move |local| base + local)
            .filter(|&index| !self.is_live(index))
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
        let base = self.base();
        let below_cursor = (0..(self.cursor * 64).min(self.records.len()) as u32)
            .filter(|&local| !self.is_live(base + local))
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
        let base = self.base();
        self.live
            .iter()
            .zip(&self.marks)
            .enumerate()
            .find_map(|(word, (live, marks))| {
                let diff = live ^ marks;
                (diff != 0).then(|| base + word as u32 * 64 + diff.trailing_zeros())
            })
    }
}

#[cfg(not(feature = "rom-realm"))]
impl<T: Record> Arena<T> {
    #[inline(always)]
    pub fn cow_growth_bytes(&self, _index: u32) -> usize {
        0
    }

    #[inline(always)]
    #[track_caller]
    pub fn get_mut_with_room(&mut self, index: u32, _room: &mut Room) -> &mut T {
        self.get_mut(index)
    }
}

/// Without `rom-realm`, every arena is a plain dynamic [`Arena`].
#[cfg(not(feature = "rom-realm"))]
pub type CowArena<T> = Arena<T>;

/// Split ROM + RAM arena with lazy Copy-on-Write for `Copy` records
/// (`ObjectHeader`, `FunctionRecord`, `SymbolRecord`, `ValidityCell`).
///
/// Indices `0..rom.len()` reside in Flash (`.rodata`); indices `>= rom.len()`
/// reside in the dynamic RAM [`Arena`]. Unmodified ROM entries allocate zero
/// RAM (even the dirty bitmap is lazily allocated on the first ROM write).
#[cfg(feature = "rom-realm")]
pub struct CowArena<T: 'static> {
    rom: &'static [T],
    /// Lazily allocated bitset marking which ROM indices have been copied into
    /// `cow`. Empty while no ROM entry has been modified.
    dirty: Vec<u64>,
    cow: FxHashMap<u32, T>,
    /// Lazily allocated GC reachability bitmap for ROM indices (GC scratch;
    /// not counted in dynamic heap bytes).
    rom_marks: Vec<u64>,
    ram: Arena<T>,
}

#[cfg(feature = "rom-realm")]
impl<T: Record + Copy + 'static> Default for CowArena<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rom-realm")]
impl<T: Record + Copy + 'static> CowArena<T> {
    pub fn new() -> Self {
        CowArena {
            rom: &[],
            dirty: Vec::new(),
            cow: FxHashMap::default(),
            rom_marks: Vec::new(),
            ram: Arena::new(),
        }
    }

    pub fn from_rom(rom: &'static [T]) -> Self {
        let base = u32::try_from(rom.len()).expect("ROM arena overflow");
        CowArena {
            rom,
            dirty: Vec::new(),
            cow: FxHashMap::default(),
            rom_marks: Vec::new(),
            ram: Arena::with_base(base),
        }
    }

    #[inline(always)]
    pub fn rom_len(&self) -> usize {
        self.rom.len()
    }

    #[inline(always)]
    pub fn is_rom(&self, index: u32) -> bool {
        (index as usize) < self.rom.len()
    }

    #[inline(always)]
    pub fn is_rom_dirty(&self, index: u32) -> bool {
        if self.dirty.is_empty() {
            return false;
        }
        let (word, mask) = bit(index);
        self.dirty[word] & mask != 0
    }

    #[inline(always)]
    pub fn is_rom_unmodified(&self, index: u32) -> bool {
        self.is_rom(index) && !self.is_rom_dirty(index)
    }

    #[inline(always)]
    pub fn alloc(&mut self, value: T, room: &mut Room) -> u32 {
        self.ram.alloc(value, room)
    }

    pub fn growth_bytes(&self, count: usize) -> usize {
        self.ram.growth_bytes(count)
    }

    #[inline]
    pub fn is_live(&self, index: u32) -> bool {
        if self.is_rom(index) {
            true
        } else {
            self.ram.is_live(index)
        }
    }

    #[inline]
    #[track_caller]
    pub fn get(&self, index: u32) -> &T {
        if (index as usize) < self.rom.len() {
            if self.is_rom_dirty(index) {
                &self.cow[&index]
            } else {
                &self.rom[index as usize]
            }
        } else {
            self.ram.get(index)
        }
    }

    /// Bytes the CoW overlay (`dirty` bitset and `cow` map) would grow by if
    /// `index` is mutated now. Returns `0` for RAM records and already-CoW'd
    /// ROM records.
    #[inline]
    pub fn cow_growth_bytes(&self, index: u32) -> usize {
        if !self.is_rom_unmodified(index) {
            return 0;
        }
        let dirty_bytes = if self.dirty.is_empty() {
            self.rom.len().div_ceil(64) * 8
        } else {
            0
        };
        dirty_bytes + super::hash::map_insert_growth_bytes(&self.cow)
    }

    #[inline]
    #[track_caller]
    pub fn get_mut(&mut self, index: u32) -> &mut T {
        if (index as usize) < self.rom.len() {
            self.cow_mut(index, None)
        } else {
            self.ram.get_mut(index)
        }
    }

    #[inline]
    #[track_caller]
    pub fn get_mut_with_room(&mut self, index: u32, room: &mut Room) -> &mut T {
        if (index as usize) < self.rom.len() {
            self.cow_mut(index, Some(room))
        } else {
            self.ram.get_mut(index)
        }
    }

    #[cold]
    #[inline(never)]
    fn cow_mut(&mut self, index: u32, room: Option<&mut Room>) -> &mut T {
        let before = self.cow_bytes();
        if self.dirty.is_empty() {
            let words = self.rom.len().div_ceil(64);
            self.dirty.reserve_exact(words);
            self.dirty.resize(words, 0);
        }
        let (word, mask) = bit(index);
        if self.dirty[word] & mask == 0 {
            self.dirty[word] |= mask;
            self.cow.insert(index, self.rom[index as usize]);
        }
        if let Some(room) = room {
            let after = self.cow_bytes();
            room.take(after.saturating_sub(before));
        }
        self.cow.get_mut(&index).expect("CoW entry just inserted")
    }

    #[track_caller]
    pub fn free(&mut self, index: u32) -> T {
        self.ram.free(index)
    }

    pub fn live_count(&self) -> usize {
        self.rom.len() + self.ram.live_count()
    }

    pub fn ram_live_count(&self) -> usize {
        self.ram.live_count()
    }

    pub fn slot_count(&self) -> usize {
        self.rom.len() + self.ram.slot_count()
    }

    pub fn ram_slot_count(&self) -> usize {
        self.ram.slot_count()
    }

    pub fn cow_count(&self) -> usize {
        self.cow.len()
    }

    pub fn cow_iter(&self) -> impl Iterator<Item = (u32, &T)> + '_ {
        self.cow.iter().map(|(&index, record)| (index, record))
    }

    fn cow_bytes(&self) -> usize {
        self.dirty.capacity() * 8 + self.cow.capacity() * (mem::size_of::<(u32, T)>() + 1)
    }

    /// Dynamic RAM bytes reserved by this arena (RAM records, bitmaps, and CoW
    /// overlay). Excludes read-only Flash ROM storage.
    pub fn bytes(&self) -> usize {
        self.ram.bytes() + self.cow_bytes()
    }

    /// Dynamic RAM bytes held by live RAM records and CoW'd ROM records.
    pub fn used_bytes(&self) -> usize {
        self.ram.used_bytes() + self.cow.len() * mem::size_of::<T>()
    }

    #[inline]
    #[track_caller]
    pub fn mark(&mut self, index: u32) -> bool {
        if self.is_rom(index) {
            if self.rom_marks.is_empty() {
                self.rom_marks.resize(self.rom.len().div_ceil(64), 0);
            }
            let (word, mask) = bit(index);
            let fresh = self.rom_marks[word] & mask == 0;
            self.rom_marks[word] |= mask;
            fresh
        } else {
            self.ram.mark(index)
        }
    }

    #[inline]
    pub fn is_marked(&self, index: u32) -> bool {
        if self.is_rom(index) {
            if self.rom_marks.is_empty() {
                return false;
            }
            let (word, mask) = bit(index);
            self.rom_marks[word] & mask != 0
        } else {
            self.ram.is_marked(index)
        }
    }

    pub fn clear_marks(&mut self) {
        self.ram.clear_marks();
        self.rom_marks.fill(0);
    }

    pub fn sweep(&mut self, mut dead: impl FnMut(u32, T)) -> usize {
        let mut freed = self.ram.sweep(&mut dead);
        if !self.cow.is_empty() {
            let dead_rom: Vec<u32> = self
                .cow
                .keys()
                .copied()
                .filter(|&index| !self.is_marked(index))
                .collect();
            for index in dead_rom {
                if let Some(record) = self.cow.remove(&index) {
                    let (word, mask) = bit(index);
                    self.dirty[word] &= !mask;
                    dead(index, record);
                    freed += 1;
                }
            }
            if self.cow.is_empty() {
                self.cow.shrink_to_fit();
                self.dirty.clear();
                self.dirty.shrink_to_fit();
            }
        }
        freed
    }

    /// Live RAM indices in ascending order (excludes ROM records).
    pub fn live_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.ram.live_indices()
    }

    pub fn free_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.ram.free_indices()
    }

    pub fn free_count_matches(&self) -> bool {
        self.ram.free_count_matches()
    }

    pub fn marks_equal_live(&self) -> Option<u32> {
        self.ram.marks_equal_live()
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
