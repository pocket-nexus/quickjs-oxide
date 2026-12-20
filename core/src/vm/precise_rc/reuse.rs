//! Destructive update for one closed replacement sequence. Require a single
//! private owner, the same named data slots in the same order, and a checked
//! integer computation. All observations and all possible misses precede the
//! first write. No register can observe the old identity after the commit.

use crate::bytecode::{CodeUnit, Insn, Opcode};
use crate::heap::atom::KeyKind;
use crate::{Heap, ObjectId, Value};

pub(super) fn replace(
    heap: &mut Heap,
    unit: &CodeUnit,
    base: usize,
    start: usize,
    id: ObjectId,
) -> Option<usize> {
    use Opcode::*;
    let code = &unit.code;
    let get = |idx: usize| -> Option<Insn> { Some(unit.resolve(*code.get(idx)?)) };
    let create = code[start];
    if create.op != NewObject || create.imm != 1 || u16::from(create.a) <= unit.parameter_count {
        return None;
    }
    let new = create.a;
    let mut pc = start + 1;
    let guard = get(pc)?;
    if guard.op == CheckInit {
        pc += 1;
    }
    let copy = get(pc)?;
    if copy.op == CopyData {
        pc += 1;
    }
    let read = get(pc)?;
    let old = read.b;
    let tmp = read.a;
    if read.op != GetField
        || u16::from(tmp) <= unit.parameter_count
        || u16::from(old) <= unit.parameter_count
        || old == new
        || tmp == old
        || tmp == new
        || heap.vm.registers[base + usize::from(old)] != Value::object(id)
        || (guard.op == CheckInit && guard.a != old)
    {
        return None;
    }
    let mut shape = heap.shape(heap.shape_of(id));
    if copy.op == CopyData {
        if copy.a != new || copy.b != old {
            return None;
        }
    } else if shape.count != 1 {
        return None;
    }
    while shape.count != 0 {
        if !matches!(shape.key.kind(), KeyKind::String(_)) {
            return None;
        }
        shape = heap.shape(shape.parent?);
    }
    let op = get(pc + 1)?;
    let define = get(pc + 2)?;
    let assign = get(pc + 3)?;
    if op.op != AddI
        || op.a != tmp
        || op.b != tmp
        || define.op != DefineField
        || define.a != new
        || define.b != tmp
        || assign.op != Mov
        || assign.a != old
        || assign.b != new
    {
        return None;
    }
    // With spread all keys are already present and keep their order.
    // Without it the sole property also has to be the destination key.
    let (from, _) = heap.lookup_own(id, read.key())?;
    let (to, _) = heap.lookup_own(id, define.key())?;
    let value = Value::int32(heap.get_slot(id, from).as_int32()?.checked_add(op.int())?);

    // The following Mov is still dispatched, including the normal last-use
    // decision. Up to it no branch, handler, poll or other observer intervenes.
    heap.set_slot(id, to, value);
    let regs = &mut heap.vm.registers[base..];
    regs[usize::from(tmp)] = value;
    regs[usize::from(new)] = Value::object(id);
    regs[usize::from(old)] = Value::UNDEFINED;
    Some(pc + 3 - start)
}
