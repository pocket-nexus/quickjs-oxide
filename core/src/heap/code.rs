//! Code units compiled at run time: `eval`, the `Function` constructors and
//! `$262.evalScript` publish into the heap, which frees a unit once no
//! bytecode record names it.
//!
//! A unit is reached through the `unit` index of its bytecode records, so a
//! collection marks it while marking them: a live function, a running frame
//! (through its function), a suspended generator and a pending job all reach
//! one. A unit published but not yet instantiated has no record; it is
//! pinned until its compilation ends. The loop holds a running unit through
//! an [`Rc`], so freeing a slot never invalidates the code it is executing;
//! by the time a slot is swept no frame names it and its count is one.
//!
//! A live unit marks its atoms ([`CodeUnit::atoms`]); a freed one returns its
//! cache entries to the [`IcStore`](crate::vm::ic::IcStore) and its bytes to
//! the heap's account.
//!
//! Units compiled from the same script may share one immutable [`SharedSource`].
//! Its allocation is charged once in [`DynamicUnits::shared_sources`] while at
//! least one live dynamic unit references it, and released when its last user
//! is swept or when surviving small closures detach into compact copies during
//! sweep.

use alloc::rc::Rc;
use alloc::vec::Vec;

use crate::bytecode::{
    CodeUnit, CodeUnitId, DYNAMIC, FunctionSource, SHARED_SOURCE_OVERHEAD, SharedSource,
};

use super::HeapError;
use super::arena::{Arena, Record};
use super::gc::Room;
use super::growth::{Growth, MapGrowth, shared_storage};
use super::hash::FxHashMap;

// CodeUnit::bytes already counts the unit itself. Its reference counts
// live in the same allocation and remain until the last reference dies.
const COUNTERS: usize = shared_storage::<CodeUnit>() - size_of::<CodeUnit>();

/// Minimum bytes a sweep-time detachment or trim must reclaim before copying
/// surviving dynamic function source slices out of a larger [`SharedSource`].
const DETACH_MIN_SAVED_BYTES: usize = 256;

/// Whether `Rc::get_mut` is guaranteed to succeed without affecting any
/// external strong or weak handles.
#[inline]
fn is_uniquely_mutable(unit: &Rc<CodeUnit>) -> bool {
    Rc::strong_count(unit) == 1 && Rc::weak_count(unit) == 0
}

impl Record for Option<Rc<CodeUnit>> {
    fn vacant() -> Self {
        None
    }

    fn extra_bytes(&self) -> usize {
        self.as_ref().map_or(0, |unit| unit.bytes())
    }
}

struct SharedSourceEntry {
    /// `shared.allocation_bytes()`, charged once while `users > 0`.
    bytes: usize,
    /// Live dynamic units currently referencing this shared source.
    users: u32,
    /// At least one user was swept (or a previous detachment was deferred
    /// while a surviving unit was on the stack), so sweep should check
    /// whether the surviving slice(s) should detach or trim.
    check_detach: bool,
}

pub(crate) struct PublishPlan {
    pub(crate) bytes: usize,
    map_growth: Option<MapGrowth<usize, SharedSourceEntry>>,
}

#[derive(Default)]
pub struct DynamicUnits {
    /// By slot, the index of a dynamic [`CodeUnitId`] without its tag.
    slots: Arena<Option<Rc<CodeUnit>>>,
    /// Published units not yet instantiated, a stack the compilations
    /// truncate when they end.
    pinned: Vec<u32>,
    /// Live shared source buffers referenced by dynamic units, keyed by
    /// [`SharedSource::id`].
    shared_sources: FxHashMap<usize, SharedSourceEntry>,
    /// Sum of `entry.bytes` across `shared_sources`.
    shared_source_bytes: usize,
    #[cfg(test)]
    shared_source_rebuilds: usize,
    #[cfg(test)]
    shared_source_reinserts: usize,
    #[cfg(test)]
    shared_source_scratch_allocs: usize,
}

impl DynamicUnits {
    pub(crate) fn plan_publish(
        &self,
        shared: Option<&SharedSource>,
        room: &Room,
    ) -> Result<PublishPlan, HeapError> {
        if self.slots.slot_count() >= DYNAMIC as usize {
            return Err(HeapError::OutOfMemory);
        }
        let pins = Growth::for_len(&self.pinned, self.pinned.len() + 1);
        let mut bytes = self.slots.growth_for(1, room) + pins.bytes + COUNTERS;
        let map_growth = match shared {
            Some(source) if !self.shared_sources.contains_key(&source.id()) => {
                let growth = MapGrowth::for_insert(&self.shared_sources)?;
                bytes = bytes
                    .saturating_add(source.allocation_bytes())
                    .saturating_add(growth.bytes);
                Some(growth)
            }
            _ => None,
        };
        Ok(PublishPlan { bytes, map_growth })
    }

    pub(crate) fn apply_plan(&mut self, plan: PublishPlan, room: &mut Room) {
        if let Some(growth) = plan.map_growth {
            let added = growth.bytes;
            growth.apply(&mut self.shared_sources);
            if added != 0 {
                room.take(added);
            }
        }
    }

