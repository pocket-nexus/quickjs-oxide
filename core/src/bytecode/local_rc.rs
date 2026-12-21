//! Register facts shared by the lowering and the publication validator.
//! No runtime state or JS execution here. Proofs start at ordinary object
//! allocations (`NewObject` / `NewObjectLit`) and end before the next
//! allocation or return.

use super::{CodeUnit, Insn, NO_SPILL, Opcode, flags};
use crate::vm::ic::FIELD_NO_SITE;
use crate::{KeyKind, PropertyKey};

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

/// The common positive list. In particular there is no entry into the
/// middle of a lifetime. Operations that can expose the receiver require
/// a separate proof in Fresh::advance.
pub fn effect(i: Insn) -> Option<Effect> {
    use Opcode::*;
    let dest = Some(i.a);
    let none = [None; 2];
    let (reads, write) = match i.op {
        LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt | LoadConst
        | NewObject | NewObjectLit => (none, dest),
        Mov | GetField => ([Some(i.b), None], dest),
        StrictEq | StrictNeq => ([Some(i.b), Some(i.c)], dest),
        CheckInit | FinishObjectLit | Return => ([dest, None], None),
        DefineField | InitField | SetField => ([dest, Some(i.b)], None),
        DropLocal => ([dest, None], dest),
        Nop | ReturnUndefined => (none, None),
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

    pub fn intersects(self, other: Self) -> bool {
        self.0.into_iter().zip(other.0).any(|(x, y)| x & y != 0)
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
}

/// One fresh ordinary allocation.
///
/// For `NewObjectLit`, `lit` stays `Some` until every slot `0..total` is
/// initialized in order by `InitField` with distinct string keys and sealed
/// by the matching `FinishObjectLit`; until then no other read, alias,
/// overwrite, or `DropLocal` of the object is admitted.
///
/// Once ready (`lit.is_none()`), `fields` holds proven own `DEFAULT` string
/// data properties and no field of the object holds the object itself.
#[derive(Clone, Copy)]
pub struct Fresh {
    owners: Registers,
    fields: FieldSet,
    lit: Option<PendingLit>,
}

impl Fresh {
    pub fn start(pc: u32, i: Insn) -> Option<Self> {
        if i.a == 0 {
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
            owners,
            fields: FieldSet::empty(),
            lit,
        })
    }

    pub fn owners(&self) -> Registers {
        self.owners
    }

    /// True once a `NewObjectLit` has finished all `InitField`s and
    /// `FinishObjectLit` (always true for `NewObject`).
    pub fn is_ready(&self) -> bool {
        self.lit.is_none()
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

/// Run once, after ordinary register checks, only on units containing a
/// consuming instruction. Never trust a compiler marker or an image hash.
pub(super) fn verify(unit: &CodeUnit) -> Result<(), u32> {
    if !eligible(unit) {
        return Err(0);
    }
    let mut active = None;
    let mut used_field_sites = Registers::default();
    let mut finished_lit_sites = Registers::default();
    for (pc, &i) in unit.code.iter().enumerate() {
        let at = pc as u32;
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
        match i.op {
            Opcode::NewObject | Opcode::NewObjectLit => active = Fresh::start(at, i),
            Opcode::DropLocal => {
                if !active.take().is_some_and(|p| p.unique(i.a)) {
                    return Err(at);
                }
            }
            Opcode::Return | Opcode::ReturnUndefined if pc + 1 == unit.code.len() => {}
            Opcode::Return | Opcode::ReturnUndefined => return Err(at),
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
