//! Compute exact local multiplicities in the final register program across
//! straight-line code and forward-only branches (DAGs). Fold only directly
//! provable block-local Move/Borrow copies; hand all remaining shared
//! lifetimes to P1/P4 and emit `DropLocal` right after the last read on each
//! path, keeping every jump strictly forward (`target > pc`).

use oxide_core::bytecode::local_rc::{
    Fresh, MAX_CODE, MAX_TARGETS, Registers, branch_target, effect, eligible, falls_through,
};
use oxide_core::{CodeUnit, Insn, Opcode};

const MAX_INSERTIONS: usize = 64;
const MAX_ARRIVALS: usize = 256;
const MAX_ALLOC_EDITS: usize = 256;

// ---- 1. Edits and forward-CFG target metadata ----

#[derive(Clone, Copy)]
enum Edit {
    /// Emit `clears` (`LoadUndefined`) and optional `drop` (`DropLocal`)
    /// immediately before `before` (sequential/fallthrough path, or directly
    /// before a non-target unconditional `Jmp`).
    Before {
        before: u16,
        clears: Registers,
        drop: Option<u8>,
        join_pc: u16,
    },
    /// Replace a dead, non-throwing constant overwrite of the sole holder.
    Replace { at: u16, reg: u8 },
    /// Emit a strictly-forward stub right before `target` for the jump at
    /// `jump_pc` (`jump_pc < stub < target`).
    JumpStub {
        jump_pc: u16,
        target: u16,
        target_idx: u8,
        clears: Registers,
        drop: Option<u8>,
        join_pc: u16,
    },
}

const _: () = assert!(core::mem::size_of::<Edit>() <= 48);

impl Edit {
    fn payload_insns(self) -> usize {
        match self {
            Self::Replace { .. } => 0,
            Self::Before { clears, drop, .. } | Self::JumpStub { clears, drop, .. } => {
                clears.count() + usize::from(drop.is_some())
            }
        }
    }

    fn has_drop(self) -> bool {
        match self {
            Self::Replace { .. } => true,
            Self::Before { drop, .. } | Self::JumpStub { drop, .. } => drop.is_some(),
        }
    }

    fn drop_pc(self) -> Option<usize> {
        match self {
            Self::Replace { at, .. } => Some(usize::from(at)),
            Self::Before {
                before,
                drop: Some(_),
                ..
            } => Some(usize::from(before)),
            Self::JumpStub {
                target,
                drop: Some(_),
                ..
            } => Some(usize::from(target)),
            _ => None,
        }
    }

    fn join_pc(self) -> usize {
        match self {
            Self::Replace { at, .. } => usize::from(at),
            Self::Before { join_pc, .. } | Self::JumpStub { join_pc, .. } => usize::from(join_pc),
        }
    }

    fn sort_key(self) -> (u16, u8, u16) {
        match self {
            Self::Before { before, .. } => (before, 0, 0),
            Self::JumpStub {
                target, jump_pc, ..
            } => (target, 1, jump_pc),
            Self::Replace { at, .. } => (at, 2, 0),
        }
    }
}

#[derive(Clone, Copy)]
struct TargetInfo {
    pc: u16,
    preds: u16,
    has_fallthrough: bool,
}

const _: () = assert!(core::mem::size_of::<TargetInfo>() <= 6);

fn is_alloc(op: Opcode) -> bool {
    matches!(op, Opcode::NewObject | Opcode::NewObjectLit)
}

fn target_index(targets: &[TargetInfo], pc: usize) -> Option<usize> {
    if targets.is_empty() {
        return None;
    }
    targets.binary_search_by_key(&(pc as u16), |t| t.pc).ok()
}

fn is_target(targets: &[TargetInfo], pc: usize) -> bool {
    target_index(targets, pc).is_some()
}

/// Split `holders` into `(non_final_clears, final_drop)`.
fn split_drop(holders: Registers) -> Option<(Registers, u8)> {
    let drop = holders.iter().last()?;
    let mut clears = holders;
    clears.set(drop, false);
    Some((clears, drop))
}

/// Emit `Edit::Before` releasing `holders` immediately before `before`.
fn insert_drop(before: usize, holders: Registers) -> Option<Edit> {
    let (clears, drop) = split_drop(holders)?;
    Some(Edit::Before {
        before: before as u16,
        clears,
        drop: Some(drop),
        join_pc: before as u16,
    })
}

