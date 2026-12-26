#![allow(dead_code)]
//! On-demand SSA promotion (Braun et al.) and budgeted Sparse Conditional
//! Constant Propagation (SCCP) for uncaptured, non-aliased local bindings.
//!
//! Per `docs/semantic-ir.zh-CN.md` §3, cold functions run only cheap
//! block-local passes and drop their HIR after lowering. Hot functions,
//! offline builds, and future JIT/AOT tiers invoke this module on demand
//! to promote eligible locals to SSA and prove cross-block constants/facts
//! within a strict work budget.

use super::{
    BinaryOp, BlockId, CmpOp, HirFunction, HirInsn, HirOp, HirRegionKind, HirTerminator, UnaryOp,
    VReg,
};
use oxide_core::FxHashMap;
use std::collections::VecDeque;

/// Budget bounds preventing quadratic blow-up on huge functions.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SsaBudget {
    pub(crate) max_blocks: usize,
    pub(crate) max_locals: usize,
    pub(crate) max_work_steps: usize,
}

impl Default for SsaBudget {
    fn default() -> Self {
        Self {
            max_blocks: 256,
            max_locals: 64,
            max_work_steps: 4_096,
        }
    }
}

/// Summary of an on-demand SSA + SCCP pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SsaStats {
    pub(crate) promoted_reads: usize,
    pub(crate) folded_constants: usize,
    pub(crate) folded_branches: usize,
    pub(crate) hit_budget: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lattice {
    /// Not yet reached along any executable edge.
    Top,
    Int(i32),
    Bool(bool),
    Undefined,
    Null,
    /// Dynamic / unknown value (overdefined).
    Bottom,
}

impl Lattice {
    fn meet(self, other: Self) -> Self {
        match (self, other) {
            (Self::Top, x) | (x, Self::Top) => x,
            (a, b) if a == b => a,
            _ => Self::Bottom,
        }
    }

    fn truthy(self) -> Option<bool> {
        match self {
            Self::Int(n) => Some(n != 0),
            Self::Bool(b) => Some(b),
            Self::Undefined | Self::Null => Some(false),
            Self::Top | Self::Bottom => None,
        }
    }

    fn to_hir_op(self) -> Option<HirOp> {
        match self {
            Self::Int(n) => Some(HirOp::ConstInt(n)),
            Self::Bool(true) => Some(HirOp::True),
            Self::Bool(false) => Some(HirOp::False),
            Self::Undefined => Some(HirOp::Undefined),
            Self::Null => Some(HirOp::Null),
            Self::Top | Self::Bottom => None,
        }
    }
}

