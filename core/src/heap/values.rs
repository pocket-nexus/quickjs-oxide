//! The value heap: one `Vec<Value>` with exact size-class recycle buckets,
//! bump-pointer growth, and sliding compaction.
//!
//! Every property value, dense element and scope slot lives in a range. The
//! classes are the powers of two and three times the powers of two (1, 2, 3,
//! 4, 6, 8, 12, 16, 24, …), and each keeps a recycle stack for `O(1)` reuse
//! (such as Perceus `DropReg` frees, range growths, and same-class sweep
//! recycling). A range's length is always its class size, which lets an object
//! header store it as one `u8` code: an exponent and one mantissa bit.
//!
//! Requests pop their exact class stack first and otherwise bump the end of
//! `values`. A collection trims any dead tail above the highest live slot and,
//! when cross-class free slots accumulate, sparse spikes collapse, or a heap
//! cap needs room, slides all live ranges contiguously via
//! [`ValueHeap::slide_compact`] without changing any `ObjectId`.

use alloc::vec::Vec;

use super::arena::{grown_capacity, step_bytes};
use super::gc::Room;
use crate::value::Value;

/// Class `i` holds [`class_size`]`(i)` slots; index 1 (a second class of one
/// slot) is unused, so the sizes increase with the index.
const CLASSES: usize = 64;
/// The largest class, 2^31 slots.
const LARGEST: u32 = 62;
/// Bump slab pre-filled with `Value::EMPTY` per `alloc_slow` refill (64 KiB):
/// amortizes `Vec::resize` across thousands of inline bump allocations without
/// faulting untouched virtual capacity pages.
const BUMP_CHUNK: usize = 8192;

/// The slots of class `class`: `2^(class / 2)` for an even class, `3 ×
/// 2^(class / 2 - 1)` for an odd one.
#[inline]
pub const fn class_size(class: u32) -> u32 {
    ((((2 | (class & 1)) as u64) << (class >> 1)) >> 1) as u32
}

/// The class of a class size.
#[inline]
pub const fn class_of(len: u32) -> u32 {
    let k = len.trailing_zeros();
    if len.is_power_of_two() {
        2 * k
    } else {
        2 * k + 3
    }
}

/// The size and the class of the smallest class of at least `len` slots
/// (`len` at least one).
#[inline]
fn class_for(len: u32) -> (u32, u32) {
    let k = u32::BITS - (len - 1).leading_zeros();
    if k >= 2 && len <= 3 << (k - 2) {
        (3 << (k - 2), 2 * k - 1)
    } else {
        (1 << k, 2 * k)
    }
}

/// The largest class of at most `slots` slots (at least one).
#[inline]
fn class_at_most(slots: usize) -> u32 {
    let k = usize::BITS - 1 - slots.leading_zeros();
    let class = if k >= 1 && slots >= 3 << (k - 1) {
        2 * k + 1
    } else {
        2 * k
    };
    class.min(LARGEST)
}

/// A block of the value heap. `len` is zero or a class size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u32,
    pub len: u32,
}

impl Range {
    pub const EMPTY: Range = Range { start: 0, len: 0 };

    #[inline(always)]
    pub const fn len_from_log(log: u8) -> u32 {
        if log == u8::MAX {
            0
        } else {
            ((((2 | (log >> 7)) as u64) << (log & 0x7f)) >> 1) as u32
        }
    }

    /// The `u8` code stored in object headers: the class's exponent, with
    /// bit 7 set for three times a power of two (`len = ((2 | m) << e) / 2`);
    /// `u8::MAX` for an empty range.
    #[inline]
    pub const fn log(self) -> u8 {
        if self.len == 0 {
            u8::MAX
        } else {
            let class = class_of(self.len);
            ((class >> 1) | ((class & 1) << 7)) as u8
        }
    }

    /// [`Range::log`] of a power-of-two range.
    #[inline]
    pub const fn exponent(self) -> u8 {
        if self.len == 0 {
            u8::MAX
        } else {
            self.len.trailing_zeros() as u8
        }
    }

    /// [`Range::from_log`] for a code without the mantissa bit (a
    /// power-of-two range).
    #[inline]
    pub const fn from_exponent(start: u32, log: u8) -> Range {
        if log == u8::MAX {
            Range::EMPTY
        } else {
            Range {
                start,
                len: 1 << log,
            }
        }
    }

