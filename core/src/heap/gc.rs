//! Root set, mark-sweep, trigger policy, stress mode and the heap cap.
//!
//! Non-moving mark-sweep. Mark bits live in each arena's side bitmap; marking
//! uses an explicit stack, never recursion. Sweep is eager and scans every
//! arena. Collection happens only at an allocation safepoint
//! ([`Heap::safepoint`]) or on an explicit [`Heap::collect`].

use alloc::{vec, vec::Vec};
use core::mem;
use core::time::Duration;

use super::arena::Arena;
use super::hash::FxHashMap;
use super::object::{InternalTag, NONE, ObjectHeader, ObjectKind};
use super::{Heap, HeapError, Need};
use crate::host::Monotonic;
use crate::shape::STATIC_CELL;
use crate::value::{Kind, ShapeId, Value};
use crate::vm::ic::Record;

#[cfg(test)]
#[path = "gc_tests.rs"]
mod tests;

/// A position on the [`RootStack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootMark(usize);

/// Values Rust code holds across an allocation. The only legal way to keep an
/// index alive across a safepoint.
#[derive(Default)]
pub struct RootStack {
    values: Vec<Value>,
}

impl RootStack {
    #[inline]
    pub fn mark(&self) -> RootMark {
        RootMark(self.values.len())
    }

    #[inline]
    pub fn push(&mut self, value: Value) {
        self.values.push(value);
    }

    #[inline]
    /// Drops the last root.
    pub fn pop_one(&mut self) {
        self.values.pop();
    }

    pub fn truncate(&mut self, mark: RootMark) {
        debug_assert!(mark.0 <= self.values.len(), "root mark above the stack");
        self.values.truncate(mark.0);
    }

    #[inline]
    pub fn get(&self, index: usize) -> Value {
        self.values[index]
    }

    #[inline]
    pub fn set(&mut self, index: usize, value: Value) {
        self.values[index] = value;
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn values(&self) -> &[Value] {
        &self.values
    }
}

/// An embedder-held value, released explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handle(u32);

#[derive(Default)]
pub struct Handles {
    slots: Vec<Value>,
    free: Vec<u32>,
}

impl Handles {
    pub fn create(&mut self, value: Value) -> Handle {
        debug_assert!(!value.is_empty(), "EMPTY marks a released handle");
        if let Some(index) = self.free.pop() {
            self.slots[index as usize] = value;
            return Handle(index);
        }
        self.slots.push(value);
        Handle(self.slots.len() as u32 - 1)
    }

    #[track_caller]
    pub fn get(&self, handle: Handle) -> Value {
        let value = self.slots[handle.0 as usize];
        debug_assert!(!value.is_empty(), "released handle");
        value
    }

    pub fn set(&mut self, handle: Handle, value: Value) {
        debug_assert!(!self.slots[handle.0 as usize].is_empty(), "released handle");
        self.slots[handle.0 as usize] = value;
    }

    pub fn release(&mut self, handle: Handle) {
        let slot = &mut self.slots[handle.0 as usize];
        assert!(!slot.is_empty(), "handle released twice");
        *slot = Value::EMPTY;
        self.free.push(handle.0);
    }

