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

/// Scratch registers reserved above temps when locals spill but temps stay in registers.
const LOCAL_SPILL_SCRATCH: u32 = 3;

/// Parameters describing a function's fixed local/parameter prefix before layout selection.
#[derive(Clone, Copy, Debug)]
pub(super) struct FrameSpec {
    pub(super) param_count: u32,
    pub(super) authored_locals: u32,
    pub(super) iter_vars: u32,
    pub(super) ret_vars: u32,
    pub(super) has_new_target: bool,
}

impl FrameSpec {
    #[inline]
    pub(super) fn new_target(self) -> Option<u32> {
        self.has_new_target.then_some(1 + self.param_count)
    }

    #[inline]
    pub(super) fn first_local(self) -> u32 {
        1 + self.param_count + u32::from(self.has_new_target)
    }

    #[inline]
    pub(super) fn iter_base_local(self) -> u32 {
        self.authored_locals
    }

    #[inline]
    pub(super) fn ret_base_local(self) -> u32 {
        self.authored_locals + self.iter_vars * 3
    }

    #[inline]
    pub(super) fn total_locals(self) -> u32 {
        self.ret_base_local() + self.ret_vars
    }
}

/// Deterministic local/spill layout of a function.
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
    /// Number of temporary slots kept in registers (`u32::MAX` when temps are unspilled).
    pub(super) temp_registers: u32,
    /// First spill slot used for spilled temporaries.
    pub(super) first_temp_slot: u32,
}

impl FrameLayout {
    #[inline]
    pub(super) fn temps_spilled(&self) -> bool {
        self.temp_registers != u32::MAX
    }

    /// Fast-path prefix computable in O(1) before lowering children whenever
    /// parameters + locals + `1 + SCRATCH` comfortably fit inside `WINDOW`
    /// (so `window_locals == total_locals` stays invariant even if temps later spill).
    /// Returns `None` on boundary functions (`>= 247` params+locals) or under
    /// `register-stress`, which resolve the exact 3-tier layout using actual temp demand.
    pub(super) fn fast_prefix(spec: FrameSpec) -> Option<Self> {
        let first_local = spec.first_local();
        let total_locals = spec.total_locals();
        let window = oxide_core::bytecode::WINDOW;
        let stress = cfg!(feature = "register-stress");
        if !stress && first_local + total_locals + 1 + SCRATCH <= window {
            Some(Self {
                new_target: spec.new_target(),
                first_local,
                iter_base_local: spec.iter_base_local(),
                ret_base_local: spec.ret_base_local(),
                total_locals,
                window_locals: total_locals,
                spill: None,
                temp_base: first_local + total_locals,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
            })
        } else {
            None
        }
    }

    pub(super) fn to_capture_summary(self) -> ParentCaptureSummary {
        ParentCaptureSummary {
            first_local: self.first_local,
            window_locals: self.window_locals,
        }
    }

    /// Resolve the exact 3-tier layout from `spec` and actual temporary/call demand:
    /// 1. All locals + temps + call windows fit directly in `WINDOW` (no spill).
    /// 2. Excess locals spill while all temps + call windows + scratch still fit in `WINDOW`.
    /// 3. Full spill reserving `1 + SCRATCH` registers at the top of `WINDOW`.
    pub(super) fn resolve(
        spec: FrameSpec,
        num_temps: u32,
        need_unspilled: u32,
        max_call_argc: u32,
    ) -> Result<Self, &'static str> {
        let first_local = spec.first_local();
        let iter_base_local = spec.iter_base_local();
        let ret_base_local = spec.ret_base_local();
        let total_locals = spec.total_locals();
        let window = oxide_core::bytecode::WINDOW;
        let stress = cfg!(feature = "register-stress");

        // Tier 1: everything fits directly inside the 256-register window.
        if !stress && max_call_argc <= 255 && first_local + total_locals + need_unspilled <= window
        {
            return Ok(Self {
                new_target: spec.new_target(),
                first_local,
                iter_base_local,
                ret_base_local,
                total_locals,
                window_locals: total_locals,
                spill: None,
                temp_base: first_local + total_locals,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
            });
        }