    #[inline]
    pub const fn from_log(start: u32, log: u8) -> Range {
        if log == u8::MAX {
            Range::EMPTY
        } else {
            let len = ((((2 | (log >> 7)) as u64) << (log & 0x7f)) >> 1) as u32;
            Range { start, len }
        }
    }
}

/// Rounds a requested length to its class size.
#[inline]
pub fn class_len(len: u32) -> u32 {
    if len == 0 { 0 } else { class_for(len).0 }
}

/// The class above `len`'s.
pub fn next_class_len(len: u32) -> u32 {
    let class = class_for(len.max(1)).1;
    class_size(if class == 0 { 2 } else { class + 1 })
}

pub struct ValueHeap {
    values: Vec<Value>,
    /// Bump cursor: `[0..top)` is handed out (live or in `free`), and
    /// `[top..values.len())` is pre-poisoned with `Value::EMPTY` for inline
    /// bump allocation.
    top: u32,
    free: [Vec<u32>; CLASSES],
    /// Bit `k` is set while bucket `k` may hold a free range.
    listed: u64,
    free_slots: usize,
}

impl Default for ValueHeap {
    fn default() -> Self {
        Self::new()
    }
}

impl ValueHeap {
    pub fn new() -> Self {
        ValueHeap {
            values: Vec::new(),
            top: 0,
            free: core::array::from_fn(|_| Vec::new()),
            listed: 0,
            free_slots: 0,
        }
    }

    /// Packed slice `[0..top)` of the value heap (all live after compaction).
    #[cfg(feature = "snapshot-encode")]
    pub(crate) fn snapshot_values(&self) -> &[Value] {
        &self.values[..self.top as usize]
    }

    /// Rebuilds a compacted `ValueHeap` from a snapshot's packed values.
    pub(crate) fn from_snapshot(values: Vec<Value>) -> Self {
        let top = values.len() as u32;
        ValueHeap {
            values,
            top,
            free: core::array::from_fn(|_| Vec::new()),
            listed: 0,
            free_slots: 0,
        }
    }

    /// Allocates a range of at least `len` slots, filled with `Value::EMPTY`.
    /// The returned length is rounded up to the class size. A growth step is
    /// charged to `room`.
    #[inline]
    pub fn alloc(&mut self, len: u32, room: &mut Room) -> Range {
        if len == 0 {
            return Range::EMPTY;
        }
        let (len, class) = class_for(len);
        self.alloc_class(len, class, room)
    }

    /// Allocates a range and returns `(start, log)` directly without recomputing `class_of`.
    #[inline]
    pub fn alloc_with_log(&mut self, len: u32, room: &mut Room) -> (u32, u8) {
        if len == 0 {
            return (0, u8::MAX);
        }
        let (len, class) = class_for(len);
        let log = ((class >> 1) | ((class & 1) << 7)) as u8;
        let range = self.alloc_class(len, class, room);
        (range.start, log)
    }

    /// [`ValueHeap::alloc`] for an object's named property slots, using the
    /// exact `{2^k, 3 * 2^(k-1)}` size classes (1, 2, 3, 4, 6, 8, 12, ...).
    #[inline]
    pub fn alloc_slots(&mut self, len: u32, room: &mut Room) -> Range {
        self.alloc(len, room)
    }

    #[inline]
    fn alloc_class(&mut self, len: u32, class: u32, room: &mut Room) -> Range {
        if let Some(start) = self.free[class as usize].pop() {
            self.free_slots -= len as usize;
            return Range { start, len };
        }
        let start = self.top;
        if let Some(end) = start.checked_add(len)
            && (end as usize) <= self.values.len()
        {
            self.top = end;
            return Range { start, len };
        }
        self.alloc_slow(len, class, room)
    }