    pub fn live_count(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    pub fn values(&self) -> impl Iterator<Item = Value> + '_ {
        self.slots.iter().copied().filter(|value| !value.is_empty())
    }
}

/// The root set owned by the heap, so that a safepoint inside `Heap::alloc_*`
/// sees every root without extra parameters.
#[derive(Default)]
pub struct Roots {
    pub stack: RootStack,
    pub handles: Handles,
    /// Runtime roots: the realm's global object and intrinsics, and from later
    /// phases the job queue and module registry.
    pub fixed: Vec<Value>,
}

impl Roots {
    pub(super) fn storage_bytes(&self) -> usize {
        use super::report::storage;
        storage(&self.stack.values)
            + storage(&self.handles.slots)
            + storage(&self.handles.free)
            + storage(&self.fixed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapLimits {
    /// Reserved bytes the heap may not exceed; `usize::MAX` for no cap.
    pub max_bytes: usize,
}

impl Default for HeapLimits {
    fn default() -> Self {
        HeapLimits {
            max_bytes: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    pub collections: u64,
    pub total_pause: Duration,
    pub max_pause: Duration,
    pub freed_records: u64,
    pub freed_bytes: u64,
    pub live_bytes: usize,
}

/// The trigger's threshold and what growth steps may still add to reserved
/// memory before the budget is reached. Every arena and the value heap charge
/// their growth steps here; a step past the budget zeroes the threshold, so
/// the next safepoint collects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    /// Bytes of growth steps left below the budget.
    left: isize,
    /// Nominal bytes that may be allocated before the next collection.
    threshold: usize,
    /// Capacity growth is independent of the collection trigger.
    pub(crate) compact_growth: bool,
}

impl Room {
    /// No budget and no trigger (`GcPolicy::Manual`, the arenas' tests).
    pub const fn unbounded() -> Room {
        Room {
            left: isize::MAX,
            threshold: usize::MAX,
            compact_growth: false,
        }
    }

    /// `left` bytes of growth below the budget and `threshold` nominal bytes
    /// before the next collection.
    pub fn new(left: usize, threshold: usize) -> Room {
        Room {
            left: left.min(isize::MAX as usize) as isize,
            threshold,
            compact_growth: false,
        }
    }

    fn reset_budget(&mut self, next: Room) {
        self.left = next.left;
        self.threshold = next.threshold;
    }

    /// Charges a growth step of `bytes`.
    #[inline]
    pub fn take(&mut self, bytes: usize) {
        self.left = self
            .left
            .saturating_sub(bytes.min(isize::MAX as usize) as isize);
        if self.left < 0 {
            self.threshold = 0;
        }
    }

    #[inline]
    pub fn threshold(&self) -> usize {
        self.threshold
    }
}

/// The growth step the budget keeps room for above reserved memory: a
/// quarter of the heap, at least 64 KiB and at most 2 MiB.
pub fn budget_step(reserved: usize) -> usize {
    (reserved / 4).clamp(64 << 10, 2 << 20)
}

pub struct GcState {
    /// Nominal bytes allocated since the last collection.
    pub(crate) allocated: usize,
    pub(crate) room: Room,
    /// Reserved bytes the heap is kept at or below between collections:
    /// `max(min_heap, (1 + growth_factor) × live)` after the last one, raised
    /// to one growth step above reserved memory when that is more.
    pub(crate) budget: usize,
    pub min_heap: usize,
    pub growth_factor: f64,
    pub limits: HeapLimits,
    /// No growth trigger: collections only at the cap and when the embedder
    /// asks (`GcPolicy::Manual` of the API).
    pub(crate) manual: bool,
    pub stats: GcStats,
    /// The host's monotonic capability; absent on a port without a clock.
    pub(crate) clock: Monotonic,
    /// When set, every pause is appended to `pauses`.
    pub record_pauses: bool,
    pub pauses: Vec<Duration>,
    /// Normally an object on this stack is marked but still needs a scan.
    /// The ordered traversal and the other heap kinds mark on pop.
    mark_stack: Vec<Value>,
    shape_stack: Vec<ShapeId>,
    /// Internal records with weak references reached by this collection.
    weak: Vec<u32>,
    /// The values of weak map entries whose key is not yet marked, by key:
    /// marking the key pushes them (the ephemeron fixpoint in one pass).
    ephemerons: FxHashMap<Value, Vec<Value>>,
    bytecode_stack: Vec<u32>,
    #[cfg(feature = "gc-stress")]
    pub stress: bool,
    /// Collect before every N-th allocating operation.
    #[cfg(feature = "gc-stress")]
    pub stress_interval: u32,
    #[cfg(feature = "gc-stress")]
    stress_counter: u32,
}

pub const DEFAULT_MIN_HEAP: usize = 1 << 20;

impl GcState {
    /// In the deduplicating traversal the first edge to an object
    /// schedules its scan. The initial drain has no waiting keys.
    #[inline]
    fn enqueue<const DEDUP: bool, const EPHEMERONS: bool>(
        &mut self,
        objects: &mut Arena<ObjectHeader>,
        value: Value,
    ) {
        if DEDUP && let Some(id) = value.as_object() {
            if !objects.mark(id.0) {
                return;
            }
            if EPHEMERONS && !self.ephemerons.is_empty() {
                self.wake::<true>(objects, value);
            }
        }
        self.mark_stack.push(value);
    }

    #[inline]
    fn enqueue_slice<const DEDUP: bool, const EPHEMERONS: bool>(
        &mut self,
        objects: &mut Arena<ObjectHeader>,
        values: &[Value],
    ) {
        for &value in values {
            if value.is_heap() {
                self.enqueue::<DEDUP, EPHEMERONS>(objects, value);
            }
        }
    }

    /// Marking a key releases its waiting values immediately. A value
    /// can itself be an object key. Walk just the newly queued suffix
    /// to follow these chains without recursion or a second worklist.
    fn wake<const DEDUP: bool>(&mut self, objects: &mut Arena<ObjectHeader>, key: Value) {
        let mut next = self.mark_stack.len();
        self.release_waiters::<DEDUP>(objects, key);
        while DEDUP && let Some(&value) = self.mark_stack.get(next) {
            next += 1;
            // Symbols will wake their own waiters on pop.
            if value.as_object().is_some() {
                self.release_waiters::<DEDUP>(objects, value);
            }
        }
    }

    fn release_waiters<const DEDUP: bool>(
        &mut self,
        objects: &mut Arena<ObjectHeader>,
        key: Value,
    ) {
        if let Some(values) = self.ephemerons.remove(&key) {
            for value in values {
                // The caller visits new keys iteratively.
                self.enqueue::<DEDUP, false>(objects, value);
            }
        }
    }

    pub(super) fn workspace_bytes(&self) -> usize {
        use super::report::storage;
        storage(&self.mark_stack)
            + storage(&self.shape_stack)
            + storage(&self.weak)
            + storage(&self.bytecode_stack)
            + storage(&self.pauses)
            + self.ephemerons.allocation_size()
            + self.ephemerons.values().map(storage).sum::<usize>()
    }

    pub fn new(limits: HeapLimits) -> Self {
        let budget = DEFAULT_MIN_HEAP.min(limits.max_bytes);
        GcState {
            allocated: 0,
            room: Room::new(budget, DEFAULT_MIN_HEAP),
            budget,
            min_heap: DEFAULT_MIN_HEAP,
            growth_factor: 2.0,
            limits,
            manual: false,
            stats: GcStats::default(),
            clock: Monotonic::NONE,
            record_pauses: false,
            pauses: Vec::new(),
            mark_stack: Vec::new(),
            weak: Vec::new(),
            ephemerons: FxHashMap::default(),
            shape_stack: Vec::new(),
            bytecode_stack: Vec::new(),
            #[cfg(feature = "gc-stress")]
            stress: true,
            #[cfg(feature = "gc-stress")]
            stress_interval: 1,
            #[cfg(feature = "gc-stress")]
            stress_counter: 0,
        }
    }

    /// The trigger of a heap that has not collected yet and reserves
    /// `reserved` bytes: `min_heap` bytes of budget, `growth_factor` for the
    /// budgets after collections.
    pub fn configure(&mut self, min_heap: usize, growth_factor: f64, reserved: usize) {
        self.min_heap = min_heap;
        self.growth_factor = growth_factor;
        self.budget = min_heap.min(self.limits.max_bytes);
        self.room
            .reset_budget(Room::new(self.budget.saturating_sub(reserved), min_heap));
    }

    /// Nominal bytes that may be allocated before the next collection.
    pub fn threshold(&self) -> usize {
        self.room.threshold
    }

    /// The reserved-bytes budget set by the last collection.
    pub fn budget(&self) -> usize {
        self.budget
    }

    pub fn is_manual(&self) -> bool {
        self.manual
    }

    /// Whether every safepoint takes the slow path: under a cap (to check it)
    /// or under stress.
    #[inline]
    fn always_slow(&self) -> bool {
        #[cfg(feature = "gc-stress")]
        if self.stress {
            return true;
        }
        self.limits.max_bytes != usize::MAX
    }

    #[cfg(feature = "gc-stress")]
    fn stress_tick(&mut self) -> bool {
        if !self.stress {
            return false;
        }
        self.stress_counter += 1;
        if self.stress_counter >= self.stress_interval.max(1) {
            self.stress_counter = 0;
            true
        } else {
            false
        }
    }
}

impl Heap {
    /// Installation can root a whole realm or script at once. After the
    /// temporary roots are released, compact runtimes need not retain the
    /// staging buffers or the worklists of a GC during installation.
    pub(crate) fn finish_installation(&mut self) {
        if self.gc.room.compact_growth {
            self.roots.stack.values.shrink_to_fit();
            self.held_atoms.shrink_to_fit();
            self.gc.mark_stack.shrink_to_fit();
            self.gc.shape_stack.shrink_to_fit();
            self.gc.bytecode_stack.shrink_to_fit();
        }
    }

    /// The allocation safepoint. Collects when the trigger fires (or always
    /// under stress), and enforces the heap cap: an allocation that would cross
    /// it collects first and fails with `OutOfMemory` if that does not free
    /// enough. `keep` are values rooted for the duration of the collection.
    #[inline]
    pub(crate) fn safepoint(&mut self, need: &Need, keep: &[Value]) -> Result<(), HeapError> {
        if need.values[0].max(need.values[1]) > super::values::MAX_RANGE {
            return Err(HeapError::OutOfMemory);
        }
        let nominal = need.nominal_bytes();
        let allocated = self.gc.allocated.saturating_add(nominal);
        if allocated < self.gc.room.threshold && !self.gc.always_slow() {
            self.gc.allocated = allocated;
            return Ok(());
        }
        self.safepoint_slow(need, keep, nominal)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn safepoint_slow(
        &mut self,
        need: &Need,
        keep: &[Value],
        nominal: usize,
    ) -> Result<(), HeapError> {
        #[allow(unused_mut)]
        let mut collect = self.gc.allocated.saturating_add(nominal) >= self.gc.room.threshold;
        #[cfg(feature = "gc-stress")]
        {
            collect |= self.gc.stress_tick();
        }
        let capped = self.gc.limits.max_bytes != usize::MAX;
        let over_cap = capped && self.over_cap(need);
        if collect || over_cap {
            self.collect_keeping(keep);
            if capped && self.over_cap(need) {
                return Err(HeapError::OutOfMemory);
            }
        }
        self.gc.allocated = self.gc.allocated.saturating_add(nominal);
        Ok(())
    }

    pub(crate) fn collect_keeping(&mut self, keep: &[Value]) {
        let mark = self.roots.stack.mark();
        for &value in keep {
            self.roots.stack.push(value);
        }
        self.collect();
        self.roots.stack.truncate(mark);
    }

    pub(super) fn over_cap(&self, need: &Need) -> bool {
        self.bytes()
            .saturating_add(self.flattening_reserve())
            .saturating_add(self.growth_bytes(need))
            .saturating_add(need.extra)
            > self.gc.limits.max_bytes
    }

    /// Bytes the arenas and the value heap grow by to satisfy `need`.
    pub(crate) fn growth_bytes(&self, need: &Need) -> usize {
        let room = &self.gc.room;
        let records = self.objects.growth_for(need.objects, room)
            + self.shapes.growth_for(need.shapes, room)
            + self.strings.growth_for(need.strings, room)
            + self.symbols.growth_for(need.symbols, room)
            + self.bigints.growth_for(need.bigints, room)
            + self.cells.growth_for(need.cells, room)
            + self.payloads.functions.growth_for(need.functions, room)
            + self.payloads.bytecode.growth_for(need.bytecodes, room)
            + self.payloads.internals.growth_for(need.internals, room);
        records.saturating_add(self.values.growth_for(need, room))
    }

    /// A full collection.
    pub fn collect(&mut self) {
        let start = crate::clock::Stopwatch::start(self.gc.clock);
        let before = self.used_bytes();
        self.mark_from_roots();
        self.process_weak();
        self.prune_caches();
        let freed = self.sweep();
        let live = self.used_bytes();
        self.set_budget(live);
        let gc = &mut self.gc;
        let pause = start.elapsed();
        let stats = &mut gc.stats;
        stats.collections += 1;
        stats.total_pause += pause;
        stats.max_pause = stats.max_pause.max(pause);
        stats.freed_records += freed as u64;
        stats.freed_bytes += before.saturating_sub(live) as u64;
        stats.live_bytes = live;
        if gc.record_pauses {
            gc.pauses.push(pause);
        }
        #[cfg(feature = "gc-stress")]
        self.verify();
    }

    /// Turns the growth trigger off (`manual`) or back on, with the budget
    /// of the live bytes the last collection left.
    pub fn set_gc_manual(&mut self, manual: bool) {
        self.gc.manual = manual;
        let allocated = self.gc.allocated;
        self.set_budget(self.gc.stats.live_bytes);
        self.gc.allocated = allocated;
    }

    /// The budget and the trigger after a collection that left `live` bytes.
    /// The threshold is what can be allocated before the bytes in use reach
    /// the budget; while the free space matches the requests, that is also
    /// when reserved memory reaches it. A growth step past the budget
    /// collects early.
    fn set_budget(&mut self, live: usize) {
        let mut reserved = self.bytes();
        if reserved > self.gc.limits.max_bytes {
            // A sweep can grow the temporary bitmap even with every slot live.
            self.values.release_sweep_storage();
            reserved = self.bytes();
        }
        // A long-lived backing store cannot supply slots for new objects.
        // Charge it to the cap and budget once. Applying the growth factor
        // to it would also give unrelated allocations more room before GC.
        // Switching from manual GC can supply an older live count.
        let buffers = self.payloads.buffer_bytes.min(live);
        let gc = &mut self.gc;
        gc.allocated = 0;
        let step = budget_step(reserved - buffers);
        let mut budget = gc
            .min_heap
            .max(((live - buffers) as f64 * (1.0 + gc.growth_factor)) as usize)
            .saturating_add(buffers);
        // The cap clamps the room for growth steps, not the threshold: a live
        // set within a step of the cap would otherwise collect at every
        // safepoint, where the cap check already collects when it must.
        let threshold = budget - live.min(budget);
        if gc.limits.max_bytes != usize::MAX {
            budget = budget.min(gc.limits.max_bytes.saturating_sub(step));
        }
        // Free space of the wrong shape, or a live set that grew: the heap
        // takes one more step before the next collection.
        gc.budget = budget
            .max(reserved.saturating_add(step))
            .min(gc.limits.max_bytes);
        gc.room.reset_budget(if gc.manual {
            Room::unbounded()
        } else {
            Room::new(gc.budget.saturating_sub(reserved), threshold)
        });
    }

    fn clear_marks(&mut self) {
        self.objects.clear_marks();
        self.shapes.clear_marks();
        self.strings.clear_marks();
        self.symbols.clear_marks();
        self.bigints.clear_marks();
        self.cells.clear_marks();
        self.payloads.functions.clear_marks();
        self.payloads.bytecode.clear_marks();
        self.payloads.internals.clear_marks();
        self.code.clear_marks();
        self.regexps.clear_marks();
    }

    /// Marks everything reachable from the root set. A reference to a freed
    /// record panics here in debug and `gc-stress` builds.
    fn mark_from_roots(&mut self) {
        self.trace::<true>();
        // Keeping the first of several pending edges changes LIFO order.
        // If two registries will enqueue cleanup jobs, recover their exact
        // previous order by marking on pop. Neither pass clears weak edges
        // or queues jobs. Those actions happen once in process_weak.
        let mut cleanup = self.gc.weak.iter().filter(|&&payload| {
            let record = self.payloads.internals.get(payload);
            record.tag == InternalTag::FinalizationRegistry
                && record.slots[1..]
                    .chunks(3)
                    .any(|cell| !cell[0].is_empty() && !self.value_marked(cell[0]))
        });
        if cleanup.nth(1).is_some() {
            self.trace::<false>();
        }
    }

    fn trace<const DEDUP: bool>(&mut self) {
        self.clear_marks();
        // verify() also marks, without consuming the weak work list. Only
        // weak objects reached by this traversal may contribute ephemerons.
        self.gc.weak.clear();
        debug_assert!(self.gc.mark_stack.is_empty());
        debug_assert!(self.gc.ephemerons.is_empty());
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, self.roots.stack.values());
        for value in self.roots.handles.values() {
            self.gc.enqueue::<DEDUP, false>(&mut self.objects, value);
        }
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, &self.roots.fixed);
        let mut job_roots = Vec::new();
        for job in &self.jobs {
            job.trace(&mut job_roots);
            self.gc
                .enqueue_slice::<DEDUP, false>(&mut self.objects, &job_roots);
            job_roots.clear();
        }
        // Registers above `top` belong to returned frames and may name freed
        // records; a call clears its window before it can be marked again.
        let top = self.vm.top as usize;
        self.vm.stale_from = self.vm.stale_from.min(self.vm.top);
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, &self.vm.registers[..top]);
        for frame in &self.vm.frames {
            self.gc
                .enqueue::<DEDUP, false>(&mut self.objects, Value::object(frame.function));
        }
        for index in 0..self.pinned_prefix {
            self.strings.mark(index);
        }
        for &id in self.pinned_atoms.iter().chain(&self.held_atoms) {
            self.strings.mark(id.0);
        }
        // Units published but not yet instantiated.
        for position in 0..self.code.pinned().len() {
            let index = self.code.pinned()[position];
            let id = crate::bytecode::CodeUnitId(index | crate::bytecode::DYNAMIC);
            if let Some(unit) = self.code.mark(id) {
                self.gc
                    .mark_stack
                    .extend(unit.atoms().iter().map(|&atom| Value::string(atom)));
            }
        }
        let mut shapes = mem::take(&mut self.gc.shape_stack);
        shapes.extend(self.closure_shapes.iter().flatten());
        shapes.extend(self.pending_closure_shapes.iter().flatten());
        shapes.extend(self.arguments_shapes.iter().flatten());
        self.mark_shapes::<DEDUP>(&mut shapes);
        self.gc.shape_stack = shapes;
        self.cells.mark(STATIC_CELL.0);
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, &self.kept);
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, &self.rejections);
        self.gc
            .enqueue_slice::<DEDUP, false>(&mut self.objects, &self.modules);
        if DEDUP {
            self.drain::<true, false>();
        } else {
            self.drain::<false, true>();
        }
        // Scan each reached weak map once. A live key admits its value
        // immediately. Otherwise the first mark of the key releases all
        // waiting values, even during this same pass over the tables.
        // Draining the stack may discover more maps for the next pass.
        let mut scanned = 0;
        loop {
            for position in scanned..self.gc.weak.len() {
                let internal = self.payloads.internals.get(self.gc.weak[position]);
                if internal.tag != InternalTag::WeakMap {
                    continue;
                }
                for entry in internal.slots.chunks(2) {
                    if entry[0].is_empty() || self.value_marked(entry[1]) {
                        continue;
                    }
                    if self.value_marked(entry[0]) {
                        self.gc.enqueue::<DEDUP, true>(&mut self.objects, entry[1]);
                    } else {
                        self.gc
                            .ephemerons
                            .entry(entry[0])
                            .or_default()
                            .push(entry[1]);
                    }
                }
            }
            scanned = self.gc.weak.len();
            if self.gc.mark_stack.is_empty() {
                break;
            }
            self.drain::<DEDUP, true>();
        }
        self.gc.ephemerons.clear();
        // Cells owned by live prototypes; the table itself is weak.
        for (object, info) in &self.prototypes {
            if self.objects.is_marked(object.0)
                && let Some(cell) = info.cell
            {
                self.cells.mark(cell.0);
            }
        }
    }

