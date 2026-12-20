//! A bounded liveness proof over the actual bytecode. No code-unit annotations,
//! dynamic bitmap or assumption about the source compiler's temporary names.

use crate::bytecode::{CodeUnit, Insn, Opcode};
use crate::{Heap, ObjectId, Value};

/// All paths must kill the register before reading it. The enclosing
/// initializer already excluded handlers, captured arguments and suspension.
/// A back edge costs budget like every other edge. Exhaustion is a miss.
fn dead_after(unit: &CodeUnit, reg: u8, mut pc: usize) -> bool {
    use Opcode::*;
    if u16::from(reg) <= unit.parameter_count {
        return false;
    }
    let mut pending = [0usize; 2];
    let mut len = 0;
    for _ in 0..32 {
        let Some(&i) = unit.code.get(pc) else {
            return false;
        };
        pc += 1;
        let killed = match i.op {
            Nop => false,
            CheckInit if i.a != reg => false,
            Return if i.a != reg => true,
            ReturnUndefined => true,
            LoadInt | LoadTrue | LoadFalse | LoadUndefined | LoadNull | LoadEmpty | LoadConst => {
                i.a == reg
            }
            NewObject | NewObjectLit if i.a == reg => true,
            Mov | GetField | Inc | Dec | AddI | SubI | MulI if i.b != reg => i.a == reg,
            Add | Sub | Mul | Div if i.b != reg && i.c != reg => i.a == reg,
            Jmp | JmpBack => {
                pc = i.imm as usize;
                false
            }
            JTrue | JFalse | JUndefinedOrNull if i.a != reg && len < pending.len() => {
                pending[len] = i.imm as usize;
                len += 1;
                false
            }
            JLt | JLte | JGt | JGte | JNlt | JNlte | JNgt | JNgte
                if i.a != reg && i.b != reg && len < pending.len() =>
            {
                pending[len] = i.imm as usize;
                len += 1;
                false
            }
            _ => return false,
        };
        if killed {
            if len == 0 {
                return true;
            }
            len -= 1;
            pc = pending[len];
        }
    }
    false
}

/// A field of an admitted record is an immediate own data property. No
/// prototype traversal, getter, conversion, cache fill or allocation.
fn own_value(heap: &Heap, id: ObjectId, i: Insn) -> Option<Value> {
    let (slot, _) = heap.lookup_own(id, i.key())?;
    Some(heap.get_slot(id, slot))
}

/// Execute only after all checks. Return the net owner delta and the number
/// of instructions already executed. A miss leaves every operand unchanged.
pub(super) fn execute(
    heap: &mut Heap,
    unit: &CodeUnit,
    base: usize,
    pc: usize,
    id: ObjectId,
    i: Insn,
) -> Option<(i8, usize)> {
    use Opcode::*;
    let owner = Value::object(id);
    let regs = &heap.vm.registers[base..base + usize::from(unit.register_count)];
    let read = |r: u8| regs[usize::from(r)];
    if !matches!(i.op, Mov | GetField) || i.a == i.b || read(i.b) != owner {
        return None;
    }
    let (dst, value, drop, step) = if dead_after(unit, i.b, pc + 1) {
        if i.op == Mov {
            heap.precise_rc.stats.moves += 1;
            (i.a, owner, i.b, 1)
        } else {
            let value = own_value(heap, id, i)?;
            heap.precise_rc.stats.last_reads += 1;
            (i.a, value, i.b, 1)
        }
    } else {
        // Mov tmp, src; [one successful TDZ guard]; GetField out, tmp.
        // Borrow src for the read without ever publishing a second owner.
        if i.op != Mov || u16::from(i.a) <= unit.parameter_count {
            return None;
        }
        let mut next = pc + 1;
        let guard = *unit.code.get(next)?;
        if guard.op == CheckInit && guard.a != i.a && !read(guard.a).is_empty() {
            next += 1;
        }
        let get = unit.resolve(*unit.code.get(next)?);
        if get.op != GetField || get.b != i.a || (get.a != i.a && !dead_after(unit, i.a, next + 1))
        {
            return None;
        }
        let value = own_value(heap, id, get)?;
        heap.precise_rc.stats.borrows += 1;
        (get.a, value, i.a, next + 1 - pc)
    };
    let delta = i8::from(value == owner)
        - i8::from(read(dst) == owner)
        - i8::from(drop != dst && read(drop) == owner);
    let regs = &mut heap.vm.registers[base..];
    regs[usize::from(dst)] = value;
    if drop != dst {
        regs[usize::from(drop)] = Value::UNDEFINED;
    }
    Some((delta, step))
}
