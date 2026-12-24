//! Linear-scan register allocator and frame layout for Register HIR.
//!
//! Respects `oxide_core`'s overlapping call-window ABI:
//! - Fixed prefix `< temp_base`: `r0 = this`, `r1.. = args`, optional `new.target`,
//!   authored locals, 3-slot `IterVar` records, 1-slot `RetVar` cells, optional `spill`.
//! - Every `VReg` live strictly after a call sits in a register `< call_base` (or in a
//!   spill slot), so the callee's frame window starting at `call_base` never clobbers
//!   any caller value.

use super::opt::LoweringPlan;
use crate::engine::compiler::hir::{
    BlockId, HirFunction, HirOp, HirRegionKind, HirTerminator, IterVar, ParentCaptureSummary,
    RetVar, VReg,
};

/// Registers past the 8-bit window live in the spill scope: `SPILLED + slot`.
pub(super) const SPILLED: u32 = ParentCaptureSummary::SPILLED;

/// Scratch registers reserved at the top of the window when spilling.
pub(super) const SCRATCH: u32 = 8;

/// Unassigned `VReg` location sentinel.
pub(super) const NO_LOC: u32 = u32::MAX;

/// Deterministic local/spill layout of a function, computable in O(1) before
/// lowering children so `ParentCaptureSummary` always agrees with the parent.
#[derive(Clone, Copy, Debug)]
pub(super) struct FrameLayout {
    pub(super) new_target: Option<u32>,
    pub(super) first_local: u32,
    pub(super) iter_base_local: u32,
    pub(super) ret_base_local: u32,
    pub(super) total_locals: u32,
    pub(super) window_locals: u32,
    /// `Some((spill_reg, spill_slots))` if this function allocates a spill scope.
    pub(super) spill: Option<(u32, u32)>,
    pub(super) temp_base: u32,
    /// Number of temporary slots kept in registers (`u32::MAX` when unspilled).
    pub(super) temp_registers: u32,
    /// First spill slot used for spilled temporaries.
    pub(super) first_temp_slot: u32,
}

impl FrameLayout {
    /// Compute the deterministic local layout prefix BEFORE lowering children.
    /// `window_locals` never changes once decided here.
    pub(super) fn prefix(
        param_count: u32,
        authored_locals: u32,
        iter_vars: u32,
        ret_vars: u32,
        has_new_target: bool,
    ) -> Result<Self, &'static str> {
        let new_target = has_new_target.then_some(1 + param_count);
        let first_local = 1 + param_count + u32::from(has_new_target);
        let iter_base_local = authored_locals;
        let ret_base_local = iter_base_local + iter_vars * 3;
        let total_locals = ret_base_local + ret_vars;
        let window = oxide_core::bytecode::WINDOW;
        let stress = cfg!(feature = "register-stress");