    /// With deduplication a mark records discovery. Each queued object
    /// must be scanned, regardless of its mark bit.
    fn drain<const DEDUP: bool, const EPHEMERONS: bool>(&mut self) {
        let mut shapes = mem::take(&mut self.gc.shape_stack);
        while let Some(value) = self.gc.mark_stack.pop() {
            match value.kind() {
                Kind::Object => {
                    let index = value.as_object().unwrap().0;
                    if !DEDUP {
                        if !self.objects.mark(index) {
                            continue;
                        }
                        if !self.gc.ephemerons.is_empty() {
                            self.gc.wake::<false>(&mut self.objects, value);
                        }
                    }
                    debug_assert!(self.objects.is_marked(index));
                    let header = *self.objects.get(index);
                    // Most objects share a shape already marked.
                    if !self.shapes.is_marked(header.shape.0) {
                        shapes.push(header.shape);
                        self.mark_shapes::<DEDUP>(&mut shapes);
                    }
                    self.gc.enqueue_slice::<DEDUP, EPHEMERONS>(
                        &mut self.objects,
                        self.values.slice(header.slots()),
                    );
                    self.gc.enqueue_slice::<DEDUP, EPHEMERONS>(
                        &mut self.objects,
                        self.values.slice(header.elements()),
                    );
                    match header.kind {
                        ObjectKind::Scope | ObjectKind::Arguments if header.payload != NONE => {
                            self.gc.enqueue::<DEDUP, EPHEMERONS>(
                                &mut self.objects,
                                Value::object(crate::ObjectId(header.payload)),
                            );
                        }
                        kind if kind.has_internal() => {
                            if self.payloads.internals.mark(header.payload) {
                                let internal = self.payloads.internals.get(header.payload);
                                match internal.tag {
                                    // Ephemerons and weak targets.
                                    InternalTag::WeakMap
                                    | InternalTag::WeakSet
                                    | InternalTag::WeakRef => {
                                        self.gc.weak.push(header.payload);
                                    }
                                    InternalTag::FinalizationRegistry => {
                                        // The callback and each cell's held
                                        // value are strong.
                                        self.gc.enqueue::<DEDUP, EPHEMERONS>(
                                            &mut self.objects,
                                            internal.slots[0],
                                        );
                                        for cell in internal.slots[1..].chunks(3) {
                                            self.gc.enqueue::<DEDUP, EPHEMERONS>(
                                                &mut self.objects,
                                                cell[1],
                                            );
                                        }
                                        self.gc.weak.push(header.payload);
                                    }
                                    _ => self.gc.enqueue_slice::<DEDUP, EPHEMERONS>(
                                        &mut self.objects,
                                        &internal.slots,
                                    ),
                                }
                                // A module namespace's export keys.
                                if let super::object::InternalData::Exports(keys) = &internal.data {
                                    self.gc
                                        .mark_stack
                                        .extend(keys.iter().filter_map(|key| key.heap_value()));
                                }
                            }
                        }
                        ObjectKind::Function => {
                            if self.payloads.functions.mark(header.payload) {
                                let record = *self.payloads.functions.get(header.payload);
                                for link in [record.scope, record.home_object, record.fields] {
                                    if link != NONE {
                                        self.gc.enqueue::<DEDUP, EPHEMERONS>(
                                            &mut self.objects,
                                            Value::object(crate::ObjectId(link)),
                                        );
                                    }
                                }
                                if record.bytecode != NONE {
                                    self.mark_bytecode::<DEDUP>(record.bytecode);
                                }
                            }
                        }
                        ObjectKind::RegExp if header.payload != NONE => {
                            if let Some(record) = self.regexps.mark(header.payload) {
                                self.gc.mark_stack.push(Value::string(record.source));
                                self.gc.mark_stack.push(Value::string(record.flags));
                            }
                        }
                        _ => {}
                    }
                }
                Kind::String => {
                    let index = value.as_string().unwrap().0;
                    if self.strings.mark(index)
                        && !self.ropes.is_empty()
                        && self.strings.get(index).flat().is_none()
                        && let Some(&(left, right)) = self.ropes.get(&index)
                    {
                        if self.gc.limits.max_bytes == usize::MAX {
                            self.gc.mark_stack.push(Value::string(left));
                            self.gc.mark_stack.push(Value::string(right));
                        } else {
                            // Consume this reachable string's reservation.
                            // Prefixes reachable only through it can die now.
                            self.string(crate::value::StringId(index));
                        }
                    }
                }
                Kind::Symbol => {
                    let index = value.as_symbol().unwrap().0;
                    if self.symbols.mark(index) {
                        if EPHEMERONS && !self.gc.ephemerons.is_empty() {
                            self.gc.wake::<DEDUP>(&mut self.objects, value);
                        }
                        // The description may be a rope whose halves only
                        // it keeps alive.
                        let description = self.symbols.get(index).description;
                        if description != NONE {
                            self.gc
                                .mark_stack
                                .push(Value::string(crate::value::StringId(description)));
                        }
                    }
                }
                Kind::BigInt => {
                    self.bigints.mark(value.as_bigint().unwrap().0);
                }
                _ => {}
            }
        }
        self.gc.shape_stack = shapes;
    }

