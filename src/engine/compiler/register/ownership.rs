//! Compute exact local multiplicities in the final register program.
//! Fold only directly provable Move/Borrow copies; hand all remaining
//! shared lifetimes to P1 and emit `DropLocal` right after the last read.

use oxide_core::bytecode::local_rc::{Fresh, Registers, effect, eligible};
use oxide_core::{CodeUnit, Insn, Opcode};

const MAX_CODE: usize = 4096;
const MAX_INSERTIONS: usize = 64;

#[derive(Clone, Copy)]
enum Release {
    /// Clear non-final holders and consume the last holder before `before`.
    Insert { before: usize, holders: Registers },
    /// Replace a dead, non-throwing constant overwrite of the sole holder.
    Replace { at: usize, reg: u8 },
}

impl Release {
    fn added_insns(self) -> usize {
        match self {
            Self::Insert { holders, .. } => holders.count(),
            Self::Replace { .. } => 0,
        }
    }
}

/// Fill `out[pc]` with the live registers immediately after `code[pc]` and
/// return the live registers entering `code[0]`.
fn compute_live_after(
    code: &[Insn],
    deleted: &[bool],
    live_out: Registers,
    out: &mut Vec<Registers>,
) -> Registers {
    out.clear();
    out.resize(code.len(), Registers::default());
    let mut live = live_out;
    for pc in (0..code.len()).rev() {
        out[pc] = live;
        if !deleted[pc] {
            effect(code[pc])
                .expect("admitted straight-line instruction")
                .demand(&mut live);
        }
    }
    live
}

fn is_alloc(op: Opcode) -> bool {
    matches!(op, Opcode::NewObject | Opcode::NewObjectLit)
}

/// Whether reads of `old` in `insn` may be redirected to another register
/// holding the identical JS value (never `CheckInit`, `Return`, or field values).
fn can_redirect_read(insn: Insn, old: u8) -> bool {
    match insn.op {
        Opcode::StrictEq | Opcode::StrictNeq => true,
        Opcode::GetField | Opcode::Mov => insn.b == old,
        Opcode::DefineField | Opcode::SetField => insn.a == old && insn.b != old,
        _ => false,
    }
}

fn redirect_read(insn: &mut Insn, old: u8, new_reg: u8) {
    match insn.op {
        Opcode::StrictEq | Opcode::StrictNeq => {
            if insn.b == old {
                insn.b = new_reg;
            }
            if insn.c == old {
                insn.c = new_reg;
            }
        }
        Opcode::GetField | Opcode::Mov => {
            if insn.b == old {
                insn.b = new_reg;
            }
        }
        Opcode::DefineField | Opcode::SetField => {
            if insn.a == old {
                insn.a = new_reg;
            }
        }
        _ => unreachable!("checked by can_redirect_read"),
    }
}

/// Earliest safe release point for the fresh allocation at `code[0]`.
fn find_release(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    live_out: Registers,
    base_pc: usize,
) -> Option<Release> {
    let mut object = Fresh::start(base_pc as u32, code[0])?;
    if object.is_ready() && !object.owners().intersects(live_after[0]) {
        return Some(release_after(
            code,
            deleted,
            live_after,
            base_pc,
            0,
            object.owners(),
        ));
    }

    for pc in 1..code.len() {
        if deleted[pc] {
            continue;
        }
        let previous = object.owners();
        let step = effect(code[pc])?;
        object.advance(step)?;

        if object.owners() == Registers::default() {
            if !object.is_ready() || step.reads_any(previous) {
                return None;
            }
            let reg = previous.single()?;
            if step.is_pure_const() && step.write() == Some(reg) && !live_after[pc].has(reg) {
                return Some(Release::Replace {
                    at: base_pc + pc,
                    reg,
                });
            }
            return Some(Release::Insert {
                before: base_pc + pc,
                holders: previous,
            });
        }

        if object.is_ready() && !object.owners().intersects(live_after[pc]) {
            return Some(release_after(
                code,
                deleted,
                live_after,
                base_pc,
                pc,
                object.owners(),
            ));
        }
    }

    let holders = object.owners();
    (object.is_ready() && !holders.intersects(live_out)).then_some(Release::Insert {
        before: base_pc + code.len(),
        holders,
    })
}