    #[inline(never)]
    fn alloc_slow(&mut self, len: u32, class: u32, room: &mut Room) -> Range {
        let mut larger = self.listed & !((2u64 << class) - 1);
        while larger != 0 {
            let source = larger.trailing_zeros();
            larger &= larger - 1;
            let Some(start) = self.free[source as usize].pop() else {
                self.listed &= !(1 << source);
                continue;
            };
            self.push_run(
                (start + len) as usize,
                (start + class_size(source)) as usize,
            );
            self.free_slots -= len as usize;
            return Range { start, len };
        }
        let start = self.top;
        let end = start as usize + len as usize;
        assert!(end <= u32::MAX as usize, "value heap overflow");
        if end > self.values.capacity() {
            let before = self.values.capacity();
            let target = grown_capacity(before, end, 8);
            self.values.reserve_exact(target - self.values.len());
            let cap = self.values.capacity();
            room.take((cap - before) * 8);
        }
        if end > self.values.len() {
            let fill = end.saturating_add(BUMP_CHUNK).min(self.values.capacity());
            self.values.resize(fill, Value::EMPTY);
        }
        self.top = end as u32;
        Range { start, len }
    }

    #[inline]
    fn push(&mut self, start: u32, class: u32) {
        self.free[class as usize].push(start);
        self.listed |= 1 << class;
    }

    /// Returns `[start, stop)` to the largest class buckets that fit.
    fn push_run(&mut self, mut start: usize, stop: usize) {
        while start < stop {
            let class = class_at_most(stop - start);
            self.push(start as u32, class);
            start += class_size(class) as usize;
        }
    }

    /// Bytes the backing vector grows by if a range of `len` is allocated now.
    pub fn growth_bytes(&self, len: u32) -> usize {
        let len = class_len(len);
        let end = self.top as usize + len as usize;
        if len == 0
            || end <= self.values.capacity()
            || self.free[class_of(len) as usize..]
                .iter()
                .any(|list| !list.is_empty())
        {
            return 0;
        }
        let capacity = self.values.capacity();
        (grown_capacity(capacity, end, 8) - capacity) * 8
    }

    /// Returns a range of at least `new_len` holding `range`'s values: the same
    /// range when it is already large enough, otherwise a new one (alloc, copy,
    /// free).
    pub fn grow(&mut self, range: Range, new_len: u32, room: &mut Room) -> Range {
        if new_len <= range.len {
            return range;
        }
        let new = self.alloc(new_len, room);
        self.moved(range, new)
    }

    /// [`ValueHeap::grow`] for named property slots, to a power of two.
    pub fn grow_slots(&mut self, range: Range, new_len: u32, room: &mut Room) -> Range {
        if new_len <= range.len {
            return range;
        }
        let new = self.alloc_slots(new_len, room);
        self.moved(range, new)
    }

    /// Copies `range`'s values into `new` and frees `range`.
    fn moved(&mut self, range: Range, new: Range) -> Range {
        let (from, to) = (range.start as usize, new.start as usize);
        self.values.copy_within(from..from + range.len as usize, to);
        self.free(range);
        new
    }

    #[inline(always)]
    fn poison_slots(&mut self, start: usize, len: usize) {
        let slice = &mut self.values[start..start + len];
        match len {
            1 => slice[0] = Value::EMPTY,
            2 => {
                slice[0] = Value::EMPTY;
                slice[1] = Value::EMPTY;
            }
            3 => {
                slice[0] = Value::EMPTY;
                slice[1] = Value::EMPTY;
                slice[2] = Value::EMPTY;
            }
            4 => slice.copy_from_slice(&[Value::EMPTY; 4]),
            6 => slice.copy_from_slice(&[Value::EMPTY; 6]),
            8 => slice.copy_from_slice(&[Value::EMPTY; 8]),
            12 => slice.copy_from_slice(&[Value::EMPTY; 12]),
            16 => slice.copy_from_slice(&[Value::EMPTY; 16]),
            _ => slice.fill(Value::EMPTY),
        }
    }

    /// Returns a range to its exact size-class bucket. The slots are poisoned
    /// with `EMPTY`.
    #[inline]
    pub fn free(&mut self, range: Range) {
        if range.len == 0 {
            return;
        }
        debug_assert_eq!(class_len(range.len), range.len);
        self.poison_slots(range.start as usize, range.len as usize);
        self.push(range.start, class_of(range.len));
        self.free_slots += range.len as usize;
    }

