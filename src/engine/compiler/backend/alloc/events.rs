//! Event-driven interval expiration and hierarchical slot bitmaps for register
//! allocation.
//!
//! Replaces O(W) linear scans over `active`, `free_overflow`, and `live_after`
//! with:
//! - [`EndMinHeap`]: an inline-backed packed `(end_pos, slot)` binary min-heap
//!   (zero heap allocations for active widths up to `INLINE_HEAP_CAP`).
//! - [`ActiveSlots`]: a single `u64` fast path for `< 64` slots that promotes
//!   lazily to a 3-level (leaf + L1 + L2) occupancy/fullness bitmap giving
//!   O(1) `first_free`, `top`, `insert`, and `remove` up to 262,144 slots
//!   (and O(S / 262144) beyond).
//! - [`NarrowLiveSet`] / [`WideLiveSet`]: specialized live-slot trackers for
//!   the op-window sweep (`num_temps <= 64` uses a single `u64` register with
//!   zero allocations; `num_temps > 64` uses a pre-sized 3-level bitmap).

use super::NO_LOC;

/// Active width kept inline on the stack before spilling [`EndMinHeap`] to the heap.
const INLINE_HEAP_CAP: usize = 16;

/// Binary min-heap of `(end_pos, slot)` packed into `u64` as `(end_pos << 32) | slot`.
///
/// Because `end_pos` sits in the high 32 bits, comparing packed entries orders
/// strictly by `end_pos` first, and checking `entry <= ((pos as u64) << 32) | u32::MAX as u64`
/// tests `end_pos <= pos` in a single comparison.
pub(super) enum EndMinHeap {
    Inline {
        buf: [u64; INLINE_HEAP_CAP],
        len: usize,
    },
    Heap(Vec<u64>),
}

impl EndMinHeap {
    #[inline]
    pub(super) fn new() -> Self {
        Self::Inline {
            buf: [0; INLINE_HEAP_CAP],
            len: 0,
        }
    }

    /// Empty the heap while preserving any allocated backing buffer for reuse.
    #[inline]
    pub(super) fn clear(&mut self) {
        match self {
            Self::Inline { len, .. } => *len = 0,
            Self::Heap(vec) => vec.clear(),
        }
    }

    #[inline(always)]
    pub(super) fn push(&mut self, end: u32, slot: u32) {
        let entry = (u64::from(end) << 32) | u64::from(slot);
        match self {
            Self::Inline { buf, len } => {
                if *len < INLINE_HEAP_CAP {
                    let idx = *len;
                    buf[idx] = entry;
                    *len = idx + 1;
                    sift_up(&mut buf[..=*len - 1]);
                } else {
                    self.promote_and_push(entry);
                }
            }
            Self::Heap(vec) => {
                vec.push(entry);
                sift_up(vec);
            }
        }
    }

    #[cold]
    fn promote_and_push(&mut self, entry: u64) {
        let Self::Inline { buf, len } = self else {
            unreachable!();
        };
        let mut vec = Vec::with_capacity(INLINE_HEAP_CAP * 4);
        vec.extend_from_slice(&buf[..*len]);
        vec.push(entry);
        sift_up(&mut vec);
        *self = Self::Heap(vec);
    }

    /// Pop and return the slot of one entry with `end <= pos`, if any exists.
    #[inline(always)]
    pub(super) fn pop_if_le(&mut self, pos: u32) -> Option<u32> {
        let threshold = (u64::from(pos) << 32) | u64::from(u32::MAX);
        match self {
            Self::Inline { buf, len } => {
                if *len == 0 || buf[0] > threshold {
                    return None;
                }
                let top = buf[0] as u32;
                let new_len = *len - 1;
                *len = new_len;
                if new_len > 0 {
                    let last = buf[new_len];
                    sift_down(&mut buf[..new_len], last);
                }
                Some(top)
            }
            Self::Heap(vec) => {
                let first = *vec.first()?;
                if first > threshold {
                    return None;
                }
                let top = first as u32;
                let last = vec.pop().unwrap();
                if !vec.is_empty() {
                    sift_down(vec, last);
                }
                Some(top)
            }
        }
    }
}

#[inline(always)]
fn sift_up(heap: &mut [u64]) {
    let mut i = heap.len() - 1;
    let item = heap[i];
    while i > 0 {
        let parent = (i - 1) >> 1;
        if heap[parent] <= item {
            break;
        }
        heap[i] = heap[parent];
        i = parent;
    }
    heap[i] = item;
}

#[inline(always)]
fn sift_down(heap: &mut [u64], item: u64) {
    let len = heap.len();
    let mut i = 0;
    loop {
        let left = (i << 1) + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let child = if right < len && heap[right] < heap[left] {
            right
        } else {
            left
        };
        if item <= heap[child] {
            break;
        }
        heap[i] = heap[child];
        i = child;
    }
    heap[i] = item;
}