/// Release right after `after_pc`, folding into an immediately following dead
/// constant overwrite of the sole holder when safe.
fn release_after(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    base_pc: usize,
    after_pc: usize,
    holders: Registers,
) -> Release {
    if let Some(reg) = holders.single()
        && let Some(next) = ((after_pc + 1)..deleted.len()).find(|&i| !deleted[i])
        && let Some(step) = effect(code[next])
        && step.is_pure_const()
        && step.write() == Some(reg)
        && !step.reads_any(holders)
        && !live_after[next].has(reg)
    {
        return Release::Replace {
            at: base_pc + next,
            reg,
        };
    }
    Release::Insert {
        before: base_pc + after_pc + 1,
        holders,
    }
}

/// Fold directly provable Move and Borrow copies in one linear pass over a
/// provably-private region. Returns `Some(true)` if any edit was applied.
///
/// - **Move**: folds a contiguous `NewObject [+ DefineField*] + Mov*` or
///   `NewObjectLit [+ InitField*] + FinishObjectLit + Mov*` prefix when each
///   source dies at the copy and the target is neither read nor written by the
///   initialization prefix.
/// - **Borrow**: folds short-lived aliases of the single surviving `owner`
///   whose reads all finish before `owner` is overwritten (and never overwrite
///   `owner`). Everything else stays untouched for P1.
fn fold_copies(
    code: &mut [Insn],
    deleted: &mut [bool],
    live_out: Registers,
    live_after: &[Registers],
    redirects: &mut Vec<(u16, u16, u8)>,
) -> Option<bool> {
    debug_assert!(code.len() <= MAX_CODE && MAX_CODE <= u16::MAX as usize);
    let orig_owner = code[0].a;
    let mut owner = orig_owner;
    let mut owner_set = Registers::default();
    owner_set.set(orig_owner, true);
    let mut blocked = Registers::default();

    // 1. Locate the object initialization prefix before any `Mov*` chain.
    let mut init_end = code.len();
    let mut can_move = false;
    if code[0].op == Opcode::NewObjectLit {
        for (pc, &insn) in code.iter().enumerate().skip(1) {
            if insn.op == Opcode::FinishObjectLit && insn.a == orig_owner {
                init_end = pc + 1;
                can_move = true;
                break;
            }
            if insn.op == Opcode::InitField && insn.a == orig_owner && insn.b != orig_owner {
                blocked.set(insn.b, true);
                continue;
            }
            let Some(step) = effect(insn) else {
                break;
            };
            if step.reads_any(owner_set) || step.write() == Some(orig_owner) {
                break;
            }
            for r in step.reads().into_iter().flatten() {
                blocked.set(r, true);
            }
            if let Some(w) = step.write() {
                blocked.set(w, true);
            }
        }
    } else {
        for (pc, &insn) in code.iter().enumerate().skip(1) {
            if insn.op == Opcode::Mov && insn.b == orig_owner {
                init_end = pc;
                can_move = true;
                break;
            }
            if insn.op == Opcode::DefineField && insn.a == orig_owner && insn.b != orig_owner {
                blocked.set(insn.b, true);
                continue;
            }
            let Some(step) = effect(insn) else {
                init_end = pc;
                break;
            };
            if step.reads_any(owner_set) || step.write() == Some(orig_owner) {
                init_end = pc;
                break;
            }
            for r in step.reads().into_iter().flatten() {
                blocked.set(r, true);
            }
            if let Some(w) = step.write() {
                blocked.set(w, true);
            }
        }
    }

    let mut start = init_end;
    let mut moved = false;
    if can_move {
        while start < code.len() && code[start].op == Opcode::Mov && code[start].b == owner {
            let dst = code[start].a;
            if dst == owner {
                deleted[start] = true;
                moved = true;
                start += 1;
                continue;
            }
            if dst == 0 || live_after[start].has(owner) || blocked.has(dst) {
                break;
            }
            deleted[start] = true;
            owner = dst;
            moved = true;
            start += 1;
        }

        if moved && owner != orig_owner {
            code[0].a = owner;
            for insn in &mut code[1..init_end] {
                if matches!(
                    insn.op,
                    Opcode::DefineField | Opcode::InitField | Opcode::FinishObjectLit
                ) && insn.a == orig_owner
                {
                    insn.a = owner;
                }
            }
        }
    }

    // 2. Single-owner Borrow pass over `start..code.len()`.
    // `real_owners` tracks registers that genuinely hold the object (starting
    // with `owner`, plus any alias whose borrow was cancelled). Pending
    // borrowed copies stay out of `real_owners` so register reuse cannot be
    // mistaken for a redundant alias copy.
    let mut real_owners = Registers::default();
    real_owners.set(owner, true);
    let mut borrowed = Registers::default();
    let mut borrow_pc = [0u16; 256];
    redirects.clear();
    let mut any_borrow_deleted = false;

    for pc in start..code.len() {
        let insn = code[pc];
        if insn.op == Opcode::Mov && insn.a == insn.b {
            deleted[pc] = true;
            any_borrow_deleted = true;
            continue;
        }
        let Some(step) = effect(insn) else {
            break;
        };

        // Overwriting `owner` terminates single-owner borrowing: close borrows
        // already dead before `pc`, cancel any that are read at or after `pc`.
        if step.write() == Some(owner) {
            for b in borrowed.iter() {
                let live_from_pc = step.reads().contains(&Some(b)) || live_after[pc - 1].has(b);
                if !live_from_pc {
                    deleted[usize::from(borrow_pc[b as usize])] = true;
                    any_borrow_deleted = true;
                }
            }
            borrowed = Registers::default();
            break;
        }

        // Redirect reads of active borrowed aliases, or cancel on unsafe read.
        let src_is_owner = insn.op == Opcode::Mov && (insn.b == owner || borrowed.has(insn.b));
        for r in step.reads().into_iter().flatten() {
            if !borrowed.has(r) {
                continue;
            }
            if can_redirect_read(insn, r) {
                redirects.try_reserve(1).ok()?;
                redirects.push((borrow_pc[r as usize], pc as u16, r));
            } else {
                borrowed.set(r, false);
                real_owners.set(r, true);
            }
        }

        // Overwriting a borrowed alias confirms its prior copy is dead.
        if let Some(w) = step.write() {
            if borrowed.has(w) {
                deleted[usize::from(borrow_pc[w as usize])] = true;
                any_borrow_deleted = true;
                borrowed.set(w, false);
            }
            let was_real = real_owners.has(w);
            if src_is_owner {
                if w == owner || was_real {
                    deleted[pc] = true;
                    any_borrow_deleted = true;
                } else {
                    borrowed.set(w, true);
                    borrow_pc[w as usize] = pc as u16;
                }
            } else {
                real_owners.set(w, insn.op == Opcode::Mov && real_owners.has(insn.b));
            }
        }
    }

    for b in borrowed.iter() {
        if !live_out.has(b) {
            deleted[usize::from(borrow_pc[b as usize])] = true;
            any_borrow_deleted = true;
        }
    }

    if any_borrow_deleted {
        for &(copy_pc, use_pc, old_reg) in redirects.iter() {
            let copy = usize::from(copy_pc);
            let target = usize::from(use_pc);
            if deleted[copy] && !deleted[target] {
                redirect_read(&mut code[target], old_reg, owner);
            }
        }
    }

    Some(moved || any_borrow_deleted)
}