    /// Sweeps a dead range encoded as `(start, log)` during collection without
    /// recomputing `class_of`.
    #[inline]
    pub fn release_log_below(&mut self, start: u32, log: u8, high_water: u32) {
        if log == u8::MAX || start >= high_water {
            return;
        }
        let len = Range::len_from_log(log);
        let class = u32::from(((log & 0x7f) << 1) | (log >> 7));
        self.poison_slots(start as usize, len as usize);
        self.push(start, class);
        self.free_slots += len as usize;
    }

    /// Sweeps a dead range during collection: recycles it into its exact class
    /// bucket when it lies below `high_water`; ranges at or above `high_water`
    /// belong to the dead tail that [`ValueHeap::trim_to`] cuts off.
    #[inline]
    pub fn release_below(&mut self, range: Range, high_water: u32) {
        if range.len != 0 && range.start < high_water {
            self.free(range);
        }
    }

    /// Ends a collection's sweep: drops any recycled entries at or above
    /// `high_water`, rewinds `top` to `high_water`, gives back a trailing
    /// free run exceeding a quarter of capacity down to `min_keep_slots`, and
    /// trims oversized bucket vectors.
    pub fn trim_to(&mut self, high_water: u32, min_keep_slots: usize) {
        let old_top = self.top as usize;
        let mark = high_water as usize;
        if mark < old_top {
            for (class, list) in self.free.iter_mut().enumerate() {
                if !list.is_empty() {
                    let before = list.len();
                    list.retain(|&start| start < high_water);
                    self.free_slots -= (before - list.len()) * class_size(class as u32) as usize;
                    if list.is_empty() {
                        self.listed &= !(1 << class);
                    }
                }
            }
            self.top = high_water;
            let capacity = self.values.capacity();
            let keep = (mark + step_bytes(mark * 8, 8) / 8).max(min_keep_slots);
            if (capacity - mark) * 4 > capacity && capacity > keep {
                self.values.truncate(mark);
                self.values.shrink_to(keep);
            } else {
                let ceiling = mark.saturating_add(BUMP_CHUNK).min(self.values.len());
                if mark < old_top.min(ceiling) {
                    self.values[mark..old_top.min(ceiling)].fill(Value::EMPTY);
                }
                self.values.truncate(ceiling);
            }
        }
        for list in &mut self.free {
            if list.capacity() > 2 * list.len() + 16 {
                list.shrink_to(2 * list.len());
            }
        }
    }

    /// Slides sorted, disjoint non-empty live ranges leftward in-place so that
    /// `[0..used_slots)` is completely contiguous (`fragmentation() == 0.0`),
    /// updating each `Range::start` in `ranges` and returning trailing capacity
    /// above one growth step to the allocator.
    ///
    /// Preconditions: `ranges` is sorted strictly ascending by `range.start`
    /// and pairwise non-overlapping (`r_i.start + r_i.len <= r_{i+1}.start`).
    /// By induction, `write_pos <= range.start` holds at every step, so
    /// `copy_within` never overwrites unread live slots.
    pub fn slide_compact<M>(&mut self, ranges: &mut [(Range, M)]) {
        self.slide_compact_keep(ranges, 0);
    }

    /// [`ValueHeap::slide_compact`] retaining at least `min_keep_slots` of
    /// backing capacity when `values` already holds it, avoiding steady-state
    /// shrink/re-double thrashing between collections.
    pub fn slide_compact_keep<M>(&mut self, ranges: &mut [(Range, M)], min_keep_slots: usize) {
        let old_top = self.top as usize;
        let mut write_pos: u32 = 0;
        for (range, _) in ranges.iter_mut() {
            if range.len == 0 {
                range.start = 0;
                continue;
            }
            debug_assert!(
                write_pos <= range.start,
                "unsorted or overlapping live value range at {}",
                range.start
            );
            if write_pos != range.start {
                let from = range.start as usize;
                let end = from + range.len as usize;
                self.values.copy_within(from..end, write_pos as usize);
                range.start = write_pos;
            }
            write_pos += range.len;
        }
        let used = write_pos as usize;
        for list in &mut self.free {
            list.clear();
            if list.capacity() > 16 {
                list.shrink_to(16);
            }
        }
        self.listed = 0;
        self.free_slots = 0;
        self.top = write_pos;
        let keep = (used + step_bytes(used * 8, 8) / 8).max(min_keep_slots);
        if self.values.capacity() > keep {
            self.values.truncate(used);
            self.values.shrink_to(keep);
        } else {
            let ceiling = used.saturating_add(BUMP_CHUNK).min(self.values.len());
            if used < old_top.min(ceiling) {
                self.values[used..old_top.min(ceiling)].fill(Value::EMPTY);
            }
            self.values.truncate(ceiling);
        }
    }

