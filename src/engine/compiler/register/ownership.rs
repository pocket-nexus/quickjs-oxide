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

#[derive(Clone, Copy)]
enum Release {
    /// Emit `LoadUndefined` for non-final holders and `DropLocal` for the last
    /// holder immediately before `before` (on the fallthrough / sequential path).
    Insert { before: usize, holders: Registers },
    /// Replace a dead, non-throwing constant overwrite of the sole holder.
    Replace { at: usize, reg: u8 },
}

#[derive(Clone, Copy)]
enum EdgeAction {
    /// Emit `clears` (`LoadUndefined`) and optional `drop` (`DropLocal`)
    /// immediately before `before` (fallthrough edge into `before`, or directly
    /// before a non-target unconditional `Jmp`).
    Before {
        before: usize,
        clears: Registers,
        drop: Option<u8>,
        join_pc: usize,
    },
    /// Emit a strictly-forward stub right before `target` for the jump at
    /// `jump_pc` (`jump_pc < stub < target`).
    JumpStub {
        jump_pc: usize,
        target: usize,
        target_idx: usize,
        clears: Registers,
        drop: Option<u8>,
        join_pc: usize,
    },
}

impl EdgeAction {
    fn payload_insns(self) -> usize {
        match self {
            Self::Before { clears, drop, .. } | Self::JumpStub { clears, drop, .. } => {
                clears.count() + usize::from(drop.is_some())
            }
        }
    }

    fn has_drop(self) -> bool {
        match self {
            Self::Before { drop, .. } | Self::JumpStub { drop, .. } => drop.is_some(),
        }
    }

    fn join_pc(self) -> usize {
        match self {
            Self::Before { join_pc, .. } | Self::JumpStub { join_pc, .. } => join_pc,
        }
    }

    fn drop_pc(self) -> Option<usize> {
        match self {
            Self::Before {
                before,
                drop: Some(_),
                ..
            } => Some(before),
            Self::JumpStub {
                target,
                drop: Some(_),
                ..
            } => Some(target),
            _ => None,
        }
    }
}

fn is_alloc(op: Opcode) -> bool {
    matches!(op, Opcode::NewObject | Opcode::NewObjectLit)
}

fn target_index(targets: &[u16], pc: usize) -> Option<usize> {
    if targets.is_empty() {
        return None;
    }
    targets.binary_search(&(pc as u16)).ok()
}

fn is_target(targets: &[u16], pc: usize) -> bool {
    target_index(targets, pc).is_some()
}