struct Planned {
    work: Vec<Insn>,
    deleted: Vec<bool>,
    releases: Vec<Release>,
    added: usize,
}

fn plan(code: &[Insn]) -> Option<Planned> {
    let (last, prefix) = code.split_last()?;
    let mut live_out = Registers::default();
    match last.op {
        Opcode::Return => live_out.set(last.a, true),
        Opcode::ReturnUndefined => {}
        _ => return None,
    }

    let mut starts: Vec<u16> = Vec::new();
    let mut max_region = 0usize;
    let mut next_boundary = prefix.len();
    for (pc, &i) in prefix.iter().enumerate().rev() {
        if matches!(
            i.op,
            Opcode::Return | Opcode::ReturnUndefined | Opcode::DropLocal
        ) {
            return None;
        }
        effect(i)?;
        if is_alloc(i.op) {
            starts.try_reserve(1).ok()?;
            starts.push(pc as u16);
            max_region = max_region.max(next_boundary - pc);
            next_boundary = pc;
        }
    }
    if starts.is_empty() {
        return None;
    }

    let mut work = Vec::new();
    work.try_reserve_exact(code.len()).ok()?;
    work.extend_from_slice(code);
    let mut deleted = Vec::new();
    deleted.try_reserve_exact(code.len()).ok()?;
    deleted.resize(code.len(), false);

    let budget = code.len().div_ceil(4).min(MAX_INSERTIONS);
    let mut releases = Vec::new();
    let mut added = 0;
    let mut boundary = prefix.len();
    let mut live_after = Vec::new();
    live_after.try_reserve_exact(max_region).ok()?;
    let mut redirects = Vec::new();

    for &start_u16 in &starts {
        let start = usize::from(start_u16);
        let mut region_in = compute_live_after(
            &work[start..boundary],
            &deleted[start..boundary],
            live_out,
            &mut live_after,
        );

        if let Some(initial) = find_release(
            &work[start..boundary],
            &deleted[start..boundary],
            &live_after,
            live_out,
            start,
        ) {
            let changed = fold_copies(
                &mut work[start..boundary],
                &mut deleted[start..boundary],
                live_out,
                &live_after,
                &mut redirects,
            );
            let chosen = if changed == Some(true) {
                let next_in = compute_live_after(
                    &work[start..boundary],
                    &deleted[start..boundary],
                    live_out,
                    &mut live_after,
                );
                match find_release(
                    &work[start..boundary],
                    &deleted[start..boundary],
                    &live_after,
                    live_out,
                    start,
                ) {
                    Some(rel) if added + rel.added_insns() <= budget => {
                        region_in = next_in;
                        Some(rel)
                    }
                    _ => {
                        // Roll back the region directly from the original slice.
                        work[start..boundary].copy_from_slice(&code[start..boundary]);
                        deleted[start..boundary].fill(false);
                        (added + initial.added_insns() <= budget).then_some(initial)
                    }
                }
            } else {
                // Ensure partial changes on OOM are discarded before fallback.
                if changed.is_none() {
                    work[start..boundary].copy_from_slice(&code[start..boundary]);
                    deleted[start..boundary].fill(false);
                }
                (added + initial.added_insns() <= budget).then_some(initial)
            };

            if let Some(rel) = chosen {
                releases.try_reserve(1).ok()?;
                releases.push(rel);
                added += rel.added_insns();
            }
        }

        live_out = region_in;
        boundary = start;
    }

    (!releases.is_empty()).then_some(Planned {
        work,
        deleted,
        releases,
        added,
    })
}