/// 3-level (leaf + L1 + L2) occupancy and fullness bitmap for `>= 64` slots.
///
/// All vectors are zero-initialized:
/// - `l0[w]`: bit `b` is 1 iff slot `w * 64 + b` is occupied.
/// - `l1_any[g]`: bit `b` is 1 iff `l0[g * 64 + b] != 0`.
/// - `l2_any[k]`: bit `b` is 1 iff `l1_any[k * 64 + b] != 0`.
/// - `l1_full[g]`: bit `b` is 1 iff `l0[g * 64 + b] == u64::MAX`.
/// - `l2_full[k]`: bit `b` is 1 iff `l1_full[k * 64 + b] == u64::MAX`.
struct WideActiveSlots {
    l0: Vec<u64>,
    l1_any: Vec<u64>,
    l2_any: Vec<u64>,
    l1_full: Vec<u64>,
    l2_full: Vec<u64>,
}

impl WideActiveSlots {
    fn from_low(low: u64) -> Self {
        let mut l0 = Vec::with_capacity(4);
        l0.push(low);
        let any = u64::from(low != 0);
        let full = u64::from(low == u64::MAX);
        Self {
            l0,
            l1_any: vec![any],
            l2_any: vec![any],
            l1_full: vec![full],
            l2_full: vec![0],
        }
    }

    #[inline]
    fn first_free(&self) -> u32 {
        for (k, &w2) in self.l2_full.iter().enumerate() {
            if w2 != u64::MAX {
                let g = (k << 6) + (w2.trailing_ones() as usize);
                if g >= self.l1_full.len() {
                    return (g << 12) as u32;
                }
                let w1 = self.l1_full[g];
                debug_assert_ne!(w1, u64::MAX);
                let w = (g << 6) + (w1.trailing_ones() as usize);
                if w >= self.l0.len() {
                    return (w << 6) as u32;
                }
                let w0 = self.l0[w];
                debug_assert_ne!(w0, u64::MAX);
                return ((w << 6) + (w0.trailing_ones() as usize)) as u32;
            }
        }
        (self.l2_full.len() << 18) as u32
    }

    #[inline]
    fn top(&self) -> u32 {
        for k in (0..self.l2_any.len()).rev() {
            let w2 = self.l2_any[k];
            if w2 != 0 {
                let g = (k << 6) + (63 - w2.leading_zeros() as usize);
                let w1 = self.l1_any[g];
                debug_assert_ne!(w1, 0);
                let w = (g << 6) + (63 - w1.leading_zeros() as usize);
                let w0 = self.l0[w];
                debug_assert_ne!(w0, 0);
                return ((w << 6) + (64 - w0.leading_zeros() as usize)) as u32;
            }
        }
        0
    }

    #[inline]
    fn insert(&mut self, slot: u32) {
        let w = (slot >> 6) as usize;
        let b = slot & 63;
        let g = w >> 6;
        let gb = w & 63;
        let k = g >> 6;
        let kb = g & 63;
        if w >= self.l0.len() {
            self.l0.resize(w + 1, 0);
            if g >= self.l1_any.len() {
                self.l1_any.resize(g + 1, 0);
                self.l1_full.resize(g + 1, 0);
                if k >= self.l2_any.len() {
                    self.l2_any.resize(k + 1, 0);
                    self.l2_full.resize(k + 1, 0);
                }
            }
        }
        let prev = self.l0[w];
        let bit = 1u64 << b;
        debug_assert_eq!(prev & bit, 0, "slot {slot} already active");
        let next = prev | bit;
        self.l0[w] = next;
        if prev == 0 {
            let prev_l1 = self.l1_any[g];
            self.l1_any[g] = prev_l1 | (1u64 << gb);
            if prev_l1 == 0 {
                self.l2_any[k] |= 1u64 << kb;
            }
        }
        if next == u64::MAX {
            let next_l1 = self.l1_full[g] | (1u64 << gb);
            self.l1_full[g] = next_l1;
            if next_l1 == u64::MAX {
                self.l2_full[k] |= 1u64 << kb;
            }
        }
    }

