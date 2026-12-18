//! The value heap: one `Vec<Value>` allocated in ranges of size classes.
//!
//! Every property value, dense element and scope slot lives in a range. The
//! classes are the powers of two and three times the powers of two (1, 2, 3,
//! 4, 6, 8, 12, 16, 24, …), and each keeps a free list. A range's length is
//! always its class size, which lets an object header store it as one `u8`
//! code: an exponent and one mantissa bit.
//! A sweep recycles dead ranges in their original classes. A dead suffix is
//! trimmed or reused as one run within the retained budget. If holes persist,
//! the collector can slide contiguous live runs left and translate offsets
//! through a temporary bitmap. Object and bytecode identities remain stable,
//! but offsets must be reloaded after safepoints.

use alloc::vec::Vec;

use super::arena::step_bytes;
use super::gc::Room;
use crate::value::Value;

/// Class `i` holds [`class_size`]`(i)` slots; index 1 (a second class of one
/// slot) is unused, so the sizes increase with the index.
const CLASSES: usize = 64;
/// The largest class, 2^31 slots.
const LARGEST: u32 = 62;
/// A single range must have a class. The full vector must fit both its
/// 32-bit offsets and the allocator's signed byte count.
pub(super) const MAX_RANGE: u32 = class_size(LARGEST);
pub(super) const MAX_SLOTS: usize = if usize::BITS <= 32 {
    isize::MAX as usize / size_of::<Value>()
} else {
    u32::MAX as usize
};
/// Free runs shorter than this go on the class lists after a collection.
const SHORT_RUN: usize = 64;
/// Initialize at most 64 KiB of already reserved storage ahead of the cursor.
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

/// A checked range request. Reuse the rounded size for the GC trigger and
/// the class for allocation, including when a collection runs in between.
pub(super) struct SlotRequest {
    len: u32,
    class: u32,
}

impl SlotRequest {
    #[inline]
    pub(super) fn new(capacity: u32) -> Result<Self, super::HeapError> {
        if capacity > MAX_RANGE {
            return Err(super::HeapError::OutOfMemory);
        }
        let (len, class) = if capacity == 0 {
            (0, 0)
        } else {
            class_for(capacity)
        };
        Ok(Self { len, class })
    }