/// Release right after `after_pc`, folding into an immediately following dead
/// constant overwrite of the sole holder when safe (never across a jump target
/// or non-fallthrough instruction).
fn release_after(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    targets: &[TargetInfo],
    after_pc: usize,
    holders: Registers,
) -> Option<Edit> {
    if falls_through(code[after_pc].op)
        && let Some(reg) = holders.single()
        && let Some(next) = ((after_pc + 1)..code.len()).find(|&i| !deleted[i])
        && !is_target(targets, next)
        && let Some(step) = effect(code[next])
        && step.is_pure_const()
        && step.write() == Some(reg)
        && !step.reads_any(holders)
        && !live_after[next].has(reg)
    {
        return Some(Edit::Replace {
            at: next as u16,
            reg,
        });
    }
    insert_drop(after_pc + 1, holders)
}

#[derive(Default)]
struct AllocEdits {
    edits: Vec<Edit>,
}

impl AllocEdits {
    fn clear(&mut self) {
        self.edits.clear();
    }

    fn push(&mut self, edit: Edit) -> Option<()> {
        if self.edits.len() >= MAX_ALLOC_EDITS {
            return None;
        }
        self.edits.try_reserve(1).ok()?;
        self.edits.push(edit);
        Some(())
    }

    fn has_any_drop(&self) -> bool {
        self.edits.iter().any(|e| e.has_drop())
    }

    /// Drop join-alignment clears whose merged state never leads to any drop.
    fn prune_unused_clears(&mut self) {
        let Some(max_drop) = self.edits.iter().filter_map(|e| e.drop_pc()).max() else {
            self.edits.clear();
            return;
        };
        self.edits
            .retain(|e| e.has_drop() || e.join_pc() <= max_drop);
    }

    /// Exact `(delta_insns, delta_targets)` for committing this allocation's
    /// edits (including any new skip/bridge `Jmp`s and distinct stub targets).
    fn cost(&self, existing_stubs: &[u8], targets: &[TargetInfo]) -> (usize, usize) {
        let mut insns = 0usize;
        let mut new_targets = 0usize;
        let mut added_stubs = [0u8; MAX_TARGETS];
        for &e in &self.edits {
            insns += e.payload_insns();
            if let Edit::JumpStub { target_idx, .. } = e {
                let tidx = usize::from(target_idx);
                let before = existing_stubs[tidx] + added_stubs[tidx];
                if before == 0 {
                    if targets[tidx].has_fallthrough {
                        insns += 1; // forward skip Jmp over stub(s)
                    }
                    if targets[tidx].preds >= 2 {
                        new_targets += 1;
                    }
                } else {
                    insns += 1; // forward bridge Jmp after previous stub
                    new_targets += 1;
                }
                added_stubs[tidx] = added_stubs[tidx].saturating_add(1);
            }
        }
        (insns, new_targets)
    }
}

// ---- 2. Liveness ----

/// Compute exact `live_after[pc]` for `0..code.len()` and `target_live_in[i]`
/// for every jump target `targets[i]` in one reverse pass. Works identically
/// for straight-line code (`targets.is_empty()`) and forward-only DAGs.
fn compute_live(
    code: &[Insn],
    deleted: &[bool],
    targets: &[TargetInfo],
    live_after: &mut Vec<Registers>,
    target_live_in: &mut Vec<Registers>,
) {
    live_after.clear();
    live_after.resize(code.len(), Registers::default());
    target_live_in.clear();
    target_live_in.resize(targets.len(), Registers::default());

    let mut next_live = Registers::default();
    let mut cursor = targets.len();
    for pc in (0..code.len()).rev() {
        let mut live = if deleted[pc] {
            next_live
        } else {
            let mut l = if falls_through(code[pc].op) {
                next_live
            } else {
                Registers::default()
            };
            if let Some(t) = branch_target(code[pc]) {
                let idx = target_index(targets, t).expect("collected forward target");
                l = l.union(target_live_in[idx]);
            }
            l
        };
        live_after[pc] = live;
        if !deleted[pc] {
            effect(code[pc])
                .expect("admitted instruction")
                .demand(&mut live);
        }
        if cursor > 0 && usize::from(targets[cursor - 1].pc) == pc {
            cursor -= 1;
            target_live_in[cursor] = live;
        }
        next_live = live;
    }
}