/// Run budgeted on-demand Braun-style local-to-SSA read forwarding and SCCP on
/// uncaptured, non-aliased locals in `f`.
///
/// Only modifies `f` once fixed-point convergence completes within `budget`;
/// if `budget` is exceeded, `f` is left untouched (conservative fallback).
pub(crate) fn optimize_on_demand(
    f: &mut HirFunction,
    captured_locals: &[bool],
    budget: SsaBudget,
) -> SsaStats {
    let mut stats = SsaStats::default();
    let nblocks = f.blocks.len();
    if nblocks == 0 || nblocks > budget.max_blocks {
        stats.hit_budget = nblocks > budget.max_blocks;
        return stats;
    }

    // Never promote across `Gosub`/`Ret` or mapped `arguments` or derived `this`.
    if f.ret_vars > 0 || f.derived_class_constructor {
        return stats;
    }

    // Identify promotable locals: uncaptured, non-lexical (or no TDZ-clear),
    // and never written inside a catch-covered block where partial writes
    // could be observed ambiguously.
    let nlocals = f.locals.len().min(captured_locals.len());
    let mut promotable = vec![false; nlocals];
    let mut promo_count = 0usize;
    for l in 0..nlocals {
        let is_captured = captured_locals[l];
        let is_lexical = f.local_info.get(l).is_some_and(|info| info.is_lexical);
        let is_special = f.eval_ret_local == Some(l as u16)
            || f.function_name_local == Some(l as u16)
            || f.arguments_local == Some(l as u16)
            || f.this_local == Some(l as u16)
            || f.new_target_local == Some(l as u16)
            || f.home_object_local == Some(l as u16)
            || f.active_function_local == Some(l as u16);
        if !is_captured && !is_lexical && !is_special && promo_count < budget.max_locals {
            promotable[l] = true;
            promo_count += 1;
        }
    }
    for block in &f.blocks {
        if !block.region.is_none() {
            for insn in &block.ops {
                match insn.op {
                    HirOp::PutLocal { local, .. }
                    | HirOp::InitLocal { local, .. }
                    | HirOp::ClearLocal(local) => {
                        if let Some(slot) = promotable.get_mut(usize::from(local)) {
                            *slot = false;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Build predecessor lists and track executable blocks & lattice values for
    // both VRegs and promotable locals (Braun-style per-block outgoing maps).
    let nvregs = f.next_vreg as usize;
    let mut vreg_val = vec![Lattice::Top; nvregs];
    let mut block_exec = vec![false; nblocks];
    let mut edge_exec: FxHashMap<(BlockId, BlockId), bool> = FxHashMap::default();
    let mut out_local: Vec<FxHashMap<u16, Lattice>> = vec![FxHashMap::default(); nblocks];
    let mut in_local: Vec<FxHashMap<u16, Lattice>> = vec![FxHashMap::default(); nblocks];

    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); nblocks];
    for (bi, block) in f.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        block.term.for_each_succ(|s| preds[s.index()].push(bb));
        let mut r = block.region;
        while !r.is_none() {
            let reg = f.regions[r.index()];
            if let HirRegionKind::Catch { handler } = reg.kind {
                preds[handler.index()].push(bb);
            }
            r = reg.parent;
        }
    }

    // Entry block: all promotable non-lexical locals start as `undefined`.
    for (l, &ok) in promotable.iter().enumerate() {
        if ok {
            in_local[0].insert(l as u16, Lattice::Undefined);
        }
    }

    let mut worklist = VecDeque::new();
    block_exec[0] = true;
    worklist.push_back(BlockId::ENTRY);
    let mut steps = 0usize;

    while let Some(bb) = worklist.pop_front() {
        steps += 1;
        if steps > budget.max_work_steps {
            stats.hit_budget = true;
            return stats;
        }
        let block = &f.blocks[bb.index()];

        // Compute incoming local state from all executable predecessors.
        let mut cur_local = if bb == BlockId::ENTRY {
            in_local[0].clone()
        } else {
            let mut merged = FxHashMap::default();
            let mut first_exec = true;
            for &pred in &preds[bb.index()] {
                if !edge_exec.get(&(pred, bb)).copied().unwrap_or(false) {
                    continue;
                }
                if first_exec {
                    merged = out_local[pred.index()].clone();
                    first_exec = false;
                } else {
                    for (&local, val) in &mut merged {
                        let pv = out_local[pred.index()]
                            .get(&local)
                            .copied()
                            .unwrap_or(Lattice::Bottom);
                        *val = val.meet(pv);
                    }
                }
            }
            merged
        };
        in_local[bb.index()] = cur_local.clone();

        // Catch handler receives unknown exception.
        if !block.params.is_empty() && bb != BlockId::ENTRY {
            for &p in &block.params {
                if vreg_val[p.index()] == Lattice::Top {
                    vreg_val[p.index()] = Lattice::Bottom;
                }
            }
        }

        for insn in &block.ops {
            let computed = eval_op(insn.op, &vreg_val, &cur_local, &promotable);
            if insn.dst.is_some() {
                vreg_val[insn.dst.index()] = vreg_val[insn.dst.index()].meet(computed);
            }
            if let Some(extra) = insn.op.extra_dst(&f.cold) {
                vreg_val[extra.index()] = Lattice::Bottom;
            }
            match insn.op {
                HirOp::PutLocal { local, val, .. } | HirOp::InitLocal { local, val } => {
                    if promotable.get(usize::from(local)).copied().unwrap_or(false) {
                        cur_local.insert(local, vreg_val[val.index()]);
                    }
                }
                HirOp::ClearLocal(local) => {
                    if promotable.get(usize::from(local)).copied().unwrap_or(false) {
                        cur_local.insert(local, Lattice::Bottom);
                    }
                }
                _ => {}
            }
        }

        let local_changed = out_local[bb.index()] != cur_local;
        if local_changed {
            out_local[bb.index()] = cur_local;
        }

        let activate_edge = |target: BlockId,
                             args: &[VReg],
                             vreg_val: &mut [Lattice],
                             edge_exec: &mut FxHashMap<(BlockId, BlockId), bool>,
                             block_exec: &mut [bool],
                             worklist: &mut VecDeque<BlockId>| {
            let target_params = &f.blocks[target.index()].params;
            let mut param_changed = false;
            for (&p, &a) in target_params.iter().zip(args.iter()) {
                let next = vreg_val[p.index()].meet(vreg_val[a.index()]);
                if next != vreg_val[p.index()] {
                    vreg_val[p.index()] = next;
                    param_changed = true;
                }
            }
            let was_exec = edge_exec.insert((bb, target), true).unwrap_or(false);
            if !was_exec || local_changed || param_changed || !block_exec[target.index()] {
                block_exec[target.index()] = true;
                worklist.push_back(target);
            }
        };

        match block.term {
            HirTerminator::Goto { target, args } => {
                let slice = f.args_slice(args).to_vec();
                activate_edge(
                    target,
                    &slice,
                    &mut vreg_val,
                    &mut edge_exec,
                    &mut block_exec,
                    &mut worklist,
                );
            }
            HirTerminator::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => match vreg_val[cond.index()].truthy() {
                Some(true) => {
                    let slice = f.args_slice(then_args).to_vec();
                    activate_edge(
                        then_block,
                        &slice,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
                Some(false) => {
                    let slice = f.args_slice(else_args).to_vec();
                    activate_edge(
                        else_block,
                        &slice,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
                None => {
                    let ts = f.args_slice(then_args).to_vec();
                    let es = f.args_slice(else_args).to_vec();
                    activate_edge(
                        then_block,
                        &ts,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                    activate_edge(
                        else_block,
                        &es,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
            },
            HirTerminator::BranchNullish {
                val,
                nullish_block,
                nullish_args,
                non_nullish_block,
                non_nullish_args,
            } => match vreg_val[val.index()] {
                Lattice::Undefined | Lattice::Null => {
                    let s = f.args_slice(nullish_args).to_vec();
                    activate_edge(
                        nullish_block,
                        &s,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
                Lattice::Int(_) | Lattice::Bool(_) => {
                    let s = f.args_slice(non_nullish_args).to_vec();
                    activate_edge(
                        non_nullish_block,
                        &s,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
                Lattice::Top | Lattice::Bottom => {
                    let ns = f.args_slice(nullish_args).to_vec();
                    let os = f.args_slice(non_nullish_args).to_vec();
                    activate_edge(
                        nullish_block,
                        &ns,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                    activate_edge(
                        non_nullish_block,
                        &os,
                        &mut vreg_val,
                        &mut edge_exec,
                        &mut block_exec,
                        &mut worklist,
                    );
                }
            },
            HirTerminator::ForInNext {
                body_block,
                done_block,
                ..
            } => {
                if let Some(&p) = f.blocks[body_block.index()].params.first() {
                    vreg_val[p.index()] = Lattice::Bottom;
                }
                activate_edge(
                    body_block,
                    &[],
                    &mut vreg_val,
                    &mut edge_exec,
                    &mut block_exec,
                    &mut worklist,
                );
                activate_edge(
                    done_block,
                    &[],
                    &mut vreg_val,
                    &mut edge_exec,
                    &mut block_exec,
                    &mut worklist,
                );
            }
            _ => {}
        }

        // Conservatively activate enclosing catch handlers if block may throw.
        let mut r = block.region;
        while !r.is_none() {
            let reg = f.regions[r.index()];
            if let HirRegionKind::Catch { handler } = reg.kind {
                if let Some(&p) = f.blocks[handler.index()].params.first() {
                    vreg_val[p.index()] = Lattice::Bottom;
                }
                activate_edge(
                    handler,
                    &[],
                    &mut vreg_val,
                    &mut edge_exec,
                    &mut block_exec,
                    &mut worklist,
                );
            }
            r = reg.parent;
        }
    }

    // Converged! Rewrite proven constant pure reads/ops and constant branches.
    for (bi, block) in f.blocks.iter_mut().enumerate() {
        if !block_exec[bi] {
            continue;
        }
        for insn in &mut block.ops {
            if !insn.dst.is_some() {
                continue;
            }
            let val = vreg_val[insn.dst.index()];
            let Some(const_op) = val.to_hir_op() else {
                continue;
            };
            let pure_replaceable = matches!(
                insn.op,
                HirOp::GetLocal { check: false, .. }
                    | HirOp::Copy(_)
                    | HirOp::Unary {
                        op: UnaryOp::Not | UnaryOp::IsUndefinedOrNull,
                        ..
                    }
                    | HirOp::Compare {
                        op: CmpOp::StrictEq | CmpOp::StrictNeq,
                        ..
                    }
            ) || (matches!(
                insn.op,
                HirOp::Binary { .. } | HirOp::Compare { .. } | HirOp::Unary { .. }
            ) && operands_are_known_primitives(insn.op, &vreg_val));
            if pure_replaceable && insn.op != const_op {
                if matches!(insn.op, HirOp::GetLocal { .. }) {
                    stats.promoted_reads += 1;
                } else {
                    stats.folded_constants += 1;
                }
                *insn = HirInsn::new(insn.dst, insn.source_offset(), const_op);
            }
        }
        match block.term {
            HirTerminator::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => {
                if let Some(truthy) = vreg_val[cond.index()].truthy() {
                    block.term = if truthy {
                        HirTerminator::Goto {
                            target: then_block,
                            args: then_args,
                        }
                    } else {
                        HirTerminator::Goto {
                            target: else_block,
                            args: else_args,
                        }
                    };
                    stats.folded_branches += 1;
                }
            }
            HirTerminator::BranchNullish {
                val,
                nullish_block,
                nullish_args,
                non_nullish_block,
                non_nullish_args,
            } => match vreg_val[val.index()] {
                Lattice::Undefined | Lattice::Null => {
                    block.term = HirTerminator::Goto {
                        target: nullish_block,
                        args: nullish_args,
                    };
                    stats.folded_branches += 1;
                }
                Lattice::Int(_) | Lattice::Bool(_) => {
                    block.term = HirTerminator::Goto {
                        target: non_nullish_block,
                        args: non_nullish_args,
                    };
                    stats.folded_branches += 1;
                }
                _ => {}
            },
            _ => {}
        }
    }

    stats
}

fn operands_are_known_primitives(op: HirOp, vreg_val: &[Lattice]) -> bool {
    let is_known = |v: VReg| !matches!(vreg_val[v.index()], Lattice::Top | Lattice::Bottom);
    match op {
        HirOp::Unary { src, .. } => is_known(src),
        HirOp::Binary { lhs, rhs, .. } | HirOp::Compare { lhs, rhs, .. } => {
            is_known(lhs) && is_known(rhs)
        }
        _ => false,
    }
}

fn eval_op(
    op: HirOp,
    vreg_val: &[Lattice],
    cur_local: &FxHashMap<u16, Lattice>,
    promotable: &[bool],
) -> Lattice {
    match op {
        HirOp::ConstInt(n) => Lattice::Int(n),
        HirOp::True => Lattice::Bool(true),
        HirOp::False => Lattice::Bool(false),
        HirOp::Undefined => Lattice::Undefined,
        HirOp::Null => Lattice::Null,
        HirOp::Copy(src) => vreg_val[src.index()],
        HirOp::GetLocal {
            local,
            check: false,
        } if promotable.get(usize::from(local)).copied().unwrap_or(false) => {
            cur_local.get(&local).copied().unwrap_or(Lattice::Bottom)
        }
        HirOp::Unary { op, src } => match (op, vreg_val[src.index()]) {
            (UnaryOp::Not, v) => v.truthy().map_or(Lattice::Bottom, |b| Lattice::Bool(!b)),
            (UnaryOp::IsUndefinedOrNull, Lattice::Undefined | Lattice::Null) => Lattice::Bool(true),
            (UnaryOp::IsUndefinedOrNull, Lattice::Int(_) | Lattice::Bool(_)) => {
                Lattice::Bool(false)
            }
            (UnaryOp::BitNot, Lattice::Int(n)) => Lattice::Int(!n),
            (UnaryOp::Neg, Lattice::Int(n)) if n != 0 && n != i32::MIN => Lattice::Int(-n),
            (UnaryOp::Inc, Lattice::Int(n)) => {
                n.checked_add(1).map_or(Lattice::Bottom, Lattice::Int)
            }
            (UnaryOp::Dec, Lattice::Int(n)) => {
                n.checked_sub(1).map_or(Lattice::Bottom, Lattice::Int)
            }
            _ => Lattice::Bottom,
        },
        HirOp::Binary { op, lhs, rhs } => {
            match (op, vreg_val[lhs.index()], vreg_val[rhs.index()]) {
                (BinaryOp::Add, Lattice::Int(a), Lattice::Int(b)) => {
                    a.checked_add(b).map_or(Lattice::Bottom, Lattice::Int)
                }
                (BinaryOp::Sub, Lattice::Int(a), Lattice::Int(b)) => {
                    a.checked_sub(b).map_or(Lattice::Bottom, Lattice::Int)
                }
                (BinaryOp::Mul, Lattice::Int(a), Lattice::Int(b))
                    if !(a == 0 && b < 0) && !(b == 0 && a < 0) =>
                {
                    a.checked_mul(b).map_or(Lattice::Bottom, Lattice::Int)
                }
                (BinaryOp::BitAnd, Lattice::Int(a), Lattice::Int(b)) => Lattice::Int(a & b),
                (BinaryOp::BitOr, Lattice::Int(a), Lattice::Int(b)) => Lattice::Int(a | b),
                (BinaryOp::BitXor, Lattice::Int(a), Lattice::Int(b)) => Lattice::Int(a ^ b),
                (BinaryOp::Shl, Lattice::Int(a), Lattice::Int(b)) => {
                    Lattice::Int(a.wrapping_shl((b as u32) & 31))
                }
                (BinaryOp::Sar, Lattice::Int(a), Lattice::Int(b)) => {
                    Lattice::Int(a.wrapping_shr((b as u32) & 31))
                }
                _ => Lattice::Bottom,
            }
        }
        HirOp::Compare { op, lhs, rhs } => match (op, vreg_val[lhs.index()], vreg_val[rhs.index()])
        {
            (CmpOp::Lt, Lattice::Int(a), Lattice::Int(b)) => Lattice::Bool(a < b),
            (CmpOp::Lte, Lattice::Int(a), Lattice::Int(b)) => Lattice::Bool(a <= b),
            (CmpOp::Gt, Lattice::Int(a), Lattice::Int(b)) => Lattice::Bool(a > b),
            (CmpOp::Gte, Lattice::Int(a), Lattice::Int(b)) => Lattice::Bool(a >= b),
            (CmpOp::Eq | CmpOp::StrictEq, Lattice::Int(a), Lattice::Int(b)) => {
                Lattice::Bool(a == b)
            }
            (CmpOp::Neq | CmpOp::StrictNeq, Lattice::Int(a), Lattice::Int(b)) => {
                Lattice::Bool(a != b)
            }
            (CmpOp::StrictEq, Lattice::Bool(a), Lattice::Bool(b)) => Lattice::Bool(a == b),
            (CmpOp::StrictNeq, Lattice::Bool(a), Lattice::Bool(b)) => Lattice::Bool(a != b),
            (CmpOp::StrictEq, Lattice::Undefined, Lattice::Undefined)
            | (CmpOp::StrictEq, Lattice::Null, Lattice::Null) => Lattice::Bool(true),
            (CmpOp::StrictNeq, Lattice::Undefined, Lattice::Undefined)
            | (CmpOp::StrictNeq, Lattice::Null, Lattice::Null) => Lattice::Bool(false),
            _ => Lattice::Bottom,
        },
        _ => Lattice::Bottom,
    }
}