pub(super) fn optimize(unit: &mut CodeUnit) {
    let code = &*unit.code;
    if !eligible(unit) || code.len() > MAX_CODE || !code.iter().any(|i| is_alloc(i.op)) {
        return;
    }
    let Some(mut planned) = plan(code) else {
        return;
    };

    planned.releases.reverse();
    let mut out = Vec::new();
    if out.try_reserve_exact(code.len() + planned.added).is_err() {
        return;
    }
    let mut orig_to_new = Vec::new();
    if orig_to_new.try_reserve_exact(code.len() + 1).is_err() {
        return;
    }

    let mut rel_iter = planned.releases.iter().peekable();
    for orig_pc in 0..code.len() {
        while let Some(Release::Insert { before, holders }) = rel_iter.peek()
            && *before == orig_pc
        {
            let mut it = holders.iter().peekable();
            while let Some(r) = it.next() {
                let op = if it.peek().is_some() {
                    Opcode::LoadUndefined
                } else {
                    Opcode::DropLocal
                };
                out.push(Insn::new(op, r, 0, 0, 0));
            }
            rel_iter.next();
        }

        orig_to_new.push(out.len() as u32);

        if let Some(Release::Replace { at, reg }) = rel_iter.peek()
            && *at == orig_pc
        {
            out.push(Insn::new(Opcode::DropLocal, *reg, 0, 0, 0));
            rel_iter.next();
        } else if !planned.deleted[orig_pc] {
            out.push(planned.work[orig_pc]);
        }
    }
    debug_assert!(rel_iter.next().is_none());
    orig_to_new.push(out.len() as u32);

    for insn in &mut out {
        if insn.op == Opcode::FinishObjectLit {
            insn.imm = orig_to_new
                .get(insn.imm as usize)
                .copied()
                .unwrap_or(insn.imm);
        }
    }

    if !unit.positions().is_empty() {
        let mut points = core::mem::take(&mut unit.metadata_mut().positions).into_vec();
        for pos in &mut points {
            pos.pc = orig_to_new
                .get(pos.pc as usize)
                .copied()
                .unwrap_or(out.len() as u32);
        }
        points.dedup_by(|later, earlier| {
            if later.pc != earlier.pc {
                return false;
            }
            *earlier = *later;
            true
        });
        unit.metadata_mut().positions = points.into();
    }

    unit.code = out.into();
}

