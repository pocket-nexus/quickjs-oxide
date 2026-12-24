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
                // Replacing one key keeps the entry count unchanged. Pre-reserve
                // a temporary buffer only if the table has no empty slots left,
                // so a tombstone can be cleared via `clear()` in place without
                // growing `shared_sources`.
                let mut scratch = Vec::new();
                if self.shared_sources.capacity() == self.shared_sources.len()
                    && scratch
                        .try_reserve_exact(self.shared_sources.len())
                        .is_err()
                {
                    continue;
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
                let before_alloc = self.shared_sources.allocation_size();
                let removed = self.shared_sources.remove(&shared_id);
                debug_assert!(removed.is_some());
                let new_entry = SharedSourceEntry {
                    bytes: new_bytes,
                    users,
                    check_detach: false,
                };
                if self.shared_sources.capacity() > self.shared_sources.len() {
                    self.shared_sources.insert(new_id, new_entry);
                } else {
                    scratch.extend(self.shared_sources.drain());
                    self.shared_sources.clear();
                    for (k, v) in scratch {
                        self.shared_sources.insert(k, v);
                    }
                    self.shared_sources.insert(new_id, new_entry);
                }
                debug_assert_eq!(self.shared_sources.allocation_size(), before_alloc);
                self.shared_source_bytes = self.shared_source_bytes - cand.old_bytes + new_bytes;
            }
        }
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