    #[inline]
    pub(super) fn len(&self) -> u32 {
        self.len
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

    #[inline]
    #[track_caller]
    pub(crate) fn index(self, slot: u32) -> u32 {
        debug_assert!(slot < self.len, "slot {slot} outside range of {}", self.len);
        self.start + slot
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
            (class as u8).rotate_right(1)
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

/// Number of free slots before each 64-slot word, plus the holes within it.
/// Each old live offset moves left by exactly the number of preceding holes.
pub(super) struct Relocations {
    holes: Vec<u64>,
    before: Vec<u32>,
}

impl Relocations {
    #[inline]
    pub(super) fn translate(&self, start: u32) -> u32 {
        let word = start as usize / 64;
        let mask = (1_u64 << (start % 64)) - 1;
        start - self.before[word] - (self.holes[word] & mask).count_ones()
    }
}

// A range holds its own link while it is free. No list can grow the heap
// during sweep or when a reallocation returns its old range.
const END: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct FreeList {
    head: u32,
    count: u32,
}

impl FreeList {
    const EMPTY: Self = Self {
        head: END,
        count: 0,
    };

    #[inline]
    fn next(values: &[Value], index: u32) -> u32 {
        values[index as usize].as_int32().expect("free range link") as u32
    }

    #[inline]
    fn pop(&mut self, values: &mut [Value]) -> Option<u32> {
        let index = self.head;
        if index == END {
            return None;
        }
        self.head = Self::next(values, index);
        self.count -= 1;
        values[index as usize] = Value::EMPTY;
        Some(index)
    }

    fn retain_below(&mut self, values: &mut [Value], high_water: u32) -> usize {
        let mut index = self.head;
        let mut previous = END;
        let before = self.count;
        while index != END {
            let next = Self::next(values, index);
            if index < high_water {
                previous = index;
            } else {
                self.count -= 1;
                if previous == END {
                    self.head = next;
                } else {
                    values[previous as usize] = Value::int32(next as i32);
                }
            }
            index = next;
        }
        (before - self.count) as usize
    }

    fn reverse(&mut self, values: &mut [Value]) {
        let mut index = self.head;
        self.head = END;
        while index != END {
            let next = Self::next(values, index);
            values[index as usize] = Value::int32(self.head as i32);
            self.head = index;
            index = next;
        }
    }
}

pub struct ValueHeap {
    values: Vec<Value>,
    /// Allocated prefix, including recycled ranges. The initialized suffix
    /// `values[top..]` is EMPTY and has never been handed out.
    top: u32,
    free: [FreeList; CLASSES],
    /// Bit `k` is set while list `k` may hold a range: set by every push,
    /// cleared when a split finds the list empty.
    listed: u64,
    /// The long free runs `[start, end)` the last collection left, highest
    /// first, each with the longest length among it and the runs above it.
    runs: Vec<(u32, u32, u32)>,
    /// The free run requests take from now.
    current: (u32, u32),
    free_slots: usize,
    /// One bit per slot, set for a free one, during a sweep.
    bits: Vec<u64>,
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
            free: [FreeList::EMPTY; CLASSES],
            listed: 0,
            runs: Vec::new(),
            current: (0, 0),
            free_slots: 0,
            bits: Vec::new(),
        }
    }

    /// Allocates a range of at least `len` slots, filled with `Value::EMPTY`.
    /// The returned length is rounded up to the class size. A growth step is
    /// charged to `room`.
    #[inline(always)]
    pub fn alloc(&mut self, len: u32, room: &mut Room) -> Range {
        if len == 0 {
            return Range::EMPTY;
        }
        let (len, class) = class_for(len);
        self.alloc_class(len, class, room)
    }

    /// Reserve the smallest class that fits the named properties.
    #[inline(always)]
    pub fn alloc_slots(&mut self, len: u32, room: &mut Room) -> Range {
        self.alloc(len, room)
    }

    /// Return the object header fields while the size class is still known.
    #[inline(always)]
    pub(super) fn alloc_with_log(&mut self, request: SlotRequest, room: &mut Room) -> (u32, u8) {
        let SlotRequest { len, class } = request;
        if len == 0 {
            return (0, u8::MAX);
        }
        let range = self.alloc_class(len, class, room);
        (range.start, (class as u8).rotate_right(1))
    }

    #[inline(always)]
    fn alloc_class(&mut self, len: u32, class: u32, room: &mut Room) -> Range {
        if self.free_slots != 0 {
            if let Some(start) = self.free[class as usize].pop(&mut self.values) {
                self.free_slots -= len as usize;
                return Range { start, len };
            }
            let (start, end) = self.current;
            if end - start >= len {
                self.current.0 += len;
                self.free_slots -= len as usize;
                return Range { start, len };
            }
            // Preflight relies on reusing larger blocks before consuming
            // fresh capacity. A prepared suffix is still fresh capacity.
            if self.listed >> class > 1 || !self.runs.is_empty() {
                return self.alloc_slow(len, class, room);
            }
        }
        let start = self.top;
        if let Some(end) = start.checked_add(len)
            && end as usize <= self.values.len()
        {
            self.top = end;
            return Range { start, len };
        }
        self.alloc_fresh(len, room)
    }

    /// A range of class `class` (`len` slots) from the current free run,
    /// split from the smallest larger free range, or fresh past the end.
    #[inline(never)]
    fn alloc_slow(&mut self, len: u32, class: u32, room: &mut Room) -> Range {
        loop {
            let (start, end) = self.current;
            if end - start >= len {
                self.current.0 += len;
                self.free_slots -= len as usize;
                return Range { start, len };
            }
            // No run left is long enough: the runs stay for later requests.
            if !self
                .runs
                .last()
                .is_some_and(|&(_, _, longest)| longest >= len)
            {
                break;
            }
            // The rest of the run is too short: it goes on the class lists,
            // and the next run is taken.
            self.push_run(start as usize, end as usize);
            match self.runs.pop() {
                Some((start, end, _)) => self.current = (start, end),
                None => unreachable!("a run long enough was left"),
            }
        }
        let mut larger = self.listed & !((2u64 << class) - 1);
        while larger != 0 {
            let source = larger.trailing_zeros();
            larger &= larger - 1;
            let Some(start) = self.free[source as usize].pop(&mut self.values) else {
                self.listed &= !(1 << source);
                continue;
            };
            // `[start, start + len)` is returned and the rest of the block
            // goes back as the largest ranges that fit.
            self.push_run(
                (start + len) as usize,
                (start + class_size(source)) as usize,
            );
            self.free_slots -= len as usize;
            return Range { start, len };
        }
        self.alloc_fresh(len, room)
    }

    #[inline]
    fn push(&mut self, start: u32, class: u32) {
        let list = &mut self.free[class as usize];
        self.values[start as usize] = Value::int32(list.head as i32);
        list.head = start;
        list.count += 1;
        self.listed |= 1 << class;
    }

    /// Lists the free slots `[start, stop)` as the largest ranges that fit,
    /// from `start`.
    fn push_run(&mut self, mut start: usize, stop: usize) {
        while start < stop {
            let class = class_at_most(stop - start);
            self.push(start as u32, class);
            start += class_size(class) as usize;
        }
    }

    #[inline(never)]
    fn alloc_fresh(&mut self, len: u32, room: &mut Room) -> Range {
        let start = self.top;
        let end = start.checked_add(len).expect("value heap overflow") as usize;
        assert!(end <= MAX_SLOTS, "value heap overflow");
        if end > self.values.capacity() {
            let before = self.values.capacity();
            let target = room.grown_capacity(before, end, 8).min(MAX_SLOTS);
            self.values.reserve_exact(target - self.values.len());
            room.take((self.values.capacity() - before) * 8);
        }
        let fill = end.saturating_add(BUMP_CHUNK).min(self.values.capacity());
        self.values.resize(fill, Value::EMPTY);
        self.top = end as u32;
        Range { start, len }
    }

    /// Bytes the backing vector grows by if a range of `len` is allocated now.
    pub fn growth_bytes(&self, len: u32) -> usize {
        self.single_growth(len, &Room::unbounded())
    }

    fn single_growth(&self, len: u32, room: &Room) -> usize {
        let len = class_len(len);
        let (start, end) = self.current;
        if len == 0
            || end - start >= len
            || self
                .runs
                .last()
                .is_some_and(|&(_, _, longest)| longest >= len)
            || self.free[class_of(len) as usize..]
                .iter()
                .any(|list| list.count != 0)
        {
            return 0;
        }
        let end = self.total_slots() + len as usize;
        let capacity = self.values.capacity();
        (room.grown_capacity(capacity, end, 8).min(MAX_SLOTS) - capacity) * 8
    }

    /// Preflight in allocation order. A split can supply a later request,
    /// but a block cannot cover two allocations that both consume it.
    pub(super) fn growth_for(&self, need: &super::Need<'_>, room: &Room) -> usize {
        let [a, b] = need.values;
        let tree = need.bytecodes;
        if tree.is_empty() && (a == 0 || b == 0) {
            return self.single_growth(a.max(b), room);
        }
        let mut slots = need.value_slots().expect("ranges validated at safepoint");
        let capacity = self.values.capacity();
        if slots <= capacity - self.total_slots() {
            return 0;
        }
        if self.free_slots > 0 {
            // Only the standalone ValueHeap::finish_sweep builds a list of
            // runs. The collector can also keep one cleared suffix.
            debug_assert!(self.runs.is_empty());
            let mut run = self.current.1 - self.current.0;
            let mut available = self.free.map(|list| list.count);
            let mut take = |requested: u32| {
                if requested == 0 {
                    return;
                }
                let (len, class) = class_for(requested);
                if available[class as usize] == 0 && run >= len {
                    run -= len;
                    slots -= len as usize;
                    return;
                }
                if let Some(source) = (class..=LARGEST).find(|&c| available[c as usize] != 0) {
                    available[source as usize] -= 1;
                    slots -= len as usize;
                    let mut rest = class_size(source) - len;
                    while rest > 0 {
                        let c = class_at_most(rest as usize);
                        available[c as usize] += 1;
                        rest -= class_size(c);
                    }
                }
            };
            if tree.is_empty() {
                take(a);
                take(b);
            } else {
                for template in tree {
                    take(template.constants.len() as u32);
                }
                for template in tree {
                    take(template.children.len() as u32);
                }
            }
        }
        (room
            .grown_capacity(capacity, self.total_slots() + slots, 8)
            .min(MAX_SLOTS)
            - capacity)
            * 8
    }

    /// Returns a range of at least `new_len` holding `range`'s values: the same
    /// range when it is already large enough, otherwise a new one (alloc, copy,
    /// free).
    pub fn grow(&mut self, range: Range, new_len: u32, room: &mut Room) -> Range {
        self.grow_range(range, new_len, room, false)
    }

    /// Grow named property storage to the capacity chosen by the shape.
    #[inline]
    pub fn grow_slots(&mut self, range: Range, new_len: u32, room: &mut Room) -> Range {
        let compact = range.len != 0 && !range.len.is_power_of_two();
        self.grow_range(range, new_len, room, compact)
    }

    fn grow_range(&mut self, range: Range, new_len: u32, room: &mut Room, compact: bool) -> Range {
        if new_len <= range.len {
            return range;
        }
        let new = self.alloc(new_len, room);
        let (from, to) = (range.start as usize, new.start as usize);
        self.values.copy_within(from..from + range.len as usize, to);
        if !compact || !self.join_run(range) {
            self.free(range);
        }
        new
    }

    /// When a batch of compact objects grows, each old range alone is
    /// smaller than the next request. Join adjacent holes in the existing
    /// cleared run so both allocation and cap preflight can reuse them.
    fn join_run(&mut self, range: Range) -> bool {
        let (start, end) = self.current;
        let last = range.start + range.len;
        let joined = if start == end {
            (range.start, last)
        } else if end == range.start {
            (start, last)
        } else if last == start {
            (range.start, end)
        } else if end - start <= range.len {
            // A small leftover must not prevent a new batch on the far
            // side of a live gap from coalescing. It is already counted.
            self.push_run(start as usize, end as usize);
            (range.start, last)
        } else {
            return false;
        };
        self.slice_mut(range).fill(Value::EMPTY);
        self.current = joined;
        self.free_slots += range.len as usize;
        true
    }

    /// Clear the payload. The first slot stores the free link until reuse.
    pub fn free(&mut self, range: Range) {
        if range.len == 0 {
            return;
        }
        debug_assert_eq!(class_len(range.len), range.len);
        assert!(
            range
                .start
                .checked_add(range.len)
                .is_some_and(|end| end <= self.top)
        );
        self.recycle(range.start, range.len, class_of(range.len));
    }

    #[inline]
    fn recycle(&mut self, start: u32, len: u32, class: u32) {
        // The link overwrites the first slot. Use fixed-size stores for
        // small ranges instead of calling a bulk fill for a few values.
        let rest = &mut self.values[start as usize + 1..start as usize + len as usize];
        match rest {
            [] => {}
            [a] => *a = Value::EMPTY,
            [a, b] => [*a, *b] = [Value::EMPTY; 2],
            [a, b, c] => [*a, *b, *c] = [Value::EMPTY; 3],
            _ => rest.fill(Value::EMPTY),
        }
        self.push(start, class);
        self.free_slots += len as usize;
    }

    /// The header already encodes the class. Skip empty and trailing
    /// ranges before decoding it, including on the common object sweep.
    #[inline]
    pub(super) fn recycle_log_below(&mut self, start: u32, log: u8, high_water: u32) {
        if log != u8::MAX && start < high_water {
            let class = u32::from(log.rotate_left(1));
            self.recycle(start, class_size(class), class);
        }
    }

    /// The collector knows the highest live end. Nothing above it needs
    /// poisoning or a free-list entry since it will be truncated.
    #[inline]
    pub(super) fn recycle_below(&mut self, range: Range, high_water: u32) {
        if range.start < high_water {
            self.free(range);
        }
    }

    /// Reclaim the dead suffix, including ranges freed before this collection.
    pub(super) fn trim_to(&mut self, high_water: u32, min_keep: usize) {
        if (high_water as usize) < self.total_slots() {
            let (start, end) = self.current;
            if end > high_water {
                debug_assert!(start >= high_water);
                self.free_slots -= (end - start) as usize;
                self.current = (0, 0);
            }
            for (class, list) in self.free.iter_mut().enumerate() {
                if list.count != 0 {
                    let removed = list.retain_below(&mut self.values, high_water);
                    self.free_slots -= removed * class_size(class as u32) as usize;
                    if list.count == 0 {
                        self.listed &= !(1 << class);
                    }
                }
            }
            let mark = high_water as usize;
            let tail = self.total_slots() - mark;
            // If the budget keeps this space anyway, clear it once for
            // consecutive allocations. Never extend the vector to do this.
            if self.total_slots() <= min_keep
                && tail >= SHORT_RUN
                && self.current.0 == self.current.1
            {
                let clear_to = if end as usize == self.total_slots() {
                    start as usize
                } else {
                    self.total_slots()
                };
                self.values[mark..clear_to].fill(Value::EMPTY);
                self.current = (high_water, self.total_slots() as u32);
                self.free_slots += tail;
            } else {
                self.trim_tail(mark, min_keep);
            }
        }
    }

    fn trim_tail(&mut self, end: usize, min_keep: usize) {
        self.top = end as u32;
        self.values.truncate(end);
        let capacity = self.values.capacity();
        if capacity - end > capacity / 4 {
            let keep = (end + step_bytes(end * 8, 8) / 8).max(min_keep);
            self.values.shrink_to(keep);
        }
    }

    /// Slide live runs in address order. Allocate both scratch arrays before
    /// consuming any free lists. A tight cap or failed reserve leaves the heap
    /// unchanged. No vector proportional to the number of owners is needed.
    pub(super) fn slide_compact(&mut self, room: usize, min_keep: usize) -> Option<Relocations> {
        let len = self.total_slots();
        let words = len.div_ceil(64);
        if self.free_slots == 0 || words > room / (size_of::<u64>() + size_of::<u32>()) {
            return None;
        }
        let mut before = Vec::new();
        before.try_reserve_exact(words).ok()?;
        self.bits
            .try_reserve_exact(words.saturating_sub(self.bits.len()))
            .ok()?;
        let used = self.used_slots();
        self.begin_sweep();
        let holes = core::mem::take(&mut self.bits);
        let mut count = 0;
        for &word in &holes {
            before.push(count);
            count += word.count_ones();
        }
        debug_assert_eq!(count as usize, len - used);
        let mut write = 0;
        let mut read = 0;
        while let Some(start) = next_bit(&holes, read, false, len) {
            read = next_bit(&holes, start, true, len).unwrap_or(len);
            // write <= start, so even overlapping copies cannot overwrite
            // the next unread run.
            if write != start {
                self.values.copy_within(start..read, write);
            }
            write += read - start;
        }
        debug_assert_eq!(write, used);
        self.trim_tail(used, min_keep);
        Some(Relocations { holes, before })
    }

    /// Starts a collection's sweep: the free space moves into the bitmap of
    /// free slots, where [`ValueHeap::release`] records the ranges the sweep
    /// frees, and [`ValueHeap::finish_sweep`] rebuilds it from the bitmap.
    pub fn begin_sweep(&mut self) {
        let mut bits = core::mem::take(&mut self.bits);
        bits.clear();
        bits.resize(self.total_slots().div_ceil(64), 0);
        for (class, list) in self.free.iter_mut().enumerate() {
            while let Some(start) = list.pop(&mut self.values) {
                let end = start as usize + class_size(class as u32) as usize;
                set_bits(&mut bits, start as usize, end);
            }
        }
        let (start, end) = core::mem::take(&mut self.current);
        for (start, end, _) in self.runs.drain(..).chain([(start, end, 0)]) {
            if start < end {
                set_bits(&mut bits, start as usize, end as usize);
            }
        }
        self.bits = bits;
        self.listed = 0;
        self.free_slots = 0;
    }

    /// Frees a range during the sweep: poisons it with `EMPTY` and records it
    /// in the bitmap of free slots.
    pub fn release(&mut self, range: Range) {
        if range.len == 0 {
            return;
        }
        let (start, end) = (range.start as usize, (range.start + range.len) as usize);
        self.values[..self.top as usize][start..end].fill(Value::EMPTY);
        set_bits(&mut self.bits, start, end);
    }

    /// Ends the sweep: rebuilds the free space from the maximal runs of free
    /// slots. A run shorter than [`SHORT_RUN`] goes on the class lists, cut
    /// from its start into the largest class ranges that fit (a run of seven
    /// becomes ranges of six and one); a longer one becomes a free
    /// run. A run that ends the heap and spans more than a quarter of its
    /// capacity is cut off instead, and the capacity past one growth step
    /// goes back to the allocator. Lower ranges and runs are reused first.
    pub fn finish_sweep(&mut self) {
        let len = self.total_slots();
        let bits = core::mem::take(&mut self.bits);
        let mut at = 0;
        while let Some(start) = next_bit(&bits, at, true, len) {
            let stop = next_bit(&bits, start, false, len).unwrap_or(len);
            let capacity = self.values.capacity();
            if stop == len && (capacity - start) * 4 > capacity {
                self.top = start as u32;
                self.values.truncate(start);
                self.values.shrink_to(start + step_bytes(start * 8, 8) / 8);
                break;
            }
            self.free_slots += stop - start;
            if stop - start < SHORT_RUN {
                self.push_run(start, stop);
            } else {
                self.runs.push((start as u32, stop as u32, 0));
            }
            at = stop;
        }
        self.bits = bits;
        self.runs.reverse();
        let mut longest = 0;
        for run in &mut self.runs {
            longest = longest.max(run.1 - run.0);
            run.2 = longest;
        }
        for list in &mut self.free {
            list.reverse(&mut self.values);
        }
    }

    /// Coalesces the free lists outside a collection.
    #[cfg(test)]
    fn coalesce(&mut self) {
        self.begin_sweep();
        self.finish_sweep();
    }

    #[inline]
    #[track_caller]
    pub fn get(&self, range: Range, slot: u32) -> Value {
        self.get_at(range.index(slot))
    }

    #[inline]
    #[track_caller]
    pub fn set(&mut self, range: Range, slot: u32, value: Value) {
        self.set_at(range.index(slot), value);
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

    /// Public absolute access excludes the initialized, unallocated suffix.
    #[inline]
    pub fn get_at(&self, index: u32) -> Value {
        self.values[..self.total_slots()][index as usize]
    }

    #[inline]
    pub fn set_at(&mut self, index: u32, value: Value) {
        self.values[..self.top as usize][index as usize] = value;
    }

    /// VM accesses already guarded by the shape, element range or bytecode.
    /// Check that invariant in debug builds. Vec indexing stays checked.
    #[inline]
    pub(crate) fn read_slot(&self, index: u32) -> Value {
        debug_assert!(index < self.top);
        self.values[index as usize]
    }

    #[inline]
    pub(crate) fn write_slot(&mut self, index: u32, value: Value) {
        debug_assert!(index < self.top);
        self.values[index as usize] = value;
    }

    #[inline]
    pub fn slice(&self, range: Range) -> &[Value] {
        let start = range.start as usize;
        &self.values[..self.total_slots()][start..start + range.len as usize]
    }

    #[inline]
    pub fn slice_mut(&mut self, range: Range) -> &mut [Value] {
        let start = range.start as usize;
        &mut self.values[..self.top as usize][start..start + range.len as usize]
    }

    /// Slots handed out, free or in use.
    pub fn total_slots(&self) -> usize {
        self.top as usize
    }

    /// Slots sitting in free lists.
    pub fn free_slots(&self) -> usize {
        self.free_slots
    }

    /// The current run can serve any smaller request, unlike class lists.
    pub(super) fn scattered_free_slots(&self) -> usize {
        self.free_slots - (self.current.1 - self.current.0) as usize
    }

    /// Slots held by live ranges.
    pub fn used_slots(&self) -> usize {
        self.total_slots() - self.free_slots
    }

    /// Free-list slots over all handed-out slots.
    pub fn fragmentation(&self) -> f64 {
        if self.top == 0 {
            0.0
        } else {
            self.free_slots as f64 / self.total_slots() as f64
        }
    }

    pub fn bytes(&self) -> usize {
        self.values.capacity() * 8 + self.runs.capacity() * 12 + self.bits.capacity() * 8
    }

    /// Every free range of the class lists.
    pub fn free_blocks(&self) -> impl Iterator<Item = Range> + '_ {
        self.free.iter().enumerate().flat_map(|(class, list)| {
            core::iter::successors((list.head != END).then_some(list.head), |&index| {
                let next = FreeList::next(&self.values, index);
                (next != END).then_some(next)
            })
            .map(move |start| Range {
                start,
                len: class_size(class as u32),
            })
        })
    }

    /// The free runs, the current one first, for the stress-mode verifier.
    pub fn free_runs(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let (start, end) = self.current;
        (start < end)
            .then_some((start, end))
            .into_iter()
            .chain(self.runs.iter().rev().map(|&(start, end, _)| (start, end)))
    }
}

/// Sets bits `[from, to)`.
fn set_bits(bits: &mut [u64], from: usize, to: usize) {
    let (first, last) = (from / 64, (to - 1) / 64);
    let low = !0u64 << (from % 64);
    let high = !0u64 >> (63 - (to - 1) % 64);
    if first == last {
        bits[first] |= low & high;
        return;
    }
    bits[first] |= low;
    bits[first + 1..last].fill(!0);
    bits[last] |= high;
}

/// The first bit at or after `from`, below `len`, that is set (`set`) or
/// clear.
fn next_bit(bits: &[u64], from: usize, set: bool, len: usize) -> Option<usize> {
    if from >= len {
        return None;
    }
    let flip = if set { 0 } else { !0 };
    let mut word = from / 64;
    let mut current = (bits[word] ^ flip) & (!0u64 << (from % 64));
    loop {
        if current != 0 {
            let index = word * 64 + current.trailing_zeros() as usize;
            return (index < len).then_some(index);
        }
        word += 1;
        if word == bits.len() {
            return None;
        }
        current = bits[word] ^ flip;
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn a_reserved_dead_suffix_serves_mixed_requests_without_growing() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let hole = heap.alloc(3, room);
        let live = heap.alloc(2, room);
        heap.set(live, 1, Value::TRUE);
        let tail = heap.alloc(128, room);
        heap.set(tail, 31, Value::TRUE);
        heap.set(tail, 127, Value::TRUE);
        let reserved = heap.bytes();
        heap.free(hole);
        heap.trim_to(5, 256);
        assert_eq!(heap.free_runs().collect::<Vec<_>>(), [(5, 133)]);
        assert_eq!(heap.used_slots(), 2);
        assert_eq!(heap.alloc(3, room), hole);
        let pair = super::super::Need {
            values: [32, 96],
            ..Default::default()
        };
        assert_eq!(heap.growth_for(&pair, room), 0);
        let a = heap.alloc(32, room);
        let b = heap.alloc(96, room);
        assert_eq!((a.start, b.start), (5, 37));
        assert!(
            heap.slice(a)
                .iter()
                .chain(heap.slice(b))
                .all(|v| v.is_empty())
        );
        assert_eq!(heap.free_slots(), 0);
        assert_eq!(heap.bytes(), reserved);
        assert_eq!(heap.get(live, 1), Value::TRUE);
    }

    #[test]
    fn switching_to_a_small_budget_drops_a_partly_reused_tail_once() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        heap.alloc(128, room);
        heap.trim_to(0, 128);
        let first = heap.alloc(6, room);
        heap.set(first, 5, Value::TRUE);
        assert_eq!(heap.free_slots(), 122);
        heap.trim_to(6, 0);
        heap.trim_to(6, 0);
        assert_eq!(heap.total_slots(), 6);
        assert_eq!(heap.free_slots(), 0);
        assert_eq!(heap.get(first, 5), Value::TRUE);
        assert_eq!(heap.alloc(1, room).start, 6);
    }