/// Compute exact `live_after[pc]` for `0..code.len()` and `target_live_in[i]`
/// for every jump target `targets[i]` in one reverse pass. Works identically
/// for straight-line code (`targets.is_empty()`) and forward-only DAGs.
fn compute_live(
    code: &[Insn],
    deleted: &[bool],
    targets: &[u16],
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
                let idx = targets
                    .binary_search(&(t as u16))
                    .expect("collected forward target");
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
        if cursor > 0 && usize::from(targets[cursor - 1]) == pc {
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
) -> Registers {
    let mut live = live_out;
    for pc in (start..end).rev() {
        live_after[pc] = live;
        if !deleted[pc] {
            effect(code[pc])
                .expect("admitted instruction")
                .demand(&mut live);
        }
    }
    live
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

/// Split `holders` into `(non_final_clears, final_drop)`.
fn split_drop(holders: Registers) -> Option<(Registers, u8)> {
    let mut last = None;
    for r in holders.iter() {
        last = Some(r);
    }
    let drop = last?;
    let mut clears = holders;
    clears.set(drop, false);
    Some((clears, drop))
}

/// Release right after `after_pc`, folding into an immediately following dead
/// constant overwrite of the sole holder when safe (never across a jump target
/// or non-fallthrough instruction).
fn release_after(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    targets: &[u16],
    after_pc: usize,
    holders: Registers,
) -> Release {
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
        return Release::Replace { at: next, reg };
    }
    Release::Insert {
        before: after_pc + 1,
        holders,
    }
}

#[derive(Clone, Copy)]
enum ArrivalKind {
    Fallthrough(usize),
    Jump(usize),
}

#[derive(Clone, Copy)]
struct Arrival {
    target_idx: u16,
    kind: ArrivalKind,
    fresh: Fresh,
}

#[derive(Default)]
struct AllocEdits {
    releases: Vec<Release>,
    edges: Vec<EdgeAction>,
}

impl AllocEdits {
    fn clear(&mut self) {
        self.releases.clear();
        self.edges.clear();
    }

    fn has_any_drop(&self) -> bool {
        !self.releases.is_empty() || self.edges.iter().any(|e| e.has_drop())
    }

    fn max_drop_pc(&self) -> Option<usize> {
        let r_max = self.releases.iter().map(|r| match *r {
            Release::Insert { before, .. } => before,
            Release::Replace { at, .. } => at,
        });
        let e_max = self.edges.iter().filter_map(|e| e.drop_pc());
        r_max.chain(e_max).max()
    }

    /// Drop join-alignment clears whose merged state never leads to any drop.
    fn prune_unused_clears(&mut self) {
        let Some(max_drop) = self.max_drop_pc() else {
            self.edges.clear();
            return;
        };
        self.edges
            .retain(|e| e.has_drop() || e.join_pc() <= max_drop);
    }

    /// Exact number of *new* distinct jump targets added by `JumpStub`s.
    fn delta_targets(&self, existing_stubs: &[u8], total_preds: &[u16]) -> usize {
        let mut new_targets = 0usize;
        let mut added_stubs = [0u8; MAX_TARGETS];
        for &e in &self.edges {
            if let EdgeAction::JumpStub { target_idx, .. } = e {
                let before = existing_stubs[target_idx] + added_stubs[target_idx];
                if before > 0 || total_preds[target_idx] >= 2 {
                    new_targets += 1;
                }
                added_stubs[target_idx] = added_stubs[target_idx].saturating_add(1);
            }
        }
        new_targets
    }

    /// Exact instruction count delta (including any new skip/bridge `Jmp`s).
    fn delta_insns(&self, existing_stubs: &[u8], target_has_fallthrough: &[bool]) -> usize {
        let mut total = 0usize;
        for &r in &self.releases {
            if let Release::Insert { holders, .. } = r {
                total += holders.count();
            }
        }
        let mut added_stubs = [0u8; MAX_TARGETS];
        for &e in &self.edges {
            total += e.payload_insns();
            if let EdgeAction::JumpStub { target_idx, .. } = e {
                let before = existing_stubs[target_idx] + added_stubs[target_idx];
                if before == 0 {
                    if target_has_fallthrough[target_idx] {
                        total += 1; // forward skip Jmp over stub(s)
                    }
                } else {
                    total += 1; // forward bridge Jmp after previous stub
                }
                added_stubs[target_idx] = added_stubs[target_idx].saturating_add(1);
            }
        }
        total
    }
}

/// Unified single-allocation planner for both straight-line code and forward
/// DAGs. Walks forward once from `start_pc`, depositing active states across
/// forward jumps, aligning only genuinely dead aliases at joins, and emitting
/// per-path drops on interior last reads or branch edges.
#[allow(clippy::too_many_arguments)]
fn plan_alloc(
    code: &[Insn],
    deleted: &[bool],
    live_after: &[Registers],
    targets: &[u16],
    total_preds: &[u16],
    target_live_in: &[Registers],
    start_pc: usize,
    arrivals: &mut Vec<Arrival>,
    edits: &mut AllocEdits,
) -> Option<bool> {
    edits.clear();
    arrivals.clear();

    let first = Fresh::start(start_pc as u32, code[start_pc])?;
    if first.is_ready() && !first.owners().intersects(live_after[start_pc]) {
        edits.releases.try_reserve(1).ok()?;
        edits.releases.push(release_after(
            code,
            deleted,
            live_after,
            targets,
            start_pc,
            first.owners(),
        ));
        return Some(true);
    }

    let mut active = Some(first);
    let mut target_cursor = targets.partition_point(|&t| usize::from(t) <= start_pc);

    for pc in (start_pc + 1)..code.len() {
        // Resolve incoming edges at a forward jump target.
        if target_cursor < targets.len() && usize::from(targets[target_cursor]) == pc {
            let tidx = target_cursor;
            target_cursor += 1;

            // Collect fallthrough arrival if active reached `pc`.
            if let Some(f) = active.take() {
                if arrivals.len() >= MAX_ARRIVALS {
                    return None;
                }
                arrivals.try_reserve(1).ok()?;
                arrivals.push(Arrival {
                    target_idx: tidx as u16,
                    kind: ArrivalKind::Fallthrough(pc),
                    fresh: f,
                });
            }

            // Count all arrivals for `tidx`.
            let count = arrivals
                .iter()
                .filter(|a| usize::from(a.target_idx) == tidx)
                .count();
            if count > 0 && count == usize::from(total_preds[tidx]) {
                let join_live = target_live_in[tidx];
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
                            edits.edges.try_reserve(1).ok()?;
                            match a.kind {
                                ArrivalKind::Fallthrough(before) => {
                                    edits.edges.push(EdgeAction::Before {
                                        before,
                                        clears: dead,
                                        drop: None,
                                        join_pc: pc,
                                    });
                                }
                                ArrivalKind::Jump(jpc) => {
                                    if code[jpc].op == Opcode::Jmp && !is_target(targets, jpc) {
                                        edits.edges.push(EdgeAction::Before {
                                            before: jpc,
                                            clears: dead,
                                            drop: None,
                                            join_pc: pc,
                                        });
                                    } else {
                                        edits.edges.push(EdgeAction::JumpStub {
                                            jump_pc: jpc,
                                            target: pc,
                                            target_idx: tidx,
                                            clears: dead,
                                            drop: None,
                                            join_pc: pc,
                                        });
                                    }
                                }
                            }
                        }
                        merged = Some(match merged {
                            None => aligned,
                            Some(prev) => prev.join(aligned)?,
                        });
                    }
                    active = merged;
                }
            }
            arrivals.retain(|a| usize::from(a.target_idx) != tidx);
        }

        if deleted[pc] {
            continue;
        }
        let Some(mut obj) = active else {
            if arrivals.is_empty() {
                break;
            }
            continue;
        };

        let insn = code[pc];
        // Another allocation replaces `active` on this path.
        if is_alloc(insn.op) {
            active = None;
            continue;
        }

        // Terminators without fallthrough end this path.
        if matches!(
            insn.op,
            Opcode::Return | Opcode::ReturnUndefined | Opcode::Throw
        ) {
            active = None;
            continue;
        }

        let previous = obj.owners();
        let step = effect(insn)?;
        if obj.advance(step).is_none() {
            active = None;
            continue;
        }

        // Forward branch: handle jump edge and (if conditional) fallthrough edge.
        if let Some(t) = branch_target(insn) {
            if !obj.is_ready() {
                active = None;
                continue;
            }
            let tidx = targets
                .binary_search(&(t as u16))
                .expect("collected target");
            let target_live = target_live_in[tidx];
            if !obj.owners().intersects(target_live) {
                let (clears, drop) = split_drop(obj.owners())?;
                edits.edges.try_reserve(1).ok()?;
                if insn.op == Opcode::Jmp && !is_target(targets, pc) {
                    edits.edges.push(EdgeAction::Before {
                        before: pc,
                        clears,
                        drop: Some(drop),
                        join_pc: pc,
                    });
                } else {
                    edits.edges.push(EdgeAction::JumpStub {
                        jump_pc: pc,
                        target: t,
                        target_idx: tidx,
                        clears,
                        drop: Some(drop),
                        join_pc: t,
                    });
                }
            } else {
                if arrivals.len() >= MAX_ARRIVALS {
                    return None;
                }
                arrivals.try_reserve(1).ok()?;
                arrivals.push(Arrival {
                    target_idx: tidx as u16,
                    kind: ArrivalKind::Jump(pc),
                    fresh: obj,
                });
            }

            if !falls_through(insn.op) {
                active = None;
            } else {
                let fall_pc = pc + 1;
                let fall_live = live_before(code, deleted, live_after, fall_pc);
                if !obj.owners().intersects(fall_live) {
                    let (clears, drop) = split_drop(obj.owners())?;
                    edits.edges.try_reserve(1).ok()?;
                    edits.edges.push(EdgeAction::Before {
                        before: fall_pc,
                        clears,
                        drop: Some(drop),
                        join_pc: fall_pc,
                    });
                    active = None;
                } else {
                    active = Some(obj);
                }
            }
            continue;
        }

        // Overwrite killed the last remaining physical owner.
        if obj.owners().is_empty() {
            if !obj.is_ready() || step.reads_any(previous) {
                active = None;
                continue;
            }
            let reg = previous.single()?;
            edits.releases.try_reserve(1).ok()?;
            if !is_target(targets, pc)
                && step.is_pure_const()
                && step.write() == Some(reg)
                && !live_after[pc].has(reg)
            {
                edits.releases.push(Release::Replace { at: pc, reg });
            } else {
                edits.releases.push(Release::Insert {
                    before: pc,
                    holders: previous,
                });
            }
            active = None;
            continue;
        }

        // Interior last read: object is dead immediately after `pc`.
        if obj.is_ready() && !obj.owners().intersects(live_after[pc]) {
            edits.releases.try_reserve(1).ok()?;
            edits.releases.push(release_after(
                code,
                deleted,
                live_after,
                targets,
                pc,
                obj.owners(),
            ));
            active = None;
            continue;
        }

        active = Some(obj);
    }

    edits.prune_unused_clears();
    Some(edits.has_any_drop())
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
fn block_body_end(code: &[Insn], targets: &[u16], start: usize) -> usize {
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

struct Planned {
    work: Vec<Insn>,
    deleted: Vec<bool>,
    releases: Vec<Release>,
    edges: Vec<EdgeAction>,
    targets: Vec<u16>,
    added: usize,
}

fn plan(code: &[Insn]) -> Option<Planned> {
    if code.is_empty() {
        return None;
    }

    // Single reverse pass: validate effects, collect allocations & forward
    // jump targets (straight-line units leave `targets` empty with 0 allocs).
    let mut starts: Vec<u16> = Vec::new();
    let mut targets: Vec<u16> = Vec::new();
    for (pc, &i) in code.iter().enumerate().rev() {
        if i.op == Opcode::DropLocal {
            return None;
        }
        effect(i)?;
        if let Some(t) = branch_target(i) {
            if t <= pc || t >= code.len() {
                return None;
            }
            if let Err(idx) = targets.binary_search(&(t as u16)) {
                if targets.len() >= MAX_TARGETS {
                    return None;
                }
                targets.try_reserve(1).ok()?;
                targets.insert(idx, t as u16);
            }
        }
        if is_alloc(i.op) {
            starts.try_reserve(1).ok()?;
            starts.push(pc as u16);
        }
    }
    if starts.is_empty() {
        return None;
    }

    // Count total incoming predecessors for each jump target (jumps + optional
    // fallthrough from `t - 1`). Only allocated when branches exist.
    let mut total_preds: Vec<u16> = Vec::new();
    let mut target_has_fallthrough: Vec<bool> = Vec::new();
    if !targets.is_empty() {
        total_preds.try_reserve_exact(targets.len()).ok()?;
        total_preds.resize(targets.len(), 0);
        target_has_fallthrough
            .try_reserve_exact(targets.len())
            .ok()?;
        for (idx, &t_u16) in targets.iter().enumerate() {
            let t = usize::from(t_u16);
            let ft = t > 0 && falls_through(code[t - 1].op);
            target_has_fallthrough.push(ft);
            if ft {
                total_preds[idx] = 1;
            }
        }
        for &i in code {
            if let Some(t) = branch_target(i) {
                let idx = targets
                    .binary_search(&(t as u16))
                    .expect("collected target");
                total_preds[idx] = total_preds[idx].saturating_add(1);
            }
        }
    }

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
    let mut releases = Vec::new();
    let mut edges = Vec::new();
    let mut added = 0usize;
    let mut post_targets = targets.len();
    let mut existing_stubs = [0u8; MAX_TARGETS];
    let mut redirects = Vec::new();
    let mut arrivals = Vec::new();
    let mut initial_edits = AllocEdits::default();
    let mut folded_edits = AllocEdits::default();

    for &start_u16 in &starts {
        let start = usize::from(start_u16);
        let has_initial = plan_alloc(
            &work,
            &deleted,
            &live_after,
            &targets,
            &total_preds,
            &target_live_in,
            start,
            &mut arrivals,
            &mut initial_edits,
        ) == Some(true);

        if !has_initial {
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

        let use_folded = if changed == Some(true) {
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
                &total_preds,
                &target_live_in,
                start,
                &mut arrivals,
                &mut folded_edits,
            ) == Some(true);
            if ok
                && added + folded_edits.delta_insns(&existing_stubs, &target_has_fallthrough)
                    <= budget
                && post_targets + folded_edits.delta_targets(&existing_stubs, &total_preds)
                    <= MAX_TARGETS
            {
                true
            } else {
                // Roll back the whole allocation's copy-fold rewrite.
                work[start..body_end].copy_from_slice(&code[start..body_end]);
                deleted[start..body_end].fill(false);
                recompute_block_live(
                    &work,
                    &deleted,
                    start,
                    body_end,
                    body_live_out,
                    &mut live_after,
                );
                false
            }
        } else {
            if changed.is_none() {
                work[start..body_end].copy_from_slice(&code[start..body_end]);
                deleted[start..body_end].fill(false);
            }
            false
        };

        let chosen = if use_folded {
            &folded_edits
        } else {
            &initial_edits
        };
        let delta = chosen.delta_insns(&existing_stubs, &target_has_fallthrough);
        let delta_tgts = chosen.delta_targets(&existing_stubs, &total_preds);
        if added + delta > budget || post_targets + delta_tgts > MAX_TARGETS {
            // Exceeds insertion or target budget: abandon this whole allocation cleanly.
            if use_folded {
                work[start..body_end].copy_from_slice(&code[start..body_end]);
                deleted[start..body_end].fill(false);
                recompute_block_live(
                    &work,
                    &deleted,
                    start,
                    body_end,
                    body_live_out,
                    &mut live_after,
                );
            }
            continue;
        }

        releases.try_reserve(chosen.releases.len()).ok()?;
        releases.extend_from_slice(&chosen.releases);
        edges.try_reserve(chosen.edges.len()).ok()?;
        for &e in &chosen.edges {
            if let EdgeAction::JumpStub { target_idx, .. } = e {
                existing_stubs[target_idx] = existing_stubs[target_idx].saturating_add(1);
            }
            edges.push(e);
        }
        added += delta;
        post_targets += delta_tgts;
    }

    (!releases.is_empty() || !edges.is_empty()).then_some(Planned {
        work,
        deleted,
        releases,
        edges,
        targets,
        added,
    })
}

fn emit_clears_and_drop(out: &mut Vec<Insn>, clears: Registers, drop: Option<u8>) {
    for r in clears.iter() {
        out.push(Insn::new(Opcode::LoadUndefined, r, 0, 0, 0));
    }
    if let Some(r) = drop {
        out.push(Insn::new(Opcode::DropLocal, r, 0, 0, 0));
    }
}

pub(super) fn optimize(unit: &mut CodeUnit) {
    let code = &*unit.code;
    if !eligible(unit) || code.len() > MAX_CODE || !code.iter().any(|i| is_alloc(i.op)) {
        return;
    }
    let Some(mut planned) = plan(code) else {
        return;
    };

    planned.releases.sort_by_key(|r| match *r {
        Release::Insert { before, .. } => (before, 0u8),
        Release::Replace { at, .. } => (at, 1u8),
    });
    planned.edges.sort_by_key(|e| match *e {
        EdgeAction::Before { before, .. } => (before, 0u8, 0usize),
        EdgeAction::JumpStub {
            target, jump_pc, ..
        } => (target, 1u8, jump_pc),
    });

    let mut out = Vec::new();
    if out.try_reserve_exact(code.len() + planned.added).is_err() {
        return;
    }
    let mut orig_to_new = Vec::new();
    if orig_to_new.try_reserve_exact(code.len() + 1).is_err() {
        return;
    }
    // Map emitted jump-edge stubs: `(jump_orig_pc, stub_new_pc)`.
    let mut stub_targets: Vec<(u16, u32)> = Vec::new();
    let has_branches = !planned.targets.is_empty();
    let mut orig_jump_at_out: Vec<(u32, u16)> = Vec::new();

    let mut rel_idx = 0usize;
    let mut edge_idx = 0usize;

    for orig_pc in 0..code.len() {
        // 1. Sequential/fallthrough releases immediately before `orig_pc`.
        while let Some(&Release::Insert { before, holders }) = planned.releases.get(rel_idx)
            && before == orig_pc
        {
            if let Some((clears, drop)) = split_drop(holders) {
                emit_clears_and_drop(&mut out, clears, Some(drop));
            }
            rel_idx += 1;
        }

        // 2. Fallthrough-edge / pre-Jmp actions immediately before `orig_pc`.
        while let Some(&EdgeAction::Before {
            before,
            clears,
            drop,
            ..
        }) = planned.edges.get(edge_idx)
            && before == orig_pc
        {
            emit_clears_and_drop(&mut out, clears, drop);
            edge_idx += 1;
        }

        // 3. Strictly-forward jump-edge stubs placed immediately before `orig_pc`.
        let stub_start = edge_idx;
        while let Some(&EdgeAction::JumpStub { target, .. }) = planned.edges.get(edge_idx)
            && target == orig_pc
        {
            edge_idx += 1;
        }
        if stub_start < edge_idx {
            let prev_falls = (0..orig_pc)
                .rev()
                .find(|&p| !planned.deleted[p])
                .is_some_and(|p| falls_through(planned.work[p].op));
            if prev_falls {
                // Skip over the jump-edge stub(s) straight to `orig_pc`.
                out.push(Insn::new(Opcode::Jmp, 0, 0, 0, orig_pc as u32));
            }
            for idx in stub_start..edge_idx {
                let EdgeAction::JumpStub {
                    jump_pc,
                    clears,
                    drop,
                    ..
                } = planned.edges[idx]
                else {
                    unreachable!();
                };
                if stub_targets.try_reserve(1).is_err() {
                    return;
                }
                stub_targets.push((jump_pc as u16, out.len() as u32));
                emit_clears_and_drop(&mut out, clears, drop);
                if idx + 1 < edge_idx {
                    out.push(Insn::new(Opcode::Jmp, 0, 0, 0, orig_pc as u32));
                }
            }
        }

        // 4. Record `orig_to_new[orig_pc]` right before emitting `orig_pc`.
        orig_to_new.push(out.len() as u32);

        if let Some(&Release::Replace { at, reg }) = planned.releases.get(rel_idx)
            && at == orig_pc
        {
            out.push(Insn::new(Opcode::DropLocal, reg, 0, 0, 0));
            rel_idx += 1;
        } else if !planned.deleted[orig_pc] {
            let insn = planned.work[orig_pc];
            if has_branches && branch_target(insn).is_some() {
                if orig_jump_at_out.try_reserve(1).is_err() {
                    return;
                }
                orig_jump_at_out.push((out.len() as u32, orig_pc as u16));
            }
            out.push(insn);
        }
    }
    debug_assert_eq!(rel_idx, planned.releases.len());
    debug_assert_eq!(edge_idx, planned.edges.len());
    orig_to_new.push(out.len() as u32);

    // Remap all forward jump targets (original + synthetic skip/bridge Jmps)
    // and `FinishObjectLit.imm` creator PCs.
    stub_targets.sort_by_key(|&(jpc, _)| jpc);
    let mut oj_idx = 0usize;
    for (out_pc, insn) in out.iter_mut().enumerate() {
        if insn.op == Opcode::FinishObjectLit {
            insn.imm = orig_to_new
                .get(insn.imm as usize)
                .copied()
                .unwrap_or(insn.imm);
        } else if branch_target(*insn).is_some() {
            let mut patched = false;
            if oj_idx < orig_jump_at_out.len() && orig_jump_at_out[oj_idx].0 == out_pc as u32 {
                let jpc = orig_jump_at_out[oj_idx].1;
                oj_idx += 1;
                if let Ok(sidx) = stub_targets.binary_search_by_key(&jpc, |&(k, _)| k) {
                    insn.imm = stub_targets[sidx].1;
                    patched = true;
                }
            }
            if !patched {
                insn.imm = orig_to_new
                    .get(insn.imm as usize)
                    .copied()
                    .unwrap_or(insn.imm);
            }
        }
    }

    // Hard publication-limit guard: never emit a unit that exceeds MAX_CODE
    // or MAX_TARGETS after insertions; leave the original unit intact instead.
    if out.len() > MAX_CODE {
        return;
    }
    if has_branches {
        let mut final_targets: Vec<u16> = Vec::new();
        for &insn in &out {
            if let Some(t) = branch_target(insn)
                && let Err(idx) = final_targets.binary_search(&(t as u16))
            {
                if final_targets.len() >= MAX_TARGETS || final_targets.try_reserve(1).is_err() {
                    return;
                }
                final_targets.insert(idx, t as u16);
            }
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

    #[test]
    fn p4_forward_cfg_shared_tail_critical_edges_and_one_side_escape() {
        let assert_all_jumps_forward = |unit: &CodeUnit, label: &str| {
            let text = disassemble(unit, &mut key_placeholder);
            for (pc, &insn) in unit.code.iter().enumerate() {
                if let Some(t) = branch_target(insn) {
                    assert!(
                        t > pc,
                        "{label}: jump at {pc} -> {t} must be strictly forward:\n{text}"
                    );
                }
            }
        };

        // 1. Shared tail block: both branches update own fields, single DropLocal in tail.
        let shared = compile_fn(
            "function f(c){let a={x:1,y:2};if(c){a.x=2}else{a.y=1}return a.x===a.y} f(true)",
        );
        let text = disassemble(&shared, &mut key_placeholder);
        assert_all_jumps_forward(&shared, "shared_tail");
        assert_eq!(
            shared
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 2. Dead-alias alignment at join: `b = a` is dead at shared tail, cleared
        //    only on the then-branch so shared tail still retires `a`.
        let join_clear = compile_fn(
            "function f(c){let a={x:1,y:2};let t=0;if(c){let b=a;t=b.x}return a.y===t} f(true)",
        );
        let text = disassemble(&join_clear, &mut key_placeholder);
        assert_all_jumps_forward(&join_clear, "join_clear");
        assert_eq!(
            join_clear
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 3. Critical edge kind 2 (jump edge into shared tail): `if (c) { res = a.x; } return res;`
        //    emits 2 DropLocals (one in then + skip Jmp, one in forward stub before Return).
        let crit_jump = compile_fn(
            "function f(c){let a={x:1,y:2};let res=0;if(c){res=a.x}return res} f(false)",
        );
        let text = disassemble(&crit_jump, &mut key_placeholder);
        assert_all_jumps_forward(&crit_jump, "crit_jump");
        assert_eq!(
            crit_jump
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            2,
            "{text}"
        );

        // 4. Critical edge kind 1 (fallthrough into shared tail also targeted by
        //    an earlier jump before the allocation).
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::JTrue, 2, 0, 0, 4)); // pc 0 -> @4 (before alloc!)
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0)); // pc 1
        b.raw(Insn::new(Opcode::JTrue, 3, 0, 0, 5)); // pc 2 -> @5; fallthrough -> @4
        b.raw(Insn::new(Opcode::LoadInt, 4, 0, 0, 0)); // pc 3 (falls into @4)
        b.raw(Insn::new(Opcode::Return, 4, 0, 0, 0)); // pc 4: shared tail (indegree 2)
        b.raw(Insn::new(Opcode::StrictEq, 4, 1, 1, 0)); // pc 5: uses r1
        b.raw(Insn::new(Opcode::Return, 4, 0, 0, 0)); // pc 6
        let mut crit_ft = b.finish(UnitLayout {
            register_count: 5,
            ..Default::default()
        });
        optimize(&mut crit_ft);
        let text = disassemble(&crit_ft, &mut key_placeholder);
        assert_all_jumps_forward(&crit_ft, "crit_fallthrough");
        assert_eq!(
            crit_ft
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            2,
            "{text}"
        );
        let mut store = CodeStore::default();
        store.publish(crit_ft).unwrap();

        // 5. One-side escape: `if (c) return a; return a.x;` drops only on else path.
        let one_side =
            compile_fn("function f(c){let a={x:1,y:2};if(c)return a;return a.x} f(false)");
        let text = disassemble(&one_side, &mut key_placeholder);
        assert_all_jumps_forward(&one_side, "one_side_escape");
        assert_eq!(
            one_side
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{text}"
        );

        // 6. Branch-condition liveness: `if (a === null) return 1; return 2;` keeps
        //    `a` live through JStrictEq and drops on both arms.
        let cond_live =
            compile_fn("function f(){let a={x:1,y:2};if(a===null)return 1;return 2} f()");
        let text = disassemble(&cond_live, &mut key_placeholder);
        assert_all_jumps_forward(&cond_live, "cond_live");
        assert_eq!(
            cond_live
                .code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            2,
            "{text}"
        );
    }

    #[test]
    fn p4_counterexamples_and_budget_rollback_stay_on_gc() {
        for source in [
            // Live alias mismatch at join: `b` is live after `if`.
            "function f(c){let a={x:1,y:2};let b=null;if(c){b=a}return b===a} f(true)",
            // Conditional allocation merged into shared tail with parameter.
            "function f(c,p){let a=p;if(c){a={x:1,y:2}}return a.x} f(true,{x:0})",
            // Coercing compare-jump on owner (`a == 1` invokes valueOf).
            "function f(){let a={x:1,y:2};if(a==1)return 1;return 2} f()",
            // Loop back-edge stays on GC in P4.
            "function f(n){let a={x:1,y:2};while(n>0){n=n-1}return a.x} f(3)",
        ] {
            let unit = compile_fn(source);
            let text = disassemble(&unit, &mut key_placeholder);
            assert!(
                !unit.code.iter().any(|i| i.op == Opcode::DropLocal),
                "P4 counterexample must stay on GC for {source}:\n{text}"
            );
        }

        // Branching budget overflow: 7-insn unit has budget = ceil(7/4) = 2, but
        // critical-edge stub + skip Jmp + then DropLocal would need 3 insertions ->
        // whole allocation rolls back with zero edits.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, 5));
        b.raw(Insn::new(Opcode::CheckInit, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0));
        b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
        b.raw(Insn::new(Opcode::Return, 3, 0, 0, 0));
        let mut over_budget = b.finish(UnitLayout {
            register_count: 5,
            ..Default::default()
        });
        let before = over_budget.code.to_vec();
        optimize(&mut over_budget);
        assert_eq!(&*over_budget.code, &before);

        // Post-insertion > MAX_CODE (4096) rolls back intact and still publishes.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::StrictEq, 2, 1, 1, 0));
        for _ in 0..(MAX_CODE - 3) {
            b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
        }
        b.raw(Insn::new(Opcode::Return, 2, 0, 0, 0));
        let mut over_len = b.finish(UnitLayout {
            register_count: 4,
            ..Default::default()
        });
        assert_eq!(over_len.code.len(), MAX_CODE);
        let before_len = over_len.code.to_vec();
        optimize(&mut over_len);
        assert_eq!(&*over_len.code, &before_len);
        let mut store = CodeStore::default();
        store.publish(over_len).unwrap();

        // Post-insertion > MAX_TARGETS (64 -> 65 via critical-edge jump stub)
        // rolls back intact and still publishes.
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0)); // pc 0
        b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, 4)); // pc 1 -> target #0 (pc 4)
        b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0)); // pc 2 (uses r1, falls to 3)
        b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0)); // pc 3 (falls to 4)
        // 63 more distinct forward jump targets (targets #1..#63 -> total 64).
        for k in 0..63u32 {
            let jpc = 4 + 2 * k;
            b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, jpc + 2));
            b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
        }
        b.raw(Insn::new(Opcode::Return, 3, 0, 0, 0)); // pc 4 + 126 = 130 (target #63)
        let mut over_targets = b.finish(UnitLayout {
            register_count: 5,
            ..Default::default()
        });
        let before_targets = over_targets.code.to_vec();
        optimize(&mut over_targets);
        assert_eq!(&*over_targets.code, &before_targets);
        let mut store = CodeStore::default();
        store.publish(over_targets).unwrap();
    }
}