    #[inline]
    fn remove(&mut self, slot: u32) {
        let w = (slot >> 6) as usize;
        let b = slot & 63;
        let g = w >> 6;
        let gb = w & 63;
        let k = g >> 6;
        let kb = g & 63;
        let prev = self.l0[w];
        let bit = 1u64 << b;
        debug_assert_ne!(prev & bit, 0, "slot {slot} not active");
        let next = prev & !bit;
        self.l0[w] = next;
        if next == 0 {
            let next_l1 = self.l1_any[g] & !(1u64 << gb);
            self.l1_any[g] = next_l1;
            if next_l1 == 0 {
                self.l2_any[k] &= !(1u64 << kb);
            }
        }
        if prev == u64::MAX {
            let prev_l1 = self.l1_full[g];
            self.l1_full[g] = prev_l1 & !(1u64 << gb);
            if prev_l1 == u64::MAX {
                self.l2_full[k] &= !(1u64 << kb);
            }
        }
    }
}

/// Active-slot set for linear-scan register allocation.
///
/// Stays in a single `u64` (zero heap allocation) until a slot `>= 64` is
/// inserted, then promotes lazily to [`WideActiveSlots`].
pub(super) struct ActiveSlots {
    low: u64,
    wide: Option<Box<WideActiveSlots>>,
}

impl ActiveSlots {
    #[inline]
    pub(super) fn new() -> Self {
        Self { low: 0, wide: None }
    }

    /// Smallest unoccupied slot `>= 0`.
    #[inline(always)]
    pub(super) fn first_free(&self) -> u32 {
        if let Some(wide) = self.wide.as_deref() {
            wide.first_free()
        } else {
            self.low.trailing_ones()
        }
    }

    /// One past the highest occupied slot, or `0` if empty.
    #[inline(always)]
    pub(super) fn top(&self) -> u32 {
        if let Some(wide) = self.wide.as_deref() {
            wide.top()
        } else if self.low == 0 {
            0
        } else {
            64 - self.low.leading_zeros()
        }
    }

    /// Mark `slot` occupied (precondition: `slot` is currently unoccupied).
    #[inline(always)]
    pub(super) fn insert(&mut self, slot: u32) {
        if let Some(wide) = self.wide.as_deref_mut() {
            wide.insert(slot);
        } else if slot < 64 {
            debug_assert_eq!(self.low & (1u64 << slot), 0, "slot {slot} already active");
            self.low |= 1u64 << slot;
        } else {
            self.promote_and_insert(slot);
        }
    }

    #[cold]
    fn promote_and_insert(&mut self, slot: u32) {
        let wide = self
            .wide
            .insert(Box::new(WideActiveSlots::from_low(self.low)));
        wide.insert(slot);
    }

    /// Mark `slot` unoccupied (precondition: `slot` is currently occupied).
    #[inline(always)]
    pub(super) fn remove(&mut self, slot: u32) {
        if let Some(wide) = self.wide.as_deref_mut() {
            wide.remove(slot);
        } else {
            debug_assert!(slot < 64);
            debug_assert_ne!(self.low & (1u64 << slot), 0, "slot {slot} not active");
            self.low &= !(1u64 << slot);
        }
    }
}

/// Live-slot tracker interface for the op-window sweep, monomorphized over
/// [`NarrowLiveSet`] (`num_temps <= 64`) and [`WideLiveSet`] (`num_temps > 64`).
pub(super) trait LiveSet {
    fn insert(&mut self, slot: u32);
    fn remove(&mut self, slot: u32);
    fn top(&self) -> u32;
    fn top_excluding(&mut self, a: u32, b: u32) -> u32;
}

/// Single-register live-slot set for functions with `num_temps <= 64`.
pub(super) struct NarrowLiveSet(u64);

impl NarrowLiveSet {
    #[inline]
    pub(super) fn new() -> Self {
        Self(0)
    }
}

impl LiveSet for NarrowLiveSet {
    #[inline(always)]
    fn insert(&mut self, slot: u32) {
        debug_assert!(slot < 64);
        debug_assert_eq!(self.0 & (1u64 << slot), 0, "slot {slot} already live");
        self.0 |= 1u64 << slot;
    }

    #[inline(always)]
    fn remove(&mut self, slot: u32) {
        debug_assert!(slot < 64);
        debug_assert_ne!(self.0 & (1u64 << slot), 0, "slot {slot} not live");
        self.0 &= !(1u64 << slot);
    }

    #[inline(always)]
    fn top(&self) -> u32 {
        if self.0 == 0 {
            0
        } else {
            64 - self.0.leading_zeros()
        }
    }

    #[inline(always)]
    fn top_excluding(&mut self, a: u32, b: u32) -> u32 {
        let mut mask = self.0;
        if a != NO_LOC {
            debug_assert!(a < 64);
            mask &= !(1u64 << a);
        }
        if b != NO_LOC {
            debug_assert!(b < 64);
            mask &= !(1u64 << b);
        }
        if mask == 0 {
            0
        } else {
            64 - mask.leading_zeros()
        }
    }
}

/// Pre-sized 3-level live-slot bitmap for functions with `num_temps > 64`.
pub(super) struct WideLiveSet {
    l0: Vec<u64>,
    l1_any: Vec<u64>,
    l2_any: Vec<u64>,
}

