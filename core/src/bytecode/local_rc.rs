//! Register facts shared by the lowering and the publication validator.
//! No runtime state or JS execution here. Proofs start at ordinary object
//! allocations (`NewObject` / `NewObjectLit`) and end before the next
//! allocation or return.

use alloc::vec::Vec;

use super::{CodeUnit, Insn, NO_SPILL, Opcode, flags};
use crate::vm::ic::FIELD_NO_SITE;
use crate::{KeyKind, PropertyKey};

/// Maximum instructions admitted to ownership analysis and verification.
pub const MAX_CODE: usize = 4096;

/// Maximum distinct forward jump targets admitted in a branching unit.
/// Bounds verification scratch to `<= 64 * 104 B = 6.5 KiB` (0 B for
/// straight-line units).
pub const MAX_TARGETS: usize = 64;

/// Maximum distinct own string data properties tracked per fresh object.
/// Matches `plain_literal`'s 16-field `NewObjectLit` limit and stays well
/// below `DICTIONARY_THRESHOLD` (64).
pub const MAX_TRACKED_FIELDS: usize = 16;

/// A single, non-resumable register window. No implicit observer of a local.
pub fn eligible(unit: &CodeUnit) -> bool {
    unit.flags & !(flags::STRICT | flags::CONSTRUCTOR | flags::PROTOTYPE) == 0
        && unit.spill_register == NO_SPILL
        && unit.register_count <= 256
        && unit.captures.is_empty()
        && unit.handlers().is_empty()
        && unit.direct_eval_sites().is_empty()
}

/// Reads refer to the state immediately before the destination changes.
/// Only this module can construct effects admitted to the proof.
#[derive(Clone, Copy)]
pub struct Effect {
    insn: Insn,
    reads: [Option<u8>; 2],
    write: Option<u8>,
}

impl Effect {
    pub fn reads(self) -> [Option<u8>; 2] {
        self.reads
    }

    pub fn write(self) -> Option<u8> {
        self.write
    }

    pub fn reads_any(self, set: Registers) -> bool {
        self.reads.into_iter().flatten().any(|r| set.has(r))
    }

    /// True only for non-throwing constant loads with no other side effects.
    pub fn is_pure_const(self) -> bool {
        matches!(
            self.insn.op,
            Opcode::LoadEmpty
                | Opcode::LoadUndefined
                | Opcode::LoadNull
                | Opcode::LoadTrue
                | Opcode::LoadFalse
                | Opcode::LoadInt
                | Opcode::LoadConst
        )
    }

    pub fn demand(self, live: &mut Registers) {
        if let Some(r) = self.write {
            live.set(r, false);
        }
        for r in self.reads.into_iter().flatten() {
            live.set(r, true);
        }
    }
}

/// Target PC of an admitted forward jump instruction, if any.
pub fn branch_target(i: Insn) -> Option<usize> {
    use Opcode::*;
    match i.op {
        Jmp | JTrue | JFalse | JUndefinedOrNull | JLt | JLte | JGt | JGte | JNlt | JNlte | JNgt
        | JNgte | JEq | JNeq | JStrictEq | JStrictNeq | JLtI | JLteI | JGtI | JGteI | JNltI
        | JNlteI | JNgtI | JNgteI | JEqI | JNeqI | JStrictEqI | JStrictNeqI => Some(i.imm as usize),
        _ => None,
    }
}

/// Whether an admitted instruction can fall through to `pc + 1`.
pub fn falls_through(op: Opcode) -> bool {
    !matches!(
        op,
        Opcode::Jmp | Opcode::Return | Opcode::ReturnUndefined | Opcode::Throw
    )
}

