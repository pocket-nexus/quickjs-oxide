//! Single-pass HIR pre-lowering analysis: use counts, deferred constants and
//! uncaptured local/arg reads, static object literals (`NewObjectLit`),
//! constant array literals (`NewArrayK`), `ConcatN` chains, `ToNumeric`+`Inc`
//! statement folding, and inferred anonymous function names.

use crate::engine::compiler::hir::{
    BinaryOp, BlockId, DefineMethodKind, HirConstant, HirFunction, HirOp, HirTerminator, UnaryOp,
    VReg,
};
use crate::engine::value::{JsString, PrimitiveValue};
use oxide_core::{FxHashMap, FxHashSet};

/// Maximum operands joined into one `ConcatN`.
pub(super) const CONCAT_OPERANDS: usize = 16;

/// How a pure `VReg` can be read without allocating a temporary register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PureDef {
    Int(i32),
    Undefined,
    Null,
    Bool(bool),
    Const(u32),
    This,
    NewTarget,
    /// Uncaptured argument read safe within its defining block.
    DirectArg(u16),
    /// Uncaptured non-checked local read safe within its defining block.
    DirectLocal(u16),
}

/// Static object literal metadata for one `NewObject(0)` instruction.
#[derive(Clone, Copy, Debug)]
pub(super) struct ObjectLitPlan {
    pub(super) field_count: u8,
}

/// Pre-lowering facts for one [`HirFunction`].
#[derive(Debug, Default)]
pub(super) struct LoweringPlan {
    /// Total uses of each `VReg` across reachable blocks.
    pub(super) use_count: Vec<u32>,
    /// Unique defining block for each `VReg` (or `BlockId::NONE` if unreachable).
    pub(super) def_block: Vec<BlockId>,
    /// Whether each `VReg` is used in a block other than its defining block.
    pub(super) used_outside_def_block: Vec<bool>,
    /// Starting flat op index for each `BlockId` in `skipped`.
    pub(super) block_op_base: Vec<usize>,
    /// Total ops across reachable blocks.
    pub(super) total_ops: usize,
    /// Deferred pure/direct definition of a `VReg` (does not need a temp reg).
    pub(super) pure_def: Vec<Option<PureDef>>,
    /// Plain object literals keyed by `(BlockId, new_obj_op_idx)`.
    pub(super) plain_literals: FxHashMap<(BlockId, usize), ObjectLitPlan>,
    /// Slot index for each `DefineField` belonging to a plain object literal.
    pub(super) literal_field_slots: FxHashMap<(BlockId, usize), u8>,
    /// Last `DefineField` op -> `(new_obj_op_idx)` for `FinishObjectLit`.
    pub(super) literal_finishes: FxHashMap<(BlockId, usize), usize>,
    /// Slot count hint for non-plain `NewObject` ops.
    pub(super) object_slot_hints: FxHashMap<(BlockId, usize), u32>,
    /// Flat per-op skip table (`block_op_base[bb] + ii`) for fused/elided ops.
    skipped: Vec<bool>,
    /// Root `Add` op of a `ConcatN` chain -> ordered operand `VReg`s (len >= 3).
    pub(super) concat_chains: FxHashMap<(BlockId, usize), Vec<VReg>>,
    /// Fused `ToNumeric` -> `Inc`/`Dec`: maps `Inc`/`Dec` op to the original `src` of `ToNumeric`.
    pub(super) inc_dec_bypass: FxHashMap<(BlockId, usize), VReg>,
    /// Fused `Branch` in block -> index of the producing `Compare` or `IsUndefinedOrNull` op.
    pub(super) fused_branches: FxHashMap<BlockId, usize>,
    /// Local retargeting: maps an op producing a `VReg` directly to the
    /// uncaptured local/arg it is immediately stored into.
    pub(super) direct_store_target: FxHashMap<(BlockId, usize), DirectStoreTarget>,
    /// `(BlockId, op_idx)` of `Inc` followed by `GetElem` using it as index -> hint `IncGetElem`.
    pub(super) inc_get_elem_sites: FxHashSet<(BlockId, usize)>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DirectStoreTarget {
    Local(u16),
    Arg(u16),
}

impl LoweringPlan {
    #[inline]
    pub(super) fn is_skipped(&self, bb: BlockId, ii: usize) -> bool {
        self.skipped[self.block_op_base[bb.index()] + ii]
    }