impl WideLiveSet {
    pub(super) fn new(num_temps: u32) -> Self {
        let l0_len = (num_temps as usize).div_ceil(64).max(1);
        let l1_len = l0_len.div_ceil(64);
        let l2_len = l1_len.div_ceil(64);
        Self {
            l0: vec![0; l0_len],
            l1_any: vec![0; l1_len],
            l2_any: vec![0; l2_len],
        }
    }

    #[inline]
    fn remove_if_present(&mut self, slot: u32) -> bool {
        let w = (slot >> 6) as usize;
        let b = slot & 63;
        let prev = self.l0[w];
        let bit = 1u64 << b;
        if (prev & bit) == 0 {
            return false;
        }
        let next = prev & !bit;
        self.l0[w] = next;
        if next == 0 {
            let g = w >> 6;
            let gb = w & 63;
            let next_l1 = self.l1_any[g] & !(1u64 << gb);
            self.l1_any[g] = next_l1;
            if next_l1 == 0 {
                let k = g >> 6;
                let kb = g & 63;
                self.l2_any[k] &= !(1u64 << kb);
            }
        }
        true
    }
}

impl LiveSet for WideLiveSet {
    #[inline]
    fn insert(&mut self, slot: u32) {
        let w = (slot >> 6) as usize;
        let b = slot & 63;
        let prev = self.l0[w];
        let bit = 1u64 << b;
        debug_assert_eq!(prev & bit, 0, "slot {slot} already live");
        self.l0[w] = prev | bit;
        if prev == 0 {
            let g = w >> 6;
            let gb = w & 63;
            let prev_l1 = self.l1_any[g];
            self.l1_any[g] = prev_l1 | (1u64 << gb);
            if prev_l1 == 0 {
                let k = g >> 6;
                let kb = g & 63;
                self.l2_any[k] |= 1u64 << kb;
            }
        }
    }

    #[inline]
    fn remove(&mut self, slot: u32) {
        let removed = self.remove_if_present(slot);
        debug_assert!(removed, "slot {slot} not live");
    }

    #[inline]
    fn top(&self) -> u32 {
        for k in (0..self.l2_any.len()).rev() {
            let w2 = self.l2_any[k];
            if w2 != 0 {
                let g = (k << 6) + (63 - w2.leading_zeros() as usize);
                let w1 = self.l1_any[g];
                debug_assert_ne!(w1, 0);
                let w = (g << 6) + (63 - w1.leading_zeros() as usize);
                let w0 = self.l0[w];
                debug_assert_ne!(w0, 0);
                return ((w << 6) + (64 - w0.leading_zeros() as usize)) as u32;
            }
        }
        0
    }

    #[inline]
    fn top_excluding(&mut self, a: u32, b: u32) -> u32 {
        let ra = a != NO_LOC && self.remove_if_present(a);
        let rb = b != NO_LOC && self.remove_if_present(b);
        let top = self.top();
        if rb {
            self.insert(b);
        }
        if ra {
            self.insert(a);
        }
        top
    }
}

/// Assign virtual temp slots to sorted live intervals `(start, end, vreg)` using
/// event-driven end expiration and [`ActiveSlots`].
///
/// Preserves the exact slot selection rules of the classic linear scan:
/// - Intervals ending at `end <= start` are retired before assigning the current
///   interval (including same-start zero-length intervals `end == start`).
/// - When `is_method_callee[v]` is true, leaves an empty receiver slot at
///   `active_top` and places the callee at `active_top + 1` (which is always
///   unoccupied because every active slot is `< active_top`).
/// - Otherwise picks the lowest unoccupied slot `>= 0`.
pub(super) fn assign_slots(
    intervals: &[(u32, u32, u32)],
    is_method_callee: &[bool],
    vreg_slot: &mut [u32],
    ends: &mut EndMinHeap,
) -> u32 {
    let mut active = ActiveSlots::new();
    let mut num_temps = 0u32;
    let has_method_callee = !is_method_callee.is_empty();

    for &(start, end, v_u32) in intervals {
        while let Some(expired_slot) = ends.pop_if_le(start) {
            active.remove(expired_slot);
        }
        let v = v_u32 as usize;
        let slot = if has_method_callee && is_method_callee[v] {
            active.top() + 1
        } else {
            active.first_free()
        };
        vreg_slot[v] = slot;
        num_temps = num_temps.max(slot + 1);
        // Zero-length intervals (`end <= start`) would retire immediately before
        // the next interval (`next_start >= start`), so leave `slot` free.
        if end > start {
            active.insert(slot);
            ends.push(end, slot);
        }
    }

    num_temps
}