    #[inline]
    #[track_caller]
    pub fn get(&self, range: Range, slot: u32) -> Value {
        debug_assert!(
            slot < range.len,
            "slot {slot} outside range of {}",
            range.len
        );
        self.values[(range.start + slot) as usize]
    }

    #[inline]
    #[track_caller]
    pub fn set(&mut self, range: Range, slot: u32, value: Value) {
        debug_assert!(
            slot < range.len,
            "slot {slot} outside range of {}",
            range.len
        );
        self.values[(range.start + slot) as usize] = value;
    }

    /// The value at `slot` of `range`, or `Value::EMPTY` past its end.
    #[inline]
    pub fn get_or_empty(&self, range: Range, slot: u32) -> Value {
        if slot < range.len {
            self.get(range, slot)
        } else {
            Value::EMPTY
        }
    }

    /// An absolute slot; callers check the range in debug builds.
    #[inline]
    pub fn get_at(&self, index: u32) -> Value {
        self.values[index as usize]
    }

    /// Panic-free absolute slot read for register-only leaf VM helpers.
    #[inline(always)]
    pub(crate) fn try_get_at(&self, index: u32) -> Option<Value> {
        self.values.get(index as usize).copied()
    }

    #[inline]
    pub fn set_at(&mut self, index: u32, value: Value) {
        self.values[index as usize] = value;
    }

    #[inline]
    pub fn slice(&self, range: Range) -> &[Value] {
        let start = range.start as usize;
        &self.values[start..start + range.len as usize]
    }

    #[inline]
    pub fn slice_mut(&mut self, range: Range) -> &mut [Value] {
        let start = range.start as usize;
        &mut self.values[start..start + range.len as usize]
    }

    /// Slots handed out, free or in use.
    pub fn total_slots(&self) -> usize {
        self.top as usize
    }

    /// Underlying vector capacity in slots.
    pub fn capacity_slots(&self) -> usize {
        self.values.capacity()
    }

    /// Slots sitting in free lists.
    pub fn free_slots(&self) -> usize {
        self.free_slots
    }

    /// Slots held by live ranges.
    pub fn used_slots(&self) -> usize {
        self.top as usize - self.free_slots
    }

    /// Free-list slots over all handed-out slots.
    pub fn fragmentation(&self) -> f64 {
        if self.top == 0 {
            0.0
        } else {
            self.free_slots as f64 / self.top as f64
        }
    }

    pub fn bytes(&self) -> usize {
        self.values.capacity() * 8
            + self
                .free
                .iter()
                .map(|list| list.capacity() * 4)
                .sum::<usize>()
    }