    /// Marks a bytecode record and the records of its children; pushes their
    /// constants.
    fn mark_bytecode<const DEDUP: bool>(&mut self, root: u32) {
        let mut pending = mem::take(&mut self.gc.bytecode_stack);
        pending.push(root);
        while let Some(index) = pending.pop() {
            if !self.payloads.bytecode.mark(index) {
                continue;
            }
            let record = *self.payloads.bytecode.get(index);
            let unit = crate::bytecode::CodeUnitId(record.unit);
            if unit.is_dynamic()
                && let Some(unit) = self.code.mark(unit)
            {
                self.gc
                    .mark_stack
                    .extend(unit.atoms().iter().map(|&atom| Value::string(atom)));
            }
            self.gc.enqueue_slice::<DEDUP, true>(
                &mut self.objects,
                self.values.slice(record.constants),
            );
            let children = &self.values.slice(record.children)[..record.child_count as usize];
            pending.extend(
                children
                    .iter()
                    .map(|child| child.as_int32().expect("child link") as u32),
            );
        }
        self.gc.bytecode_stack = pending;
    }

    /// Marks shapes and their parent chains; pushes the keys and prototypes
    /// they hold.
    fn mark_shapes<const DEDUP: bool>(&mut self, shapes: &mut Vec<ShapeId>) {
        while let Some(mut id) = shapes.pop() {
            loop {
                if !self.shapes.mark(id.0) {
                    break;
                }
                let shape = self.shapes.get(id.0);
                if shape.count > 0
                    && let Some(key) = shape.key.heap_value()
                {
                    self.gc.mark_stack.push(key);
                }
                if let Some(prototype) = shape.prototype {
                    self.gc
                        .enqueue::<DEDUP, true>(&mut self.objects, Value::object(prototype));
                }
                if shape.validity.0 != NONE {
                    self.cells.mark(shape.validity.0);
                }
                if let Some(dictionary) = &shape.dictionary {
                    self.gc.mark_stack.extend(
                        dictionary
                            .entries()
                            .filter_map(|entry| entry.key.heap_value()),
                    );
                }
                match shape.parent {
                    Some(parent) => id = parent,
                    None => break,
                }
            }
        }
    }