        let need_local_spill = stress || first_local + total_locals + 1 + SCRATCH > window;
        if !need_local_spill {
            Ok(Self {
                new_target,
                first_local,
                iter_base_local,
                ret_base_local,
                total_locals,
                window_locals: total_locals,
                spill: None,
                temp_base: first_local + total_locals,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
            })
        } else {
            let available = window
                .checked_sub(first_local + 1 + SCRATCH)
                .ok_or("functions with more than 256 registers")?;
            let window_locals = total_locals.min(window / 4).min(available);
            let mut temp_registers = available - window_locals;
            if stress {
                temp_registers = temp_registers.min(2);
            }
            let spilled_locals = total_locals - window_locals;
            let spill_reg = first_local + window_locals;
            Ok(Self {
                new_target,
                first_local,
                iter_base_local,
                ret_base_local,
                total_locals,
                window_locals,
                spill: Some((spill_reg, spilled_locals)),
                temp_base: spill_reg + 1,
                temp_registers,
                first_temp_slot: spilled_locals,
            })
        }
    }

    pub(super) fn to_capture_summary(self) -> ParentCaptureSummary {
        ParentCaptureSummary {
            first_local: self.first_local,
            window_locals: self.window_locals,
        }
    }

    /// Upgrade an unspilled prefix to spill ONLY temporaries (leaving
    /// `window_locals == total_locals` untouched so child captures stay valid)
    /// when temps or a call window exceed `WINDOW`.
    pub(super) fn finalize_with_temps(
        mut self,
        max_temps: u32,
        max_call_top: u32,
        max_call_argc: u32,
    ) -> Result<Self, &'static str> {
        let window = oxide_core::bytecode::WINDOW;
        if let Some((spill_reg, spilled_locals)) = self.spill {
            let spilled_temps = max_temps.saturating_sub(self.temp_registers);
            self.spill = Some((spill_reg, spilled_locals + spilled_temps));
            return Ok(self);
        }
        // Unspilled prefix: check if temps and all call windows fit within WINDOW.
        let need_top = (self.temp_base + max_temps).max(max_call_top);
        if need_top <= window && max_call_argc <= 255 {
            return Ok(self);
        }
        // Keep `window_locals = total_locals` untouched; place spill_reg right after locals!
        let spill_reg = self.first_local + self.window_locals;
        let available = window
            .checked_sub(spill_reg + 1 + SCRATCH)
            .ok_or("functions with more than 256 registers")?;
        let spilled_temps = max_temps.saturating_sub(available);
        self.spill = Some((spill_reg, spilled_temps));
        self.temp_base = spill_reg + 1;
        self.temp_registers = available;
        self.first_temp_slot = 0;
        Ok(self)
    }

    #[inline]
    pub(super) fn local(&self, local: u16) -> u32 {
        let local = u32::from(local);
        if local < self.window_locals {
            self.first_local + local
        } else {
            SPILLED + (local - self.window_locals)
        }
    }

    #[inline]
    pub(super) fn iter_slot(&self, iter: IterVar, offset: u32) -> u32 {
        let idx = self.iter_base_local + u32::from(iter.0) * 3 + offset;
        if idx < self.window_locals {
            self.first_local + idx
        } else {
            SPILLED + (idx - self.window_locals)
        }
    }

    #[inline]
    pub(super) fn ret_slot(&self, rv: RetVar) -> u32 {
        let idx = self.ret_base_local + u32::from(rv.0);
        if idx < self.window_locals {
            self.first_local + idx
        } else {
            SPILLED + (idx - self.window_locals)
        }
    }

    #[inline]
    pub(super) fn temp(&self, slot: u32) -> u32 {
        if slot < self.temp_registers {
            self.temp_base + slot
        } else {
            SPILLED + self.first_temp_slot + (slot - self.temp_registers)
        }
    }
}

/// Result of register allocation for one [`HirFunction`].
pub(super) struct Allocation {
    pub(super) layout: FrameLayout,
    /// Virtual temp slot (`0..num_temps`) assigned to each `VReg`, or `NO_LOC`
    /// if the `VReg` is deferred/pure/dead/direct-stored.
    pub(super) vreg_slot: Vec<u32>,
    /// Total virtual temp slots allocated.
    pub(super) num_temps: u32,
    /// For every op at `(bb, op_idx)` that needs a call window or consecutive run,
    /// the lowest temp slot STRICTLY ABOVE all temp slots live after that op.
    /// Indexed by linear op position `op_pos[bb] + op_idx`.
    pub(super) op_live_top: Vec<u32>,
    /// Lowest temp slot strictly above all temp slots live BEFORE OR AFTER op `(bb, op_idx)`
    /// (excluding `dst`), safe as a rotating scratch register for that instruction.
    pub(super) op_scratch_base: Vec<u32>,
    /// Starting index into `op_live_top` / `op_scratch_base` for each `BlockId`.
    pub(super) block_op_base: Vec<usize>,
}

/// Simple flat bitset for fast liveness dataflow.
struct BitSet {
    words: Vec<u64>,
    stride: usize,
}

impl BitSet {
    fn new(rows: usize, bits: usize) -> Self {
        let stride = bits.div_ceil(64).max(1);
        Self {
            words: vec![0; rows * stride],
            stride,
        }
    }