    pub(crate) fn reserve_pin(&mut self) -> Result<(), HeapError> {
        Growth::for_len(&self.pinned, self.pinned.len() + 1).reserve(&mut self.pinned)
    }

    /// Stores and pins an admitted unit, returning its id and the newly charged
    /// bytes (counting a shared source buffer only on its first dynamic user).
    pub(crate) fn publish(&mut self, unit: CodeUnit, room: &mut Room) -> (CodeUnitId, usize) {
        let mut charged = unit.bytes();
        if let Some(shared) = unit.shared_source() {
            let id = shared.id();
            if let Some(entry) = self.shared_sources.get_mut(&id) {
                entry.users += 1;
            } else {
                let bytes = shared.allocation_bytes();
                self.shared_sources.insert(
                    id,
                    SharedSourceEntry {
                        bytes,
                        users: 1,
                        check_detach: false,
                    },
                );
                self.shared_source_bytes += bytes;
                charged = charged.saturating_add(bytes);
            }
        }
        let index = self.slots.alloc(Some(Rc::new(unit)), room);
        self.pinned.push(index);
        (CodeUnitId(index | DYNAMIC), charged)
    }

    /// The live unit `id`.
    #[inline]
    #[track_caller]
    pub fn get(&self, id: CodeUnitId) -> Rc<CodeUnit> {
        Rc::clone(self.slot(id).expect("a live dynamic unit"))
    }

    /// The unit `id`, if it is live.
    pub fn lookup(&self, id: CodeUnitId) -> Option<&CodeUnit> {
        self.slot(id).map(|unit| &**unit)
    }

    #[inline]
    fn slot(&self, id: CodeUnitId) -> Option<&Rc<CodeUnit>> {
        debug_assert!(id.is_dynamic());
        let index = id.0 & !DYNAMIC;
        if !self.slots.is_live(index) {
            return None;
        }
        self.slots.get(index).as_ref()
    }

    /// The live units with their ids, by slot.
    pub fn units(&self) -> impl Iterator<Item = (CodeUnitId, &CodeUnit)> {
        self.slots.live_indices().map(|index| {
            let id = CodeUnitId(index | DYNAMIC);
            (id, self.slots.get(index).as_deref().expect("a live unit"))
        })
    }