    /// The weak-table hook, run after marking: shape roots, transitions and
    /// prototype infos drop entries whose target died.
    /// Whether `value` survives this collection (a primitive always does).
    fn value_marked(&self, value: Value) -> bool {
        match value.kind() {
            Kind::Object => self.objects.is_marked(value.as_object().unwrap().0),
            Kind::Symbol => self.symbols.is_marked(value.as_symbol().unwrap().0),
            Kind::String => self.strings.is_marked(value.as_string().unwrap().0),
            Kind::BigInt => self.bigints.is_marked(value.as_bigint().unwrap().0),
            _ => true,
        }
    }

    /// Clears the weak references to records about to be swept: dead keys
    /// leave weak collections, dead targets leave `WeakRef`s, and a dead
    /// registry target queues its cleanup job.
    fn clear_weak(&mut self) {
        let weak = mem::take(&mut self.gc.weak);
        for &payload in &weak {
            let tag = self.payloads.internals.get(payload).tag;
            match tag {
                InternalTag::WeakMap | InternalTag::WeakSet => {
                    let width = if tag == InternalTag::WeakMap { 2 } else { 1 };
                    let entries = self.payloads.internals.get(payload).slots.len() / width;
                    for entry in 0..entries {
                        let key = self.payloads.internals.get(payload).slots[entry * width];
                        if !key.is_empty() && !self.value_marked(key) {
                            super::table::tombstone(
                                self.payloads.internals.get_mut(payload),
                                entry,
                            );
                        }
                    }
                }
                InternalTag::WeakRef => {
                    let target = self.payloads.internals.get(payload).slots[0];
                    if !self.value_marked(target) {
                        self.payloads.internals.get_mut(payload).slots[0] = Value::UNDEFINED;
                    }
                }
                InternalTag::FinalizationRegistry => {
                    let internal = self.payloads.internals.get(payload);
                    let callback = internal.slots[0];
                    let mut jobs = Vec::new();
                    let mut dead_targets = Vec::new();
                    let mut dead_tokens = Vec::new();
                    for (index, cell) in internal.slots[1..].chunks(3).enumerate() {
                        if cell[0].is_empty() {
                            continue;
                        }
                        if !self.value_marked(cell[0]) {
                            dead_targets.push(index);
                            jobs.push(crate::vm::jobs::Job::Call {
                                function: callback,
                                this: Value::UNDEFINED,
                                args: vec![cell[1]],
                            });
                        } else if !cell[2].is_empty() && !self.value_marked(cell[2]) {
                            dead_tokens.push(index);
                        }
                    }
                    let internal = self.payloads.internals.get_mut(payload);
                    for index in dead_targets {
                        for slot in &mut internal.slots[1 + index * 3..4 + index * 3] {
                            *slot = Value::EMPTY;
                        }
                    }
                    for index in dead_tokens {
                        internal.slots[3 + index * 3] = Value::EMPTY;
                    }
                    self.jobs.extend(jobs);
                }
                _ => {}
            }
        }
        self.gc.weak = weak;
        self.gc.weak.clear();
    }