#[cfg(all(test, not(feature = "register-stress")))]
mod tests {
    use super::*;
    use crate::engine::compiler::{compile_unlinked_script, register::lower_script};
    use oxide_core::bytecode::disasm::{disassemble, key_placeholder};
    use oxide_core::bytecode::{CodeBuilder, ValidateErrorKind, builder::UnitLayout};
    use oxide_core::{CodeStore, HeapLimits, Runtime};

    fn compile_fn(source: &str) -> CodeUnit {
        let script = compile_unlinked_script(source).unwrap();
        let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
        let root = lower_script(&mut runtime, &script).unwrap().root;
        let child = runtime.code().get(root).children[0];
        runtime.code().get(child).clone()
    }

    #[test]
    fn p1_overlapping_sharing_has_independent_1_2_1_0_structure_and_drops_after_last_read() {
        let unit = compile_fn(
            "function f(){let a={};let b=a;let t1=a===b;a=null;let t2=b===a;let t3=t1===t2;return t3} f()",
        );
        let text = disassemble(&unit, &mut key_placeholder);
        let new_pc = unit
            .code
            .iter()
            .position(|i| i.op == Opcode::NewObject)
            .unwrap();
        let body = &unit.code[new_pc..];
        // Independent raw-instruction check (does NOT call Fresh or effect()).
        assert_eq!(body.len(), 8, "{text}");
        let ra = body[0].a;
        assert_eq!(body[0].op, Opcode::NewObject, "{text}");
        assert_eq!(body[1].op, Opcode::Mov, "{text}");
        let rb = body[1].a;
        assert_eq!(body[1].b, ra, "{text}");
        assert_ne!(ra, rb, "{text}");
        assert_eq!(body[2].op, Opcode::StrictEq, "{text}");
        assert_eq!((body[2].b, body[2].c), (ra, rb), "{text}");
        assert_eq!(body[3], Insn::new(Opcode::LoadNull, ra, 0, 0, 0), "{text}");
        assert_eq!(body[4].op, Opcode::StrictEq, "{text}");
        assert_eq!((body[4].b, body[4].c), (rb, ra), "{text}");
        assert_eq!(body[5], Insn::new(Opcode::DropLocal, rb, 0, 0, 0), "{text}");
        assert_eq!(body[6].op, Opcode::StrictEq, "{text}");
        assert_eq!(body[7].op, Opcode::Return, "{text}");

        // External check: moving DropLocal earlier (while ra still holds the
        // object) must be rejected at publication.
        let mut premature = unit.clone();
        let mut code = premature.code.to_vec();
        code.swap(new_pc + 4, new_pc + 5);
        code.swap(new_pc + 3, new_pc + 4);
        premature.code = code.into();
        let mut store = CodeStore::default();
        assert_eq!(
            store.publish(premature).unwrap_err().kind,
            ValidateErrorKind::Ownership
        );
    }

