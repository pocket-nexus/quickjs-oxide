//! OEP 0001. Follow a single allocation in one dispatch activation. A second
//! allocation, an unverified control transfer or an unknown opcode ends the
//! region before it runs. No count survives a call or goes in a code image.

mod last_use;
mod reuse;

use super::Cx;
use crate::bytecode::{CodeUnit, CodeUnitId, Insn, Opcode, flags};
use crate::heap::object::{ObjectKind, flags as object_flags};
use crate::{Heap, Intrinsic, ObjectId, PropertyFlags, Value};

/// Policy selected once, when the runtime is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreciseRcMode {
    /// Ordinary tracing, no ownership checks.
    #[default]
    Off,
    /// Check every count against the physical registers. Leave all reclamation to GC.
    Shadow,
    /// Drop leaf records on their last local overwrite. Shared references
    /// remain counted unless they cross the supported boundary.
    Release,
    /// Control for Release. The first independent copy ends tracking.
    EscapeOnCopy,
    /// Release plus bounded moves and own data-property borrows.
    LastUse,
    /// LastUse plus guarded in-place replacement of private records.
    Reuse,
    /// Reuse across jumps and non-coercing conditional branches.
    Loops,
}

/// Diagnostic events. Counts cover admitted regions only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreciseRcStats {
    pub admitted: u64,
    pub copies: u64,
    pub moves: u64,
    pub borrows: u64,
    pub last_reads: u64,
    pub reused: u64,
    pub recovered_unique: u64,
    pub last_drops: u64,
    pub released: u64,
    /// Retained for diagnostics compatibility. In-place free lists never defer.
    pub deferred: u64,
    pub escapes: u64,
    pub overflows: u64,
    pub shadow_checks: u64,
}

#[derive(Default)]
pub(crate) struct Tracking {
    pub mode: PreciseRcMode,
    #[cfg(feature = "precise-rc-stats")]
    pub stats: PreciseRcStats,
}

impl Tracking {
    // All changes to ownership and heap state happen outside this callback.
    #[inline]
    fn record(&mut self, _update: impl FnOnce(&mut PreciseRcStats)) {
        #[cfg(feature = "precise-rc-stats")]
        _update(&mut self.stats);
    }
}

// The static CodeStore is immutable throughout run_at. Only bytecode
// facts survive re-entry at one site. Never keep a dynamic unit ID, which
// can be recycled, or any runtime value or count in this cache.
#[derive(Default)]
struct Plan {
    unit: Option<CodeUnitId>,
    site: usize,
    // A zero length is a cached rejection. Literal regions are at most
    // MAX_INIT_INSNS + 1 instructions.
    len: u8,
    known: u32,
    dead: u32,
}

impl Plan {
    fn end(&mut self, id: CodeUnitId, unit: &CodeUnit, pc: usize) -> Option<usize> {
        if self.unit != Some(id) || pc != self.site {
            self.unit = (!id.is_dynamic()).then_some(id);
            self.site = pc;
            self.known = 0;
            self.dead = 0;
            self.len = initializer(unit, pc).map_or(0, |end| (end - pc) as u8);
        }
        (self.len != 0).then_some(pc + usize::from(self.len))
    }

    // Every query is for the b operand of the instruction at pc. In
    // particular, the destination of a borrowed Mov is the following
    // GetField's b operand. The two masks share this index.
    fn source_dies(&mut self, unit: &CodeUnit, pc: usize) -> bool {
        let reg = unit.code[pc].b;
        let offset = pc.wrapping_sub(self.site);
        if offset >= u32::BITS as usize {
            return last_use::dead_after(unit, reg, pc + 1);
        }
        let bit = 1u32 << offset;
        if self.known & bit == 0 {
            self.known |= bit;
            if last_use::dead_after(unit, reg, pc + 1) {
                self.dead |= bit;
            }
        }
        self.dead & bit != 0
    }
}

enum Entry {
    Idle,
    Building(u8),
    Counting { id: ObjectId, owners: u8 },
}

pub(super) struct Region {
    entry: Entry,
    collections_at_start: u64,
    plan: Plan,
}

impl Default for Region {
    fn default() -> Self {
        Self {
            entry: Entry::Idle,
            collections_at_start: 0,
            plan: Plan::default(),
        }
    }
}

const MAX_FIELDS: u32 = 8;
const MAX_INIT_INSNS: usize = 32;