    fn process_weak(&mut self) {
        self.clear_weak();
        // A rope's halves are dropped once it dies or flattens.
        let strings = &self.strings;
        self.ropes
            .retain(|&index, _| strings.is_marked(index) && strings.get(index).flat().is_none());
        let objects = &self.objects;
        self.holey.retain(|&index, ()| objects.is_marked(index));
        if let Some((error, _)) = &self.vm.unpositioned
            && !objects.is_marked(error.0)
        {
            self.vm.unpositioned = None;
        }
        self.prototypes.retain(|object, info| {
            if !objects.is_marked(object.0) {
                self.dependent_bytes -= info.dependents.capacity() * size_of::<crate::ObjectId>();
                return false;
            }
            info.dependents
                .retain(|dependent| objects.is_marked(dependent.0));
            true
        });
        self.last_root = None;
        let shapes = &mut self.shapes;
        self.shape_roots
            .retain(|_, shape| shapes.is_marked(shape.0));
        // The mark bitmap still covers every reachable shape. Walk it
        // directly so pruning needs no temporary copy of the live indices.
        for index in 0..shapes.slot_count() as u32 {
            if !shapes.is_marked(index) || shapes.get(index).transitions.is_empty() {
                continue;
            }
            let mut transitions = mem::take(&mut shapes.get_mut(index).transitions);
            let before = transitions.owned_bytes();
            transitions.retain(|child| shapes.is_marked(child.0));
            shapes.adjust_extra(before, transitions.owned_bytes());
            shapes.get_mut(index).transitions = transitions;
        }
    }

