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

use alloc::rc::Rc;
use alloc::vec::Vec;

use crate::bytecode::{CodeUnit, CodeUnitId, DYNAMIC};
use crate::vm::compile::LazyCompileFn;

use super::HeapError;
use super::arena::{Arena, Record};
use super::gc::Room;
use super::growth::{Growth, shared_storage};

// CodeUnit::bytes already counts the unit itself. Its reference counts
// live in the same allocation and remain until the last reference dies.
const COUNTERS: usize = shared_storage::<CodeUnit>() - size_of::<CodeUnit>();

#[derive(Default)]
struct Slot {
    unit: Option<Rc<CodeUnit>>,
    // No heap values. Captures the source compiler's recovery record.
    resume: Option<LazyCompileFn>,
}

impl Record for Slot {
    fn vacant() -> Self {
        Self::default()
    }

    fn extra_bytes(&self) -> usize {
        self.unit.as_ref().map_or(0, |unit| unit.bytes())
    }
}

#[derive(Default)]
pub struct DynamicUnits {
    /// By slot, the index of a dynamic [`CodeUnitId`] without its tag.
    slots: Arena<Slot>,
    /// Published units not yet instantiated, a stack the compilations
    /// truncate when they end.
    pinned: Vec<u32>,
}

impl DynamicUnits {
    pub(crate) fn growth(&self, room: &Room) -> Result<usize, HeapError> {
        if self.slots.slot_count() >= DYNAMIC as usize {
            return Err(HeapError::OutOfMemory);
        }
        let pins = Growth::for_len(&self.pinned, self.pinned.len() + 1);
        Ok(self.slots.growth_for(1, room) + pins.bytes + COUNTERS)
    }

    pub(crate) fn reserve_pin(&mut self) -> Result<(), HeapError> {
        Growth::for_len(&self.pinned, self.pinned.len() + 1).reserve(&mut self.pinned)
    }

    /// Stores and pins an admitted unit.
    pub(crate) fn publish(&mut self, unit: CodeUnit, room: &mut Room) -> CodeUnitId {
        let index = self.slots.alloc(
            Slot {
                unit: Some(Rc::new(unit)),
                resume: None,
            },
            room,
        );
        self.pinned.push(index);
        CodeUnitId(index | DYNAMIC)
    }

    pub(crate) fn resume(&mut self, id: CodeUnitId) -> &mut Option<LazyCompileFn> {
        &mut self.slots.get_mut(id.0 & !DYNAMIC).resume
    }

    /// Preserve references in the parent's child table. Both slots are live
    /// and their combined charge is unchanged. The temporary slot now holds
    /// the empty header and will be reclaimed by the next collection.
    pub(crate) fn install(&mut self, id: CodeUnitId, fresh: CodeUnitId) {
        debug_assert!(id.is_dynamic() && fresh.is_dynamic() && id != fresh);
        let header = self.slots.get_mut(id.0 & !DYNAMIC).unit.take();
        let unit = core::mem::replace(&mut self.slots.get_mut(fresh.0 & !DYNAMIC).unit, header);
        self.slots.get_mut(id.0 & !DYNAMIC).unit = unit;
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
        self.slots.get(index).unit.as_ref()
    }

    /// The live units with their ids, by slot.
    pub fn units(&self) -> impl Iterator<Item = (CodeUnitId, &CodeUnit)> {
        self.slots.live_indices().map(|index| {
            let id = CodeUnitId(index | DYNAMIC);
            (
                id,
                self.slots.get(index).unit.as_deref().expect("a live unit"),
            )
        })
    }

    /// Live units.
    pub fn len(&self) -> usize {
        self.slots.live_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes the live units hold.
    pub fn live_bytes(&self) -> usize {
        self.slots.extra_bytes()
    }

    pub(super) fn reserved_bytes(&self) -> usize {
        self.slots.bytes() + self.pinned.capacity() * size_of::<u32>() + self.len() * COUNTERS
    }

    pub(super) fn used_bytes(&self) -> usize {
        self.slots.used_bytes() + self.len() * COUNTERS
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
        self.slots.get(index).unit.as_deref()
    }

    pub(crate) fn sweep(&mut self, room: &Room, mut dead: impl FnMut(CodeUnitId, &CodeUnit)) {
        self.slots.sweep_in(room, |index, unit| {
            let unit = unit.unit.expect("a live dynamic unit");
            debug_assert_eq!(
                Rc::strong_count(&unit),
                1,
                "a swept dynamic unit is still running"
            );
            dead(CodeUnitId(index | DYNAMIC), &unit);
        });
    }

    pub(crate) fn verify(&self) {
        assert_eq!(
            self.slots.marks_equal_live(),
            None,
            "gc verify: dynamic unit marks"
        );
        assert!(self.slots.free_count_matches());
    }
}