        // Tier 2: spill excess locals only while keeping all temps/calls in registers.
        // Functions with spilled iterator records need a 3-reg `iter_window` run plus
        // operand/result scratch (5 total); ordinary local spills need at most 3.
        let tier2_scratch = if spec.iter_vars > 0 {
            5
        } else {
            LOCAL_SPILL_SCRATCH
        };
        if !stress
            && max_call_argc <= 255
            && let Some(avail_locals) =
                window.checked_sub(first_local + 1 + need_unspilled + tier2_scratch)
        {
            let window_locals = total_locals.min(avail_locals);
            let spilled_locals = total_locals - window_locals;
            let spill_reg = first_local + window_locals;
            return Ok(Self {
                new_target: spec.new_target(),
                first_local,
                iter_base_local,
                ret_base_local,
                total_locals,
                window_locals,
                spill: Some((spill_reg, spilled_locals)),
                temp_base: spill_reg + 1,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
            });
        }

        // Tier 3: spill both excess locals and excess temps, reserving `1 + SCRATCH`.
        let available = window
            .checked_sub(first_local + 1 + SCRATCH)
            .ok_or("functions with more than 256 registers")?;
        let window_locals = total_locals.min(window / 4).min(available);
        let mut temp_registers = available - window_locals;
        if stress {
            temp_registers = temp_registers.min(2);
        }
        let spilled_locals = total_locals - window_locals;
        let spilled_temps = num_temps.saturating_sub(temp_registers);
        let spill_reg = first_local + window_locals;
        Ok(Self {
            new_target: spec.new_target(),
            first_local,
            iter_base_local,
            ret_base_local,
            total_locals,
            window_locals,
            spill: Some((spill_reg, spilled_locals + spilled_temps)),
            temp_base: spill_reg + 1,
            temp_registers,
            first_temp_slot: spilled_locals,
        })
    }

    /// Upgrade a fast-path unspilled prefix to spill ONLY temporaries (leaving
    /// `window_locals == total_locals` untouched so child captures stay valid)
    /// when temps or a call window exceed `WINDOW`.
    pub(super) fn finalize_fast_prefix(
        mut self,
        num_temps: u32,
        need_unspilled: u32,
        max_call_argc: u32,
    ) -> Result<Self, &'static str> {
        let window = oxide_core::bytecode::WINDOW;
        if self.temp_base + need_unspilled <= window && max_call_argc <= 255 {
            return Ok(self);
        }
        // Keep `window_locals == total_locals` untouched; place spill_reg right after locals.
        let spill_reg = self.first_local + self.window_locals;
        let available = window
            .checked_sub(spill_reg + 1 + SCRATCH)
            .ok_or("functions with more than 256 registers")?;
        let spilled_temps = num_temps.saturating_sub(available);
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

#[inline(always)]
fn visit_op_uses<F: FnMut(VReg)>(
    function: &HirFunction,
    plan: &LoweringPlan,
    has_concat: bool,
    has_bypass: bool,
    bb: BlockId,
    ii: usize,
    mut f: F,
) {
    let insn = &function.blocks[bb.index()].ops[ii];
    if has_concat && let Some(operands) = plan.concat_chains.get(&(bb, ii)) {
        for &v in operands {
            f(v);
        }
        return;
    }
    if has_bypass && let Some(&orig) = plan.inc_dec_bypass.get(&(bb, ii)) {
        f(orig);
        return;
    }
    insn.op.for_each_use(&function.arg_pool, &function.cold, f);
}