    /// Clears the cache entries that name a record about to be swept, before
    /// its index can be recycled.
    fn prune_caches(&mut self) {
        let (objects, shapes, cells, strings) =
            (&self.objects, &self.shapes, &self.cells, &self.strings);
        self.ics.prune(|record| match record {
            Record::Shape(index) => shapes.is_marked(index),
            Record::Object(index) => objects.is_marked(index),
            Record::Cell(index) => cells.is_marked(index),
            Record::Atom(index) => strings.is_marked(index),
        });
    }

    fn sweep(&mut self) -> usize {
        let room = &self.gc.room;
        let values = &mut self.values;
        values.begin_sweep();
        let mut freed = self.objects.sweep_in(room, |_, header| {
            values.release(header.slots());
            values.release(header.elements());
        });
        freed += self.payloads.bytecode.sweep_in(room, |_, bytecode| {
            values.release(bytecode.constants);
            values.release(bytecode.children);
        });
        values.finish_sweep_in(room);
        freed += self.payloads.functions.sweep_in(room, |_, _| {});
        let buffers = &mut self.payloads.buffer_bytes;
        freed += self
            .payloads
            .internals
            .sweep_in(room, |_, record| *buffers -= record.data.buffer_bytes());
        freed += self.shapes.sweep_in(room, |_, _| {});
        let ics = &mut self.ics;
        self.code.sweep(room, |id, unit| ics.release(id, unit));
        self.regexps.sweep(room);
        let (rope_bytes, atoms) = (&self.rope_bytes, &mut self.atoms);
        freed += self.strings.sweep_in(room, |index, record| {
            // Flat strings only contribute their owned bytes to the arena.
            if record.born_rope {
                rope_bytes.set(rope_bytes.get() - record.flattened_rope_bytes());
                self.deferred_ropes
                    .set(self.deferred_ropes.get() - record.deferred_bytes());
            }
            if record.is_atom {
                atoms.remove(record.repr().content_hash(), crate::value::StringId(index));
            }
        });
        freed += self.symbols.sweep_in(room, |_, _| {});
        freed += self.bigints.sweep_in(room, |_, _| {});
        freed += self.cells.sweep_in(room, |_, _| {});
        freed
    }