    /// Every free range of the class lists.
    pub fn free_blocks(&self) -> impl Iterator<Item = Range> + '_ {
        self.free.iter().enumerate().flat_map(|(class, starts)| {
            starts.iter().map(move |&start| Range {
                start,
                len: class_size(class as u32),
            })
        })
    }

    /// Uncoalesced free runs outside class buckets (always empty: trailing free
    /// space is truncated by [`ValueHeap::trim_to`] and cross-class holes are
    /// compacted by [`ValueHeap::slide_compact`]).
    pub fn free_runs(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        core::iter::empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_round_up_and_reuse() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let a = heap.alloc(5, room);
        assert_eq!(a, Range { start: 0, len: 6 });
        assert!(heap.slice(a).iter().all(|v| v.is_empty()));
        heap.set(a, 2, Value::int32(5));
        let b = heap.alloc(1, room);
        assert_eq!(b, Range { start: 6, len: 1 });
        heap.free(a);
        assert_eq!(heap.free_slots(), 6);
        let c = heap.alloc(6, room);
        assert_eq!(c.start, 0);
        assert!(heap.get(c, 2).is_empty(), "freed slots are poisoned");
        assert_eq!(heap.alloc(0, room), Range::EMPTY);
    }

    #[test]
    fn grow_copies_and_frees_exact_class() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let a = heap.alloc(2, room);
        heap.set(a, 0, Value::int32(1));
        heap.set(a, 1, Value::int32(2));
        assert_eq!(heap.grow(a, 2, room), a);
        let b = heap.grow(a, 3, room);
        assert_eq!(b.len, 3);
        assert_eq!(heap.get(b, 0), Value::int32(1));
        assert_eq!(heap.get(b, 1), Value::int32(2));
        assert!(heap.get(b, 2).is_empty());
        assert_eq!(heap.free_blocks().collect::<Vec<_>>(), [a]);
        let large = heap.alloc(1000, room);
        assert_eq!(large.len, 1024);
        heap.free(large);
        assert_eq!(heap.alloc(769, room).start, large.start);
    }

    #[test]
    fn trim_to_cuts_dead_tail_and_gives_back_capacity() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let keep = heap.alloc(64, room);
        let hole = heap.alloc(4, room);
        let survivor = heap.alloc(2, room);
        let large = heap.alloc(1 << 20, room);
        heap.free(hole);
        heap.free(large);
        let before = heap.bytes();
        let high_water = survivor.start + survivor.len;
        heap.trim_to(high_water, 0);
        assert_eq!(heap.total_slots(), high_water as usize);
        assert_eq!(heap.free_slots(), hole.len as usize);
        assert_eq!(heap.free_blocks().collect::<Vec<_>>(), [hole]);
        assert!(heap.bytes() < before / 4);
        assert_eq!(heap.alloc(4, room).start, hole.start);
        assert_eq!(
            heap.alloc(64, room).start,
            keep.len + hole.len + survivor.len
        );
    }

    #[test]
    fn classes_are_powers_of_two_and_three_times_them() {
        let sizes: Vec<u32> = (0..12)
            .filter(|&class| class != 1)
            .map(class_size)
            .collect();
        assert_eq!(sizes, [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48]);
        assert_eq!(class_size(LARGEST), 1 << 31);
        for len in 1..5000 {
            let (size, class) = class_for(len);
            assert_eq!(class_size(class), size);
            assert_eq!(class_of(size), class);
            assert!(size >= len);
            assert!(class <= 2 || class_size(class - 1 - u32::from(class == 2)) < len);
        }
        assert_eq!(class_len(10), 12);
        assert_eq!(next_class_len(1024), 1536);
        assert_eq!(next_class_len(1536), 2048);
        assert_eq!(next_class_len(1), 2);
    }

    #[test]
    fn range_log_round_trips() {
        for len in [0, 1, 2, 3, 6, 12, 256, 384, 1 << 20, 3 << 29, 1 << 31] {
            let range = Range { start: 9, len };
            let decoded = Range::from_log(9, range.log());
            assert_eq!(decoded.len, len);
            assert!(len == 0 || decoded == range);
        }
    }

    #[test]
    fn slide_compact_packs_live_ranges_and_zeroes_fragmentation() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let mut ranges: Vec<Range> = (0..16).map(|i| heap.alloc((i % 4) + 1, room)).collect();
        for (i, &r) in ranges.iter().enumerate() {
            for off in 0..r.len {
                heap.set(r, off, Value::int32((i as i32) * 100 + off as i32));
            }
        }
        // Free every odd range to create alternating external fragmentation holes.
        for i in (1..16).step_by(2) {
            heap.free(ranges[i]);
            ranges[i] = Range::EMPTY;
        }
        assert!(heap.free_slots() > 0);
        assert!(heap.fragmentation() > 0.0);

        let mut live: Vec<(Range, usize)> = ranges
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, r)| r.len > 0)
            .map(|(idx, r)| (r, idx))
            .collect();
        heap.slide_compact(&mut live);
        assert_eq!(heap.free_slots(), 0);
        assert_eq!(heap.fragmentation(), 0.0);

        let mut expected_start = 0u32;
        for (relocated, idx) in live {
            assert_eq!(relocated.start, expected_start);
            expected_start += relocated.len;
            for off in 0..relocated.len {
                assert_eq!(
                    heap.get(relocated, off),
                    Value::int32((idx as i32) * 100 + off as i32)
                );
            }
        }
        assert_eq!(heap.total_slots(), expected_start as usize);
    }
}