/// Run exact CFG liveness + linear-scan register allocation over reachable blocks.
///
/// Cross-block liveness uses per-variable backward worklist traversal over CSR
/// predecessor lists (O(sum of live blocks per cross-block VReg), zero N*M bitsets),
/// keeping compile time and peak memory strictly linear even on multi-megabyte scripts.
pub(super) fn allocate(
    function: &HirFunction,
    rpo: &[BlockId],
    plan: &LoweringPlan,
    spec: FrameSpec,
    fast_prefix: Option<FrameLayout>,
) -> Result<Allocation, &'static str> {
    let nv = function.next_vreg as usize;
    let nblocks = function.blocks.len();
    let multi_block = rpo.len() > 1;

    // Assign linear positions to every block entry, op, and block exit in RPO order.
    let mut block_start_pos = vec![0u32; nblocks];
    let mut block_end_pos = vec![0u32; nblocks];
    let mut in_rpo = if multi_block {
        vec![false; nblocks]
    } else {
        Vec::new()
    };
    let mut pos = 0u32;
    for &bb in rpo {
        let bi = bb.index();
        if multi_block {
            in_rpo[bi] = true;
        }
        block_start_pos[bi] = pos;
        let nops = function.blocks[bi].ops.len();
        // +1 for block entry params, +nops for instructions, +1 for terminator.
        pos += 1 + (nops as u32) + 1;
        block_end_pos[bi] = pos - 1;
    }
    let total_ops = plan.total_ops;
    let block_op_base = plan.block_op_base.clone();

    // Check which VRegs actually need a temp slot:
    // Pure constants and direct uncaptured local/arg reads never need a temp slot,
    // NOR do skipped/unused/direct-stored ops.
    let has_direct_stores = !plan.direct_store_target.is_empty();
    let mut needs_slot = vec![false; nv];
    for &bb in rpo {
        let block = &function.blocks[bb.index()];
        for &p in &block.params {
            if plan.use_count[p.index()] > 0 {
                needs_slot[p.index()] = true;
            }
        }
        for (ii, insn) in block.ops.iter().enumerate() {
            if plan.is_skipped(bb, ii) {
                continue;
            }
            if insn.dst.is_some()
                && plan.pure_def[insn.dst.index()].is_none()
                && (!has_direct_stores || !plan.direct_store_target.contains_key(&(bb, ii)))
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

    let has_concat = !plan.concat_chains.is_empty();
    let has_bypass = !plan.inc_dec_bypass.is_empty();
    let has_fused = !plan.fused_branches.is_empty();

    // Build live intervals [start[v], end[v]] in linear RPO coordinates.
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

    // Step 1: intra-block defs and uses for every VReg.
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
            if plan.is_skipped(bb, ii) {
                continue;
            }
            let p = b_start + 1 + (ii as u32);
            visit_op_uses(function, plan, has_concat, has_bypass, bb, ii, |v| {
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

        if has_fused && let Some(&fused_i) = plan.fused_branches.get(&bb) {
            visit_op_uses(function, plan, has_concat, has_bypass, bb, fused_i, |v| {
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
    }

    // Step 2: per-variable backward worklist CFG liveness over cross-block VRegs ONLY.
    // Every VReg is single-assignment with a unique `def_block[v]`, so walking
    // backwards from each external use block and stopping at `def_block[v]` visits
    // strictly the live blocks of `v` with O(nblocks) working memory (no BitSet!).
    if multi_block {
        let mut cross_id = vec![NO_LOC; nv];
        let mut cross_vregs: Vec<usize> = Vec::new();
        for v in 0..nv {
            if needs_slot[v] && plan.used_outside_def_block[v] {
                cross_id[v] = cross_vregs.len() as u32;
                cross_vregs.push(v);
            }
        }
        let ncross = cross_vregs.len();
        if ncross > 0 {
            let mut ret_var_targets: Vec<Vec<BlockId>> =
                vec![Vec::new(); usize::from(function.ret_vars)];
            if function.ret_vars > 0 {
                for &bb in rpo {
                    if let HirTerminator::Gosub {
                        ret_var, ret_block, ..
                    } = function.blocks[bb.index()].term
                    {
                        ret_var_targets[usize::from(ret_var.0)].push(ret_block);
                    }
                }
            }

            let has_regions = !function.regions.is_empty();

            // Build flat CSR predecessor lists over reachable blocks in O(B + E).
            let mut pred_count = vec![0u32; nblocks];
            for &bb in rpo {
                let block = &function.blocks[bb.index()];
                block.term.for_each_succ(|t| {
                    pred_count[t.index()] += 1;
                });
                if let HirTerminator::Ret { ret_var: rv } = block.term {
                    for &ret_bb in &ret_var_targets[usize::from(rv.0)] {
                        pred_count[ret_bb.index()] += 1;
                    }
                }
                if has_regions {
                    let mut reg = block.region;
                    while !reg.is_none() {
                        let r = &function.regions[reg.index()];
                        if let HirRegionKind::Catch { handler } = r.kind
                            && in_rpo[handler.index()]
                        {
                            pred_count[handler.index()] += 1;
                        }
                        reg = r.parent;
                    }
                }
            }
            let mut pred_offsets = vec![0u32; nblocks + 1];
            for i in 0..nblocks {
                pred_offsets[i + 1] = pred_offsets[i] + pred_count[i];
            }
            let total_edges = pred_offsets[nblocks] as usize;
            let mut pred_data = vec![BlockId::NONE; total_edges];
            pred_count.copy_from_slice(&pred_offsets[..nblocks]);
            for &bb in rpo {
                let block = &function.blocks[bb.index()];
                block.term.for_each_succ(|t| {
                    let ti = t.index();
                    let slot = pred_count[ti] as usize;
                    pred_data[slot] = bb;
                    pred_count[ti] = (slot + 1) as u32;
                });
                if let HirTerminator::Ret { ret_var: rv } = block.term {
                    for &ret_bb in &ret_var_targets[usize::from(rv.0)] {
                        let ti = ret_bb.index();
                        let slot = pred_count[ti] as usize;
                        pred_data[slot] = bb;
                        pred_count[ti] = (slot + 1) as u32;
                    }
                }
                if has_regions {
                    let mut reg = block.region;
                    while !reg.is_none() {
                        let r = &function.regions[reg.index()];
                        if let HirRegionKind::Catch { handler } = r.kind
                            && in_rpo[handler.index()]
                        {
                            let ti = handler.index();
                            let slot = pred_count[ti] as usize;
                            pred_data[slot] = bb;
                            pred_count[ti] = (slot + 1) as u32;
                        }
                        reg = r.parent;
                    }
                }
            }

            // Collect deduplicated external use blocks per cross-block VReg in CSR form.
            let mut last_use_bb = vec![BlockId::NONE; ncross];
            let mut use_counts = vec![0u32; ncross];
            let mut use_pairs: Vec<(u32, BlockId)> = Vec::with_capacity(ncross * 2);
            let mut record_use = |v: VReg, bb: BlockId| {
                let cid = cross_id[v.index()];
                if cid != NO_LOC && plan.def_block[v.index()] != bb {
                    let c = cid as usize;
                    if last_use_bb[c] != bb {
                        last_use_bb[c] = bb;
                        use_counts[c] += 1;
                        use_pairs.push((cid, bb));
                    }
                }
            };
            for &bb in rpo {
                let block = &function.blocks[bb.index()];
                for (ii, _insn) in block.ops.iter().enumerate() {
                    if plan.is_skipped(bb, ii) {
                        continue;
                    }
                    visit_op_uses(function, plan, has_concat, has_bypass, bb, ii, |v| {
                        record_use(v, bb);
                    });
                }
                if has_fused && let Some(&fused_i) = plan.fused_branches.get(&bb) {
                    visit_op_uses(function, plan, has_concat, has_bypass, bb, fused_i, |v| {
                        record_use(v, bb);
                    });
                } else {
                    block
                        .term
                        .for_each_use(&function.arg_pool, |v| record_use(v, bb));
                }
            }
            let mut use_offsets = vec![0u32; ncross + 1];
            for c in 0..ncross {
                use_offsets[c + 1] = use_offsets[c] + use_counts[c];
            }
            let mut use_blocks = vec![BlockId::NONE; use_pairs.len()];
            use_counts.copy_from_slice(&use_offsets[..ncross]);
            for &(cid, bb) in &use_pairs {
                let c = cid as usize;
                let slot = use_counts[c] as usize;
                use_blocks[slot] = bb;
                use_counts[c] = (slot + 1) as u32;
            }
            drop(use_pairs);
            drop(last_use_bb);
            drop(use_counts);

            // Backward worklist traversal per cross-block VReg using an epoch array.
            let mut visited = vec![0u32; nblocks];
            let mut worklist: Vec<BlockId> = Vec::with_capacity(16);
            for (cid, &v) in cross_vregs.iter().enumerate() {
                let def_bb = plan.def_block[v];
                let epoch = (cid as u32) + 1;
                let us = use_offsets[cid] as usize;
                let ue = use_offsets[cid + 1] as usize;
                for &u in &use_blocks[us..ue] {
                    let ui = u.index();
                    if visited[ui] != epoch {
                        visited[ui] = epoch;
                        worklist.push(u);
                    }
                }
                while let Some(b) = worklist.pop() {
                    let bi = b.index();
                    let b_start = block_start_pos[bi];
                    extend(v, b_start, b_start, &mut iv_start, &mut iv_end);
                    let ps = pred_offsets[bi] as usize;
                    let pe = pred_offsets[bi + 1] as usize;
                    for &p in &pred_data[ps..pe] {
                        let pi = p.index();
                        if p == def_bb {
                            extend(
                                v,
                                iv_start[v],
                                block_end_pos[pi],
                                &mut iv_start,
                                &mut iv_end,
                            );
                        } else {
                            extend(
                                v,
                                block_start_pos[pi],
                                block_end_pos[pi],
                                &mut iv_start,
                                &mut iv_end,
                            );
                            if visited[pi] != epoch {
                                visited[pi] = epoch;
                                worklist.push(p);
                            }
                        }
                    }
                }
            }
        }
    }

    // Catch handler exception param is always written by the VM even if unused.
    if !function.regions.is_empty() {
        for reg in &function.regions {
            if let HirRegionKind::Catch { handler } = reg.kind
                && let Some(&exc) = function.blocks[handler.index()].params.first()
                && !needs_slot[exc.index()]
                && (!multi_block || in_rpo[handler.index()])
            {
                let p = block_start_pos[handler.index()];
                needs_slot[exc.index()] = true;
                extend(exc.index(), p, p, &mut iv_start, &mut iv_end);
            }
        }
    }

    // Identify `CallMethod` callees whose receiver is a pure/direct local/arg/this
    // so linear scan places the callee at `active_top + 1` (leaving `active_top`
    // open for the receiver in the CallMethod window, eliminating an extra `Mov`!).
    let mut is_method_callee = vec![false; nv];
    for &bb in rpo {
        for (ii, insn) in function.blocks[bb.index()].ops.iter().enumerate() {
            if plan.is_skipped(bb, ii) {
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

    // Collect intervals in RPO definition order (almost always already sorted by start,
    // avoiding O(N log N) quicksort even on large multi-block expression functions).
    let mut intervals: Vec<(u32, u32, u32)> = Vec::with_capacity(nv);
    let mut sorted = true;
    let mut prev_start = 0u32;
    let mut prev_end = 0u32;
    let mut push_iv = |v: usize, needs_slot: &mut [bool], intervals: &mut Vec<(u32, u32, u32)>| {
        if needs_slot[v] && iv_start[v] != u32::MAX {
            needs_slot[v] = false;
            let s = iv_start[v];
            let e = iv_end[v];
            if !intervals.is_empty() && (s < prev_start || (s == prev_start && e < prev_end)) {
                sorted = false;
            }
            prev_start = s;
            prev_end = e;
            intervals.push((s, e, v as u32));
        }
    };
    for &bb in rpo {
        let block = &function.blocks[bb.index()];
        for &p in &block.params {
            push_iv(p.index(), &mut needs_slot, &mut intervals);
        }
        for insn in &block.ops {
            if insn.dst.is_some() {
                push_iv(insn.dst.index(), &mut needs_slot, &mut intervals);
            }
            if let Some(extra) = insn.op.extra_dst(&function.cold) {
                push_iv(extra.index(), &mut needs_slot, &mut intervals);
            }
        }
    }
    drop(needs_slot);
    drop(iv_start);
    drop(iv_end);
    if !sorted {
        intervals.sort_unstable_by_key(|&(s, e, v)| (s, e, v));
    }

    // Classic linear scan assigning lowest free temp slot `0, 1, 2, ...`.
    // Slots 0..64 use a single `u64` bitmask (`trailing_zeros`) for O(1) lookup.
    let mut vreg_slot = vec![NO_LOC; nv];
    let mut active: Vec<(u32, u32)> = Vec::with_capacity(16);
    let mut free_mask: u64 = 0;
    let mut free_overflow: Vec<u32> = Vec::new();
    let mut num_temps = 0u32;

    for &(start, end, v_u32) in &intervals {
        let v = v_u32 as usize;
        let mut i = 0;
        while i < active.len() {
            if active[i].0 <= start {
                let (_, slot) = active.swap_remove(i);
                if slot < 64 {
                    free_mask |= 1u64 << slot;
                } else {
                    free_overflow.push(slot);
                }
            } else {
                i += 1;
            }
        }
        let min_slot = if is_method_callee[v] {
            let active_top = active.iter().map(|&(_, s)| s + 1).max().unwrap_or(0);
            active_top + 1
        } else {
            0
        };
        let slot = if min_slot < 64 && (free_mask & (!0u64 << min_slot)) != 0 {
            let avail = free_mask & (!0u64 << min_slot);
            let s = avail.trailing_zeros();
            free_mask &= !(1u64 << s);
            s
        } else if let Some((pos_i, _)) = free_overflow
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s >= min_slot)
            .min_by_key(|&(_, &s)| s)
        {
            free_overflow.swap_remove(pos_i)
        } else {
            while num_temps < min_slot {
                if num_temps < 64 {
                    free_mask |= 1u64 << num_temps;
                } else {
                    free_overflow.push(num_temps);
                }
                num_temps += 1;
            }
            let s = num_temps;
            num_temps += 1;
            s
        };
        vreg_slot[v] = slot;
        active.push((end, slot));
    }
    drop(is_method_callee);
    drop(active);
    drop(free_overflow);

    // Sweep sorted `intervals` once with a single cursor (zero `starts_at` Vec<Vec>!)
    // to compute `op_live_top`, `op_scratch_base`, `max_call_rel_top`, and `max_call_argc`.
    let mut op_live_top = vec![0u32; total_ops];
    let mut op_scratch_base = vec![0u32; total_ops];
    let mut max_call_rel_top = 0u32;
    let mut max_call_argc = 0u32;
    let mut max_scratch_top = 0u32;

    let mut live_after: Vec<(u32, u32)> = Vec::new();
    let mut iv_cursor = 0usize;
    let n_iv = intervals.len();

    for &bb in rpo {
        let bi = bb.index();
        let b_start = block_start_pos[bi];
        let op_base = block_op_base[bi];
        let ops = &function.blocks[bi].ops;

        // Advance through block entry position `b_start`.
        live_after.retain(|&(e, _)| e > b_start);
        while iv_cursor < n_iv && intervals[iv_cursor].0 <= b_start {
            let (_, e, v) = intervals[iv_cursor];
            iv_cursor += 1;
            if e > b_start {
                live_after.push((e, vreg_slot[v as usize]));
            }
        }

        for (ii, insn) in ops.iter().enumerate() {
            let p = b_start + 1 + (ii as u32);
            let mut before_top = 0u32;
            for &(_, slot) in &live_after {
                before_top = before_top.max(slot + 1);
            }

            live_after.retain(|&(e, _)| e > p);
            while iv_cursor < n_iv && intervals[iv_cursor].0 <= p {
                let (_, e, v) = intervals[iv_cursor];
                iv_cursor += 1;
                if e > p {
                    live_after.push((e, vreg_slot[v as usize]));
                }
            }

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

            if plan.is_skipped(bb, ii) {
                continue;
            }
            let (win_size, argc) = match insn.op {
                HirOp::Call { args, .. } | HirOp::EvalCall { args, .. } => (1 + args.len, args.len),
                HirOp::CallMethod { args, .. } => (1 + args.len, args.len.saturating_sub(1)),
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
                HirOp::Binary {
                    op: crate::engine::compiler::hir::BinaryOp::Add,
                    ..
                } if has_concat => {
                    if let Some(chain) = plan.concat_chains.get(&(bb, ii)) {
                        (chain.len() as u32, 0)
                    } else {
                        (0, 0)
                    }
                }
                _ => (0, 0),
            };
            if win_size > 0 {
                max_call_rel_top = max_call_rel_top.max(top + win_size);
                max_call_argc = max_call_argc.max(argc);
            }
            // Count pure-constant operands that may materialize into rotating scratch regs.
            let mut pure_uses = 0u32;
            visit_op_uses(function, plan, has_concat, has_bypass, bb, ii, |v| {
                if matches!(
                    plan.pure_def[v.index()],
                    Some(
                        crate::engine::compiler::backend::opt::PureDef::Int(_)
                            | crate::engine::compiler::backend::opt::PureDef::Undefined
                            | crate::engine::compiler::backend::opt::PureDef::Null
                            | crate::engine::compiler::backend::opt::PureDef::Bool(_)
                            | crate::engine::compiler::backend::opt::PureDef::Const(_)
                    )
                ) {
                    pure_uses += 1;
                }
            });
            if pure_uses > 0 {
                max_scratch_top = max_scratch_top.max(top.max(before_top) + pure_uses.min(2));
            }
        }

        // Advance through block end position.
        let b_end = block_end_pos[bi];
        live_after.retain(|&(e, _)| e > b_end);
        while iv_cursor < n_iv && intervals[iv_cursor].0 <= b_end {
            let (_, e, v) = intervals[iv_cursor];
            iv_cursor += 1;
            if e > b_end {
                live_after.push((e, vreg_slot[v as usize]));
            }
        }
    }

    // Account for catch handler unused-exception slot if any catch region exists.
    let catch_extra = u32::from(
        function
            .regions
            .iter()
            .any(|r| matches!(r.kind, HirRegionKind::Catch { .. })),
    );
    let need_unspilled = (num_temps + catch_extra)
        .max(max_call_rel_top)
        .max(max_scratch_top);
    let layout = if let Some(prefix) = fast_prefix {
        prefix.finalize_fast_prefix(num_temps + 1, need_unspilled, max_call_argc)?
    } else {
        FrameLayout::resolve(spec, num_temps + 1, need_unspilled, max_call_argc)?
    };
    let final_temps = if !layout.temps_spilled() {
        num_temps.max(max_call_rel_top)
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