// Construction is a straight line from an allocation that actually ran.
// A jump to a FinishObjectLit can never manufacture a fresh owner.
fn initializer(unit: &CodeUnit, pc: usize) -> Option<usize> {
    use Opcode::*;
    let creator = unit.code[pc];
    if unit.has(
        flags::SCRIPT
            | flags::MODULE
            | flags::ASYNC
            | flags::GENERATOR
            | flags::ARGUMENTS
            | flags::CLASS_CONSTRUCTOR
            | flags::EVAL,
    ) || !unit.handlers().is_empty()
        || !(1..=MAX_FIELDS).contains(&creator.imm)
        || u16::from(creator.a) <= unit.parameter_count
    {
        return None;
    }
    let reg = creator.a;
    let mut fields = 0;
    for i in 1..=MAX_INIT_INSNS {
        let insn = unit.code.get(pc + i)?;
        match insn.op {
            LoadInt | LoadNull | LoadUndefined | LoadTrue | LoadFalse | LoadConst
                if insn.a != reg => {}
            CheckInit | Nop => {}
            DefineField
                if creator.op == NewObject
                    && creator.imm == 1
                    && insn.a == reg
                    && insn.b != reg =>
            {
                return Some(pc + i + 1);
            }
            InitField
                if creator.op == NewObjectLit
                    && insn.a == reg
                    && insn.b != reg
                    && u32::from(insn.c) == fields =>
            {
                fields += 1;
            }
            FinishObjectLit
                if creator.op == NewObjectLit
                    && insn.imm as usize == pc
                    && insn.a == reg
                    && fields == creator.imm =>
            {
                return Some(pc + i + 1);
            }
            _ => return None,
        }
    }
    None
}

fn leaf(cx: &Cx<'_>, value: Value) -> Option<ObjectId> {
    let id = value.as_object()?;
    let heap = &*cx.heap;
    let header = heap.objects.get(id.index());
    let slots = header.slots();
    let mut shape = heap.shape(header.shape);
    if header.kind != ObjectKind::Ordinary
        || header.flags != object_flags::EXTENSIBLE
        || header.elements().len != 0
        || slots.len > MAX_FIELDS
        || shape.is_dictionary()
        || shape.count == 0
        || shape.count != shape.width
        || shape.width > slots.len
        || shape.prototype != Some(cx.realm.intrinsic(Intrinsic::ObjectPrototype))
        || heap.values.slice(slots).iter().any(|v| v.is_heap())
    {
        return None;
    }
    while shape.count != 0 {
        if shape.flags != PropertyFlags::DEFAULT || heap.get_slot(id, shape.slot).is_empty() {
            return None;
        }
        shape = heap.shape(shape.parent?);
    }
    Some(id)
}

/// Only comparisons with known register reads. Immediate operands are
/// encoded in b/c rather than naming a second register.
fn branch_inputs(i: Insn) -> Option<(u8, Option<u8>)> {
    use Opcode::*;
    match i.op {
        JTrue | JFalse | JUndefinedOrNull | JLtI | JLteI | JGtI | JGteI | JNltI | JNlteI
        | JNgtI | JNgteI | JEqI | JNeqI | JStrictEqI | JStrictNeqI => Some((i.a, None)),
        JLt | JLte | JGt | JGte | JNlt | JNlte | JNgt | JNgte | JEq | JNeq | JStrictEq
        | JStrictNeq => Some((i.a, Some(i.b))),
        _ => None,
    }
}

/// A supported operation can neither retain an alias elsewhere nor re-enter
/// JS. Predict the destination's ownership, then check the *actual* register
/// file on the next dispatch. Unsupported operations see untouched operands.
fn transfer(heap: &Heap, regs: &[Value], insn: Insn, id: ObjectId) -> Option<i8> {
    use Opcode::*;
    let owner = Value::object(id);
    let read = |reg: u8| regs[usize::from(reg)];
    let acquire = match insn.op {
        Mov => read(insn.b) == owner,
        Swap | Nop => return Some(0),
        CheckInit if !read(insn.a).is_empty() => return Some(0),
        LoadInt | LoadTrue | LoadFalse | LoadUndefined | LoadNull | LoadEmpty | LoadConst => false,
        GetField if read(insn.b) == owner && heap.lookup_own(id, insn.key()).is_some() => false,
        Inc | Dec | AddI | SubI | MulI if read(insn.b).is_number() => false,
        Add | Sub | Mul | Div if read(insn.b).is_number() && read(insn.c).is_number() => false,
        // Count the actual path only. Dispatch still executes the branch
        // and polls for interrupts. A throw cancels tracking before unwind.
        Jmp | JmpBack if heap.precise_rc.mode == PreciseRcMode::Loops => return Some(0),
        _ if heap.precise_rc.mode == PreciseRcMode::Loops => {
            let (a, b) = branch_inputs(insn)?;
            return (read(a).is_number() && b.is_none_or(|r| read(r).is_number())).then_some(0);
        }
        _ => return None,
    };
    Some(i8::from(acquire) - i8::from(read(insn.a) == owner))
}

/// Only the fresh, unexposed object can be retired. Its IC entries name
/// shapes, never this object's identity. Installing an indirect reference
/// (including a weak key or a prototype holder) already ended the region.
fn retire(heap: &mut Heap, id: ObjectId, collections: u64, requested: u32) {
    let slots = heap.objects.get(id.index()).slots();
    // The free list stores its link in the released range itself.
    heap.values.free(slots);
    heap.objects.retire(id.index());
    heap.gc.retire_local(collections, requested);
    heap.precise_rc.record(|stats| stats.released += 1);
}