    /// Live units.
    pub fn len(&self) -> usize {
        self.slots.live_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes the live units hold, including each shared source buffer once.
    pub fn live_bytes(&self) -> usize {
        self.slots.extra_bytes() + self.shared_source_bytes
    }

    pub(super) fn reserved_bytes(&self) -> usize {
        self.slots.bytes()
            + self.pinned.capacity() * size_of::<u32>()
            + self.len() * COUNTERS
            + self.shared_source_bytes
            + self.shared_sources.allocation_size()
    }

    pub(super) fn used_bytes(&self) -> usize {
        self.slots.used_bytes() + self.len() * COUNTERS + self.shared_source_bytes
    }

    /// The position a compilation's pins start at.
    pub(crate) fn pin_mark(&self) -> usize {
        self.pinned.len()
    }

    /// Unpins the units published since `mark`: instantiated, they are
    /// reached through their records; abandoned, the next collection frees
    /// them.
    pub(crate) fn unpin(&mut self, mark: usize) {
        self.pinned.truncate(mark);
    }

    pub(crate) fn pinned(&self) -> &[u32] {
        &self.pinned
    }

    pub(crate) fn clear_marks(&mut self) {
        self.slots.clear_marks();
    }

    /// Marks unit `id` and returns it on the first visit.
    #[inline]
    pub(crate) fn mark(&mut self, id: CodeUnitId) -> Option<&CodeUnit> {
        let index = id.0 & !DYNAMIC;
        if !self.slots.mark(index) {
            return None;
        }
        self.slots.get(index).as_deref()
    }

    pub(crate) fn sweep(&mut self, room: &Room, mut dead: impl FnMut(CodeUnitId, &CodeUnit)) {
        let mut check_any = false;
        self.slots.sweep_in(room, |index, unit| {
            let unit = unit.expect("a live dynamic unit");
            debug_assert_eq!(
                Rc::strong_count(&unit),
                1,
                "a swept dynamic unit is still running"
            );
            if let Some(shared) = unit.shared_source() {
                let id = shared.id();
                if let Some(entry) = self.shared_sources.get_mut(&id) {
                    debug_assert!(entry.users > 0);
                    entry.users -= 1;
                    if entry.users == 0 {
                        let bytes = entry.bytes;
                        self.shared_sources.remove(&id);
                        self.shared_source_bytes -= bytes;
                    } else {
                        entry.check_detach = true;
                        check_any = true;
                    }
                }
            }
            dead(CodeUnitId(index | DYNAMIC), &unit);
        });
        if !check_any {
            check_any = self.shared_sources.values().any(|entry| entry.check_detach);
        }
        if check_any {
            self.compact_shared_sources();
        }
        if self.shared_sources.is_empty() && self.shared_sources.capacity() > 0 {
            self.shared_sources = FxHashMap::default();
        }
    }

    /// Detaches or trims surviving dynamic units that still pin a much larger
    /// [`SharedSource`] after sibling units were swept.
    fn compact_shared_sources(&mut self) {
        struct Candidate {
            old_bytes: usize,
            min_start: u32,
            max_end: u32,
            total_slice_bytes: usize,
            all_mutable: bool,
            slots: Vec<u32>,
        }

        let mut candidates: FxHashMap<usize, Candidate> = FxHashMap::default();
        for (&id, entry) in &self.shared_sources {
            if entry.check_detach {
                candidates.insert(
                    id,
                    Candidate {
                        old_bytes: entry.bytes,
                        min_start: u32::MAX,
                        max_end: 0,
                        total_slice_bytes: 0,
                        all_mutable: true,
                        slots: Vec::new(),
                    },
                );
            }
        }
        if candidates.is_empty() {
            return;
        }

        for index in self.slots.live_indices() {
            let slot_rc = self.slots.get(index).as_ref().expect("a live dynamic unit");
            let Some(source) = slot_rc.source_entry() else {
                continue;
            };
            let Some(shared) = source.shared_source() else {
                continue;
            };
            let Some(cand) = candidates.get_mut(&shared.id()) else {
                continue;
            };
            let (start, end) = source.shared_range().expect("shared source range");
            cand.min_start = cand.min_start.min(start);
            cand.max_end = cand.max_end.max(end);
            cand.total_slice_bytes = cand
                .total_slice_bytes
                .saturating_add((end - start) as usize);
            cand.all_mutable &= is_uniquely_mutable(slot_rc);
            cand.slots.push(index);
        }

        let before_alloc = self.shared_sources.allocation_size();
        let mut pending_inserts: Vec<(usize, SharedSourceEntry)> = Vec::new();

        for (shared_id, cand) in candidates {
            if !cand.all_mutable
                || cand.slots.is_empty()
                || !cand.slots.iter().all(|&index| {
                    self.slots
                        .get(index)
                        .as_ref()
                        .is_some_and(is_uniquely_mutable)
                })
            {
                // Keep `check_detach = true` so a later sweep retries once any
                // external strong or weak `Rc<CodeUnit>` handle is dropped.
                continue;
            }
            let span = (cand.max_end - cand.min_start) as usize;
            let owned_cost = cand.total_slice_bytes;
            let shrunk_shared_cost = span.saturating_add(SHARED_SOURCE_OVERHEAD);
            let use_shrunk_shared = cand.slots.len() > 1 && shrunk_shared_cost < owned_cost;
            let best_cost = if use_shrunk_shared {
                shrunk_shared_cost
            } else {
                owned_cost
            };
            let saved = cand.old_bytes.saturating_sub(best_cost);
            if saved < DETACH_MIN_SAVED_BYTES || best_cost.saturating_mul(2) > cand.old_bytes {
                if let Some(entry) = self.shared_sources.get_mut(&shared_id) {
                    entry.check_detach = false;
                }
                continue;
            }

            if !use_shrunk_shared {
                let mut detached = Vec::new();
                if detached.try_reserve_exact(cand.slots.len()).is_err() {
                    continue;
                }
                let mut ok = true;
                for &slot_index in &cand.slots {
                    let bytes = self
                        .slots
                        .get(slot_index)
                        .as_deref()
                        .and_then(CodeUnit::source)
                        .expect("shared source bytes");
                    match FunctionSource::try_owned(bytes) {
                        Ok(owned) => detached.push(owned),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    continue;
                }
                for (slot_index, owned) in cand.slots.into_iter().zip(detached) {
                    let before = self.slots.get(slot_index).extra_bytes();
                    let unit = Rc::get_mut(
                        self.slots
                            .get_mut(slot_index)
                            .as_mut()
                            .expect("a live dynamic unit"),
                    )
                    .expect("verified uniquely mutable dynamic unit");
                    unit.metadata_mut().source = Some(owned);
                    let after = self.slots.get(slot_index).extra_bytes();
                    self.slots.adjust_extra(before, after);
                }
                self.shared_sources.remove(&shared_id);
                self.shared_source_bytes -= cand.old_bytes;
            } else {
                // Replacing one key keeps the live entry count unchanged, so a
                // full table never needs to grow. When `growth_left == 0`
                // (`capacity == len`), reserve `pending_inserts` at most once
                // per sweep to the non-increasing total entry count, defer
                // replacement entries, and rebuild the table in place once at
                // the end of the sweep.
                let needs_deferred_insert = !pending_inserts.is_empty()
                    || self.shared_sources.capacity() == self.shared_sources.len();
                if needs_deferred_insert {
                    let max_entries = pending_inserts.len() + self.shared_sources.len();
                    if pending_inserts.capacity() < max_entries {
                        if pending_inserts
                            .try_reserve_exact(max_entries - pending_inserts.len())
                            .is_err()
                        {
                            continue;
                        }
                        #[cfg(test)]
                        {
                            self.shared_source_scratch_allocs += 1;
                        }
                    }
                }
                let trimmed_shared = {
                    let first = self
                        .slots
                        .get(cand.slots[0])
                        .as_deref()
                        .and_then(CodeUnit::shared_source)
                        .expect("shared source");
                    let slice = &first.as_bytes()[cand.min_start as usize..cand.max_end as usize];
                    match SharedSource::try_from_slice(slice) {
                        Ok(shared) => shared,
                        Err(_) => continue,
                    }
                };
                let new_id = trimmed_shared.id();
                let new_bytes = trimmed_shared.allocation_bytes();
                let users = cand.slots.len() as u32;
                for slot_index in cand.slots {
                    let unit = Rc::get_mut(
                        self.slots
                            .get_mut(slot_index)
                            .as_mut()
                            .expect("a live dynamic unit"),
                    )
                    .expect("verified uniquely mutable dynamic unit");
                    let (start, end) = unit
                        .source_entry()
                        .and_then(FunctionSource::shared_range)
                        .expect("shared source range");
                    let next = trimmed_shared
                        .slice(start - cand.min_start, end - cand.min_start)
                        .expect("trimmed slice in bounds");
                    unit.metadata_mut().source = Some(next);
                }
                // Remove `shared_id` immediately after the old `SharedSource`
                // drops so a subsequent allocation reusing its address cannot
                // collide with a stale key in `shared_sources`.
                let removed = self.shared_sources.remove(&shared_id);
                debug_assert!(removed.is_some());
                let new_entry = SharedSourceEntry {
                    bytes: new_bytes,
                    users,
                    check_detach: false,
                };
                if pending_inserts.is_empty()
                    && self.shared_sources.capacity() > self.shared_sources.len()
                {
                    let prev = self.shared_sources.insert(new_id, new_entry);
                    debug_assert!(prev.is_none());
                } else {
                    pending_inserts.push((new_id, new_entry));
                }
                self.shared_source_bytes = self.shared_source_bytes - cand.old_bytes + new_bytes;
            }
        }

        if !pending_inserts.is_empty() {
            debug_assert!(
                pending_inserts.len() + self.shared_sources.len() <= pending_inserts.capacity()
            );
            // Draining unconditionally resets all control bytes (clearing
            // tombstones) and restores `growth_left` to the table's full
            // capacity without reallocating.
            pending_inserts.extend(self.shared_sources.drain());
            debug_assert!(self.shared_sources.capacity() >= pending_inserts.len());
            #[cfg(test)]
            {
                self.shared_source_rebuilds += 1;
                self.shared_source_reinserts += pending_inserts.len();
            }
            for (k, v) in pending_inserts {
                let prev = self.shared_sources.insert(k, v);
                debug_assert!(prev.is_none());
            }
        }
        debug_assert_eq!(self.shared_sources.allocation_size(), before_alloc);
    }

    pub(crate) fn verify(&self) {
        assert_eq!(
            self.slots.marks_equal_live(),
            None,
            "gc verify: dynamic unit marks"
        );
        assert!(self.slots.free_count_matches());
        let mut counts: FxHashMap<usize, (u32, usize)> = FxHashMap::default();
        for (_, unit) in self.units() {
            if let Some(shared) = unit.shared_source() {
                let entry = counts
                    .entry(shared.id())
                    .or_insert((0, shared.allocation_bytes()));
                entry.0 += 1;
                assert_eq!(
                    entry.1,
                    shared.allocation_bytes(),
                    "gc verify: shared source bytes mismatch"
                );
            }
        }
        assert_eq!(
            counts.len(),
            self.shared_sources.len(),
            "gc verify: dynamic shared source count"
        );
        let mut total = 0usize;
        for (&id, entry) in &self.shared_sources {
            assert!(entry.users > 0, "gc verify: zero-user shared source");
            let &(live_users, bytes) = counts
                .get(&id)
                .expect("gc verify: untracked live shared source");
            assert_eq!(
                entry.users, live_users,
                "gc verify: shared source user count"
            );
            assert_eq!(entry.bytes, bytes, "gc verify: shared source bytes");
            total += entry.bytes;
        }
        assert_eq!(
            total, self.shared_source_bytes,
            "gc verify: shared source byte total"
        );
    }
}

#[cfg(test)]
mod tests {
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;

    use crate::bytecode::builder::UnitLayout;
    use crate::bytecode::{
        CodeBuilder, CodeUnitId, Opcode, SHARED_SOURCE_OVERHEAD, SharedSource, UnitRef,
    };
    use crate::{HeapLimits, Runtime, Value};

    fn make_unit(shared: &SharedSource, start: u32, end: u32) -> crate::bytecode::CodeUnit {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    }

    fn run_full_table_shrink_scale(groups: usize) -> (usize, usize, usize) {
        const BACKING: u32 = 1024;
        const OUTER_START: u32 = 400;
        const OUTER_END: u32 = 800;
        const INNER_START: u32 = 450;
        const INNER_END: u32 = 750;

        let mut rt = Runtime::new(HeapLimits::default()).unwrap();
        rt.run_gc();

        let mut big_handles = Vec::with_capacity(groups);
        let mut kept_handles = Vec::with_capacity(groups * 2);
        let mut expected = Vec::with_capacity(groups);
        let mut unit_own_bytes = 0usize;

        for group in 0..groups {
            let mut raw = vec![b'0' + (group % 10) as u8; BACKING as usize];
            for (i, byte) in raw[OUTER_START as usize..OUTER_END as usize]
                .iter_mut()
                .enumerate()
            {
                *byte = b'a' + ((group + i) % 26) as u8;
            }
            let exp_outer = raw[OUTER_START as usize..OUTER_END as usize].to_vec();
            let exp_inner = raw[INNER_START as usize..INNER_END as usize].to_vec();
            let shared = SharedSource::new(raw.into_boxed_slice());
            let old_id = shared.id();

            let mut compiler = rt.transient_compiler();
            let u_big = make_unit(&shared, 0, BACKING);
            unit_own_bytes = u_big.bytes();
            let id_big = compiler.publish(u_big).unwrap();
            let id_outer = compiler
                .publish(make_unit(&shared, OUTER_START, OUTER_END))
                .unwrap();
            let id_inner = compiler
                .publish(make_unit(&shared, INNER_START, INNER_END))
                .unwrap();
            let f_big = compiler.instantiate(id_big, &[&[]]).unwrap();
            big_handles.push(compiler.hold(Value::object(f_big)));
            let f_outer = compiler.instantiate(id_outer, &[&[]]).unwrap();
            kept_handles.push(compiler.hold(Value::object(f_outer)));
            let f_inner = compiler.instantiate(id_inner, &[&[]]).unwrap();
            kept_handles.push(compiler.hold(Value::object(f_inner)));
            expected.push((old_id, id_outer, exp_outer, id_inner, exp_inner));
        }

        rt.run_gc();
        rt.heap_mut().verify();
        assert_eq!(rt.heap.code.shared_sources.len(), groups);
        assert_eq!(
            rt.heap.code.shared_sources.capacity(),
            groups,
            "table must start at exact usable capacity ({groups})"
        );
        let before_alloc = rt.heap.code.shared_sources.allocation_size();
        let before_reserved = rt.heap().bytes();
        let before_rebuilds = rt.heap.code.shared_source_rebuilds;
        let before_reinserts = rt.heap.code.shared_source_reinserts;
        let before_scratch_allocs = rt.heap.code.shared_source_scratch_allocs;

        // Enforce a zero-headroom heap cap before sweeping and shrinking all groups.
        rt.heap_mut().gc_mut().limits.max_bytes = before_reserved;
        for h in big_handles {
            rt.release(h);
        }
        rt.run_gc();
        rt.heap_mut().verify();

        let rebuilds = rt.heap.code.shared_source_rebuilds - before_rebuilds;
        let reinserts = rt.heap.code.shared_source_reinserts - before_reinserts;
        let scratch_allocs = rt.heap.code.shared_source_scratch_allocs - before_scratch_allocs;

        assert!(
            rebuilds <= 1,
            "at most one table rebuild per sweep for {groups} groups, got {rebuilds}"
        );
        assert!(
            scratch_allocs <= 1,
            "at most one scratch buffer allocation per sweep for {groups} groups, got {scratch_allocs}"
        );
        assert!(
            reinserts <= groups,
            "re-inserts must stay O(N) (<= {groups}), got {reinserts}"
        );
        assert_eq!(
            rt.heap.code.shared_sources.allocation_size(),
            before_alloc,
            "shared_sources must not grow when replacing {groups} keys"
        );
        assert_eq!(rt.heap.code.shared_sources.len(), groups);

        let after = rt.memory_report();
        assert_eq!(after.reserved_bytes(), rt.heap().bytes());
        assert!(rt.heap().bytes() < before_reserved);
        let expected_span = (OUTER_END - OUTER_START) as usize;
        assert_eq!(after.code.dynamic_units, groups * 2);
        assert_eq!(after.code.source_bytes, groups * expected_span);
        assert_eq!(
            after.code.dynamic_bytes,
            groups * (2 * unit_own_bytes + expected_span + SHARED_SOURCE_OVERHEAD)
        );
        assert_eq!(
            rt.heap.code.shared_source_bytes,
            groups * (expected_span + SHARED_SOURCE_OVERHEAD)
        );

        for (_old_id, id_outer, exp_outer, id_inner, exp_inner) in expected {
            let u_outer = rt.units().get(id_outer);
            let u_inner = rt.units().get(id_inner);
            let s_outer = u_outer.shared_source().unwrap();
            let s_inner = u_inner.shared_source().unwrap();
            assert!(s_outer.ptr_eq(s_inner));
            assert_eq!(s_outer.as_bytes().len(), expected_span);
            assert_eq!(u_outer.source().unwrap(), exp_outer.as_slice());
            assert_eq!(u_inner.source().unwrap(), exp_inner.as_slice());
        }

        for h in kept_handles {
            rt.release(h);
        }
        rt.run_gc();
        rt.heap_mut().verify();
        assert_eq!(rt.memory_report().code.dynamic_units, 0);
        assert_eq!(rt.heap.code.shared_sources.len(), 0);
        assert_eq!(rt.heap.code.shared_source_bytes, 0);

        (rebuilds, reinserts, scratch_allocs)
    }

    #[test]
    fn batched_full_table_shrink_is_linear_across_scales() {
        let (rebuilds_28, reinserts_28, allocs_28) = run_full_table_shrink_scale(28);
        let (rebuilds_112, reinserts_112, allocs_112) = run_full_table_shrink_scale(112);
        let (rebuilds_224, reinserts_224, allocs_224) = run_full_table_shrink_scale(224);

        assert!(rebuilds_28 <= 1 && allocs_28 <= 1 && reinserts_28 <= 28);
        assert!(rebuilds_112 <= 1 && allocs_112 <= 1 && reinserts_112 <= 112);
        assert!(rebuilds_224 <= 1 && allocs_224 <= 1 && reinserts_224 <= 224);
        assert!(
            rebuilds_28 + rebuilds_112 + rebuilds_224 >= 1,
            "at least one full-table scale should exercise the tombstone rebuild path"
        );

        #[cfg(not(feature = "gc-stress"))]
        {
            let (rebuilds_896, reinserts_896, allocs_896) = run_full_table_shrink_scale(896);
            assert_eq!(rebuilds_896, 1);
            assert_eq!(allocs_896, 1);
            assert_eq!(reinserts_896, 896);
        }
    }

    #[test]
    fn batched_full_table_mixed_defer_detach_shrink_and_skip() {
        // Fill a 256-bucket table to exact usable capacity (224 entries) with
        // all four compaction outcomes in a single zero-headroom sweep:
        //   - 100 overlapping shrink groups
        //   - 40 Weak-deferred overlapping groups (untouched on GC 1, shrunk on GC 2)
        //   - 40 single-closure detach-to-Owned groups
        //   - 44 below-threshold skipped groups (check_detach cleared to false)
        const SHRINK_GROUPS: usize = 100;
        const DEFER_GROUPS: usize = 40;
        const DETACH_GROUPS: usize = 40;
        const SKIP_GROUPS: usize = 44;
        const TOTAL_GROUPS: usize = SHRINK_GROUPS + DEFER_GROUPS + DETACH_GROUPS + SKIP_GROUPS;
        const BACKING: u32 = 1024;
        const OUTER_START: u32 = 400;
        const OUTER_END: u32 = 800;
        const INNER_START: u32 = 450;
        const INNER_END: u32 = 750;
        const SMALL_START: u32 = 100;
        const SMALL_END: u32 = 164;
        const LARGE_START: u32 = 0;
        const LARGE_END: u32 = 900;

        let mut rt = Runtime::new(HeapLimits::default()).unwrap();
        rt.run_gc();

        let mut big_handles = Vec::with_capacity(TOTAL_GROUPS);
        let mut kept_handles = Vec::new();
        let mut weak_refs = Vec::with_capacity(DEFER_GROUPS);
        struct ShrunkGroup {
            id_outer: CodeUnitId,
            exp_outer: Vec<u8>,
            id_inner: CodeUnitId,
            exp_inner: Vec<u8>,
        }
        struct DeferredGroup {
            old_id: usize,
            id_outer: CodeUnitId,
            exp_outer: Vec<u8>,
            id_inner: CodeUnitId,
            exp_inner: Vec<u8>,
        }
        let mut shrink_expect: Vec<ShrunkGroup> = Vec::with_capacity(SHRINK_GROUPS);
        let mut defer_expect: Vec<DeferredGroup> = Vec::with_capacity(DEFER_GROUPS);
        let mut detach_expect: Vec<(CodeUnitId, Vec<u8>)> = Vec::with_capacity(DETACH_GROUPS);
        let mut skip_expect: Vec<(usize, CodeUnitId, Vec<u8>)> = Vec::with_capacity(SKIP_GROUPS);
        let mut unit_own_bytes = 0usize;

        for group in 0..TOTAL_GROUPS {
            let mut raw = vec![b'0' + (group % 10) as u8; BACKING as usize];
            for (i, byte) in raw.iter_mut().enumerate() {
                if i % 3 == 0 {
                    *byte = b'a' + ((group + i) % 26) as u8;
                }
            }
            let shared = SharedSource::new(raw.clone().into_boxed_slice());
            let old_id = shared.id();

            let mut compiler = rt.transient_compiler();
            let u_big = make_unit(&shared, 0, BACKING);
            unit_own_bytes = u_big.bytes();
            let id_big = compiler.publish(u_big).unwrap();
            let f_big = compiler.instantiate(id_big, &[&[]]).unwrap();
            big_handles.push(compiler.hold(Value::object(f_big)));

            if group < SHRINK_GROUPS {
                let id_outer = compiler
                    .publish(make_unit(&shared, OUTER_START, OUTER_END))
                    .unwrap();
                let id_inner = compiler
                    .publish(make_unit(&shared, INNER_START, INNER_END))
                    .unwrap();
                let f_outer = compiler.instantiate(id_outer, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_outer)));
                let f_inner = compiler.instantiate(id_inner, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_inner)));
                shrink_expect.push(ShrunkGroup {
                    id_outer,
                    exp_outer: raw[OUTER_START as usize..OUTER_END as usize].to_vec(),
                    id_inner,
                    exp_inner: raw[INNER_START as usize..INNER_END as usize].to_vec(),
                });
            } else if group < SHRINK_GROUPS + DEFER_GROUPS {
                let id_outer = compiler
                    .publish(make_unit(&shared, OUTER_START, OUTER_END))
                    .unwrap();
                let id_inner = compiler
                    .publish(make_unit(&shared, INNER_START, INNER_END))
                    .unwrap();
                let f_outer = compiler.instantiate(id_outer, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_outer)));
                let f_inner = compiler.instantiate(id_inner, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_inner)));
                defer_expect.push(DeferredGroup {
                    old_id,
                    id_outer,
                    exp_outer: raw[OUTER_START as usize..OUTER_END as usize].to_vec(),
                    id_inner,
                    exp_inner: raw[INNER_START as usize..INNER_END as usize].to_vec(),
                });
            } else if group < SHRINK_GROUPS + DEFER_GROUPS + DETACH_GROUPS {
                let id_small = compiler
                    .publish(make_unit(&shared, SMALL_START, SMALL_END))
                    .unwrap();
                let f_small = compiler.instantiate(id_small, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_small)));
                detach_expect.push((
                    id_small,
                    raw[SMALL_START as usize..SMALL_END as usize].to_vec(),
                ));
            } else {
                let id_large = compiler
                    .publish(make_unit(&shared, LARGE_START, LARGE_END))
                    .unwrap();
                let f_large = compiler.instantiate(id_large, &[&[]]).unwrap();
                kept_handles.push(compiler.hold(Value::object(f_large)));
                skip_expect.push((
                    old_id,
                    id_large,
                    raw[LARGE_START as usize..LARGE_END as usize].to_vec(),
                ));
            }
        }

        // Hold Weak references on one survivor in each deferred group.
        for g in &defer_expect {
            let weak = match rt.units().get(g.id_inner) {
                UnitRef::Dynamic(rc) => Rc::downgrade(&rc),
                UnitRef::Static(_) => panic!("expected dynamic unit"),
            };
            weak_refs.push(weak);
        }

        rt.run_gc();
        rt.heap_mut().verify();
        assert_eq!(rt.heap.code.shared_sources.len(), TOTAL_GROUPS);
        assert_eq!(rt.heap.code.shared_sources.capacity(), TOTAL_GROUPS);
        let before_alloc = rt.heap.code.shared_sources.allocation_size();
        let before_reserved = rt.heap().bytes();
        let before_rebuilds = rt.heap.code.shared_source_rebuilds;
        let before_reinserts = rt.heap.code.shared_source_reinserts;
        let before_scratch_allocs = rt.heap.code.shared_source_scratch_allocs;

        // Sweep under a zero-headroom cap.
        rt.heap_mut().gc_mut().limits.max_bytes = before_reserved;
        for h in big_handles {
            rt.release(h);
        }
        rt.run_gc();
        rt.heap_mut().verify();

        let rebuilds_gc1 = rt.heap.code.shared_source_rebuilds - before_rebuilds;
        let reinserts_gc1 = rt.heap.code.shared_source_reinserts - before_reinserts;
        let allocs_gc1 = rt.heap.code.shared_source_scratch_allocs - before_scratch_allocs;
        let expected_entries_gc1 = TOTAL_GROUPS - DETACH_GROUPS;

        assert!(rebuilds_gc1 <= 1, "rebuilds_gc1={rebuilds_gc1}");
        assert!(allocs_gc1 <= 1, "allocs_gc1={allocs_gc1}");
        assert!(
            reinserts_gc1 <= expected_entries_gc1,
            "reinserts_gc1={reinserts_gc1}, max={expected_entries_gc1}"
        );
        assert_eq!(rt.heap.code.shared_sources.allocation_size(), before_alloc);
        assert_eq!(rt.heap.code.shared_sources.len(), expected_entries_gc1);

        let span = (OUTER_END - OUTER_START) as usize;
        let small_len = (SMALL_END - SMALL_START) as usize;
        let after_gc1 = rt.memory_report();
        assert_eq!(after_gc1.reserved_bytes(), rt.heap().bytes());
        assert!(rt.heap().bytes() < before_reserved);
        let expected_shared_bytes_gc1 = SHRINK_GROUPS * (span + SHARED_SOURCE_OVERHEAD)
            + (DEFER_GROUPS + SKIP_GROUPS) * (BACKING as usize + SHARED_SOURCE_OVERHEAD);
        assert_eq!(rt.heap.code.shared_source_bytes, expected_shared_bytes_gc1);
        assert_eq!(
            after_gc1.code.source_bytes,
            SHRINK_GROUPS * span
                + (DEFER_GROUPS + SKIP_GROUPS) * BACKING as usize
                + DETACH_GROUPS * small_len
        );
        let expected_units = (SHRINK_GROUPS + DEFER_GROUPS) * 2 + DETACH_GROUPS + SKIP_GROUPS;
        assert_eq!(after_gc1.code.dynamic_units, expected_units);
        assert_eq!(
            after_gc1.code.dynamic_bytes,
            expected_units * unit_own_bytes + DETACH_GROUPS * small_len + expected_shared_bytes_gc1
        );

        for g in &shrink_expect {
            let u_outer = rt.units().get(g.id_outer);
            let u_inner = rt.units().get(g.id_inner);
            let s_outer = u_outer.shared_source().unwrap();
            let s_inner = u_inner.shared_source().unwrap();
            assert!(s_outer.ptr_eq(s_inner));
            assert_eq!(s_outer.as_bytes().len(), span);
            assert_eq!(u_outer.source().unwrap(), g.exp_outer.as_slice());
            assert_eq!(u_inner.source().unwrap(), g.exp_inner.as_slice());
        }
        for g in &defer_expect {
            assert_eq!(
                rt.units().get(g.id_outer).shared_source().unwrap().id(),
                g.old_id
            );
            assert_eq!(
                rt.units().get(g.id_inner).shared_source().unwrap().id(),
                g.old_id
            );
            assert!(
                rt.heap
                    .code
                    .shared_sources
                    .get(&g.old_id)
                    .unwrap()
                    .check_detach
            );
            assert_eq!(
                rt.units().get(g.id_outer).source().unwrap(),
                g.exp_outer.as_slice()
            );
            assert_eq!(
                rt.units().get(g.id_inner).source().unwrap(),
                g.exp_inner.as_slice()
            );
        }
        for (id_small, exp_small) in &detach_expect {
            let u = rt.units().get(*id_small);
            assert!(u.shared_source().is_none());
            assert_eq!(u.source().unwrap(), exp_small.as_slice());
        }
        for (old_id, id_large, exp_large) in &skip_expect {
            assert_eq!(
                rt.units().get(*id_large).shared_source().unwrap().id(),
                *old_id
            );
            assert!(
                !rt.heap
                    .code
                    .shared_sources
                    .get(old_id)
                    .unwrap()
                    .check_detach
            );
            assert_eq!(
                rt.units().get(*id_large).source().unwrap(),
                exp_large.as_slice()
            );
        }

        // Drop all Weak handles: GC 2 must retry and shrink all 40 deferred groups.
        let before_rebuilds_gc2 = rt.heap.code.shared_source_rebuilds;
        drop(weak_refs);
        rt.run_gc();
        rt.heap_mut().verify();

        let rebuilds_gc2 = rt.heap.code.shared_source_rebuilds - before_rebuilds_gc2;
        assert!(rebuilds_gc2 <= 1, "rebuilds_gc2={rebuilds_gc2}");
        assert_eq!(rt.heap.code.shared_sources.allocation_size(), before_alloc);
        assert_eq!(rt.heap.code.shared_sources.len(), expected_entries_gc1);

        let after_gc2 = rt.memory_report();
        assert_eq!(after_gc2.reserved_bytes(), rt.heap().bytes());
        let expected_shared_bytes_gc2 = (SHRINK_GROUPS + DEFER_GROUPS)
            * (span + SHARED_SOURCE_OVERHEAD)
            + SKIP_GROUPS * (BACKING as usize + SHARED_SOURCE_OVERHEAD);
        assert_eq!(rt.heap.code.shared_source_bytes, expected_shared_bytes_gc2);
        assert_eq!(
            after_gc2.code.source_bytes,
            (SHRINK_GROUPS + DEFER_GROUPS) * span
                + SKIP_GROUPS * BACKING as usize
                + DETACH_GROUPS * small_len
        );
        for g in &defer_expect {
            let u_outer = rt.units().get(g.id_outer);
            let u_inner = rt.units().get(g.id_inner);
            let s_outer = u_outer.shared_source().unwrap();
            let s_inner = u_inner.shared_source().unwrap();
            assert!(s_outer.ptr_eq(s_inner));
            assert_ne!(s_outer.id(), g.old_id);
            assert_eq!(s_outer.as_bytes().len(), span);
            assert_eq!(u_outer.source().unwrap(), g.exp_outer.as_slice());
            assert_eq!(u_inner.source().unwrap(), g.exp_inner.as_slice());
        }

        for h in kept_handles {
            rt.release(h);
        }
        rt.run_gc();
        rt.heap_mut().verify();
        assert_eq!(rt.memory_report().code.dynamic_units, 0);
        assert_eq!(rt.heap.code.shared_sources.len(), 0);
        assert_eq!(rt.heap.code.shared_source_bytes, 0);
    }
}