/// Live registers immediately before `code[pc]`.
fn live_before(code: &[Insn], deleted: &[bool], live_after: &[Registers], pc: usize) -> Registers {
    if pc >= code.len() {
        return Registers::default();
    }
    let mut live = live_after[pc];
    if !deleted[pc] {
        effect(code[pc])
            .expect("admitted instruction")
            .demand(&mut live);
    }
    live
}

/// Recompute `live_after[start..end]` inside one straight-line block slice.
fn recompute_block_live(
    code: &[Insn],
    deleted: &[bool],
    start: usize,
    end: usize,
    live_out: Registers,
    live_after: &mut [Registers],
) {
    let mut live = live_out;
    for pc in (start..end).rev() {
        live_after[pc] = live;
        if !deleted[pc] {
            effect(code[pc])
                .expect("admitted instruction")
                .demand(&mut live);
        }
    }
}

// ---- 3. Block-local Move / Borrow copy folding ----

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

/// Locate the contiguous object initialization prefix before a `Mov*` chain,
/// returning `(init_end, can_move, blocked_regs)` for both `NewObjectLit` and
/// `NewObject`.
fn find_move_prefix(code: &[Insn], orig_owner: u8) -> (usize, bool, Registers) {
    let is_lit = code[0].op == Opcode::NewObjectLit;
    let init_op = if is_lit {
        Opcode::InitField
    } else {
        Opcode::DefineField
    };
    let mut owner_set = Registers::default();
    owner_set.set(orig_owner, true);
    let mut blocked = Registers::default();

    for (pc, &insn) in code.iter().enumerate().skip(1) {
        if is_lit && insn.op == Opcode::FinishObjectLit && insn.a == orig_owner {
            return (pc + 1, true, blocked);
        }
        if !is_lit && insn.op == Opcode::Mov && insn.b == orig_owner {
            return (pc, true, blocked);
        }
        if insn.op == init_op && insn.a == orig_owner && insn.b != orig_owner {
            blocked.set(insn.b, true);
            continue;
        }
        let Some(step) = effect(insn) else {
            return (if is_lit { code.len() } else { pc }, false, blocked);
        };
        if step.reads_any(owner_set) || step.write() == Some(orig_owner) {
            return (if is_lit { code.len() } else { pc }, false, blocked);
        }
        for r in step.reads().into_iter().flatten() {
            blocked.set(r, true);
        }
        if let Some(w) = step.write() {
            blocked.set(w, true);
        }
    }
    (code.len(), false, blocked)
}