impl Region {
    #[inline(never)]
    pub fn begin<'a>(&mut self, cx: &Cx<'_>, unit: &'a CodeUnit, pc: usize) -> &'a [Insn] {
        debug_assert!(matches!(self.entry, Entry::Idle));
        if cx.heap.precise_rc.mode == PreciseRcMode::Off {
            return &unit.code;
        }
        let id = cx.heap.vm.frames.last().expect("running frame").unit;
        if let Some(end) = self.plan.end(id, unit, pc) {
            self.collections_at_start = cx.heap.gc.stats.collections;
            self.entry = Entry::Building(unit.code[pc].a);
            return &unit.code[..end];
        }
        &unit.code
    }

    /// Once admitted, check the next actual successor, including back edges.
    /// Restore the full fetch range on escape, retirement or failed admission.
    #[inline]
    pub fn fetch_range<'a>(&self, unit: &'a CodeUnit) -> &'a [Insn] {
        if matches!(self.entry, Entry::Idle) {
            &unit.code
        } else {
            // Keep the same backing instructions and change only the bound.
            &unit.code[..0]
        }
    }

    pub fn cancel(&mut self) {
        self.entry = Entry::Idle;
    }

    /// Execute consecutive proven moves, reads and replacements. Only a
    /// positive step has committed an instruction. Zero returns the current
    /// PC to dispatch, including every branch and interrupt poll.
    #[cold]
    #[inline(never)]
    pub fn checkpoint(
        &mut self,
        cx: &mut Cx<'_>,
        unit: &CodeUnit,
        base: usize,
        mut pc: usize,
    ) -> usize {
        loop {
            let step = self.before(cx, unit, base, pc);
            if step == 0 {
                return pc;
            }
            pc += step;
        }
    }

    #[inline]
    fn before(&mut self, cx: &mut Cx<'_>, unit: &CodeUnit, base: usize, pc: usize) -> usize {
        let regs = &cx.heap.vm.registers[base..base + usize::from(unit.register_count)];
        let (id, owners) = match self.entry {
            Entry::Idle => unreachable!("idle RC entry"),
            Entry::Building(reg) => {
                let Some(id) = leaf(cx, regs[usize::from(reg)]) else {
                    self.cancel();
                    return 0;
                };
                cx.heap.precise_rc.record(|stats| stats.admitted += 1);
                (id, 1)
            }
            Entry::Counting { id, owners } => (id, owners),
        };
        let owner = Value::object(id);
        let mode = cx.heap.precise_rc.mode;
        if mode == PreciseRcMode::Shadow || cfg!(any(debug_assertions, feature = "gc-stress")) {
            let actual = regs.iter().filter(|&&v| v == owner).count();
            assert_eq!(actual, usize::from(owners), "RC owner mismatch at pc {pc}");
            cx.heap.precise_rc.record(|stats| stats.shadow_checks += 1);
        }
        let insn = unit.resolve(unit.code[pc]);
        if owners == 0 {
            cx.heap.precise_rc.record(|stats| stats.last_drops += 1);
            self.cancel();
            if mode != PreciseRcMode::Shadow {
                retire(
                    cx.heap,
                    id,
                    self.collections_at_start,
                    unit.code[self.plan.site].imm,
                );
            }
        } else {
            if matches!(mode, PreciseRcMode::Reuse | PreciseRcMode::Loops)
                && owners == 1
                && insn.op == Opcode::NewObject
                && let Some(step) = reuse::replace(cx.heap, unit, base, pc, id)
            {
                cx.heap.precise_rc.record(|stats| stats.reused += 1);
                self.entry = Entry::Counting { id, owners };
                return step;
            }
            let executed = if matches!(
                mode,
                PreciseRcMode::LastUse | PreciseRcMode::Reuse | PreciseRcMode::Loops
            ) {
                last_use::execute(cx.heap, unit, base, pc, id, insn, &mut self.plan)
            } else {
                None
            };
            let effect = executed.or_else(|| {
                let regs = &cx.heap.vm.registers[base..base + usize::from(unit.register_count)];
                transfer(cx.heap, regs, insn, id).map(|delta| (delta, 0))
            });
            let tracking = &mut cx.heap.precise_rc;
            if let Some((delta, step)) = effect {
                let next = owners.checked_add_signed(delta).expect("live RC entry");
                if next != u8::MAX && (mode != PreciseRcMode::EscapeOnCopy || next <= 1) {
                    tracking.record(|stats| {
                        stats.copies += u64::from(delta > 0);
                        stats.recovered_unique += u64::from(owners > 1 && next == 1);
                    });
                    self.entry = Entry::Counting { id, owners: next };
                    return step;
                }
                tracking.record(|stats| stats.overflows += u64::from(next == u8::MAX));
            }
            tracking.record(|stats| stats.escapes += 1);
            self.cancel();
        }
        0
    }
}
