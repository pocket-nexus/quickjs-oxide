//! The common instruction contract for the host compiler and the core.
//! Hints affect optimization eligibility only. Never trust an interval's
//! contents or assume its end has zero owners.

use super::{Insn, Opcode};
use crate::Value;

/// A local interval is bounded even in hand-built code.
pub const MAX_STEPS: usize = 64;
const VERSION: u8 = 0xc1;

/// Empty NewObject's ACount format leaves b and c unused. The ordinary
/// instruction, including its slot reservation, remains executable as is.
pub fn mark(allocation: &mut Insn, steps: usize) {
    if allocation.op == Opcode::NewObject && allocation.imm == 0 && (1..=MAX_STEPS).contains(&steps)
    {
        allocation.b = steps as u8;
        allocation.c = VERSION;
    }
}

pub fn length(allocation: Insn) -> Option<usize> {
    let count = usize::from(allocation.b);
    (allocation.op == Opcode::NewObject
        && allocation.imm == 0
        && allocation.c == VERSION
        && (1..=MAX_STEPS).contains(&count))
    .then_some(count)
}

/// The closed set of register operations allowed between creation and
/// retirement. No heap publication, callback, allocation or transfer of
/// control. A failed check must leave the PC at the check.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Copy {
        to: u8,
        from: u8,
    },
    Swap(u8, u8),
    Primitive {
        to: u8,
        value: Value,
    },
    Compare {
        to: u8,
        left: u8,
        right: u8,
        equal: bool,
    },
    Check(u8),
    Nop,
}

impl Step {
    pub fn decode(insn: Insn) -> Option<Self> {
        use Opcode::*;
        let Insn { op, a, b, c, .. } = insn;
        let value = match op {
            Mov => return Some(Self::Copy { to: a, from: b }),
            Swap => return Some(Self::Swap(a, b)),
            StrictEq | StrictNeq => {
                return Some(Self::Compare {
                    to: a,
                    left: b,
                    right: c,
                    equal: op == StrictEq,
                });
            }
            CheckInit => return Some(Self::Check(a)),
            Nop => return Some(Self::Nop),
            LoadUndefined => Value::UNDEFINED,
            LoadNull => Value::NULL,
            LoadTrue => Value::TRUE,
            LoadFalse => Value::FALSE,
            LoadInt => Value::int32(insn.int()),
            LoadEmpty => Value::EMPTY,
            _ => return None,
        };
        Some(Self::Primitive { to: a, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_only_uses_unassigned_bytes_on_the_empty_allocation() {
        let new = Insn::new(Opcode::NewObject, 11, 0, 0, 0);
        let mut i = new;
        for count in [0, MAX_STEPS + 1, usize::MAX] {
            mark(&mut i, count);
            assert_eq!(i, new);
        }
        mark(&mut i, MAX_STEPS);
        assert_eq!((i.a, i.imm, length(i)), (11, 0, Some(MAX_STEPS)));
        for malformed in [
            Insn {
                op: Opcode::NewObjectLit,
                ..i
            },
            Insn { imm: 1, ..i },
            Insn { b: 0, ..i },
            Insn { b: u8::MAX, ..i },
            Insn { c: i.c ^ 1, ..i },
        ] {
            assert_eq!(length(malformed), None);
        }
    }
}