/// The common positive list. Operations that can expose the receiver require
/// a separate proof in `Fresh::advance`.
pub fn effect(i: Insn) -> Option<Effect> {
    use Opcode::*;
    let dest = Some(i.a);
    let none = [None; 2];
    let (reads, write) = match i.op {
        LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt | LoadConst
        | NewObject | NewObjectLit => (none, dest),
        Mov | GetField => ([Some(i.b), None], dest),
        StrictEq | StrictNeq => ([Some(i.b), Some(i.c)], dest),
        CheckInit | FinishObjectLit | Return | Throw | JTrue | JFalse | JUndefinedOrNull | JLtI
        | JLteI | JGtI | JGteI | JNltI | JNlteI | JNgtI | JNgteI | JEqI | JNeqI | JStrictEqI
        | JStrictNeqI => ([dest, None], None),
        DefineField | InitField | SetField | JLt | JLte | JGt | JGte | JNlt | JNlte | JNgt
        | JNgte | JEq | JNeq | JStrictEq | JStrictNeq => ([dest, Some(i.b)], None),
        DropLocal => ([dest, None], dest),
        Nop | Jmp | ReturnUndefined => (none, None),
        _ => return None,
    };
    Some(Effect {
        insn: i,
        reads,
        write,
    })
}

/// A set of physical locations. Its cardinality is the precise local count.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Registers([u64; 4]);

impl Registers {
    pub fn set(&mut self, r: u8, present: bool) {
        let word = &mut self.0[usize::from(r / 64)];
        let bit = 1 << (r % 64);
        if present {
            *word |= bit;
        } else {
            *word &= !bit;
        }
    }

    pub fn has(self, r: u8) -> bool {
        self.0[usize::from(r / 64)] & (1 << (r % 64)) != 0
    }

    pub fn count(self) -> usize {
        self.0.into_iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn single(self) -> Option<u8> {
        let mut iter = self.iter();
        let first = iter.next()?;
        iter.next().is_none().then_some(first)
    }

    pub fn is_empty(self) -> bool {
        self.0 == [0; 4]
    }

    pub fn intersects(self, other: Self) -> bool {
        self.0.into_iter().zip(other.0).any(|(x, y)| x & y != 0)
    }

    pub fn union(self, other: Self) -> Self {
        Self([
            self.0[0] | other.0[0],
            self.0[1] | other.0[1],
            self.0[2] | other.0[2],
            self.0[3] | other.0[3],
        ])
    }

    pub fn intersect(self, other: Self) -> Self {
        Self([
            self.0[0] & other.0[0],
            self.0[1] & other.0[1],
            self.0[2] & other.0[2],
            self.0[3] & other.0[3],
        ])
    }

    pub fn difference(self, other: Self) -> Self {
        Self([
            self.0[0] & !other.0[0],
            self.0[1] & !other.0[1],
            self.0[2] & !other.0[2],
            self.0[3] & !other.0[3],
        ])
    }

    pub fn iter(self) -> impl Iterator<Item = u8> {
        self.0.into_iter().enumerate().flat_map(|(word, mut bits)| {
            core::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                Some((word * 64) as u8 + bit as u8)
            })
        })
    }
}

#[derive(Clone, Copy)]
struct PendingLit {
    creator_pc: u32,
    reg: u8,
    next_slot: u8,
    total: u8,
}

/// Fixed-capacity under-approximation of proven own writable, enumerable,
/// configurable string data properties (`PropertyFlags::DEFAULT`) on one
/// fresh ordinary object.
#[derive(Clone, Copy)]
struct FieldSet {
    keys: [PropertyKey; MAX_TRACKED_FIELDS],
    len: u8,
}

impl FieldSet {
    const fn empty() -> Self {
        Self {
            keys: [PropertyKey::from_raw(0); MAX_TRACKED_FIELDS],
            len: 0,
        }
    }

    fn has(&self, key: PropertyKey) -> bool {
        self.keys[..usize::from(self.len)].contains(&key)
    }

    /// Record `key` if absent and capacity remains. Returns whether `key` is
    /// now tracked in this set.
    fn insert(&mut self, key: PropertyKey) -> bool {
        if self.has(key) {
            return true;
        }
        let len = usize::from(self.len);
        if len >= MAX_TRACKED_FIELDS {
            return false;
        }
        self.keys[len] = key;
        self.len += 1;
        true
    }