    #[inline]
    fn mark_skipped(&mut self, bb: BlockId, ii: usize) {
        let idx = self.block_op_base[bb.index()] + ii;
        self.skipped[idx] = true;
    }

    pub(super) fn build(
        function: &HirFunction,
        rpo: &[BlockId],
        captured_args: &[bool],
        captured_locals: &[bool],
        named_children: &[bool],
        has_new_target: bool,
        allow_concat: bool,
    ) -> Self {
        let nv = function.next_vreg as usize;
        let mut block_op_base = vec![0usize; function.blocks.len()];
        let mut total_ops = 0usize;
        for &bb in rpo {
            block_op_base[bb.index()] = total_ops;
            total_ops += function.blocks[bb.index()].ops.len();
        }
        let mut plan = Self {
            use_count: vec![0; nv],
            def_block: vec![BlockId::NONE; nv],
            used_outside_def_block: vec![false; nv],
            block_op_base,
            total_ops,
            pure_def: vec![None; nv],
            skipped: vec![false; total_ops],
            ..Self::default()
        };

        // 1. Single pass for defs + pure constant definitions (fused).
        let mut def_op = vec![u32::MAX; nv];
        let mut last_use_in_block = vec![u32::MAX; nv];

        for &bb in rpo {
            let block = &function.blocks[bb.index()];
            for &p in &block.params {
                plan.def_block[p.index()] = bb;
            }
            for (ii, insn) in block.ops.iter().enumerate() {
                if insn.dst.is_some() {
                    let di = insn.dst.index();
                    plan.def_block[di] = bb;
                    def_op[di] = ii as u32;
                    let pure = match insn.op {
                        HirOp::ConstInt(n) => Some(PureDef::Int(n)),
                        HirOp::Undefined => Some(PureDef::Undefined),
                        HirOp::Null => Some(PureDef::Null),
                        HirOp::True => Some(PureDef::Bool(true)),
                        HirOp::False => Some(PureDef::Bool(false)),
                        HirOp::Const(idx) => Some(PureDef::Const(idx)),
                        HirOp::This => Some(PureDef::This),
                        HirOp::NewTarget if has_new_target => Some(PureDef::NewTarget),
                        _ => None,
                    };
                    if pure.is_some() {
                        plan.pure_def[di] = pure;
                    }
                }
                if let Some(extra) = insn.op.extra_dst(&function.cold) {
                    let ei = extra.index();
                    plan.def_block[ei] = bb;
                    def_op[ei] = ii as u32;
                }
            }
        }

        // 2. Single pass for use counts + cross-block flags + last intra-block use (fused).
        for &bb in rpo {
            let block = &function.blocks[bb.index()];
            for (ii, insn) in block.ops.iter().enumerate() {
                let pos = ii as u32;
                insn.op
                    .for_each_use(&function.arg_pool, &function.cold, |v| {
                        let vi = v.index();
                        if vi < nv {
                            plan.use_count[vi] = plan.use_count[vi].saturating_add(1);
                            if plan.def_block[vi] != bb {
                                plan.used_outside_def_block[vi] = true;
                            } else {
                                last_use_in_block[vi] = pos;
                            }
                        }
                    });
            }
            let term_pos = block.ops.len() as u32;
            block.term.for_each_use(&function.arg_pool, |v| {
                let vi = v.index();
                if vi < nv {
                    plan.use_count[vi] = plan.use_count[vi].saturating_add(1);
                    if plan.def_block[vi] != bb {
                        plan.used_outside_def_block[vi] = true;
                    } else {
                        last_use_in_block[vi] = term_pos;
                    }
                }
            });
        }

        // 3. Per-block local analyses:
        //    - Direct uncaptured local/arg reads (valid when no write to that binding
        //      occurs between def_op and last_use_in_block, and not used outside block).
        //    - Dead `ToNumeric` before `Inc`/`Dec`.
        //    - Elided `SetName` on named children.
        //    - Static object literals (`NewObjectLit` / `InitField` / `FinishObjectLit`).
        //    - `ConcatN` chains.
        //    - Fused compare/nullish branches.
        //    - `IncGetElem` hint.
        let mut last_local_write = vec![u32::MAX; function.locals.len()];
        let mut last_arg_write = vec![u32::MAX; function.parameters.len()];
        let mut touched_locals: Vec<u16> = Vec::new();
        let mut touched_args: Vec<u16> = Vec::new();

        for &bb in rpo {
            let block = &function.blocks[bb.index()];
            let ops = &block.ops;

            // 3a. Direct local/arg read validation (single backward scan over block;
            //     only reset locals/args actually written in `bb` to stay O(ops)).
            for (ii, insn) in ops.iter().enumerate().rev() {
                match insn.op {
                    HirOp::PutLocal { local, .. }
                    | HirOp::InitLocal { local, .. }
                    | HirOp::InitDerivedLocal { local, .. }
                    | HirOp::ClearLocal(local)
                    | HirOp::CloseLocal(local)
                    | HirOp::InitPrivateName(local)
                    | HirOp::InitPrivateMethod { local, .. } => {
                        let slot = &mut last_local_write[usize::from(local)];
                        if *slot == u32::MAX {
                            touched_locals.push(local);
                        }
                        *slot = ii as u32;
                    }
                    HirOp::PutArg { arg, .. } => {
                        let slot = &mut last_arg_write[usize::from(arg)];
                        if *slot == u32::MAX {
                            touched_args.push(arg);
                        }
                        *slot = ii as u32;
                    }
                    HirOp::GetLocal {
                        local,
                        check: false,
                    } if insn.dst.is_some()
                        && !captured_locals[usize::from(local)]
                        && !plan.used_outside_def_block[insn.dst.index()] =>
                    {
                        let last_use = last_use_in_block[insn.dst.index()];
                        let next_write = last_local_write[usize::from(local)];
                        if last_use == u32::MAX || next_write >= last_use {
                            plan.pure_def[insn.dst.index()] = Some(PureDef::DirectLocal(local));
                        }
                    }
                    HirOp::GetArg(arg)
                        if insn.dst.is_some()
                            && !captured_args[usize::from(arg)]
                            && !plan.used_outside_def_block[insn.dst.index()] =>
                    {
                        let last_use = last_use_in_block[insn.dst.index()];
                        let next_write = last_arg_write[usize::from(arg)];
                        if last_use == u32::MAX || next_write >= last_use {
                            plan.pure_def[insn.dst.index()] = Some(PureDef::DirectArg(arg));
                        }
                    }
                    _ => {}
                }
            }
            for local in touched_locals.drain(..) {
                last_local_write[usize::from(local)] = u32::MAX;
            }
            for arg in touched_args.drain(..) {
                last_arg_write[usize::from(arg)] = u32::MAX;
            }

            // 3b. Elided `SetName` on named children.
            for (ii, insn) in ops.iter().enumerate() {
                if let HirOp::SetName { func, .. } = insn.op
                    && plan.def_block[func.index()] == bb
                {
                    let def_i = def_op[func.index()];
                    if (def_i as usize) < ii
                        && let HirOp::MakeClosure(child_const) = ops[def_i as usize].op
                        && named_children.get(child_const as usize) == Some(&true)
                    {
                        plan.mark_skipped(bb, ii);
                    }
                }
            }

            // 3c. Dead `ToNumeric` feeding `Inc`/`Dec` (`x++` as a statement).
            for (ii, insn) in ops.iter().enumerate() {
                if let HirOp::Unary {
                    op: UnaryOp::Inc | UnaryOp::Dec,
                    src,
                } = insn.op
                    && plan.use_count[src.index()] == 1
                    && plan.def_block[src.index()] == bb
                {
                    let def_i = def_op[src.index()];
                    if def_i != u32::MAX
                        && (def_i as usize) + 1 == ii
                        && let HirOp::Unary {
                            op: UnaryOp::ToNumeric,
                            src: orig,
                        } = ops[def_i as usize].op
                    {
                        plan.mark_skipped(bb, def_i as usize);
                        plan.inc_dec_bypass.insert((bb, ii), orig);
                    }
                }
            }

            // 3d. Static object literals (`NewObjectLit` / `InitField` / `FinishObjectLit`).
            //     Bound scan strictly by `last_use_in_block[obj]` so unused literals
            //     or large single-block scripts never go quadratic!
            for (ii, insn) in ops.iter().enumerate() {
                if let HirOp::NewObject(0) = insn.op
                    && insn.dst.is_some()
                {
                    let obj = insn.dst;
                    let last_use = last_use_in_block[obj.index()];
                    if last_use == u32::MAX || (last_use as usize) <= ii {
                        continue;
                    }
                    let scan_end = ((last_use as usize) + 1).min(ops.len());
                    let mut fields: Vec<(usize, u32)> = Vec::new();
                    let mut eligible = true;
                    for (jj, next) in ops[..scan_end].iter().enumerate().skip(ii + 1) {
                        match next.op {
                            HirOp::DefineField {
                                obj: target, name, ..
                            } if target == obj => {
                                fields.push((jj, name));
                                if fields.len() > 16 {
                                    eligible = false;
                                }
                            }
                            _ => {
                                // Check if `next` uses `obj` at all.
                                let mut uses_obj = false;
                                next.op
                                    .for_each_use(&function.arg_pool, &function.cold, |v| {
                                        if v == obj {
                                            uses_obj = true;
                                        }
                                    });
                                if uses_obj {
                                    if matches!(
                                        next.op,
                                        HirOp::DefineElem { .. }
                                            | HirOp::DefineMethod(_)
                                            | HirOp::DefineMethodComputed(_)
                                            | HirOp::SetProto { .. }
                                            | HirOp::CopyData { .. }
                                            | HirOp::CopyDataExcluded { .. }
                                    ) {
                                        eligible = false;
                                    }
                                    break;
                                }
                            }
                        }
                    }

                    if eligible && fields.len() >= 2 {
                        // Verify all keys are unique non-array-index string constants.
                        let mut seen_keys: Vec<&JsString> = Vec::with_capacity(fields.len());
                        let mut all_unique_strings = true;
                        for &(_, name_idx) in &fields {
                            match function.constants.get(name_idx as usize) {
                                Some(
                                    HirConstant::Primitive(PrimitiveValue::String(s))
                                    | HirConstant::AtomString(s),
                                ) if !is_array_index_string(s) => {
                                    if seen_keys.contains(&s) {
                                        all_unique_strings = false;
                                        break;
                                    }
                                    seen_keys.push(s);
                                }
                                _ => {
                                    all_unique_strings = false;
                                    break;
                                }
                            }
                        }
                        if all_unique_strings {
                            let last_op = fields.last().unwrap().0;
                            plan.plain_literals.insert(
                                (bb, ii),
                                ObjectLitPlan {
                                    field_count: fields.len() as u8,
                                },
                            );
                            for (slot, &(op_i, _)) in fields.iter().enumerate() {
                                plan.literal_field_slots.insert((bb, op_i), slot as u8);
                            }
                            plan.literal_finishes.insert((bb, last_op), ii);
                            continue;
                        }
                    }

                    if !fields.is_empty() {
                        plan.object_slot_hints.insert((bb, ii), fields.len() as u32);
                    }
                }
            }

            // 3e. `ConcatN` chains.
            if allow_concat {
                let bb_base = plan.block_op_base[bb.index()];
                let is_string_const = |v: VReg| -> bool {
                    matches!(
                        plan.pure_def[v.index()],
                        Some(PureDef::Const(idx))
                            if matches!(
                                function.constants.get(idx as usize),
                                Some(
                                    HirConstant::Primitive(PrimitiveValue::String(_))
                                        | HirConstant::AtomString(_)
                                )
                            )
                    )
                };
                let is_plain_prim_const = |v: VReg| -> bool {
                    match plan.pure_def[v.index()] {
                        Some(PureDef::Const(idx)) => matches!(
                            function.constants.get(idx as usize),
                            Some(HirConstant::Primitive(_) | HirConstant::AtomString(_))
                        ),
                        Some(
                            PureDef::Int(_)
                            | PureDef::Undefined
                            | PureDef::Null
                            | PureDef::Bool(_)
                            | PureDef::This
                            | PureDef::DirectLocal(_)
                            | PureDef::DirectArg(_),
                        ) => true,
                        _ => false,
                    }
                };

                let mut ii = 0;
                while ii < ops.len() {
                    if let HirOp::Binary {
                        op: BinaryOp::Add,
                        lhs,
                        rhs,
                    } = ops[ii].op
                        && !plan.skipped[bb_base + ii]
                        && (is_string_const(lhs) || is_string_const(rhs))
                    {
                        let mut operands = vec![lhs, rhs];
                        let mut cur_idx = ii;
                        let mut cur_dst = ops[ii].dst;
                        while operands.len() < CONCAT_OPERANDS
                            && cur_dst.is_some()
                            && plan.use_count[cur_dst.index()] == 1
                        {
                            // Next non-pure-constant op in block must be `Add(cur_dst, plain_const)`.
                            let mut next_idx = cur_idx + 1;
                            while next_idx < ops.len()
                                && ops[next_idx].dst.is_some()
                                && plan.pure_def[ops[next_idx].dst.index()].is_some()
                            {
                                next_idx += 1;
                            }
                            if next_idx >= ops.len() {
                                break;
                            }
                            if let HirOp::Binary {
                                op: BinaryOp::Add,
                                lhs: n_lhs,
                                rhs: n_rhs,
                            } = ops[next_idx].op
                                && n_lhs == cur_dst
                                && is_plain_prim_const(n_rhs)
                            {
                                plan.skipped[bb_base + cur_idx] = true;
                                operands.push(n_rhs);
                                cur_idx = next_idx;
                                cur_dst = ops[next_idx].dst;
                            } else {
                                break;
                            }
                        }
                        if operands.len() >= 3 {
                            plan.concat_chains.insert((bb, cur_idx), operands);
                            ii = cur_idx + 1;
                            continue;
                        }
                    }
                    ii += 1;
                }
            }

            // 3f. Fused compare / nullish branches at block end (only when edge args are empty).
            if let HirTerminator::Branch {
                cond,
                then_args,
                else_args,
                ..
            } = block.term
                && then_args.is_empty()
                && else_args.is_empty()
                && plan.use_count[cond.index()] == 1
                && plan.def_block[cond.index()] == bb
            {
                let def_i = def_op[cond.index()];
                if def_i == u32::MAX {
                    continue;
                }
                let def_i = def_i as usize;
                // Ensure no side-effecting op sits between `def_i` and block end.
                let trailing_pure = ops[def_i + 1..]
                    .iter()
                    .all(|o| o.dst.is_some() && plan.pure_def[o.dst.index()].is_some());
                if trailing_pure
                    && matches!(
                        ops[def_i].op,
                        HirOp::Compare { .. }
                            | HirOp::Unary {
                                op: UnaryOp::IsUndefinedOrNull,
                                ..
                            }
                    )
                {
                    plan.fused_branches.insert(bb, def_i);
                    plan.mark_skipped(bb, def_i);
                }
            }

            // 3g. Direct-to-local retargeting: `v = op(...); PutLocal { local, val: v, check: false }`
            //     (or `InitLocal` for uncaptured local, or `PutArg` for uncaptured arg).
            //     Also handles multi-use `v` (e.g. `a[++k]`) when `v` stays within `bb` and
            //     the target binding is not overwritten before `last_use_in_block[v]`.
            for ii in 1..ops.len() {
                if plan.is_skipped(bb, ii) {
                    continue;
                }
                let target_and_val = match ops[ii].op {
                    HirOp::PutLocal {
                        local,
                        val,
                        check: false,
                    }
                    | HirOp::InitLocal { local, val }
                        if !captured_locals[usize::from(local)] =>
                    {
                        Some((DirectStoreTarget::Local(local), val))
                    }
                    HirOp::PutArg { arg, val } if !captured_args[usize::from(arg)] => {
                        Some((DirectStoreTarget::Arg(arg), val))
                    }
                    _ => None,
                };
                let Some((target, val)) = target_and_val else {
                    continue;
                };
                if plan.def_block[val.index()] != bb || plan.pure_def[val.index()].is_some() {
                    continue;
                }
                let prod_i = def_op[val.index()];
                if prod_i == u32::MAX
                    || (prod_i as usize) + 1 != ii
                    || plan.is_skipped(bb, prod_i as usize)
                {
                    continue;
                }
                let prod_i = prod_i as usize;
                let multi_use = plan.use_count[val.index()] > 1;
                if multi_use {
                    if plan.used_outside_def_block[val.index()] {
                        continue;
                    }
                    let last_use = last_use_in_block[val.index()] as usize;
                    let clobbered =
                        ops[ii + 1..ops.len().min(last_use)]
                            .iter()
                            .any(|o| match target {
                                DirectStoreTarget::Local(loc) => matches!(
                                    o.op,
                                    HirOp::PutLocal { local, .. }
                                        | HirOp::InitLocal { local, .. }
                                        | HirOp::InitDerivedLocal { local, .. }
                                        | HirOp::ClearLocal(local)
                                        | HirOp::CloseLocal(local)
                                        | HirOp::InitPrivateName(local)
                                        | HirOp::InitPrivateMethod { local, .. }
                                        if local == loc
                                ),
                                DirectStoreTarget::Arg(a) => {
                                    matches!(o.op, HirOp::PutArg { arg, .. } if arg == a)
                                }
                            });
                    if clobbered {
                        continue;
                    }
                }
                // Only retarget single-destination ops whose core opcode writes directly to `a`.
                let retargetable = matches!(
                    ops[prod_i].op,
                    HirOp::Unary { .. }
                        | HirOp::Binary { .. }
                        | HirOp::Compare { .. }
                        | HirOp::GetField { .. }
                        | HirOp::GetElem { .. }
                        | HirOp::GetGlobal { .. }
                        | HirOp::GetCapture { check: false, .. }
                        | HirOp::GetLocal { check: false, .. }
                        | HirOp::MakeClosure(_)
                        | HirOp::NewArray(_)
                        | HirOp::NewObject(_)
                        | HirOp::NewRegExp(_)
                        | HirOp::Call { .. }
                        | HirOp::CallMethod { .. }
                        | HirOp::Construct { .. }
                        | HirOp::CallSpread { .. }
                        | HirOp::ConstructSpread { .. }
                );
                if retargetable
                    && !plan.plain_literals.contains_key(&(bb, prod_i))
                    && !plan.direct_store_target.contains_key(&(bb, prod_i))
                {
                    plan.direct_store_target.insert((bb, prod_i), target);
                    plan.mark_skipped(bb, ii);
                    if multi_use {
                        plan.pure_def[val.index()] = Some(match target {
                            DirectStoreTarget::Local(loc) => PureDef::DirectLocal(loc),
                            DirectStoreTarget::Arg(arg) => PureDef::DirectArg(arg),
                        });
                    }
                }
            }

            // 3h. `IncGetElem` hint: `Inc` (direct into local or temp) immediately followed by `GetElem { key }`.
            for ii in 0..ops.len().saturating_sub(1) {
                if plan.is_skipped(bb, ii) {
                    continue;
                }
                if !matches!(
                    ops[ii].op,
                    HirOp::Unary {
                        op: UnaryOp::Inc,
                        ..
                    }
                ) {
                    continue;
                }
                // Find the next non-skipped, non-pure-deferred op.
                let mut next = ii + 1;
                while next < ops.len()
                    && (plan.is_skipped(bb, next)
                        || (ops[next].dst.is_some()
                            && plan.pure_def[ops[next].dst.index()].is_some()
                            && !plan.direct_store_target.contains_key(&(bb, next))))
                {
                    next += 1;
                }
                if next < ops.len()
                    && let HirOp::GetElem { key, .. } = ops[next].op
                {
                    let matches_key = if key == ops[ii].dst {
                        true
                    } else if let Some(DirectStoreTarget::Local(loc)) =
                        plan.direct_store_target.get(&(bb, ii))
                    {
                        plan.pure_def[key.index()] == Some(PureDef::DirectLocal(*loc))
                    } else if let Some(DirectStoreTarget::Arg(arg)) =
                        plan.direct_store_target.get(&(bb, ii))
                    {
                        plan.pure_def[key.index()] == Some(PureDef::DirectArg(*arg))
                    } else {
                        false
                    };
                    if matches_key {
                        plan.inc_get_elem_sites.insert((bb, ii));
                    }
                }
            }
        }

        plan
    }
}

/// Whether `string` is a canonical u32 array index (which `PropertyKey` encodes as an index, not a string atom).
fn is_array_index_string(string: &JsString) -> bool {
    let len = string.len();
    if len == 0 || len > 10 {
        return false;
    }
    let mut value: u64 = 0;
    for (i, u) in string.utf16_units().enumerate() {
        let Some(d) = u.checked_sub(u16::from(b'0')).filter(|d| *d <= 9) else {
            return false;
        };
        if i == 0 && d == 0 && len > 1 {
            return false;
        }
        value = value * 10 + u64::from(d);
    }
    value < u64::from(u32::MAX)
}

/// Infer anonymous function names from parent `HirFunction` before children are dropped.
pub(super) fn inferred_child_names<'f>(
    parent: &'f HirFunction,
    child_is_anonymous: &[bool],
) -> Vec<Option<&'f JsString>> {
    if !parent
        .constants
        .iter()
        .any(|c| matches!(c, HirConstant::Child(_)))
    {
        return Vec::new();
    }
    let string_of = |idx: u32| match parent.constants.get(idx as usize)? {
        HirConstant::Primitive(PrimitiveValue::String(s)) => Some(s),
        _ => None,
    };
    let mut names: Vec<Option<Option<&'f JsString>>> = vec![None; parent.constants.len()];

    for block in &parent.blocks {
        for (ii, insn) in block.ops.iter().enumerate() {
            let HirOp::MakeClosure(child_const) = insn.op else {
                continue;
            };
            let anonymous = child_is_anonymous
                .get(child_const as usize)
                .copied()
                .unwrap_or(false);
            let func_vreg = insn.dst;
            let name = if !anonymous {
                None
            } else {
                match block.ops.get(ii + 1).map(|n| n.op) {
                    Some(HirOp::SetName { func, name }) if func == func_vreg => string_of(name),
                    Some(HirOp::DefineMethod(idx)) => {
                        let m = &parent.cold.method_defs[idx as usize];
                        if m.func == func_vreg && m.kind == DefineMethodKind::Method {
                            string_of(m.key)
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            };
            if let Some(entry) = names.get_mut(child_const as usize) {
                match entry {
                    None => *entry = Some(name),
                    Some(seen) if *seen != name => *seen = None,
                    Some(_) => {}
                }
            }
        }
    }

    names.into_iter().map(Option::flatten).collect()
}
