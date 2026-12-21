//! P2 rewrites only unpublished straight-line code. Keep a liveness
//! bitset at each allocation boundary, never a per-PC register file.
//! No VM instruction or execution mode is specific to this pass.

use super::{Lifetime, Owners, Step, local_rc, ownership};
use oxide_core::{CodeUnit, Insn, Opcode};

#[derive(Clone, Copy, Default)]
struct Live([u64; 4]);

impl Live {
    fn has(self, r: u8) -> bool {
        self.0[usize::from(r / 64)] & (1 << (r % 64)) != 0
    }

    fn set(&mut self, r: u8, live: bool) {
        let word = &mut self.0[usize::from(r / 64)];
        let mask = 1 << (r % 64);
        if live {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Inputs are still required when a result overwrites its own source.
    fn before(mut self, step: Step) -> Self {
        let (reads, writes) = operands(step);
        for r in writes.into_iter().flatten() {
            self.set(r, false);
        }
        for r in reads.into_iter().flatten() {
            self.set(r, true);
        }
        self
    }
}

type Operands = [Option<u8>; 2];

fn operands(step: Step) -> (Operands, Operands) {
    let none = [None; 2];
    let one = |r| [Some(r), None];
    let two = |a, b| [Some(a), Some(b)];
    match step {
        Step::Copy { to, from } => (one(from), one(to)),
        Step::Swap(a, b) => (two(a, b), two(a, b)),
        Step::Primitive { to, .. } => (none, one(to)),
        Step::Compare {
            to, left, right, ..
        } => (two(left, right), one(to)),
        Step::Check(r) => (one(r), none),
        Step::Nop => (none, none),
    }
}

struct Region {
    start: usize,
    end: usize,
    live_out: Live,
}

/// Only a return at the end is allowed. All other control transfers,
/// hidden inputs and unmodeled instructions invalidate the whole pass.
fn regions(code: &[Insn], sites: usize) -> Option<Vec<Region>> {
    let (last, prefix) = code.split_last()?;
    let mut live = Live::default();
    match last.op {
        Opcode::Return => live.set(last.a, true),
        Opcode::ReturnUndefined => {}
        _ => return None,
    }
    let mut result = Vec::new();
    result.try_reserve_exact(sites).ok()?;
    let mut end = prefix.len();
    let mut live_out = live;
    for (start, &insn) in prefix.iter().enumerate().rev() {
        if insn.op == Opcode::NewObject && insn.imm == 0 {
            if result.len() == sites {
                return None;
            }
            result.push(Region {
                start,
                end,
                live_out,
            });
            live.set(insn.a, false);
            end = start;
            live_out = live;
        } else {
            live = live.before(Step::decode(insn)?);
        }
    }
    Some(result)
}

fn live_in(body: &[Insn], out: Live) -> Option<Live> {
    body.iter()
        .rev()
        .try_fold(out, |live, &i| Some(live.before(Step::decode(i)?)))
}

/// A transfer must not extend the lifetime of a previous heap value.
/// Look back through at most one interval. A miss just keeps the copy.
fn known_primitive(prefix: &[Insn], r: u8) -> bool {
    for &insn in prefix.iter().rev().take(local_rc::MAX_STEPS) {
        let Some(step) = Step::decode(insn) else {
            return false;
        };
        if operands(step).1.contains(&Some(r)) {
            return matches!(step, Step::Primitive { .. } | Step::Compare { .. });
        }
    }
    false
}

/// Redirect reads only up to a redefinition of either place. A write to
/// the source can end a borrow only if the copy is dead at that point.
fn borrow(body: &mut [Insn], from: u8, to: u8, out: Live) -> Option<()> {
    let mut limit = body.len();
    let mut killed = false;
    for (pc, &insn) in body.iter().enumerate() {
        let step = Step::decode(insn)?;
        let (reads, writes) = operands(step);
        if reads.contains(&Some(to)) && !matches!(step, Step::Compare { .. }) {
            return None;
        }
        killed = writes.contains(&Some(to));
        if killed || writes.contains(&Some(from)) {
            limit = pc + 1;
            break;
        }
    }
    if !killed && live_in(&body[limit..], out)?.has(to) {
        return None;
    }
    for insn in &mut body[..limit] {
        if matches!(insn.op, Opcode::StrictEq | Opcode::StrictNeq) {
            for r in [&mut insn.b, &mut insn.c] {
                if *r == to {
                    *r = from;
                }
            }
        }
    }
    Some(())
}

fn clear(r: u8) -> Insn {
    Insn::new(Opcode::LoadUndefined, r, 0, 0, 0)
}

/// Start with just the first copy directly after an allocation. All
/// subsequent copies still use P1's exact location count.
fn shorten(prefix: &[Insn], dst: u8, body: &mut [Insn], out: Live) {
    let Some((first, tail)) = body.split_first_mut() else {
        return;
    };
    let Some(Step::Copy { to, from }) = Step::decode(*first) else {
        return;
    };
    if from != dst || to == from {
        return;
    }
    let Some(live) = live_in(tail, out) else {
        return;
    };
    if !live.has(from) && live.has(to) && known_primitive(prefix, to) {
        *first = Insn::new(Opcode::Swap, to, from, 0, 0);
    } else if borrow(tail, from, to, out).is_some() {
        // Preserve the kill of the previous destination even in Off mode.
        *first = clear(to);
    }
}

/// Reproject after shortening. Explicit clears are ordinary writes too.
/// Do not trust a logical last use to kill a surviving physical input.
fn finish(code: &mut Vec<Insn>, start: usize, out: Live, capacity: usize) -> Option<()> {
    let mut owners = Owners::new(code[start].a);
    for pc in start + 1..code.len() {
        owners.step(code[pc])?;
        if !owners.0.contains(&true) {
            local_rc::mark(&mut code[start], pc - start);
            return Some(());
        }
    }
    for r in 0..=u8::MAX {
        if owners.0[r as usize] {
            if out.has(r) || code.len() >= capacity {
                return None;
            }
            let insn = clear(r);
            owners.step(insn)?;
            code.push(insn);
        }
    }
    let steps = code.len() - start - 1;
    debug_assert!(!owners.0.contains(&true));
    local_rc::mark(&mut code[start], steps);
    Some(())
}

/// Stage all replacements off to the side. Only insert at a boundary, so
/// the offsets of existing instructions are piecewise constant.
fn edited(unit: &CodeUnit, origins: &[usize], plans: &[Lifetime]) -> Option<Edits> {
    let original = &*unit.code;
    if original.len() > ownership::MAX_CODE
        || unit.has(oxide_core::bytecode::flags::ARGUMENTS)
        || !unit.captures.is_empty()
        || !unit.direct_eval_sites().is_empty()
        || !origins.is_sorted()
    {
        return None;
    }
    let windows = regions(original, plans.len())?;
    // Future edits can only read the allocation's own result or exchange
    // it with a known primitive. They cannot introduce a new incoming
    // object dependency at an earlier boundary.
    let growth = original.len().div_ceil(4).min(local_rc::MAX_STEPS);
    let mut code = Vec::new();
    let mut shifts = Vec::new();
    code.try_reserve_exact(original.len() + growth).ok()?;
    shifts.try_reserve_exact(growth).ok()?;
    let mut cursor = 0;
    for Region {
        start,
        end,
        live_out,
    } in windows.into_iter().rev()
    {
        code.extend_from_slice(&original[cursor..start]);
        cursor = start;
        let id = plans
            .binary_search_by_key(&origins[start], |plan| plan.start.0)
            .ok()?;
        if end - start - 1 > local_rc::MAX_STEPS
            || plans[id].last_demand.is_none_or(|pc| pc.0 >= origins[end])
        {
            continue;
        }
        let at = code.len();
        let budget = (end + growth).min(at + 1 + local_rc::MAX_STEPS);
        code.extend_from_slice(&original[start..end]);
        let (prefix, interval) = code.split_at_mut(at);
        shorten(prefix, interval[0].a, &mut interval[1..], live_out);
        let before = code.len();
        if finish(&mut code, at, live_out, budget).is_none() {
            // Keep this entire P1 interval including its original hint.
            code.truncate(at);
            continue;
        }
        if code.len() > before {
            shifts.push((end as u32, (code.len() - end) as u32));
        }
        cursor = end;
    }
    code.extend_from_slice(&original[cursor..]);
    if code == original {
        return None;
    }
    Some(Edits { code, shifts })
}

struct Edits {
    code: Vec<Insn>,
    /// Original boundary PC and cumulative instruction growth there.
    shifts: Vec<(u32, u32)>,
}

pub(super) fn rewrite(unit: &mut CodeUnit, origins: &[usize], plans: &[Lifetime]) {
    let Some(Edits { code, shifts }) = edited(unit, origins, plans) else {
        return;
    };
    if !shifts.is_empty() && !unit.positions().is_empty() {
        for position in &mut unit.metadata_mut().positions {
            let count = shifts.partition_point(|&(boundary, _)| boundary <= position.pc);
            if count > 0 {
                position.pc += shifts[count - 1].1;
            }
        }
    }
    unit.code = code.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suffix_can_keep_a_place_alive_across_an_allocation() {
        let allocation = Insn::new(Opcode::NewObject, 7, 0, 0, 0);
        let code = [
            allocation,
            Insn::new(Opcode::Mov, 255, 7, 0, 0),
            allocation,
            Insn::new(Opcode::CheckInit, 255, 0, 0, 0),
            Insn::new(Opcode::Return, 7, 0, 0, 0),
        ];
        let windows = regions(&code, 2).unwrap();
        let first = &windows[1];
        assert!(first.live_out.has(255));
        assert!(!first.live_out.has(7));
        assert!(regions(&code, 1).is_none());
        let mut jump = code;
        jump[3] = Insn::new(Opcode::Jmp, 0, 0, 0, 4);
        assert!(regions(&jump, 2).is_none());
    }

    #[test]
    fn no_borrow_across_a_required_check_or_swap() {
        for op in [Opcode::CheckInit, Opcode::Swap, Opcode::Mov] {
            let mut tail = [
                Insn::new(Opcode::StrictEq, 3, 1, 2, 0),
                Insn::new(op, 2, 2, 0, 0),
            ];
            let original = tail;
            assert!(borrow(&mut tail, 1, 2, Live::default()).is_none());
            assert_eq!(tail, original);
        }
    }

    #[test]
    fn exhausting_growth_discards_the_shortened_copy_and_every_clear() {
        use crate::engine::code::bytecode::Instruction::*;
        use oxide_core::bytecode::{CodeBuilder, builder::UnitLayout};
        let stack = [
            Object,
            PutLocal(0),
            GetLocal(0),
            PutLocal(1),
            GetLocal(0),
            PutLocal(2),
            GetLocal(0),
            PutLocal(3),
            PushTrue,
            Return,
        ];
        let depths = [0, 1, 0, 1, 0, 1, 0, 1, 0, 1].map(Some);
        let plans = ownership::analyze(&stack, &depths, 4).unwrap();
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        for to in 2..=4 {
            b.ab(Opcode::Mov, to, 1);
        }
        b.a(Opcode::LoadTrue, 5);
        b.a(Opcode::Return, 5);
        let mut unit = b.finish(UnitLayout {
            register_count: 6,
            ..Default::default()
        });
        // The first unused copy can be removed, but three holders remain
        // and the whole function can grow by at most two instructions.
        let original = unit.clone();
        rewrite(&mut unit, &[0, 3, 5, 7, 8, 9], &plans);
        assert_eq!(unit, original);
    }
}