    fn intersect(self, other: Self) -> Self {
        let mut out = Self::empty();
        for &key in &self.keys[..usize::from(self.len)] {
            if other.has(key) {
                let _ = out.insert(key);
            }
        }
        out
    }
}

/// One fresh ordinary allocation.
///
/// For `NewObjectLit`, `lit` stays `Some` until every slot `0..total` is
/// initialized in order by `InitField` with distinct string keys and sealed
/// by the matching `FinishObjectLit`; until then no other read, alias,
/// overwrite, branch, or `DropLocal` of the object is admitted.
///
/// Once ready (`lit.is_none()`), `fields` holds proven own `DEFAULT` string
/// data properties and no field of the object holds the object itself.
#[derive(Clone, Copy)]
pub struct Fresh {
    alloc_pc: u16,
    owners: Registers,
    fields: FieldSet,
    lit: Option<PendingLit>,
}

impl Fresh {
    pub fn start(pc: u32, i: Insn) -> Option<Self> {
        if i.a == 0 || pc as usize >= MAX_CODE {
            return None;
        }
        let lit = match i.op {
            Opcode::NewObject => None,
            Opcode::NewObjectLit if (1..=MAX_TRACKED_FIELDS as u32).contains(&i.imm) => {
                Some(PendingLit {
                    creator_pc: pc,
                    reg: i.a,
                    next_slot: 0,
                    total: i.imm as u8,
                })
            }
            _ => return None,
        };
        let mut owners = Registers::default();
        owners.set(i.a, true);
        Some(Self {
            alloc_pc: pc as u16,
            owners,
            fields: FieldSet::empty(),
            lit,
        })
    }

    pub fn alloc_pc(&self) -> u16 {
        self.alloc_pc
    }

    pub fn owners(&self) -> Registers {
        self.owners
    }

    /// Remove dead aliases cleared on an incoming join edge.
    pub fn clear_owners(&mut self, cleared: Registers) {
        self.owners = self.owners.difference(cleared);
    }

    /// True once a `NewObjectLit` has finished all `InitField`s and
    /// `FinishObjectLit` (always true for `NewObject`).
    pub fn is_ready(&self) -> bool {
        self.lit.is_none()
    }

    /// Exact join at a forward CFG merge point. Both predecessors must share
    /// the same allocation site, have finished literal initialization, and
    /// agree on the exact physical holder set; own fields intersect.
    pub fn join(self, other: Self) -> Option<Self> {
        if self.alloc_pc != other.alloc_pc
            || self.lit.is_some()
            || other.lit.is_some()
            || self.owners != other.owners
        {
            return None;
        }
        Some(Self {
            alloc_pc: self.alloc_pc,
            owners: self.owners,
            fields: self.fields.intersect(other.fields),
            lit: None,
        })
    }

