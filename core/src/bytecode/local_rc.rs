//! Register facts shared by the lowering and the publication validator.
//! No runtime state or JS execution here. Proofs start at NewObject and
//! end before the next allocation or return.

use super::{CodeUnit, Insn, NO_SPILL, Opcode, flags};
use crate::{KeyKind, PropertyKey};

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
        LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt | NewObject => {
            (none, dest)
        }
        Mov | GetField => ([Some(i.b), None], dest),
        StrictEq | StrictNeq => ([Some(i.b), Some(i.c)], dest),
        CheckInit | Return => ([dest, None], None),
        DefineField => ([dest, Some(i.b)], None),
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

/// One fresh allocation. The proof tracks at most one successful own
/// data definition. A definition cannot store the receiver into itself.
#[derive(Clone, Copy)]
pub struct Fresh {
    owners: Registers,
    field: Option<PropertyKey>,
}

impl Fresh {
    pub fn start(i: Insn) -> Option<Self> {
        if i.op != Opcode::NewObject || i.imm > 1 || i.a == 0 {
            return None;
        }
        let mut owners = Registers::default();
        owners.set(i.a, true);
        Some(Self {
            owners,
            field: None,
        })
    }

    pub fn owners(&self) -> Registers {
        self.owners
    }

    /// Apply only the normal successor. Every read precedes the kill.
    /// Losing this proof permanently hands the allocation back to GC.
    pub fn advance(&mut self, step: Effect) -> Option<()> {
        use Opcode::*;
        let i = step.insn;
        let aliases = match i.op {
            Mov => self.owners.has(i.b),
            DefineField
                if self.owners.has(i.a)
                    && !self.owners.has(i.b)
                    && self.field.is_none()
                    && matches!(i.key().kind(), KeyKind::String(_)) =>
            {
                self.field = Some(i.key());
                return Some(());
            }
            // Successful DefineField on this ordinary receiver created
            // an own data property. No intervening mutation can remove it.
            GetField if self.owners.has(i.b) && self.field == Some(i.key()) => false,
            LoadEmpty | LoadUndefined | LoadNull | LoadTrue | LoadFalse | LoadInt | StrictEq
            | StrictNeq | CheckInit | Nop => false,
            _ => return None,
        };
        if let Some(r) = step.write {
            self.owners.set(r, aliases);
        }
        Some(())
    }

    pub fn unique(self, r: u8) -> bool {
        self.owners.single() == Some(r)
    }
}

/// Run once, after ordinary register checks, only on units containing a
/// consuming instruction. Never trust a compiler marker or an image hash.
pub(super) fn verify(unit: &CodeUnit) -> Result<(), u32> {
    if !eligible(unit) {
        return Err(0);
    }
    let mut active = None;
    for (pc, &i) in unit.code.iter().enumerate() {
        let at = pc as u32;
        match i.op {
            Opcode::NewObject => active = Fresh::start(i),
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