    #[test]
    fn header_codes_and_growth_agree_for_mixed_allocations() {
        let widths = [0, 1, 2, 3, 4, 5, 6, 7, 9, 12, 13, 17, 33];
        for compact in [false, true] {
            let mut room = Room::unbounded();
            room.compact_growth = compact;
            for a in widths {
                for b in widths {
                    let mut heap = ValueHeap::new();
                    heap.values.reserve_exact(32);
                    let hole = heap.alloc(9, &mut room);
                    let keep = heap.alloc(3, &mut room);
                    heap.set(keep, 2, Value::TRUE);
                    heap.free(hole);
                    let need = super::super::Need {
                        values: [a, b],
                        ..Default::default()
                    };
                    let expected = heap.bytes() + heap.growth_for(&need, &room);
                    for width in [a, b] {
                        let request = SlotRequest::new(width).unwrap();
                        let (start, log) = heap.alloc_with_log(request, &mut room);
                        let range = Range::from_log(start, log);
                        assert_eq!(range.len, class_len(width));
                        assert!(heap.slice(range).iter().all(|v| v.is_empty()));
                        heap.slice_mut(range).fill(Value::TRUE);
                    }
                    assert_eq!(heap.bytes(), expected, "widths {a}, {b}");
                    assert_eq!(heap.get(keep, 2), Value::TRUE);
                }
            }
        }
    }