    /// Apply only the normal successor. Every read precedes the kill.
    /// Losing this proof permanently hands the allocation back to GC.
    pub fn advance(&mut self, step: Effect) -> Option<()> {
        use Opcode::*;
        let i = step.insn;
        if let Some(lit) = &mut self.lit {
            return match i.op {
                InitField
                    if i.a == lit.reg
                        && !self.owners.has(i.b)
                        && i.c == lit.next_slot
                        && lit.next_slot < lit.total
                        && matches!(i.key().kind(), KeyKind::String(_))
                        && !self.fields.has(i.key()) =>
                {
                    let inserted = self.fields.insert(i.key());
                    debug_assert!(inserted);
                    lit.next_slot += 1;
                    Some(())
                }
                FinishObjectLit
                    if i.a == lit.reg && lit.next_slot == lit.total && i.imm == lit.creator_pc =>
                {
                    self.lit = None;
                    Some(())
                }
                LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt
                | LoadConst | Mov | StrictEq | StrictNeq | CheckInit | Nop | GetField
                | SetField
                    if !step.reads_any(self.owners) && step.write != Some(lit.reg) =>
                {
                    Some(())
                }
                _ => None,
            };
        }

        let aliases = match i.op {
            Mov => self.owners.has(i.b),
            DefineField
                if self.owners.has(i.a)
                    && !self.owners.has(i.b)
                    && matches!(i.key().kind(), KeyKind::String(_)) =>
            {
                let _ = self.fields.insert(i.key());
                return Some(());
            }
            // Own data property read on the tracked object cannot invoke a
            // prototype getter or return the object itself (self-store is
            // forbidden). A read on any non-owner cannot observe or return
            // this strictly private object.
            GetField if self.owners.has(i.b) => {
                if !self.fields.has(i.key()) {
                    return None;
                }
                false
            }
            GetField => false,
            // Never store the tracked object into any field (self-store or
            // heap escape). Writing an existing own writable data property on
            // the tracked object cannot consult Object.prototype; writing a
            // missing property might invoke an inherited setter with `this`
            // and is rejected. Writing a non-owner value to a non-owner
            // receiver cannot observe or mutate the tracked object.
            SetField if self.owners.has(i.b) => return None,
            SetField if self.owners.has(i.a) => {
                if !self.fields.has(i.key()) {
                    return None;
                }
                return Some(());
            }
            SetField => return Some(()),
            // Pure non-coercing branches never invoke ToPrimitive or observe
            // the receiver even when an operand is an owner.
            Jmp | JTrue | JFalse | JUndefinedOrNull | JStrictEq | JStrictNeq | JStrictEqI
            | JStrictNeqI => return Some(()),
            // Coercing compare-jumps may invoke valueOf/toString/Symbol.toPrimitive
            // on an object operand; admit them only when no operand is an owner.
            JLt | JLte | JGt | JGte | JNlt | JNlte | JNgt | JNgte | JEq | JNeq | JLtI | JLteI
            | JGtI | JGteI | JNltI | JNlteI | JNgtI | JNgteI | JEqI | JNeqI => {
                if step.reads_any(self.owners) {
                    return None;
                }
                return Some(());
            }
            LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt | LoadConst
            | StrictEq | StrictNeq | CheckInit | Nop => false,
            _ => return None,
        };
        if let Some(r) = step.write {
            self.owners.set(r, aliases);
        }
        Some(())
    }

    pub fn unique(self, r: u8) -> bool {
        self.lit.is_none() && self.owners.single() == Some(r)
    }
}

/// Compact join-target state for forward-only CFG verification (omits
/// `PendingLit`, which cannot cross a branch or join).
#[derive(Clone, Copy)]
struct TargetEntry {
    owners: Registers,
    fields: FieldSet,
    pc: u16,
    alloc_pc: u16,
    active: bool,
}

const _: () = assert!(core::mem::size_of::<TargetEntry>() == 112);

impl TargetEntry {
    fn new(pc: u16, state: Option<Fresh>) -> Self {
        match state.filter(Fresh::is_ready) {
            Some(f) => Self {
                owners: f.owners,
                fields: f.fields,
                pc,
                alloc_pc: f.alloc_pc,
                active: true,
            },
            None => Self {
                owners: Registers::default(),
                fields: FieldSet::empty(),
                pc,
                alloc_pc: 0,
                active: false,
            },
        }
    }

    fn into_fresh(self) -> Option<Fresh> {
        self.active.then_some(Fresh {
            alloc_pc: self.alloc_pc,
            owners: self.owners,
            fields: self.fields,
            lit: None,
        })
    }

    fn merge(&mut self, incoming: Option<Fresh>) {
        let joined = match (self.into_fresh(), incoming.filter(Fresh::is_ready)) {
            (Some(a), Some(b)) => a.join(b),
            _ => None,
        };
        *self = Self::new(self.pc, joined);
    }
}

/// Descending-PC table of pending forward jump targets. Allocated lazily on
/// the first reachable forward jump so straight-line units pay 0 bytes.
struct TargetTable {
    entries: Vec<TargetEntry>,
    seen: usize,
}