    #[test]
    fn p2_move_retargets_producer_without_copy_or_extra_clear() {
        for source in [
            "function f(){let a={};let b=a;return b===null} f()",
            "function f(){let a={};let b=a;let c=b;return c===null} f()",
            "function f(x){let a={n:x};let b=a;return b.n===x} f(7)",
        ] {
            let unit = compile_fn(source);
            let text = disassemble(&unit, &mut key_placeholder);
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::Mov),
                "Move should eliminate Mov in {source}:\n{text}"
            );
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::LoadUndefined),
                "Move should need no extra LoadUndefined in {source}:\n{text}"
            );
            assert_eq!(
                unit.code
                    .iter()
                    .filter(|i| i.op == Opcode::DropLocal)
                    .count(),
                1,
                "{source}:\n{text}"
            );
        }

        let unit = compile_fn("function f(x){let a={n:x};let b=a;return b.n===x} f(7)");
        let get_pc = unit
            .code
            .iter()
            .position(|i| i.op == Opcode::GetField)
            .unwrap();
        let drop_pc = unit
            .code
            .iter()
            .position(|i| i.op == Opcode::DropLocal)
            .unwrap();
        assert_eq!(
            drop_pc,
            get_pc + 1,
            "{}",
            disassemble(&unit, &mut key_placeholder)
        );
    }

    #[test]
    fn p2_borrow_redirects_reads_without_copy_or_extra_clear() {
        for source in [
            "function f(){let a={};let b=a;let t=a===b;let u=t===true;return u} f()",
            "function f(x){let a={n:x};let b=a;let t=a===b;let u=b.n===x;return t===u} f(7)",
            "function f(){let b=7;let a={n:b};b=a;return b.n} f()",
            "function f(){let a={};let b=a;let c=b;return a===c} f()",
        ] {
            let unit = compile_fn(source);
            let text = disassemble(&unit, &mut key_placeholder);
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::Mov),
                "Borrow should eliminate Mov in {source}:\n{text}"
            );
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::LoadUndefined),
                "Borrow should need no extra LoadUndefined in {source}:\n{text}"
            );
            assert_eq!(
                unit.code
                    .iter()
                    .filter(|i| i.op == Opcode::DropLocal)
                    .count(),
                1,
                "{source}:\n{text}"
            );
        }
    }

    #[test]
    fn dead_overwrite_folds_into_drop_while_live_overwrite_is_preserved() {
        let dead = compile_fn("function f(){let a={};let t=a===a;a=null;return t} f()");
        assert!(!dead.code.iter().any(|i| i.op == Opcode::LoadNull));
        assert_eq!(
            dead.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1
        );

        let live = compile_fn("function f(){let a={};let t=a===null;a=null;return a===null} f()");
        let drop_pc = live
            .code
            .iter()
            .position(|i| i.op == Opcode::DropLocal)
            .unwrap();
        let drop_reg = live.code[drop_pc].a;
        assert_eq!(
            live.code[drop_pc + 1],
            Insn::new(Opcode::LoadNull, drop_reg, 0, 0, 0),
            "{}",
            disassemble(&live, &mut key_placeholder)
        );
    }

    #[test]
    fn register_reuse_source_clobber_and_two_allocations_stay_sound() {
        // 1. Register reuse: first `b = a` is borrowed & deleted, second `b = a`
        //    must be kept because `a = null` precedes `b === a`.
        let reuse = compile_fn(
            "function f(){let a={};let b=a;let t1=a===b;b=a;a=null;let t2=b===a;return t1===t2} f()",
        );
        let text = disassemble(&reuse, &mut key_placeholder);
        assert_eq!(
            reuse.code.iter().filter(|i| i.op == Opcode::Mov).count(),
            1,
            "second Mov must remain intact:\n{text}"
        );
        assert_eq!(
            reuse
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 2. Chained copy + borrow source clobbered (a is read at `a === b` so
        //    Move cannot fire): `b = a` folds into `c = a`, while `c = a` must
        //    stay because `a = null` precedes `c === a`.
        let chained = compile_fn(
            "function f(){let a={};let b=a;let c=b;let t1=a===b;a=null;return t1===(c===a)} f()",
        );
        let text = disassemble(&chained, &mut key_placeholder);
        assert_eq!(
            chained.code.iter().filter(|i| i.op == Opcode::Mov).count(),
            1,
            "{text}"
        );
        assert_eq!(
            chained
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 3. Across two allocations reusing the same local `a`: both objects
        //    borrow cleanly and retire independently.
        let two = compile_fn(
            "function f(){let a={};let b=a;let t=a===b;a={};let c=a;let u=a===c;return t===u} f()",
        );
        let text = disassemble(&two, &mut key_placeholder);
        assert!(!two.code.iter().any(|i| i.op == Opcode::Mov), "{text}");
        assert_eq!(
            two.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            2,
            "{text}"
        );
    }

    #[test]
    fn failed_rewrite_and_budget_overflow_leave_original_code_intact() {
        // 1. Sole owner overwritten by a read-write same-slot op: code stays unchanged.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::LoadNull, 2, 0, 0, 0));
        b.raw(Insn::new(Opcode::StrictEq, 1, 1, 2, 0));
        b.raw(Insn::new(Opcode::Return, 1, 0, 0, 0));
        let mut same_slot = b.finish(UnitLayout {
            register_count: 4,
            ..Default::default()
        });
        let before = same_slot.code.to_vec();
        optimize(&mut same_slot);
        assert_eq!(&*same_slot.code, &before);

        // 2. Budget overflow: 7-insn unit has budget = ceil(7/4) = 2. Three
        //    live holders pinned by CheckInit (blocking Move and Borrow) need
        //    3 insertions > budget 2, so the unit must roll back untouched.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::Mov, 2, 1, 0, 0));
        b.raw(Insn::new(Opcode::Mov, 3, 1, 0, 0));
        b.raw(Insn::new(Opcode::CheckInit, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::CheckInit, 2, 0, 0, 0));
        b.raw(Insn::new(Opcode::CheckInit, 3, 0, 0, 0));
        b.raw(Insn::new(Opcode::ReturnUndefined, 0, 0, 0, 0));
        let mut over_budget = b.finish(UnitLayout {
            register_count: 5,
            ..Default::default()
        });
        let before_budget = over_budget.code.to_vec();
        optimize(&mut over_budget);
        assert_eq!(&*over_budget.code, &before_budget);

        // 3. When Move would collapse `t0 -> l0` into same-slot `GetField l0, l0`,
        //    the rewrite falls back cleanly to the unrewritten region and still
        //    retires `t0` safely.
        let field_same = compile_fn("function f(x){let a={n:x};a=a.n;return a} f(7)");
        let get = field_same
            .code
            .iter()
            .find(|i| i.op == Opcode::GetField)
            .unwrap();
        let drop = field_same
            .code
            .iter()
            .find(|i| i.op == Opcode::DropLocal)
            .unwrap();
        assert_ne!(
            drop.a,
            get.a,
            "{}",
            disassemble(&field_same, &mut key_placeholder)
        );
    }

    #[test]
    fn borrow_never_creates_read_write_same_slot_clobber() {
        let unit = compile_fn("function f(x){let a={n:x};let b=a;a=b.n;return a} f(7)");
        let text = disassemble(&unit, &mut key_placeholder);
        let get = unit.code.iter().find(|i| i.op == Opcode::GetField).unwrap();
        assert_ne!(
            get.a, get.b,
            "must not fold into same-slot GetField:\n{text}"
        );
        assert_eq!(
            unit.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );
    }

    #[test]
    fn p3_multi_field_literal_move_borrow_set_field_and_pc_remap() {
        // 1. Multi-field NewObjectLit folds Move into l0, allows own SetField &
        //    GetField, and emits DropLocal immediately after the last GetField.
        let lit = compile_fn(
            "function f(x,y){let a={x:x,y:y,z:\"ok\"};a.x=y;let t=a.x===a.y;return t===(a.z===\"ok\")} f(1,2)",
        );
        let text = disassemble(&lit, &mut key_placeholder);
        let new_pc = lit
            .code
            .iter()
            .position(|i| i.op == Opcode::NewObjectLit)
            .unwrap();
        let finish_pc = lit
            .code
            .iter()
            .position(|i| i.op == Opcode::FinishObjectLit)
            .unwrap();
        assert_eq!(lit.code[finish_pc].imm, new_pc as u32, "{text}");
        assert_eq!(lit.code[finish_pc].a, lit.code[new_pc].a, "{text}");
        assert!(!lit.code.iter().any(|i| i.op == Opcode::Mov), "{text}");
        assert_eq!(
            lit.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );
        let last_get = lit
            .code
            .iter()
            .rposition(|i| i.op == Opcode::GetField)
            .unwrap();
        let drop_pc = lit
            .code
            .iter()
            .position(|i| i.op == Opcode::DropLocal)
            .unwrap();
        assert_eq!(drop_pc, last_get + 1, "{text}");

        // 2. Borrow redirects SetField & GetField on alias without extra Mov.
        let borrow_set =
            compile_fn("function f(x,y){let a={x:x,y:y};let b=a;b.x=y;return a.x===b.y} f(1,2)");
        let text = disassemble(&borrow_set, &mut key_placeholder);
        assert!(
            !borrow_set.code.iter().any(|i| i.op == Opcode::Mov),
            "{text}"
        );
        assert_eq!(
            borrow_set
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 3. Overwriting parameter `p = { x: p.x, y: p.y }`: Move must NOT
        //    retarget NewObjectLit into p0 before p.x / p.y are read.
        let param_clobber =
            compile_fn("function f(p){p={x:p.x,y:p.y};return p.x===p.y} f({x:1,y:1})");
        let text = disassemble(&param_clobber, &mut key_placeholder);
        let lit_pc = param_clobber
            .code
            .iter()
            .position(|i| i.op == Opcode::NewObjectLit)
            .unwrap();
        let lit_reg = param_clobber.code[lit_pc].a;
        assert_ne!(
            lit_reg, 1,
            "must not clobber p0 before reading p.x:\n{text}"
        );
        assert_eq!(
            param_clobber
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 4. Earlier DropLocal (without offsetting Move deletion) strictly
        //    shifts a later escaping NewObjectLit; FinishObjectLit.imm must
        //    remap to the new creator PC.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::NewObjectLit, 2, 0, u8::MAX, 2));
        b.raw(Insn::new(Opcode::InitField, 2, 3, 0, 7));
        b.raw(Insn::new(Opcode::InitField, 2, 4, 1, 8));
        b.raw(Insn::new(Opcode::FinishObjectLit, 2, 0, 0, 1));
        b.raw(Insn::new(Opcode::Return, 2, 0, 0, 0));
        let mut shifted = b.finish(UnitLayout {
            register_count: 5,
            ..Default::default()
        });
        optimize(&mut shifted);
        let text = disassemble(&shifted, &mut key_placeholder);
        let drop_pc = shifted
            .code
            .iter()
            .position(|i| i.op == Opcode::DropLocal)
            .unwrap();
        let lit_pc = shifted
            .code
            .iter()
            .position(|i| i.op == Opcode::NewObjectLit)
            .unwrap();
        let fin_pc = shifted
            .code
            .iter()
            .position(|i| i.op == Opcode::FinishObjectLit)
            .unwrap();
        assert_eq!(drop_pc, 1, "{text}");
        assert_eq!(lit_pc, 2, "NewObjectLit must shift from PC 1 to 2:\n{text}");
        assert_eq!(
            shifted.code[fin_pc].imm, 2,
            "FinishObjectLit.imm must remap 1 -> 2:\n{text}"
        );
        let mut store = CodeStore::default();
        store.publish(shifted).unwrap();

        // 5. Duplicate key literal uses NewObject + multi-DefineField and retires.
        let dup = compile_fn("function f(x,y){let a={x:x,x:y,z:1};a.x=3;return a.x===a.z} f(1,2)");
        let text = disassemble(&dup, &mut key_placeholder);
        assert!(dup.code.iter().any(|i| i.op == Opcode::NewObject), "{text}");
        assert_eq!(
            dup.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );
    }

    #[test]
    fn p3_counterexamples_fall_back_to_gc_without_drop() {
        for source in [
            // Missing property write (can invoke inherited Object.prototype setter).
            "function f(){let a={};a.x=1;return a.x} f()",
            "function f(){let a={x:1,y:2};a.z=3;return a.x} f()",
            // Missing property read (can invoke inherited Object.prototype getter).
            "function f(){let a={x:1,y:2};return a.z} f()",
            // Self-store and alias self-store.
            "function f(){let a={x:1,y:2};a.x=a;return a.y} f()",
            "function f(){let a={x:1,y:2};let b=a;a.x=b;return a.y} f()",
            // Heap escape into external object.
            "function f(out){let a={x:1,y:2};out.k=a;return a.x} f({})",
            // Prototype setter, __proto__ literal, accessor, index key, computed key, delete.
            "function f(p){let a={x:1,y:2};a.__proto__=p;return a.x} f(null)",
            "function f(p){let a={__proto__:p,x:1};return a.x} f(null)",
            "function f(){let a={get x(){return 1},y:2};return a.x} f()",
            "function f(){let a={0:1,x:2};return a.x} f()",
            "function f(k){let a={[k]:1,x:2};return a.x} f('a')",
            "function f(){let a={x:1,y:2};delete a.x;return a.y} f()",
            // >16 distinct fields reading the 17th untracked field.
            "function f(){let a={f0:0,f1:1,f2:2,f3:3,f4:4,f5:5,f6:6,f7:7,f8:8,f9:9,f10:10,f11:11,f12:12,f13:13,f14:14,f15:15,f16:16};return a.f16} f()",
        ] {
            let unit = compile_fn(source);
            let text = disassemble(&unit, &mut key_placeholder);
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::DropLocal),
                "counterexample must stay on GC for {source}:\n{text}"
            );
        }
    }
}