    #[test]
    fn prepared_slots_are_not_part_of_the_allocated_heap() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        heap.values.reserve_exact(128);
        let bytes = heap.bytes();
        let row = heap.alloc_slots(5, room);
        let prepared = heap.values.len();
        assert!(prepared >= 21, "small allocations should share one fill");
        assert_eq!(heap.total_slots(), 6);
        assert_eq!(heap.growth_bytes(96), 0);
        let live = heap.alloc(1, room);
        heap.set(live, 0, Value::TRUE);
        let pair = heap.alloc_slots(2, room);
        let next = heap.alloc_slots(9, room);
        assert_eq!(pair.start, 7);
        assert_eq!(live.start, 6);
        assert_eq!(next.start, 9);
        assert_eq!(heap.values.len(), prepared);
        assert_eq!(heap.bytes(), bytes);
        heap.free(row);
        assert_eq!(heap.free_slots(), 6);
        assert_eq!(heap.used_slots(), 15);
        assert_eq!(heap.alloc_slots(5, room), row, "prefer exact reuse");
        assert!(heap.slice(row).iter().all(|v| v.is_empty()));
        assert!(heap.slice(next).iter().all(|v| v.is_empty()));
        assert_eq!(heap.get_at(live.start), Value::TRUE);
    }

    #[test]
    fn preflight_does_not_spend_the_prepared_suffix_twice() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        heap.values.reserve_exact(14);
        let hole = heap.alloc_slots(5, room);
        heap.free(hole);
        let pair = super::super::Need {
            values: [3, 8],
            ..Default::default()
        };
        let expected = heap.growth_for(&pair, room);
        let before = heap.bytes();
        // Split the six-slot hole so all eight prepared slots remain
        // available for the elements. Growing here would exceed the cap.
        assert_eq!(heap.alloc_slots(3, room).start, hole.start);
        heap.alloc(8, room);
        assert_eq!(heap.bytes(), before);
        assert_eq!(expected, heap.bytes() - before);
    }

    #[test]
    fn compaction_forgets_the_prepared_suffix_and_does_not_reveal_old_values() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        heap.values.reserve_exact(128);
        let first = heap.alloc_slots(5, room);
        let live = heap.alloc_slots(3, room);
        heap.set(live, 1, Value::TRUE);
        heap.free(first);
        heap.slide_compact(12, 128).expect("one bitmap word");
        assert_eq!(heap.total_slots(), 3);
        assert_eq!(heap.used_slots(), 3);
        assert_eq!(heap.get_at(1), Value::TRUE);
        let next = heap.alloc(8, room);
        assert_eq!(next.start, 3);
        assert!(heap.slice(next).iter().all(|v| v.is_empty()));
    }

    #[test]
    #[should_panic]
    fn a_raw_free_cannot_insert_an_unallocated_slot() {
        let mut heap = ValueHeap::new();
        heap.values.reserve_exact(16);
        heap.alloc(1, &mut Room::unbounded());
        heap.free(Range { start: 1, len: 1 });
    }

    #[test]
    #[should_panic]
    fn a_sweep_cannot_release_an_unallocated_slot() {
        let mut heap = ValueHeap::new();
        heap.values.reserve_exact(16);
        heap.alloc(1, &mut Room::unbounded());
        heap.begin_sweep();
        heap.release(Range { start: 1, len: 1 });
    }

    #[test]
    #[should_panic]
    fn a_raw_write_cannot_reach_the_next_allocation() {
        let mut heap = ValueHeap::new();
        heap.alloc(1, &mut Room::unbounded());
        heap.set_at(1, Value::TRUE);
    }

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
    fn recycled_small_ranges_clear_every_value_and_their_link() {
        let room = &mut Room::unbounded();
        for width in [1, 2, 3, 4, 6, 8, 12, 16, 24] {
            let mut heap = ValueHeap::new();
            let a = heap.alloc(width, room);
            let b = heap.alloc(width, room);
            let keep = heap.alloc(1, room);
            heap.slice_mut(a).fill(Value::TRUE);
            heap.slice_mut(b).fill(Value::FALSE);
            heap.set(keep, 0, Value::int32(42));
            heap.free(a);
            heap.free(b);
            for expected in [b, a] {
                let range = heap.alloc(width, room);
                assert_eq!(range, expected);
                assert!(
                    heap.slice(range).iter().all(|v| v.is_empty()),
                    "width {width}"
                );
            }
            assert_eq!(heap.get(keep, 0), Value::int32(42));
        }
    }

    #[test]
    fn consecutive_property_growth_reuses_the_old_compact_rows() {
        let room = &mut Room::unbounded();
        for (width, target) in [(3u32, 4u32), (6, 8), (12, 16), (24, 32)] {
            let mut heap = ValueHeap::new();
            // Eight old rows, two initial moves and one more new row.
            // With isolated free lists every move would need a new row.
            heap.values.reserve_exact((8 * width + 3 * target) as usize);
            let bytes = heap.bytes();
            let mut rows = [Range::EMPTY; 8];
            for (index, row) in rows.iter_mut().enumerate() {
                *row = heap.alloc_slots(width, room);
                heap.slice_mut(*row).fill(Value::int32(index as i32));
            }
            for row in &mut rows {
                assert_eq!(heap.growth_bytes(target), 0, "width {width}");
                *row = heap.grow_slots(*row, target, room);
            }
            assert_eq!(heap.bytes(), bytes);
            assert_eq!(heap.used_slots(), 8 * target as usize);
            let moves = heap.slide_compact(usize::MAX, 0).unwrap();
            for (index, mut row) in rows.into_iter().enumerate() {
                row.start = moves.translate(row.start);
                let (copied, fresh) = heap.slice(row).split_at(width as usize);
                assert!(copied.iter().all(|v| *v == Value::int32(index as i32)));
                assert!(fresh.iter().all(|v| v.is_empty()));
            }
        }
    }

    #[test]
    fn a_short_hole_before_a_live_gap_does_not_block_the_next_batch() {
        let room = &mut Room::unbounded();
        for remaining in [4u32, 6] {
            let mut heap = ValueHeap::new();
            heap.values.reserve_exact(6 + 1 + 2 * 6 + 3 * 8);
            let early = heap.alloc_slots(5, room);
            let live = heap.alloc(1, room);
            heap.slice_mut(live)[0] = Value::TRUE;
            let a = heap.alloc_slots(5, room);
            let b = heap.alloc_slots(5, room);
            heap.grow_slots(early, 8, room);
            let prefix = heap.alloc(6 - remaining, room);
            heap.slice_mut(prefix).fill(Value::TRUE);
            heap.grow_slots(a, 8, room);
            heap.grow_slots(b, 8, room);

            assert_eq!(heap.growth_bytes(8), 0);
            assert_eq!(heap.alloc(8, room).start, a.start);
            let reused = heap.alloc(remaining, room);
            assert_eq!(reused.start, early.start + prefix.len);
            assert!(heap.slice(reused).iter().all(|v| v.is_empty()));
            assert!(heap.slice(prefix).iter().all(|v| *v == Value::TRUE));
            assert_eq!(heap.slice(live), &[Value::TRUE]);
            assert_eq!(heap.free_slots(), 4);
        }
    }

    #[test]
    fn a_live_range_separates_two_compact_holes() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let left = heap.alloc_slots(5, room);
        let live = heap.alloc(1, room);
        let right = heap.alloc_slots(5, room);
        heap.slice_mut(live)[0] = Value::TRUE;
        heap.grow_slots(left, 8, room);
        heap.grow_slots(right, 8, room);
        assert_eq!(heap.free_slots(), 12);
        let larger = heap.alloc(8, room);
        heap.slice_mut(larger).fill(Value::FALSE);
        assert_eq!(heap.free_slots(), 12);
        let mut starts = [
            heap.alloc_slots(5, room).start,
            heap.alloc_slots(5, room).start,
        ];
        starts.sort_unstable();
        assert_eq!(starts, [left.start, right.start]);
        assert_eq!(heap.slice(live), &[Value::TRUE]);
        assert_eq!(heap.free_slots(), 0);
    }

    #[test]
    fn a_joined_range_satisfies_only_one_of_two_larger_requests() {
        let room = &mut Room::unbounded();
        for reverse in [false, true] {
            let mut heap = ValueHeap::new();
            heap.values.reserve_exact(28);
            let a = heap.alloc_slots(5, room);
            let b = heap.alloc_slots(5, room);
            for row in if reverse { [b, a] } else { [a, b] } {
                heap.slice_mut(row).fill(Value::TRUE);
                heap.grow_slots(row, 8, room);
            }
            assert_eq!(heap.free_slots(), 12);
            assert_eq!(heap.growth_bytes(8), 0);
            let pair = super::super::Need {
                values: [8, 8],
                ..Default::default()
            };
            let growth = heap.growth_for(&pair, room);
            assert!(growth > 0);
            let bytes = heap.bytes();
            let first = heap.alloc(8, room);
            assert!(heap.slice(first).iter().all(|v| v.is_empty()));
            assert_eq!(heap.bytes(), bytes);
            heap.alloc(8, room);
            assert_eq!(heap.bytes(), bytes + growth);
        }
    }

    #[test]
    fn grow_copies_and_frees() {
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
        assert_eq!(heap.alloc(513, room).start, large.start);
    }

    #[test]
    fn a_request_splits_a_larger_range() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let big = heap.alloc(16, room);
        let after = heap.alloc(1, room);
        heap.free(big);
        assert_eq!(heap.alloc(2, room), Range { start: 0, len: 2 });
        // The rest of the block: ranges of 8, 4 and 2.
        assert_eq!(heap.alloc(2, room), Range { start: 14, len: 2 });
        assert_eq!(heap.alloc(8, room), Range { start: 2, len: 8 });
        assert_eq!(heap.alloc(4, room), Range { start: 10, len: 4 });
        assert_eq!(heap.free_slots(), 0);
        assert_eq!(heap.alloc(1, room).start, after.start + 1);
    }

    #[test]
    fn requests_take_from_free_runs_in_address_order() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        heap.alloc(1, room);
        let big = heap.alloc(1024, room);
        let tail = heap.alloc(1, room);
        heap.free(big);
        heap.coalesce();
        assert_eq!(heap.free_runs().collect::<Vec<_>>(), [(1, 1025)]);
        assert_eq!(heap.alloc(4, room).start, 1);
        assert_eq!(heap.alloc(2, room).start, 5);
        assert_eq!(heap.alloc(512, room).start, 7);
        // 506 slots are left: too few for 512, which no run fits, so the run
        // stays for the requests it does fit.
        assert_eq!(heap.alloc(512, room).start, tail.start + 1);
        assert_eq!(heap.free_runs().collect::<Vec<_>>(), [(519, 1025)]);
        assert_eq!(heap.free_slots(), 506);
        assert_eq!(heap.alloc(256, room).start, 519);
    }

    #[test]
    fn coalescing_rebuilds_runs_and_cuts_the_end() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let ranges: Vec<Range> = (0..8).map(|_| heap.alloc(2, room)).collect();
        // Free slots 2..8 (a run of six) and 10..16 (the end).
        for &index in &[1, 2, 3, 5, 6, 7] {
            heap.free(ranges[index]);
        }
        heap.coalesce();
        assert_eq!(heap.total_slots(), 10);
        assert_eq!(heap.free_slots(), 6);
        assert_eq!(
            heap.free_blocks().collect::<Vec<_>>(),
            [Range { start: 2, len: 6 }]
        );
        assert_eq!(heap.alloc(4, room).start, 2);
        assert_eq!(heap.alloc(2, room).start, 6);
        assert_eq!(heap.alloc(2, room).start, 10);
    }

    #[test]
    fn a_short_free_end_stays_listed() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let ranges: Vec<Range> = (0..8).map(|_| heap.alloc(2, room)).collect();
        heap.free(ranges[7]);
        heap.coalesce();
        assert_eq!(heap.total_slots(), 16);
        assert_eq!(heap.free_blocks().collect::<Vec<_>>(), [ranges[7]]);
    }

    #[test]
    fn a_long_free_end_gives_back_capacity() {
        let room = &mut Room::unbounded();
        let mut heap = ValueHeap::new();
        let keep = heap.alloc(64, room);
        let large = heap.alloc(1 << 20, room);
        heap.free(large);
        let before = heap.bytes();
        heap.coalesce();
        assert_eq!(heap.total_slots(), 64);
        assert!(heap.bytes() < before / 4);
        assert_eq!(heap.alloc(64, room).start, keep.start + 64);
    }

    #[test]
    fn bit_runs() {
        let mut bits = vec![0u64; 3];
        set_bits(&mut bits, 3, 130);
        assert_eq!(next_bit(&bits, 0, true, 192), Some(3));
        assert_eq!(next_bit(&bits, 3, false, 192), Some(130));
        assert_eq!(next_bit(&bits, 130, true, 192), None);
        set_bits(&mut bits, 150, 151);
        assert_eq!(next_bit(&bits, 130, true, 192), Some(150));
        assert_eq!(next_bit(&bits, 150, false, 140), None);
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
        assert_eq!(class_at_most(7), class_of(6));
        assert_eq!(class_at_most(5), class_of(4));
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
}