    #[inline]
    fn set(&mut self, row: usize, bit: usize) -> bool {
        let idx = row * self.stride + (bit >> 6);
        let mask = 1u64 << (bit & 63);
        let prev = self.words[idx];
        self.words[idx] = prev | mask;
        (prev & mask) == 0
    }

    #[inline]
    fn union_from_other(&mut self, dst: usize, other: &Self, src: usize) -> bool {
        let d = dst * self.stride;
        let s = src * other.stride;
        let mut changed = false;
        for w in 0..self.stride {
            let old = self.words[d + w];
            let new = old | other.words[s + w];
            if new != old {
                self.words[d + w] = new;
                changed = true;
            }
        }
        changed
    }

    fn for_each_bit(&self, row: usize, mut f: impl FnMut(usize)) {
        let base = row * self.stride;
        for w in 0..self.stride {
            let mut word = self.words[base + w];
            while word != 0 {
                let tz = word.trailing_zeros() as usize;
                f((w << 6) + tz);
                word &= word - 1;
            }
        }
    }
}

/// Run exact CFG liveness + linear-scan register allocation over reachable blocks.
pub(super) fn allocate(
    function: &HirFunction,
    rpo: &[BlockId],
    plan: &LoweringPlan,
    prefix: FrameLayout,
) -> Result<Allocation, &'static str> {
    let nv = function.next_vreg as usize;
    let nblocks = function.blocks.len();

    // Assign linear positions to every block entry, op, and block exit in RPO order.
    let mut block_start_pos = vec![0u32; nblocks];
    let mut block_end_pos = vec![0u32; nblocks];
    let mut block_op_base = vec![0usize; nblocks];
    let mut total_ops = 0usize;
    let mut pos = 0u32;
    for &bb in rpo {
        let bi = bb.index();
        block_start_pos[bi] = pos;
        block_op_base[bi] = total_ops;
        let nops = function.blocks[bi].ops.len();
        total_ops += nops;
        // +1 for block entry params, +nops for instructions, +1 for terminator.
        pos += 1 + (nops as u32) + 1;
        block_end_pos[bi] = pos - 1;
    }

    // Check which VRegs actually need a temp slot:
    // Pure constants and direct uncaptured local/arg reads never need a temp slot
    // (consumers materialize/read them directly), NOR do skipped/unused/direct-stored ops.
    let mut needs_slot = vec![false; nv];
    for &bb in rpo {
        let block = &function.blocks[bb.index()];
        for &p in &block.params {
            if plan.use_count[p.index()] > 0 {
                needs_slot[p.index()] = true;
            }
        }
        for (ii, insn) in block.ops.iter().enumerate() {
            if plan.skipped_ops.contains(&(bb, ii)) {
                continue;
            }
            if insn.dst.is_some()
                && plan.pure_def[insn.dst.index()].is_none()
                && !plan.direct_store_target.contains_key(&(bb, ii))
                && plan.use_count[insn.dst.index()] > 0
            {
                needs_slot[insn.dst.index()] = true;
            }
            if let Some(extra) = insn.op.extra_dst(&function.cold)
                && plan.use_count[extra.index()] > 0
            {
                needs_slot[extra.index()] = true;
            }
        }
    }

    // Collect Gosub return blocks per RetVar so Ret(rv) preserves values live at ret_block.
    let mut ret_var_targets: Vec<Vec<BlockId>> = vec![Vec::new(); usize::from(function.ret_vars)];
    for &bb in rpo {
        if let HirTerminator::Gosub {
            ret_var, ret_block, ..
        } = function.blocks[bb.index()].term
        {
            ret_var_targets[usize::from(ret_var.0)].push(ret_block);
        }
    }

    // Collect active catch handlers per block (innermost -> outermost).
    let mut block_catch_handlers: Vec<Vec<BlockId>> = vec![Vec::new(); nblocks];
    for &bb in rpo {
        let mut reg = function.blocks[bb.index()].region;
        while !reg.is_none() {
            let r = &function.regions[reg.index()];
            if let HirRegionKind::Catch { handler } = r.kind {
                block_catch_handlers[bb.index()].push(handler);
            }
            reg = r.parent;
        }
    }

    // Record each op's uses (accounting for fused ops like ConcatN, IncDec bypass, fused Branch).
    // Compute block-level `use_before_def` and `def` sets, then iterate backward dataflow.
    let mut live_in = BitSet::new(nblocks, nv);
    let mut live_out = BitSet::new(nblocks, nv);
    let mut block_use = BitSet::new(nblocks, nv);
    let mut block_def = BitSet::new(nblocks, nv);

    let visit_op_uses = |bb: BlockId, ii: usize, f: &mut dyn FnMut(VReg)| {
        let insn = &function.blocks[bb.index()].ops[ii];
        if let Some(operands) = plan.concat_chains.get(&(bb, ii)) {
            for &v in operands {
                f(v);
            }
            return;
        }
        if let Some(&orig) = plan.inc_dec_bypass.get(&(bb, ii)) {
            f(orig);
            return;
        }
        insn.op.for_each_use(&function.arg_pool, &function.cold, |v| {
            f(v);
        });
    };

    for &bb in rpo {
        let bi = bb.index();
        let block = &function.blocks[bi];
        for &p in &block.params {
            if needs_slot[p.index()] {
                block_def.set(bi, p.index());
            }
        }
        for (ii, insn) in block.ops.iter().enumerate() {
            if plan.skipped_ops.contains(&(bb, ii)) {
                continue;
            }
            visit_op_uses(bb, ii, &mut |v| {
                if needs_slot[v.index()] {
                    // Check if defined in this block already.
                    let idx = bi * block_def.stride + (v.index() >> 6);
                    if (block_def.words[idx] & (1u64 << (v.index() & 63))) == 0 {
                        block_use.set(bi, v.index());
                    }
                }
            });
            if insn.dst.is_some() && needs_slot[insn.dst.index()] {
                block_def.set(bi, insn.dst.index());
            }
            if let Some(extra) = insn.op.extra_dst(&function.cold)
                && needs_slot[extra.index()]
            {
                block_def.set(bi, extra.index());
            }
        }
        // Terminator uses (including fused branch op uses!).
        if let Some(&fused_i) = plan.fused_branches.get(&bb) {
            visit_op_uses(bb, fused_i, &mut |v| {
                if needs_slot[v.index()] {
                    let idx = bi * block_def.stride + (v.index() >> 6);
                    if (block_def.words[idx] & (1u64 << (v.index() & 63))) == 0 {
                        block_use.set(bi, v.index());
                    }
                }
            });
        } else {
            block.term.for_each_use(&function.arg_pool, |v| {
                if needs_slot[v.index()] {
                    let idx = bi * block_def.stride + (v.index() >> 6);
                    if (block_def.words[idx] & (1u64 << (v.index() & 63))) == 0 {
                        block_use.set(bi, v.index());
                    }
                }
            });
        }
        // Initialize live_in[bi] = block_use[bi].
        let base = bi * live_in.stride;
        for w in 0..live_in.stride {
            live_in.words[base + w] = block_use.words[base + w];
        }
    }

    // Iterate backward liveness until fixed point.
    if rpo.len() > 1 {
        let mut changed = true;
        while changed {
            changed = false;
            for &bb in rpo.iter().rev() {
                let bi = bb.index();
                let block = &function.blocks[bi];

                // 1. CFG terminator successors.
                let mut add_succ = |target: BlockId| {
                    let ti = target.index();
                    // target.params are defined AT entry of target, so they are NOT in
                    // block_use[ti] and NOT in live_in[ti]: live_in[ti] is already exact.
                    if live_out.union_from_other(bi, &live_in, ti) {
                        changed = true;
                    }
                };
                block.term.for_each_succ(&mut add_succ);
                if let HirTerminator::Ret { ret_var: rv } = block.term {
                    for &ret_bb in &ret_var_targets[usize::from(rv.0)] {
                        add_succ(ret_bb);
                    }
                }
                // 2. Active catch handlers.
                for &handler in &block_catch_handlers[bi] {
                    add_succ(handler);
                }

                // 3. live_in[bi] = block_use[bi] | (live_out[bi] \ block_def[bi]).
                let base = bi * live_in.stride;
                for w in 0..live_in.stride {
                    let old = live_in.words[base + w];
                    let new = block_use.words[base + w]
                        | (live_out.words[base + w] & !block_def.words[base + w]);
                    if new != old {
                        live_in.words[base + w] = new;
                        changed = true;
                    }
                }
            }
        }
    }

    // Build live intervals [start[v], end[v]] in linear RPO coordinates!
    // Every VReg defined at pos d has start = d.
    // Every use at pos u extends end = max(end, u).
    // Every VReg in live_out[bi] extends [start, end] to cover the entire block [block_start, block_end]
    // (or from def_pos to block_end if defined in bi).
    // Every VReg in live_in[bi] extends start = min(start, block_start) and end = max(end, block_start).
    let mut iv_start = vec![u32::MAX; nv];
    let mut iv_end = vec![0u32; nv];

    let extend = |v: usize, s: u32, e: u32, iv_start: &mut [u32], iv_end: &mut [u32]| {
        if s < iv_start[v] {
            iv_start[v] = s;
        }
        if e > iv_end[v] {
            iv_end[v] = e;
        }
    };

    for &bb in rpo {
        let bi = bb.index();
        let block = &function.blocks[bi];
        let b_start = block_start_pos[bi];
        let b_end = block_end_pos[bi];

        for &p in &block.params {
            if needs_slot[p.index()] {
                extend(p.index(), b_start, b_start, &mut iv_start, &mut iv_end);
            }
        }

        for (ii, insn) in block.ops.iter().enumerate() {
            if plan.skipped_ops.contains(&(bb, ii)) {
                continue;
            }
            let p = b_start + 1 + (ii as u32);
            visit_op_uses(bb, ii, &mut |v| {
                if needs_slot[v.index()] {
                    extend(v.index(), p, p, &mut iv_start, &mut iv_end);
                }
            });
            if insn.dst.is_some() && needs_slot[insn.dst.index()] {
                extend(insn.dst.index(), p, p, &mut iv_start, &mut iv_end);
            }
            if let Some(extra) = insn.op.extra_dst(&function.cold)
                && needs_slot[extra.index()]
            {
                extend(extra.index(), p, p, &mut iv_start, &mut iv_end);
            }
        }

        if let Some(&fused_i) = plan.fused_branches.get(&bb) {
            visit_op_uses(bb, fused_i, &mut |v| {
                if needs_slot[v.index()] {
                    extend(v.index(), b_end, b_end, &mut iv_start, &mut iv_end);
                }
            });
        } else {
            block.term.for_each_use(&function.arg_pool, |v| {
                if needs_slot[v.index()] {
                    extend(v.index(), b_end, b_end, &mut iv_start, &mut iv_end);
                }
            });
        }

        live_in.for_each_bit(bi, |v| {
            extend(v, b_start, b_start, &mut iv_start, &mut iv_end);
        });
        live_out.for_each_bit(bi, |v| {
            // If defined inside this block, start is already its def pos; otherwise b_start.
            let s = if iv_start[v] >= b_start && iv_start[v] <= b_end {
                iv_start[v]
            } else {
                b_start
            };
            extend(v, s, b_end, &mut iv_start, &mut iv_end);
        });
    }

    // Also: if a block param is a catch handler exception param, ensure it is
    // allocated even if unused (Catch handler always writes the thrown value into a register).
    for reg in &function.regions {
        if let HirRegionKind::Catch { handler } = reg.kind {
            if let Some(&exc) = function.blocks[handler.index()].params.first() {
                let p = block_start_pos[handler.index()];
                if !needs_slot[exc.index()] && rpo.contains(&handler) {
                    needs_slot[exc.index()] = true;
                    extend(exc.index(), p, p, &mut iv_start, &mut iv_end);
                }
            }
        }
    }

    // Identify `CallMethod` callees whose receiver is a pure/direct local/arg/this
    // so linear scan places the callee at `active_top + 1` (leaving `active_top`
    // open for the receiver in the CallMethod window, eliminating an extra `Mov`!).
    let mut is_method_callee = vec![false; nv];
    for &bb in rpo {
        for (ii, insn) in function.blocks[bb.index()].ops.iter().enumerate() {
            if plan.skipped_ops.contains(&(bb, ii)) {
                continue;
            }
            if let HirOp::CallMethod { recv, args } = insn.op
                && args.len >= 1
            {
                let callee = function.arg_pool[args.start as usize];
                if plan.pure_def[recv.index()].is_some()
                    && needs_slot[callee.index()]
                    && plan.use_count[callee.index()] == 1
                {
                    is_method_callee[callee.index()] = true;
                }
            }
        }
    }

    // Collect intervals and sort by start ascending.
    let mut intervals: Vec<(u32, u32, usize)> = Vec::new();
    for v in 0..nv {
        if needs_slot[v] && iv_start[v] != u32::MAX {
            intervals.push((iv_start[v], iv_end[v], v));
        }
    }
    intervals.sort_unstable_by_key(|&(s, e, v)| (s, e, v));

    // Classic linear scan assigning lowest free temp slot `0, 1, 2, ...`.
    let mut vreg_slot = vec![NO_LOC; nv];
    // active: (end_pos, slot, vreg)
    let mut active: Vec<(u32, u32, usize)> = Vec::new();
    let mut free_slots: Vec<u32> = Vec::new();
    let mut num_temps = 0u32;

    for (start, end, v) in intervals {
        // Expire intervals with end <= start (an op can reuse the slot of an operand
        // whose last use IS this exact op!).
        let mut i = 0;
        while i < active.len() {
            if active[i].0 <= start {
                let (_, slot, _) = active.swap_remove(i);
                free_slots.push(slot);
            } else {
                i += 1;
            }
        }
        // Pick the lowest free slot so live values pack tightly at the bottom
        // (keeping call_base low and enabling zero-copy nested calls!).
        // For a `CallMethod` callee whose receiver is a direct local/arg/this,
        // prefer `min_slot = active_top + 1` so `recv` lands at `active_top`
        // and `callee` is already in place at `active_top + 1`.
        let min_slot = if is_method_callee[v] {
            let active_top = active.iter().map(|&(_, s, _)| s + 1).max().unwrap_or(0);
            active_top + 1
        } else {
            0
        };
        let slot = if let Some((pos_i, _)) = free_slots
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s >= min_slot)
            .min_by_key(|&(_, &s)| s)
        {
            free_slots.swap_remove(pos_i)
        } else {
            while num_temps < min_slot {
                free_slots.push(num_temps);
                num_temps += 1;
            }
            let s = num_temps;
            num_temps += 1;
            s
        };
        vreg_slot[v] = slot;
        active.push((end, slot, v));
    }

    // Compute `op_live_top` (lowest temp slot strictly above all temps live STRICTLY AFTER
    // each op), `op_scratch_base` (strictly above all temps live BEFORE OR AFTER each op),
    // and `max_call_top` / `max_call_argc` in one sweep!
    let mut op_live_top = vec![0u32; total_ops];
    let mut op_scratch_base = vec![0u32; total_ops];
    let mut max_call_top = 0u32;
    let mut max_call_argc = 0u32;

    let total_positions = pos as usize;
    let mut starts_at: Vec<Vec<(u32, u32)>> = vec![Vec::new(); total_positions];
    for v in 0..nv {
        let slot = vreg_slot[v];
        if slot != NO_LOC {
            let s = iv_start[v] as usize;
            let e = iv_end[v];
            if s < total_positions {
                starts_at[s].push((e, slot));
            }
        }
    }

    // active_slots: (end_pos, slot) for all intervals with start <= p < end (live strictly after p).
    let mut live_after: Vec<(u32, u32)> = Vec::new();
    for &bb in rpo {
        let bi = bb.index();
        let b_start = block_start_pos[bi] as usize;
        let op_base = block_op_base[bi];
        let ops = &function.blocks[bi].ops;

        // Advance through block entry position `b_start`.
        live_after.retain(|&(e, _)| e > b_start as u32);
        for &(e, slot) in &starts_at[b_start] {
            if e > b_start as u32 {
                live_after.push((e, slot));
            }
        }

        for (ii, insn) in ops.iter().enumerate() {
            let p = (b_start + 1 + ii) as u32;
            // Temps live BEFORE this op (includes operands whose last use is `p`).
            let mut before_top = 0u32;
            for &(_, slot) in &live_after {
                before_top = before_top.max(slot + 1);
            }

            live_after.retain(|&(e, _)| e > p);
            for &(e, slot) in &starts_at[p as usize] {
                if e > p {
                    live_after.push((e, slot));
                }
            }
            // Exclude dst / extra_dst of THIS op from `live_top` (they are written BY this op).
            let dst_slot = if insn.dst.is_some() {
                vreg_slot[insn.dst.index()]
            } else {
                NO_LOC
            };
            let extra_slot = insn
                .op
                .extra_dst(&function.cold)
                .map_or(NO_LOC, |v| vreg_slot[v.index()]);

            let mut top = 0u32;
            for &(_, slot) in &live_after {
                if slot != dst_slot && slot != extra_slot {
                    top = top.max(slot + 1);
                }
            }
            op_live_top[op_base + ii] = top;
            op_scratch_base[op_base + ii] = top.max(before_top);

            if plan.skipped_ops.contains(&(bb, ii)) {
                continue;
            }
            let (win_size, argc) = match insn.op {
                HirOp::Call { args, .. } | HirOp::EvalCall { args, .. } => (1 + args.len, args.len),
                HirOp::CallMethod { args, .. } => {
                    // recv + callee + actuals = 1 + args.len; argc = args.len - 1
                    (1 + args.len, args.len.saturating_sub(1))
                }
                HirOp::Construct { args, .. } => (1 + args.len, args.len.saturating_sub(1)),
                HirOp::TemplateCall { args, method } => {
                    let fixed = if method { 2 } else { 1 };
                    (args.len, args.len.saturating_sub(fixed))
                }
                HirOp::CallSpread { .. }
                | HirOp::ConstructSpread { .. }
                | HirOp::EvalCallSpread { .. } => (3, 0),
                HirOp::NewArray(elems) => (elems.len, 0),
                HirOp::Yield { .. }
                | HirOp::YieldStar { .. }
                | HirOp::IterCallReturn { .. }
                | HirOp::IterCallReturnNoArg { .. }
                | HirOp::IterCallThrow { .. } => (2, 0),
                HirOp::GetSuperValue { .. } => (3, 0),
                HirOp::PutSuperValue(_) => (4, 0),
                HirOp::Binary { op: crate::engine::compiler::hir::BinaryOp::Add, .. } => {
                    if let Some(chain) = plan.concat_chains.get(&(bb, ii)) {
                        (chain.len() as u32, 0)
                    } else {
                        (0, 0)
                    }
                }
                _ => (0, 0),
            };
            if win_size > 0 {
                // Ensure `num_temps` covers any window placed at `top .. top + win_size` when unspilled.
                let needed = prefix.temp_base + top + win_size;
                max_call_top = max_call_top.max(needed);
                max_call_argc = max_call_argc.max(argc);
            }
        }

        // Advance through block end position.
        let b_end = block_end_pos[bi] as usize;
        live_after.retain(|&(e, _)| e > b_end as u32);
        for &(e, slot) in &starts_at[b_end] {
            if e > b_end as u32 {
                live_after.push((e, slot));
            }
        }
    }

    // Reserve `num_temps` to also cover unspilled call/range windows + 1 scratch temp for TDZ/const checks.
    let layout = prefix.finalize_with_temps(num_temps + 1, max_call_top, max_call_argc)?;
    let final_temps = if layout.spill.is_none() {
        let call_temps = max_call_top.saturating_sub(layout.temp_base);
        (num_temps + 1).max(call_temps)
    } else {
        num_temps
    };

    Ok(Allocation {
        layout,
        vreg_slot,
        num_temps: final_temps,
        op_live_top,
        op_scratch_base,
        block_op_base,
    })
}