    /// Post-collection verification: every live record is reachable and every
    /// reachable record is live; no free slot is marked and every arena's free
    /// count agrees with its bitmap; every value-heap slot has exactly one
    /// owner, a live range or the free space; and no live record, side table
    /// or root names a freed record (`verify.rs`, which reads the edges
    /// without the marking code).
    pub fn verify(&mut self) {
        self.mark_from_roots();
        fn check<T: super::arena::Record>(name: &str, arena: &super::arena::Arena<T>) {
            if let Some(index) = arena.marks_equal_live() {
                panic!(
                    "gc verify: {name} {index} is {}",
                    if arena.is_live(index) {
                        "live but unreachable"
                    } else {
                        "reachable but freed"
                    }
                );
            }
            for index in arena.free_indices() {
                assert!(
                    !arena.is_marked(index),
                    "gc verify: free {name} {index} is marked"
                );
            }
            assert!(
                arena.free_count_matches(),
                "gc verify: {name}'s free count or cursor disagrees with its bitmap"
            );
        }
        check("object", &self.objects);
        check("shape", &self.shapes);
        check("string", &self.strings);
        check("symbol", &self.symbols);
        check("bigint", &self.bigints);
        check("cell", &self.cells);
        check("function", &self.payloads.functions);
        check("bytecode", &self.payloads.bytecode);
        check("internal", &self.payloads.internals);
        self.code.verify();
        self.regexps.verify();
        self.ics.verify_free();
        for index in self.payloads.bytecode.live_indices() {
            let unit = crate::bytecode::CodeUnitId(self.payloads.bytecode.get(index).unit);
            assert!(
                !unit.is_dynamic() || self.code.lookup(unit).is_some(),
                "gc verify: bytecode {index} names a freed dynamic unit"
            );
        }

        let mut owner = vec![false; self.values.total_slots()];
        let mut claim = |range: super::values::Range, what: &str| {
            for slot in range.start..range.start + range.len {
                assert!(
                    !owner[slot as usize],
                    "gc verify: value slot {slot} has two owners ({what})"
                );
                owner[slot as usize] = true;
            }
        };
        for index in self.objects.live_indices() {
            let header = self.objects.get(index);
            claim(header.slots(), "object slots");
            claim(header.elements(), "object elements");
        }
        for index in self.payloads.bytecode.live_indices() {
            let record = self.payloads.bytecode.get(index);
            claim(record.constants, "bytecode constants");
            claim(record.children, "bytecode children");
        }
        for block in self.values.free_blocks() {
            claim(block, "free block");
        }
        for (start, end) in self.values.free_runs() {
            claim(
                super::values::Range {
                    start,
                    len: end - start,
                },
                "free run",
            );
        }
        // After a collection's rebuild every slot is owned or free.
        if let Some(slot) = owner.iter().position(|&owned| !owned) {
            panic!("gc verify: value slot {slot} is neither owned nor free");
        }

        // Every filled cache entry names live records.
        for record in self.ics.named_records() {
            let live = match record {
                Record::Shape(index) => self.shapes.is_live(index),
                Record::Object(index) => self.objects.is_live(index),
                Record::Cell(index) => self.cells.is_live(index),
                Record::Atom(index) => self.strings.is_live(index),
            };
            assert!(live, "gc verify: a cache entry names freed {record:?}");
        }
        self.verify_edges();
        self.clear_marks();
    }
}