/// Fold directly provable Move and Borrow copies in one linear pass over the
/// straight-line basic-block slice starting at `code[0]`. Returns `Some(true)`
/// if any edit was applied.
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
    let (init_end, can_move, blocked) = find_move_prefix(code, orig_owner);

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

    let mut real_owners = Registers::default();
    real_owners.set(owner, true);
    let mut borrowed = Registers::default();
    let mut borrow_pc = [0u16; 256];
    redirects.clear();
    let mut any_borrow_deleted = false;

    for pc in start..code.len() {
        let insn = code[pc];
        if insn.op == Opcode::Mov
            && insn.a == insn.b
            && (real_owners.has(insn.a) || borrowed.has(insn.a))
        {
            deleted[pc] = true;
            any_borrow_deleted = true;
            continue;
        }
        let Some(step) = effect(insn) else {
            break;
        };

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

/// Exclusive end of the straight-line basic-block body starting at `start`
/// (stopping before any jump, terminator, jump target, or next allocation).
fn block_body_end(code: &[Insn], targets: &[TargetInfo], start: usize) -> usize {
    for (pc, &insn) in code.iter().enumerate().skip(start + 1) {
        if is_target(targets, pc)
            || is_alloc(insn.op)
            || branch_target(insn).is_some()
            || !falls_through(insn.op)
        {
            return pc;
        }
    }
    code.len()
}

fn rollback_block(
    code: &[Insn],
    work: &mut [Insn],
    deleted: &mut [bool],
    start: usize,
    body_end: usize,
    body_live_out: Registers,
    live_after: &mut [Registers],
) {
    work[start..body_end].copy_from_slice(&code[start..body_end]);
    deleted[start..body_end].fill(false);
    recompute_block_live(work, deleted, start, body_end, body_live_out, live_after);
}

// ---- 4. Unified forward-DAG ownership planning ----

#[derive(Clone, Copy)]
enum ArrivalKind {
    Fallthrough(u16),
    Jump(u16),
}

#[derive(Clone, Copy)]
struct Arrival {
    target_idx: u8,
    kind: ArrivalKind,
    fresh: Fresh,
}

const _: () = assert!(core::mem::size_of::<Arrival>() <= 128);

/// Resolve all incoming arrivals at jump target `targets[tidx]`. Joins only
/// when every CFG predecessor arrives from this allocation with identical live
/// owners; clears only genuinely dead aliases on incoming edges.
#[allow(clippy::too_many_arguments)]
fn resolve_join(
    code: &[Insn],
    targets: &[TargetInfo],
    tidx: usize,
    join_live: Registers,
    fallthrough: Option<Fresh>,
    arrivals: &mut Vec<Arrival>,
    edits: &mut AllocEdits,
) -> Option<Option<Fresh>> {
    let pc = usize::from(targets[tidx].pc);
    if let Some(f) = fallthrough {
        if arrivals.len() >= MAX_ARRIVALS {
            return None;
        }
        arrivals.try_reserve(1).ok()?;
        arrivals.push(Arrival {
            target_idx: tidx as u8,
            kind: ArrivalKind::Fallthrough(pc as u16),
            fresh: f,
        });
    }

    let count = arrivals
        .iter()
        .filter(|a| usize::from(a.target_idx) == tidx)
        .count();
    let mut joined = None;
    if count > 0 && count == usize::from(targets[tidx].preds) {
        let mut target_owners: Option<Registers> = None;
        let mut ok = true;
        for a in arrivals
            .iter()
            .filter(|a| usize::from(a.target_idx) == tidx)
        {
            if !a.fresh.is_ready() {
                ok = false;
                break;
            }
            let kept = a.fresh.owners().intersect(join_live);
            if kept.is_empty() {
                ok = false;
                break;
            }
            match target_owners {
                None => target_owners = Some(kept),
                Some(prev) if prev == kept => {}
                Some(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && let Some(kept) = target_owners {
            let mut merged: Option<Fresh> = None;
            for a in arrivals
                .iter()
                .filter(|a| usize::from(a.target_idx) == tidx)
            {
                let dead = a.fresh.owners().difference(kept);
                let mut aligned = a.fresh;
                if !dead.is_empty() {
                    aligned.clear_owners(dead);
                    let edit = match a.kind {
                        ArrivalKind::Fallthrough(before) => Edit::Before {
                            before,
                            clears: dead,
                            drop: None,
                            join_pc: pc as u16,
                        },
                        ArrivalKind::Jump(jpc) => {
                            let j = usize::from(jpc);
                            if code[j].op == Opcode::Jmp && !is_target(targets, j) {
                                Edit::Before {
                                    before: jpc,
                                    clears: dead,
                                    drop: None,
                                    join_pc: pc as u16,
                                }
                            } else {
                                Edit::JumpStub {
                                    jump_pc: jpc,
                                    target: pc as u16,
                                    target_idx: tidx as u8,
                                    clears: dead,
                                    drop: None,
                                    join_pc: pc as u16,
                                }
                            }
                        }
                    };
                    edits.push(edit)?;
                }
                merged = Some(match merged {
                    None => aligned,
                    Some(prev) => prev.join(aligned)?,
                });
            }
            joined = merged;
        }
    }
    arrivals.retain(|a| usize::from(a.target_idx) != tidx);
    Some(joined)
}

/// Handle a forward branch instruction at `pc`, emitting edge drops where the
/// object dies and depositing live arrivals into `arrivals`.
#[allow(clippy::too_many_arguments)]
fn plan_branch(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    targets: &[TargetInfo],
    target_live_in: &[Registers],
    pc: usize,
    target: usize,
    obj: Fresh,
    arrivals: &mut Vec<Arrival>,
    edits: &mut AllocEdits,
) -> Option<Option<Fresh>> {
    if !obj.is_ready() {
        return Some(None);
    }
    let tidx = target_index(targets, target).expect("collected target");
    if !obj.owners().intersects(target_live_in[tidx]) {
        let (clears, drop) = split_drop(obj.owners())?;
        let edit = if code[pc].op == Opcode::Jmp && !is_target(targets, pc) {
            Edit::Before {
                before: pc as u16,
                clears,
                drop: Some(drop),
                join_pc: pc as u16,
            }
        } else {
            Edit::JumpStub {
                jump_pc: pc as u16,
                target: target as u16,
                target_idx: tidx as u8,
                clears,
                drop: Some(drop),
                join_pc: target as u16,
            }
        };
        edits.push(edit)?;
    } else {
        if arrivals.len() >= MAX_ARRIVALS {
            return None;
        }
        arrivals.try_reserve(1).ok()?;
        arrivals.push(Arrival {
            target_idx: tidx as u8,
            kind: ArrivalKind::Jump(pc as u16),
            fresh: obj,
        });
    }

    if !falls_through(code[pc].op) {
        return Some(None);
    }
    let fall_pc = pc + 1;
    let fall_live = live_before(code, deleted, live_after, fall_pc);
    if !obj.owners().intersects(fall_live) {
        edits.push(insert_drop(fall_pc, obj.owners())?)?;
        return Some(None);
    }
    Some(Some(obj))
}

/// Single-allocation planner for both straight-line code and forward DAGs.
/// When `active` becomes `None` (e.g. hitting a subsequent allocation), jumps
/// straight to the earliest pending arrival target instead of scanning the
/// intervening suffix.
#[allow(clippy::too_many_arguments)]
fn plan_alloc(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    targets: &[TargetInfo],
    target_live_in: &[Registers],
    start_pc: usize,
    arrivals: &mut Vec<Arrival>,
    edits: &mut AllocEdits,
) -> Option<bool> {
    edits.clear();
    arrivals.clear();

    let first = Fresh::start(start_pc as u32, code[start_pc])?;
    if first.is_ready() && !first.owners().intersects(live_after[start_pc]) {
        edits.push(release_after(
            code,
            deleted,
            live_after,
            targets,
            start_pc,
            first.owners(),
        )?)?;
        return Some(true);
    }

    let mut active = Some(first);
    let mut target_cursor = targets.partition_point(|t| usize::from(t.pc) <= start_pc);
    let mut pc = start_pc + 1;

    while pc < code.len() {
        if target_cursor < targets.len() && usize::from(targets[target_cursor].pc) == pc {
            let tidx = target_cursor;
            target_cursor += 1;
            active = resolve_join(
                code,
                targets,
                tidx,
                target_live_in[tidx],
                active.take(),
                arrivals,
                edits,
            )?;
        }

        if deleted[pc] {
            pc += 1;
            continue;
        }
        let Some(mut obj) = active else {
            let Some(next_tidx) = arrivals.iter().map(|a| usize::from(a.target_idx)).min() else {
                break;
            };
            target_cursor = next_tidx;
            pc = usize::from(targets[next_tidx].pc);
            continue;
        };

        let insn = code[pc];
        if is_alloc(insn.op)
            || matches!(
                insn.op,
                Opcode::Return | Opcode::ReturnUndefined | Opcode::Throw
            )
        {
            active = None;
            pc += 1;
            continue;
        }

        let previous = obj.owners();
        let step = effect(insn)?;
        if obj.advance(step).is_none() {
            active = None;
            pc += 1;
            continue;
        }

        if let Some(target) = branch_target(insn) {
            active = plan_branch(
                code,
                deleted,
                live_after,
                targets,
                target_live_in,
                pc,
                target,
                obj,
                arrivals,
                edits,
            )?;
            pc += 1;
            continue;
        }

        if obj.owners().is_empty() {
            if !obj.is_ready() || step.reads_any(previous) {
                active = None;
                pc += 1;
                continue;
            }
            let reg = previous.single()?;
            let edit = if !is_target(targets, pc)
                && step.is_pure_const()
                && step.write() == Some(reg)
                && !live_after[pc].has(reg)
            {
                Edit::Replace { at: pc as u16, reg }
            } else {
                insert_drop(pc, previous)?
            };
            edits.push(edit)?;
            active = None;
            pc += 1;
            continue;
        }

        if obj.is_ready() && !obj.owners().intersects(live_after[pc]) {
            edits.push(release_after(
                code,
                deleted,
                live_after,
                targets,
                pc,
                obj.owners(),
            )?)?;
            active = None;
            pc += 1;
            continue;
        }

        active = Some(obj);
        pc += 1;
    }

    edits.prune_unused_clears();
    Some(edits.has_any_drop())
}

struct Planned {
    work: Vec<Insn>,
    deleted: Vec<bool>,
    edits: Vec<Edit>,
    has_branches: bool,
    added: usize,
}

/// Single reverse scan: validate effects, collect allocations, forward jump
/// targets, and exact incoming predecessor counts inline (straight-line units
/// leave `targets` empty with 0 heap allocation).
fn scan_unit(code: &[Insn]) -> Option<(Vec<u16>, Vec<TargetInfo>)> {
    let mut starts: Vec<u16> = Vec::new();
    let mut targets: Vec<TargetInfo> = Vec::new();
    for (pc, &i) in code.iter().enumerate().rev() {
        if i.op == Opcode::DropLocal {
            return None;
        }
        effect(i)?;
        if let Some(t) = branch_target(i) {
            if t <= pc || t >= code.len() {
                return None;
            }
            match targets.binary_search_by_key(&(t as u16), |info| info.pc) {
                Ok(idx) => targets[idx].preds = targets[idx].preds.saturating_add(1),
                Err(idx) => {
                    if targets.len() >= MAX_TARGETS {
                        return None;
                    }
                    let has_fallthrough = t > 0 && falls_through(code[t - 1].op);
                    targets.try_reserve(1).ok()?;
                    targets.insert(
                        idx,
                        TargetInfo {
                            pc: t as u16,
                            preds: 1 + u16::from(has_fallthrough),
                            has_fallthrough,
                        },
                    );
                }
            }
        }
        if is_alloc(i.op) {
            starts.try_reserve(1).ok()?;
            starts.push(pc as u16);
        }
    }
    (!starts.is_empty()).then_some((starts, targets))
}

fn plan(code: &[Insn]) -> Option<Planned> {
    if code.is_empty() {
        return None;
    }
    let (starts, targets) = scan_unit(code)?;

    let mut work = Vec::new();
    work.try_reserve_exact(code.len()).ok()?;
    work.extend_from_slice(code);
    let mut deleted = Vec::new();
    deleted.try_reserve_exact(code.len()).ok()?;
    deleted.resize(code.len(), false);

    let mut live_after = Vec::new();
    live_after.try_reserve_exact(code.len()).ok()?;
    let mut target_live_in = Vec::new();
    if !targets.is_empty() {
        target_live_in.try_reserve_exact(targets.len()).ok()?;
    }
    compute_live(
        &work,
        &deleted,
        &targets,
        &mut live_after,
        &mut target_live_in,
    );

    let budget = code.len().div_ceil(4).min(MAX_INSERTIONS);
    let mut edits = Vec::new();
    let mut any_drop = false;
    let mut added = 0usize;
    let mut post_targets = targets.len();
    let mut existing_stubs = [0u8; MAX_TARGETS];
    let mut redirects = Vec::new();
    let mut arrivals = Vec::new();
    let mut initial_edits = AllocEdits::default();
    let mut folded_edits = AllocEdits::default();

    for &start_u16 in &starts {
        let start = usize::from(start_u16);
        if plan_alloc(
            &work,
            &deleted,
            &live_after,
            &targets,
            &target_live_in,
            start,
            &mut arrivals,
            &mut initial_edits,
        ) != Some(true)
        {
            continue;
        }

        let body_end = block_body_end(&work, &targets, start);
        let body_live_out = live_before(&work, &deleted, &live_after, body_end);
        let changed = fold_copies(
            &mut work[start..body_end],
            &mut deleted[start..body_end],
            body_live_out,
            &live_after[start..body_end],
            &mut redirects,
        );

        let mut use_folded = false;
        if changed == Some(true) {
            recompute_block_live(
                &work,
                &deleted,
                start,
                body_end,
                body_live_out,
                &mut live_after,
            );
            let ok = plan_alloc(
                &work,
                &deleted,
                &live_after,
                &targets,
                &target_live_in,
                start,
                &mut arrivals,
                &mut folded_edits,
            ) == Some(true);
            let (di, dt) = folded_edits.cost(&existing_stubs, &targets);
            if ok && added + di <= budget && post_targets + dt <= MAX_TARGETS {
                use_folded = true;
            } else {
                rollback_block(
                    code,
                    &mut work,
                    &mut deleted,
                    start,
                    body_end,
                    body_live_out,
                    &mut live_after,
                );
            }
        } else if changed.is_none() {
            rollback_block(
                code,
                &mut work,
                &mut deleted,
                start,
                body_end,
                body_live_out,
                &mut live_after,
            );
        }

        let chosen = if use_folded {
            &folded_edits
        } else {
            &initial_edits
        };
        let (di, dt) = chosen.cost(&existing_stubs, &targets);
        if added + di > budget || post_targets + dt > MAX_TARGETS {
            if use_folded {
                rollback_block(
                    code,
                    &mut work,
                    &mut deleted,
                    start,
                    body_end,
                    body_live_out,
                    &mut live_after,
                );
            }
            continue;
        }

        // Committed equal-length `Replace`s write `DropLocal` directly into
        // `work` (each `at > start` is strictly dominated by `start`, so later
        // iterations for earlier allocations never visit or roll back `at`).
        // `edits` then holds only length-changing `Before`/`JumpStub` entries
        // (`payload_insns() >= 1`), keeping `edits.len() <= MAX_INSERTIONS`.
        for &e in &chosen.edits {
            match e {
                Edit::Replace { at, reg } => {
                    work[usize::from(at)] = Insn::new(Opcode::DropLocal, reg, 0, 0, 0);
                }
                Edit::JumpStub { target_idx, .. } => {
                    let tidx = usize::from(target_idx);
                    existing_stubs[tidx] = existing_stubs[tidx].saturating_add(1);
                    edits.try_reserve(1).ok()?;
                    edits.push(e);
                }
                Edit::Before { .. } => {
                    edits.try_reserve(1).ok()?;
                    edits.push(e);
                }
            }
        }
        any_drop = true;
        added += di;
        post_targets += dt;
    }

    debug_assert!(edits.len() <= MAX_INSERTIONS);
    any_drop.then_some(Planned {
        work,
        deleted,
        edits,
        has_branches: !targets.is_empty(),
        added,
    })
}

// ---- 5. Strictly-forward emission and remapping ----

fn emit_clears_and_drop(out: &mut Vec<Insn>, clears: Registers, drop: Option<u8>) {
    for r in clears.iter() {
        out.push(Insn::new(Opcode::LoadUndefined, r, 0, 0, 0));
    }
    if let Some(r) = drop {
        out.push(Insn::new(Opcode::DropLocal, r, 0, 0, 0));
    }
}

struct Emitted {
    out: Vec<Insn>,
    orig_to_new: Vec<u32>,
    stub_targets: Vec<(u16, u32)>,
    orig_jumps: Vec<(u32, u16)>,
}

fn emit_code(planned: &Planned) -> Option<Emitted> {
    let len = planned.work.len();
    let mut out = Vec::new();
    out.try_reserve_exact(len + planned.added).ok()?;
    let mut orig_to_new = Vec::new();
    orig_to_new.try_reserve_exact(len + 1).ok()?;
    let mut stub_targets: Vec<(u16, u32)> = Vec::new();
    let mut orig_jumps: Vec<(u32, u16)> = Vec::new();

    let mut eidx = 0usize;
    for orig_pc in 0..len {
        let orig_u16 = orig_pc as u16;
        // 1. Sequential/fallthrough releases and pre-Jmp clears before `orig_pc`.
        while let Some(&Edit::Before {
            before,
            clears,
            drop,
            ..
        }) = planned.edits.get(eidx)
            && before == orig_u16
        {
            emit_clears_and_drop(&mut out, clears, drop);
            eidx += 1;
        }

        // 2. Strictly-forward jump-edge stubs placed immediately before `orig_pc`.
        let stub_start = eidx;
        while let Some(&Edit::JumpStub { target, .. }) = planned.edits.get(eidx)
            && target == orig_u16
        {
            eidx += 1;
        }
        if stub_start < eidx {
            let prev_falls = (0..orig_pc)
                .rev()
                .find(|&p| !planned.deleted[p])
                .is_some_and(|p| falls_through(planned.work[p].op));
            if prev_falls {
                out.push(Insn::new(Opcode::Jmp, 0, 0, 0, orig_pc as u32));
            }
            for idx in stub_start..eidx {
                let Edit::JumpStub {
                    jump_pc,
                    clears,
                    drop,
                    ..
                } = planned.edits[idx]
                else {
                    unreachable!();
                };
                stub_targets.try_reserve(1).ok()?;
                stub_targets.push((jump_pc, out.len() as u32));
                emit_clears_and_drop(&mut out, clears, drop);
                if idx + 1 < eidx {
                    out.push(Insn::new(Opcode::Jmp, 0, 0, 0, orig_pc as u32));
                }
            }
        }

        // 3. Record `orig_to_new[orig_pc]` right before emitting `orig_pc`.
        orig_to_new.push(out.len() as u32);

        if !planned.deleted[orig_pc] {
            let insn = planned.work[orig_pc];
            if planned.has_branches && branch_target(insn).is_some() {
                orig_jumps.try_reserve(1).ok()?;
                orig_jumps.push((out.len() as u32, orig_u16));
            }
            out.push(insn);
        }
    }
    debug_assert_eq!(eidx, planned.edits.len());
    orig_to_new.push(out.len() as u32);

    Some(Emitted {
        out,
        orig_to_new,
        stub_targets,
        orig_jumps,
    })
}

/// Remap forward jumps and `FinishObjectLit.imm`, enforcing the hard
/// `MAX_CODE` and `MAX_TARGETS` publication caps before mutating `unit`.
fn remap_and_check(emitted: &mut Emitted, has_branches: bool) -> bool {
    if emitted.out.len() > MAX_CODE {
        return false;
    }
    emitted.stub_targets.sort_by_key(|&(jpc, _)| jpc);
    let mut oj_idx = 0usize;
    let mut final_targets: Vec<u16> = Vec::new();
    for (out_pc, insn) in emitted.out.iter_mut().enumerate() {
        if insn.op == Opcode::FinishObjectLit {
            insn.imm = emitted
                .orig_to_new
                .get(insn.imm as usize)
                .copied()
                .unwrap_or(insn.imm);
            continue;
        }
        if branch_target(*insn).is_none() {
            continue;
        }
        let mut patched = false;
        if oj_idx < emitted.orig_jumps.len() && emitted.orig_jumps[oj_idx].0 == out_pc as u32 {
            let jpc = emitted.orig_jumps[oj_idx].1;
            oj_idx += 1;
            if let Ok(sidx) = emitted.stub_targets.binary_search_by_key(&jpc, |&(k, _)| k) {
                insn.imm = emitted.stub_targets[sidx].1;
                patched = true;
            }
        }
        if !patched {
            insn.imm = emitted
                .orig_to_new
                .get(insn.imm as usize)
                .copied()
                .unwrap_or(insn.imm);
        }
        if has_branches {
            let t = insn.imm as u16;
            if let Err(idx) = final_targets.binary_search(&t) {
                if final_targets.len() >= MAX_TARGETS || final_targets.try_reserve(1).is_err() {
                    return false;
                }
                final_targets.insert(idx, t);
            }
        }
    }
    true
}

pub(super) fn optimize(unit: &mut CodeUnit) {
    let code = &*unit.code;
    if !eligible(unit) || code.len() > MAX_CODE || !code.iter().any(|i| is_alloc(i.op)) {
        return;
    }
    let Some(mut planned) = plan(code) else {
        return;
    };

    planned.edits.sort_by_key(|e| e.sort_key());
    let Some(mut emitted) = emit_code(&planned) else {
        return;
    };
    if !remap_and_check(&mut emitted, planned.has_branches) {
        return;
    }

    if !unit.positions().is_empty() {
        let mut points = core::mem::take(&mut unit.metadata_mut().positions).into_vec();
        for pos in &mut points {
            pos.pc = emitted
                .orig_to_new
                .get(pos.pc as usize)
                .copied()
                .unwrap_or(emitted.out.len() as u32);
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

    unit.code = emitted.out.into();
}

#[cfg(all(test, not(feature = "register-stress")))]
#[path = "ownership_tests.rs"]
mod tests;