impl TargetTable {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            seen: 0,
        }
    }

    fn take(&mut self, pc: u16) -> Option<Option<Fresh>> {
        if self.entries.last().is_some_and(|e| e.pc == pc) {
            Some(self.entries.pop().unwrap().into_fresh())
        } else {
            None
        }
    }

    fn deposit(&mut self, pc: u16, incoming: Option<Fresh>) -> Result<(), ()> {
        match self.entries.binary_search_by(|e| pc.cmp(&e.pc)) {
            Ok(idx) => {
                self.entries[idx].merge(incoming);
                Ok(())
            }
            Err(idx) => {
                if self.seen >= MAX_TARGETS {
                    return Err(());
                }
                self.entries.try_reserve(1).map_err(|_| ())?;
                self.entries.insert(idx, TargetEntry::new(pc, incoming));
                self.seen += 1;
                Ok(())
            }
        }
    }
}

/// Run once, after ordinary register checks, only on units containing a
/// consuming instruction. Never trust a compiler marker or an image hash.
///
/// Straight-line units run in one stack-only `O(N)` pass (0 B heap).
/// Forward-only branching units (`target > pc`) run in the same single `O(N)`
/// pass, lazily tracking up to `MAX_TARGETS` join states (`<= 7,168 B` /
/// `7.0 KiB` worst-case temporary capacity, 0 B retained).
pub(super) fn verify(unit: &CodeUnit) -> Result<(), u32> {
    if !eligible(unit) || unit.code.len() > MAX_CODE {
        return Err(0);
    }
    let mut active: Option<Fresh> = None;
    let mut reachable = true;
    let mut targets: Option<TargetTable> = None;
    let mut used_field_sites = Registers::default();
    let mut finished_lit_sites = Registers::default();

    for (pc, &i) in unit.code.iter().enumerate() {
        let at = pc as u32;
        if let Some(table) = &mut targets
            && let Some(incoming) = table.take(pc as u16)
        {
            if reachable {
                active = match (active.filter(Fresh::is_ready), incoming) {
                    (Some(a), Some(b)) => a.join(b),
                    _ => None,
                };
            } else {
                reachable = true;
                active = incoming;
            }
        }

        if matches!(
            i.op,
            Opcode::NewObjectLit | Opcode::GetField | Opcode::SetField
        ) && i.c != FIELD_NO_SITE
        {
            if used_field_sites.has(i.c) {
                return Err(at);
            }
            used_field_sites.set(i.c, true);
        }
        if i.op == Opcode::FinishObjectLit {
            let creator = unit.code[i.imm as usize];
            if creator.c != FIELD_NO_SITE {
                if finished_lit_sites.has(creator.c) {
                    return Err(at);
                }
                finished_lit_sites.set(creator.c, true);
            }
        }

        if let Some(target) = branch_target(i) {
            if target <= pc {
                return Err(at);
            }
            let step = effect(i).ok_or(at)?;
            if reachable {
                if let Some(p) = &mut active
                    && p.advance(step).is_none()
                {
                    active = None;
                }
                let table = targets.get_or_insert_with(TargetTable::new);
                table.deposit(target as u16, active).map_err(|()| at)?;
                if !falls_through(i.op) {
                    active = None;
                    reachable = false;
                }
            }
            continue;
        }

        if !reachable {
            if i.op == Opcode::DropLocal {
                return Err(at);
            }
            effect(i).ok_or(at)?;
            continue;
        }

        match i.op {
            Opcode::NewObject | Opcode::NewObjectLit => active = Fresh::start(at, i),
            Opcode::DropLocal => {
                if !active.take().is_some_and(|p| p.unique(i.a)) {
                    return Err(at);
                }
            }
            Opcode::Return | Opcode::ReturnUndefined | Opcode::Throw => {
                active = None;
                reachable = false;
            }
            _ => {
                let step = effect(i).ok_or(at)?;
                if let Some(p) = &mut active
                    && p.advance(step).is_none()
                {
                    active = None;
                }
            }
        }
    }
    Ok(())
}
