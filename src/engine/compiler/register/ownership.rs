//! Compute exact local multiplicities in the final register program.
//! The interpreter needs only the uncancelled last decrement.

use oxide_core::bytecode::local_rc::{Fresh, Registers, effect, eligible};
use oxide_core::{CodeUnit, Insn, Opcode};

const MAX_CODE: usize = 4096;
const MAX_INSERTIONS: usize = 64;

struct End {
    before: usize,
    holders: Registers,
}

/// Reads use the previous value even if the operation writes its input.
/// At a boundary all remaining physical holders must be dead in the suffix.
fn last_owner(code: &[Insn], start: usize, end: usize, live: Registers) -> Option<End> {
    let mut object = Fresh::start(code[start])?;
    for (pc, &insn) in code.iter().enumerate().take(end).skip(start + 1) {
        let previous = object.owners();
        let step = effect(insn)?;
        object.advance(step)?;
        if object.owners() == Registers::default() {
            // An ordinary kill may follow a drop. A final read writing
            // its own source still needs the object during the operation.
            if step.reads_any(previous) {
                return None;
            }
            return Some(End {
                before: pc,
                holders: previous,
            });
        }
    }
    let holders = object.owners();
    (!holders.intersects(live)).then_some(End {
        before: end,
        holders,
    })
}

fn plan(code: &[Insn]) -> Option<(Vec<End>, usize)> {
    let (last, prefix) = code.split_last()?;
    let mut live = Registers::default();
    match last.op {
        Opcode::Return => live.set(last.a, true),
        Opcode::ReturnUndefined => {}
        _ => return None,
    }
    let mut boundary = prefix.len();
    let mut live_out = live;
    let mut ends = Vec::new();
    let mut added = 0;
    let budget = code.len().div_ceil(4).min(MAX_INSERTIONS);
    for (pc, &i) in prefix.iter().enumerate().rev() {
        if matches!(
            i.op,
            Opcode::Return | Opcode::ReturnUndefined | Opcode::DropLocal
        ) {
            return None;
        }
        effect(i)?.demand(&mut live);
        if i.op == Opcode::NewObject {
            if let Some(end) = last_owner(code, pc, boundary, live_out) {
                let cost = end.holders.iter().count();
                if added + cost <= budget {
                    ends.try_reserve(1).ok()?;
                    ends.push(end);
                    added += cost;
                }
            }
            boundary = pc;
            live_out = live;
        }
    }
    (!ends.is_empty()).then_some((ends, added))
}

pub(super) fn optimize(unit: &mut CodeUnit) {
    let code = &*unit.code;
    if !eligible(unit) || code.len() > MAX_CODE || !code.iter().any(|i| i.op == Opcode::NewObject) {
        return;
    }
    let Some((ends, added)) = plan(code) else {
        return;
    };
    let mut out = Vec::new();
    if out.try_reserve_exact(code.len() + added).is_err() {
        return;
    }
    let mut cursor = 0;
    for end in ends.iter().rev() {
        out.extend_from_slice(&code[cursor..end.before]);
        let mut holders = end.holders.iter().peekable();
        while let Some(r) = holders.next() {
            let op = if holders.peek().is_some() {
                Opcode::LoadUndefined
            } else {
                Opcode::DropLocal
            };
            out.push(Insn::new(op, r, 0, 0, 0));
        }
        cursor = end.before;
    }
    out.extend_from_slice(&code[cursor..]);
    debug_assert_eq!(out.len(), code.len() + added);
    if !unit.positions().is_empty() {
        let mut changes = ends.iter().rev().peekable();
        let mut shift = 0;
        for pos in &mut unit.metadata_mut().positions {
            while let Some(edit) = changes.next_if(|e| e.before <= pos.pc as usize) {
                shift += edit.holders.iter().count() as u32;
            }
            pos.pc += shift;
        }
    }
    unit.code = out.into();
}
