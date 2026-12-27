//! Bounded conditional constant propagation over register SSA. A block's
//! incoming row represents implicit phi nodes for non-escaping locals.
//! Nothing survives this function's lowering, including on a budget miss.

use super::{
    BinaryOp, BlockId, ClosureVariableKind, CmpOp, ExecutionKind, FunctionKind, HirFunction,
    HirInsn, HirOp, HirTerminator, UnaryOp, VRegRange,
};

// One bit per block/local. All variable-sized state fits in one allocation.
// A large block with few results is bounded independently of next_vreg.
const MAX_CELLS: usize = 2048;
const MAX_VREGS: usize = 512;
const MAX_OPS: usize = 768;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SsaBudget {
    pub(crate) max_blocks: usize,
    pub(crate) max_locals: usize,
    pub(crate) max_work_steps: usize,
}

impl Default for SsaBudget {
    fn default() -> Self {
        Self {
            max_blocks: 64,
            max_locals: 32,
            max_work_steps: 8192,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SsaStats {
    pub(crate) promoted_reads: usize,
    pub(crate) eliminated_write_checks: usize,
    pub(crate) folded_constants: usize,
    pub(crate) folded_branches: usize,
    pub(crate) hit_budget: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lattice {
    /// No executable input yet.
    Top,
    Int(i32),
    Bool(bool),
    Undefined,
    Null,
    /// An initialized value of unknown type.
    Dynamic,
    /// A local that might still be in its temporal dead zone.
    MaybeEmpty,
}

impl Lattice {
    fn merge(&mut self, input: Self) -> bool {
        let next = match (*self, input) {
            (Self::Top, x) | (x, Self::Top) => x,
            (Self::MaybeEmpty, _) | (_, Self::MaybeEmpty) => Self::MaybeEmpty,
            (a, b) if a == b => a,
            _ => Self::Dynamic,
        };
        let changed = next != *self;
        *self = next;
        changed
    }

    fn initialized(self) -> bool {
        !matches!(self, Self::MaybeEmpty | Self::Top)
    }

    fn truthy(self) -> Option<bool> {
        match self {
            Self::Int(n) => Some(n != 0),
            Self::Bool(b) => Some(b),
            Self::Undefined | Self::Null => Some(false),
            _ => None,
        }
    }

    fn nullish(self) -> Option<bool> {
        match self {
            Self::Undefined | Self::Null => Some(true),
            Self::Bool(_) | Self::Int(_) => Some(false),
            _ => None,
        }
    }

    fn to_hir_op(self) -> Option<HirOp> {
        match self {
            Self::Int(n) => Some(HirOp::ConstInt(n)),
            Self::Bool(true) => Some(HirOp::True),
            Self::Bool(false) => Some(HirOp::False),
            Self::Undefined => Some(HirOp::Undefined),
            Self::Null => Some(HirOp::Null),
            _ => None,
        }
    }
}

/// Require a read of a local with a useful initial fact. Never
/// speculate on frame metadata, argument aliases, closure cells, or a
/// partial store observed by an exception handler.
fn candidates(f: &HirFunction, captured: &[bool]) -> u64 {
    if !matches!(
        f.kind,
        FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
    ) || f.execution_kind != ExecutionKind::Normal
        || f.class_constructor
        || f.derived_class_constructor
        || f.class_initializer_kind.is_some()
        || !f.has_simple_parameter_list
        || f.arguments_local.is_some()
        || f.has_direct_eval
        || f.has_with_statement
        || f.ret_vars != 0
        || !f.blocks[0].params.is_empty()
        || !f.regions.is_empty()
        || captured.len() != f.locals.len()
        || f.local_info.len() != f.locals.len()
    {
        return 0;
    }

    let mut reads = 0;
    let mut writes = 0;
    let mut initialized = 0;
    let mut computed = 0;
    for block in &f.blocks {
        if !block.region.is_none()
            || matches!(
                block.term,
                HirTerminator::ForInNext { .. }
                    | HirTerminator::Gosub { .. }
                    | HirTerminator::Ret { .. }
            )
        {
            return 0;
        }
        let mut literal = None;
        for (index, insn) in block.ops.iter().enumerate() {
            match insn.op {
                // A fused branch restores the comparison's site. Only
                // admit it when that is also the block's final marker,
                // regardless of whether lowering chooses to fuse.
                HirOp::Compare { .. }
                | HirOp::Unary {
                    op: UnaryOp::IsUndefinedOrNull,
                    ..
                } if matches!(block.term, HirTerminator::Branch { cond, .. } if cond == insn.dst)
                    && (index + 1 != block.ops.len() || block.term_site != HirInsn::NO_SITE) =>
                {
                    return 0;
                }
                HirOp::GetLocal { local, .. } => reads |= 1u64 << local,
                // Even a dynamic initializer can prove later TDZ checks redundant.
                HirOp::InitLocal { local, .. } => {
                    initialized |= 1u64 << local;
                    writes |= 1u64 << local;
                }
                HirOp::PutLocal { local, val, .. } => {
                    writes |= 1u64 << local;
                    if literal != Some(val) {
                        computed |= 1u64 << local;
                    }
                }
                HirOp::Arguments { mapped: true } | HirOp::InitDerivedLocal { .. } => return 0,
                _ => {}
            }
            literal = matches!(
                insn.op,
                HirOp::ConstInt(_) | HirOp::True | HirOp::False | HirOp::Null | HirOp::Undefined
            )
            .then_some(insn.dst);
        }
    }
    let mut mask = reads & writes;
    if mask == 0 {
        return 0;
    }
    for (i, info) in f.local_info.iter().enumerate() {
        if captured[i]
            || info.name.is_none()
            || info.is_parameter_initializer
            || info.kind != ClosureVariableKind::Normal
        {
            mask &= !(1u64 << i);
        }
    }
    for local in [
        f.eval_ret_local,
        f.function_name_local,
        f.this_local,
        f.new_target_local,
        f.home_object_local,
        f.active_function_local,
    ]
    .into_iter()
    .flatten()
    {
        mask &= !(1u64 << local);
    }
    // Skip ordinary induction variables (literal start, computed update).
    // Once admitted, also follow derived assignments such as k = c + 1.
    if mask & (initialized | !computed) != 0 {
        mask
    } else {
        0
    }
}

fn transfer(op: HirOp, locals: &mut [Lattice], values: &[Lattice], mask: u64) {
    match op {
        HirOp::PutLocal { local, val, .. } | HirOp::InitLocal { local, val }
            if mask & (1 << local) != 0 =>
        {
            locals[usize::from(local)] = values[val.index()];
        }
        HirOp::ClearLocal(local) | HirOp::CloseLocal(local) => {
            locals[usize::from(local)] = Lattice::MaybeEmpty;
        }
        _ => {}
    }
}

/// Use exactly the same edge selection for analysis and commit, including
/// edge arguments when both arms have the same destination.
fn simplify(term: HirTerminator, values: &[Lattice]) -> HirTerminator {
    use HirTerminator::*;
    let (choice, yes, no) = match term {
        Branch {
            cond,
            then_block,
            then_args,
            else_block,
            else_args,
        } => (
            values[cond.index()].truthy(),
            (then_block, then_args),
            (else_block, else_args),
        ),
        BranchNullish {
            val,
            nullish_block,
            nullish_args,
            non_nullish_block,
            non_nullish_args,
        } => (
            values[val.index()].nullish(),
            (nullish_block, nullish_args),
            (non_nullish_block, non_nullish_args),
        ),
        _ => return term,
    };
    let Some(taken) = choice else { return term };
    let (target, args) = if taken { yes } else { no };
    Goto { target, args }
}

fn solve(
    f: &HirFunction,
    rpo: &[BlockId],
    mask: u64,
    state: &mut [Lattice],
    mut work: usize,
) -> Option<(u64, bool)> {
    let n = f.locals.len();
    let (values, rows) = state.split_at_mut(f.next_vreg as usize);
    let (incoming, locals) = rows.split_at_mut(f.blocks.len() * n);
    for (i, info) in f.local_info.iter().enumerate() {
        incoming[i] = if info.is_lexical || mask & (1 << i) == 0 {
            Lattice::MaybeEmpty
        } else {
            Lattice::Undefined
        };
    }
    let mut executable = 1u64;
    // Revisit *all executable* blocks after any weakening. A dominating
    // register can change even when the local was overwritten before the
    // outgoing edge. No predecessor maps or per-value use lists are needed.
    loop {
        let mut changed = false;
        let mut prunes = false;
        work = work.checked_sub(rpo.len())?;
        for &bb in rpo {
            let bi = bb.index();
            let block = &f.blocks[bi];
            if executable & (1 << bi) == 0 {
                continue;
            }
            work = work.checked_sub(n + block.ops.len())?;
            locals.copy_from_slice(&incoming[bi * n..][..n]);
            for insn in &block.ops {
                if insn.dst.is_some() {
                    let value = eval_op(insn.op, values, locals);
                    changed |= values[insn.dst.index()].merge(value);
                }
                if let Some(extra) = insn.op.extra_dst(&f.cold) {
                    changed |= values[extra.index()].merge(Lattice::Dynamic);
                }
                transfer(insn.op, locals, values, mask);
            }

            let selected = simplify(block.term, values);
            prunes |= selected != block.term;
            let mut edge = |target: BlockId, args: VRegRange| -> Option<()> {
                work = work.checked_sub(1 + n + args.len as usize)?;
                let t = target.index();
                let bit = 1 << t;
                changed |= executable & bit == 0;
                executable |= bit;
                for (dst, &src) in incoming[t * n..][..n].iter_mut().zip(locals.iter()) {
                    changed |= dst.merge(src);
                }
                for (&param, &arg) in f.blocks[t].params.iter().zip(f.args_slice(args)) {
                    let input = values[arg.index()];
                    changed |= values[param.index()].merge(input);
                }
                Some(())
            };
            match selected {
                HirTerminator::Goto { target, args } => edge(target, args)?,
                HirTerminator::Branch {
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                    ..
                }
                | HirTerminator::BranchNullish {
                    nullish_block: then_block,
                    nullish_args: then_args,
                    non_nullish_block: else_block,
                    non_nullish_args: else_args,
                    ..
                } => {
                    edge(then_block, then_args)?;
                    edge(else_block, else_args)?;
                }
                _ => {}
            }
        }
        if !changed {
            return Some((executable, prunes));
        }
    }
}

/// A missing site inherits the preceding marker in *emission* order.
/// An arm that never executes can still supply a surviving block's marker.
/// Make that inheritance explicit before pruning changes the order.
fn preserve_entry_sites(f: &mut HirFunction, rpo: &[BlockId]) {
    let mut site = f.source.definition.get();
    for &bb in rpo {
        let block = &mut f.blocks[bb.index()];
        let first = block
            .ops
            .first_mut()
            .map_or(&mut block.term_site, |op| &mut op.site);
        if *first == HirInsn::NO_SITE {
            *first = site;
        }
        if block.term_site != HirInsn::NO_SITE {
            site = block.term_site;
        } else if let Some(last) = block.ops.iter().rev().find(|i| i.site != HirInsn::NO_SITE) {
            site = last.site;
        }
    }
}

#[cfg(test)]
pub(crate) fn optimize_on_demand(
    f: &mut HirFunction,
    captured_locals: &[bool],
    budget: SsaBudget,
) -> SsaStats {
    let rpo = f.reachable_rpo();
    optimize_in_order(f, captured_locals, &rpo, budget)
}

/// Leave the original HIR intact until all reachable values and inputs
/// stabilize. Charge admission, position preservation and commit up front.
pub(crate) fn optimize_in_order(
    f: &mut HirFunction,
    captured_locals: &[bool],
    rpo: &[BlockId],
    budget: SsaBudget,
) -> SsaStats {
    let mut stats = SsaStats::default();
    #[cfg(test)]
    if !control::enabled() {
        return stats;
    }
    let blocks = f.blocks.len();
    let n = f.locals.len();
    if blocks > budget.max_blocks.min(64)
        || n > budget.max_locals.min(64)
        || f.next_vreg as usize > MAX_VREGS
    {
        stats.hit_budget = true;
        return stats;
    }
    if blocks < 2 || n == 0 {
        return stats;
    }
    let cells = f.next_vreg as usize + (blocks + 1) * n;
    let ops: usize = f.blocks.iter().map(|b| b.ops.len()).sum();
    // Include both local scans and the worst case of a second RPO
    // (at most two successors per admitted block).
    let fixed = cells + 7 * blocks + 3 * ops + 2 * n;
    if cells > MAX_CELLS || ops > MAX_OPS || fixed > budget.max_work_steps {
        stats.hit_budget = true;
        return stats;
    }
    let mask = candidates(f, captured_locals);
    if mask == 0 {
        return stats;
    }
    let mut state = Vec::new();
    if state.try_reserve_exact(cells).is_err() {
        return stats;
    }
    state.resize(cells, Lattice::Top);
    let Some((executable, prunes)) = solve(f, rpo, mask, &mut state, budget.max_work_steps - fixed)
    else {
        stats.hit_budget = true;
        return stats;
    };

    if prunes {
        preserve_entry_sites(f, rpo);
    }
    let (values, rows) = state.split_at_mut(f.next_vreg as usize);
    for (bi, block) in f.blocks.iter_mut().enumerate() {
        if executable & (1 << bi) == 0 {
            continue;
        }
        let locals = &mut rows[bi * n..][..n];
        for insn in &mut block.ops {
            match insn.op {
                HirOp::GetLocal { local, check: true }
                    if locals[usize::from(local)].initialized() =>
                {
                    // A direct unchecked read is often already free in the
                    // backend. Do not turn it into a new constant load.
                    insn.op = HirOp::GetLocal {
                        local,
                        check: false,
                    };
                    stats.promoted_reads += 1;
                }
                HirOp::PutLocal {
                    local,
                    val,
                    check: true,
                } if locals[usize::from(local)].initialized() => {
                    insn.op = HirOp::PutLocal {
                        local,
                        val,
                        check: false,
                    };
                    stats.eliminated_write_checks += 1;
                }
                HirOp::Unary { .. } | HirOp::Binary { .. } | HirOp::Compare { .. }
                    if insn.dst.is_some() =>
                {
                    if let Some(op) = values[insn.dst.index()].to_hir_op() {
                        *insn = HirInsn::new(insn.dst, insn.source_offset(), op);
                        stats.folded_constants += 1;
                    }
                }
                _ => {}
            }
            transfer(insn.op, locals, values, mask);
        }
        let term = simplify(block.term, values);
        if term != block.term {
            block.term = term;
            stats.folded_branches += 1;
        }
    }
    stats
}

fn eval_op(op: HirOp, vreg_val: &[Lattice], locals: &[Lattice]) -> Lattice {
    match op {
        HirOp::ConstInt(n) => Lattice::Int(n),
        HirOp::True => Lattice::Bool(true),
        HirOp::False => Lattice::Bool(false),
        HirOp::Undefined => Lattice::Undefined,
        HirOp::Null => Lattice::Null,
        HirOp::Copy(src) => vreg_val[src.index()],
        HirOp::GetLocal { local, .. } => locals[usize::from(local)],
        HirOp::Unary { op, src } => match (op, vreg_val[src.index()]) {
            (UnaryOp::Not, v) => v.truthy().map_or(Lattice::Dynamic, |b| Lattice::Bool(!b)),
            (UnaryOp::IsUndefinedOrNull, v) => v.nullish().map_or(Lattice::Dynamic, Lattice::Bool),
            (UnaryOp::BitNot, Lattice::Int(n)) => Lattice::Int(!n),
            (UnaryOp::Neg, Lattice::Int(n)) if n != 0 && n != i32::MIN => Lattice::Int(-n),
            (UnaryOp::Inc, Lattice::Int(n)) => {
                n.checked_add(1).map_or(Lattice::Dynamic, Lattice::Int)
            }
            (UnaryOp::Dec, Lattice::Int(n)) => {
                n.checked_sub(1).map_or(Lattice::Dynamic, Lattice::Int)
            }
            _ => Lattice::Dynamic,
        },
        HirOp::Binary { op, lhs, rhs } => {
            match (op, vreg_val[lhs.index()], vreg_val[rhs.index()]) {
                (BinaryOp::Add, Lattice::Int(a), Lattice::Int(b)) => {
                    a.checked_add(b).map_or(Lattice::Dynamic, Lattice::Int)
                }
                (BinaryOp::Sub, Lattice::Int(a), Lattice::Int(b)) => {
                    a.checked_sub(b).map_or(Lattice::Dynamic, Lattice::Int)
                }
                (BinaryOp::Mul, Lattice::Int(a), Lattice::Int(b))
                    if !(a == 0 && b < 0) && !(b == 0 && a < 0) =>
                {
                    a.checked_mul(b).map_or(Lattice::Dynamic, Lattice::Int)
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
                _ => Lattice::Dynamic,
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
            _ => Lattice::Dynamic,
        },
        _ => Lattice::Dynamic,
    }
}

#[cfg(test)]
pub(crate) mod control {
    use std::cell::Cell;
    thread_local! {
        static ENABLED: Cell<bool> = const { Cell::new(true) };
    }

    pub(crate) fn enabled() -> bool {
        ENABLED.get()
    }

    pub(crate) fn without<T>(run: impl FnOnce() -> T) -> T {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                ENABLED.set(self.0);
            }
        }
        let _restore = Restore(ENABLED.replace(false));
        run()
    }
}
