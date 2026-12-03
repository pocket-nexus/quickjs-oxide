//! Perceus ownership planning over stack bytecode (`DropReg`, `EscapeReg`,
//! `MoveUnique`, `ReuseObjectLit`, `CallPerceus`, and `NewPerceus`).
//!
//! Identifies safe, high-frequency patterns that the core's publication
//! validator (`oxide_core::bytecode::validate`) independently verifies:
//!
//! 1. **Eager local drop (`DropReg`):** An uncaptured local holding an object
//!    literal (including single-level owned nested literals), a `new Class(...)`
//!    instance (`NewPerceus`), a temporary array literal (`NewArray c=1`), or a
//!    short-lived concatenated string (`ConcatN c=1`), whose reads are
//!    non-escaping, is allocated with `rc = 1` and freed immediately at its
//!    last use (`!live_out`) or before overwrite.
//! 2. **Perceus constructor (`flags::PERCEUS_CTOR`):** A non-derived
//!    constructor whose `this` (`r0`) is only read/written via `GetField`/
//!    `PutField`/`GetElem`/`PutElem` and never escapes can receive `rc = 1`
//!    from `NewPerceus`.
//! 3. **Perceus reuse function (`flags::PERCEUS_UNIQUE` + `ReuseObjectLit`):**
//!    A synchronous function whose first parameter `s` (`r1`) is inspected via
//!    `GetField` / returned directly, and that returns a plain object literal
//!    at `s`'s last use, reuses `s` in-place when `rc(s) == 1`.
//! 4. **Caller / loop linear ownership transfer (`MoveUnique` + `CallPerceus` /
//!    intra-procedural `ReuseObjectLit`):** An uncaptured local `s` initialized
//!    from a tracked 2-field literal and updated in a loop via `ReuseObjectLit`
//!    or a known `PERCEUS_UNIQUE` callee transfers `rc == 1` linearly without
//!    intermediate heap allocation.

use oxide_core::{FxHashMap, FxHashSet};

use super::analysis::Analysis;
use super::liveness::Liveness;
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::code::function::metadata::{
    ClosureVariableName, ConstructorKind, EvalKind, FunctionKind, TsTypeHint,
};
use crate::engine::value::PrimitiveValue;

/// Maximum operands fused into a single `ConcatN` (matches `register::CONCAT_OPERANDS`).
const MAX_CONCAT_OPERANDS: usize = 16;

/// A plain object literal `{ k0: e0, ..., k_{N-1}: e_{N-1} }` (`2..=8` fields)
/// lowered into `ReuseObjectLit`.
#[derive(Clone, Debug)]
pub(super) struct ReuseLitPlan {
    /// Stack PCs of `Instruction::DefineField(k_i)` in literal order.
    pub(super) field_pcs: Vec<usize>,
    /// Constant indices of the string property names `[k0, ..., k_{N-1}]`.
    pub(super) keys: Vec<u32>,
    /// Source candidate to consume at `field_pcs.last()`.
    pub(super) candidate: ReuseCandidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReuseCandidate {
    /// Parameter 0 (`r1` in the register window).
    Param0,
    /// Authored local `local`.
    Local(u16),
}

/// Call site `pc` (`Instruction::Call(argc)`) lowered as `MoveUnique` + `CallPerceus`.
#[derive(Clone, Copy, Debug)]
pub(super) struct PerceusCallSite {
    /// Authored local passed linearly as argument 0.
    pub(super) arg0_local: u16,
}

#[derive(Default)]
pub(super) struct PerceusPlan {
    /// Whether this unit sets `oxide_core::bytecode::flags::PERCEUS_UNIQUE`.
    pub(super) unit_perceus_unique: bool,
    /// Whether this unit sets `oxide_core::bytecode::flags::PERCEUS_CTOR`.
    pub(super) unit_perceus_ctor: bool,
    /// Stack PCs of `Instruction::Object` that allocate with `b = 1` (`MaybeUnique`).
    pub(super) tracked_object_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::DefineField` that transfer a tracked child
    /// object literal into its tracked parent without `EscapeReg`.
    pub(super) owned_child_init_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Construct` lowered as `Opcode::NewPerceus`.
    pub(super) tracked_new_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::ArrayFrom` lowered as `Opcode::NewArray` (`c = 1`).
    pub(super) tracked_array_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Add` lowered as `Opcode::ConcatN` (`c = 1`).
    pub(super) tracked_concat_pcs: FxHashSet<usize>,
    /// Map from a non-escaping use stack PC to an authored local to `DropReg` after it.
    pub(super) drop_after_use: FxHashMap<usize, u16>,
    /// Stack PCs of `PutLocal`/`SetLocal` before which the overwritten tracked
    /// local must be `DropReg`ped (when live-in on a skipped branch).
    pub(super) drop_before_put: FxHashSet<usize>,
    /// Map from `Instruction::Object` stack PC to its `ReuseLitPlan`.
    pub(super) reuse_literals: FxHashMap<usize, ReuseLitPlan>,
    /// Lookup from non-final `DefineField` PC to `(object_pc, field_index)`.
    pub(super) reuse_prefix_fields: FxHashMap<usize, (usize, usize)>,
    /// Lookup from final `DefineField` PC to `object_pc` of an active `ReuseLitPlan`.
    pub(super) reuse_final_fields: FxHashMap<usize, usize>,
    /// Stack PCs of `Instruction::Return` before which parameter 0 (`r1`) must be `DropReg`ped.
    pub(super) drop_param0_before_return: FxHashSet<usize>,
    /// Stack PCs of `Instruction::GetArg(0)` whose result escapes and needs `EscapeReg r1`.
    pub(super) escape_param0_at_get_arg: FxHashSet<usize>,
    /// Stack PCs of `Instruction::GetLocal(l)` where tracked local `l` escapes (`EscapeReg`).
    pub(super) escape_local_at_get: FxHashSet<usize>,
    /// Map from `Instruction::Call` stack PC to `PerceusCallSite`.
    pub(super) perceus_calls: FxHashMap<usize, PerceusCallSite>,
    /// Locals whose `GetLocal` pushes a `MaybeUnique` register until escaped or moved.
    pub(super) tracked_locals: FxHashSet<u16>,
}

/// Scans `pc` for an `N`-field plain data literal (`2 <= N <= max_fields`) with no
/// labels, spreads, computed keys, prototypes, or methods inside it.
fn scan_plain_reuse_literal(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
    max_fields: usize,
) -> Option<(Vec<usize>, Vec<u32>)> {
    let base = analysis.depth[pc]?;
    let code = function.code();
    let constants = function.constants();
    let mut field_pcs = Vec::with_capacity(max_fields);
    let mut keys = Vec::with_capacity(max_fields);

    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if analysis.label[next] {
            return None;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            if keys.contains(&name) || keys.len() >= max_fields {
                return None;
            }
            let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive()
            else {
                return None;
            };
            if super::is_tagged_int_atom(s) {
                return None;
            }
            field_pcs.push(next);
            keys.push(name);
            continue;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(
                insn,
                Instruction::DefineFieldComputed
                    | Instruction::DefineMethod { .. }
                    | Instruction::DefineMethodComputed { .. }
                    | Instruction::SetProto
                    | Instruction::CopyDataProperties
                    | Instruction::CopyDataPropertiesExcluded { .. }
            ) {
                return None;
            }
            break;
        }
    }

    if field_pcs.len() < 2 || field_pcs.len() > max_fields {
        return None;
    }
    Some((field_pcs, keys))
}

/// Scans a plain literal starting at `pc` (`Instruction::Object`), returning
/// its `(field_define_pc, key_const)` pairs (2..=16 distinct string keys).
fn scan_plain_literal_fields(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
) -> Option<Vec<(usize, u32)>> {
    let base = analysis.depth[pc]?;
    let code = function.code();
    let constants = function.constants();
    let mut fields = Vec::new();
    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if analysis.label[next] {
            return None;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            fields.push((next, name));
            if fields.len() > 16 {
                return None;
            }
            continue;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(
                insn,
                Instruction::DefineFieldComputed
                    | Instruction::DefineMethod { .. }
                    | Instruction::DefineMethodComputed { .. }
                    | Instruction::SetProto
                    | Instruction::CopyDataProperties
                    | Instruction::CopyDataPropertiesExcluded { .. }
            ) {
                return None;
            }
            break;
        }
    }
    if fields.len() < 2 {
        return None;
    }
    let mut seen = Vec::with_capacity(fields.len());
    for &(_, name) in &fields {
        let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive() else {
            return None;
        };
        if super::is_tagged_int_atom(s) || seen.contains(&name) {
            return None;
        }
        seen.push(name);
    }
    Some(fields)
}

/// Scan any plain literal (`>= 2` distinct named fields) ending at `last_pc`, matching `Lowerer::plain_literal`.
fn scan_any_plain_literal_end(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
) -> Option<usize> {
    Some(scan_plain_literal_fields(function, analysis, pc)?.last()?.0)
}

/// Finds the start PC of an expression whose result sits at `target_depth`
/// after `end_pc` (walking backwards while `depth > target_depth` and crossing
/// no labels).
fn find_expr_start(analysis: &Analysis, end_pc: usize, target_depth: u32) -> Option<usize> {
    for pc in (0..=end_pc).rev() {
        let d = analysis.depth[pc]?;
        if d == target_depth {
            return Some(pc);
        }
        if d < target_depth || analysis.label[pc] {
            return None;
        }
    }
    None
}

/// Finds the instruction `use_pc > get_pc` that pops the stack value pushed at
/// `get_pc` (depth `base`), requiring no labels along `(get_pc + 1)..=use_pc`.
fn find_stack_consumer(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
) -> Option<(usize, u32)> {
    let base = analysis.depth[get_pc]?;
    for (next, insn) in code.iter().enumerate().skip(get_pc + 1) {
        if analysis.label[next] {
            return None;
        }
        let depth = analysis.depth[next]?;
        if depth <= base {
            return None;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            return Some((next, depth - base));
        }
    }
    None
}

fn is_string_const(function: &UnlinkedFunction, index: u32) -> bool {
    matches!(
        function
            .constants()
            .get(index as usize)
            .and_then(|c| c.as_primitive()),
        Some(PrimitiveValue::String(_))
    )
}

fn is_plain_concat_push(function: &UnlinkedFunction, insn: &Instruction) -> bool {
    match *insn {
        Instruction::PushI32(_) => true,
        Instruction::PushConst(index) => function
            .constants()
            .get(index as usize)
            .is_some_and(|c| c.as_primitive().is_some()),
        _ => false,
    }
}

fn is_simple_push(insn: &Instruction) -> bool {
    matches!(
        *insn,
        Instruction::PushI32(_)
            | Instruction::PushConst(_)
            | Instruction::Undefined
            | Instruction::Null
            | Instruction::PushTrue
            | Instruction::PushFalse
            | Instruction::GetLocal(_)
            | Instruction::GetLocalCheck(_)
            | Instruction::GetArg(_)
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_function(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    captured_arguments: &[bool],
    window_locals: u32,
    temp_base: u32,
    no_spilled_temps: bool,
    coalesced_slot_of: &[u16],
    perceus_children: &[bool],
    known_perceus_names: &FxHashSet<crate::engine::value::JsString>,
) -> PerceusPlan {
    let mut plan = PerceusPlan::default();
    let metadata = function.metadata();
    let code = function.code();

    // Bail out on eval, generator/async, derived constructor, mega-units, or `arguments`/`rest`.
    if liveness.is_empty()
        || metadata.eval_kind != EvalKind::None
        || metadata.function_kind != FunctionKind::Normal
        || metadata.constructor_kind == ConstructorKind::Derived
        || code
            .iter()
            .any(|i| matches!(i, Instruction::Arguments(_) | Instruction::Rest(_)))
    {
        return plan;
    }

    let fusible =
        |pc: usize| pc < code.len() && analysis.depth[pc].is_some() && !analysis.label[pc];

    // ---- 1. Check if this function qualifies as `PERCEUS_UNIQUE` reusing Param 0 ----
    let is_script_or_module =
        metadata.is_module || function.func_name().is_none() && metadata.argument_count == 0;
    if !is_script_or_module
        && metadata.argument_count >= 1
        && !captured_arguments.first().copied().unwrap_or(true)
    {
        try_plan_perceus_unique_param0(function, analysis, liveness, &mut plan);
    }

    // ---- 1b. Check if this function qualifies as `PERCEUS_CTOR` (`this` never escapes) ----
    if !plan.unit_perceus_unique
        && !is_script_or_module
        && metadata.constructor_kind == ConstructorKind::Base
        && !metadata.class_private_brand
    {
        try_plan_perceus_ctor(function, analysis, &mut plan);
    }

    // Identify locals/closure-vars in this function bound to a `PERCEUS_UNIQUE` child closure
    // (e.g. `function step(s, n) { ... }` or `const step = (s, n) => ...`).
    let mut perceus_callee_locals: FxHashSet<u16> = FxHashSet::default();
    let mut perceus_callee_closures: FxHashSet<u16> = FxHashSet::default();
    let mut child_idx = 0usize;
    let mut child_is_perceus = vec![false; function.constants().len()];
    for (c_idx, constant) in function.constants().iter().enumerate() {
        if constant.as_child().is_some() {
            if perceus_children.get(child_idx).copied().unwrap_or(false) {
                child_is_perceus[c_idx] = true;
            }
            child_idx += 1;
        }
    }
    // Allow direct self-recursion when `plan.unit_perceus_unique` is true!
    if plan.unit_perceus_unique
        && let Some(fn_name) = function.func_name()
    {
        for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
            if let ClosureVariableName::Constant(c) = cv.name
                && matches!(
                    function.constants().get(c as usize).and_then(|v| v.as_primitive()),
                    Some(PrimitiveValue::String(s)) if s == fn_name
                )
            {
                perceus_callee_closures.insert(cv_idx as u16);
            }
        }
    }
    if plan.unit_perceus_unique
        && let Some(fn_local) = metadata.function_name_local
    {
        perceus_callee_locals.insert(fn_local);
    }
    // Also recognize sibling / enclosing `PERCEUS_UNIQUE` functions lowered earlier in this tree.
    if !known_perceus_names.is_empty() {
        for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
            if let ClosureVariableName::Constant(c) = cv.name
                && let Some(PrimitiveValue::String(s)) = function
                    .constants()
                    .get(c as usize)
                    .and_then(|v| v.as_primitive())
                && known_perceus_names.contains(s)
            {
                perceus_callee_closures.insert(cv_idx as u16);
            }
        }
    }

    let local_count = usize::from(metadata.local_count);
    let mut local_writes = vec![0u32; local_count];
    let mut var_writes = vec![0u32; usize::from(metadata.closure_count)];
    for insn in code {
        match *insn {
            Instruction::PutLocal(x)
            | Instruction::InitializeLocal(x)
            | Instruction::SetLocal(x)
            | Instruction::PutLocalCheck(x)
            | Instruction::SetLocalCheck(x) => {
                if let Some(c) = local_writes.get_mut(usize::from(x)) {
                    *c += 1;
                }
            }
            Instruction::PutVar(x)
            | Instruction::PutVarInit(x)
            | Instruction::PutVarRef(x)
            | Instruction::InitializeVarRef(x)
            | Instruction::SetVarRef(x)
            | Instruction::PutVarRefCheck(x)
            | Instruction::InitializeModuleImportCollision(x)
            | Instruction::InitializeDerivedVarRef(x)
            | Instruction::DeleteVar(x)
            | Instruction::GlobalReference(x) => {
                if let Some(c) = var_writes.get_mut(usize::from(x)) {
                    *c += 1;
                }
            }
            _ => {}
        }
    }

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if let Instruction::FClosure(c_idx) = *insn
            && child_is_perceus
                .get(c_idx as usize)
                .copied()
                .unwrap_or(false)
        {
            // Skip optional `SetName` right after `FClosure`.
            let next = if fusible(pc + 1) && matches!(code[pc + 1], Instruction::SetName(_)) {
                pc + 2
            } else {
                pc + 1
            };
            if fusible(next) {
                match code[next] {
                    Instruction::PutLocal(l) | Instruction::InitializeLocal(l) => {
                        if local_writes.get(usize::from(l)).copied() == Some(1) {
                            perceus_callee_locals.insert(l);
                        }
                    }
                    Instruction::PutVar(cv)
                    | Instruction::PutVarInit(cv)
                    | Instruction::PutVarRef(cv)
                    | Instruction::InitializeVarRef(cv) => {
                        if var_writes.get(usize::from(cv)).copied() == Some(1) {
                            perceus_callee_closures.insert(cv);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // ---- 2. Plan uncaptured window locals: Candidate A (DropReg) & Candidate C (Loop/Call Reuse) ----
    // Precompute producer store sites (`store_pc -> producer`) ONCE per function:
    //  - plain object literals (`obj_for_put`, plus nested child literals `child_obj_for_field`),
    //  - `new Class(...)` (`new_for_put`),
    //  - array literals `[...]` (`array_for_put`),
    //  - string concatenations (`concat_for_put`).
    let mut obj_for_put: FxHashMap<usize, usize> = FxHashMap::default();
    let mut child_obj_for_field: FxHashMap<usize, usize> = FxHashMap::default();
    let mut new_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut array_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut concat_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut candidate_locals: Vec<u16> = Vec::new();
    let mut seen_cand: FxHashSet<u16> = FxHashSet::default();

    let consuming_target = |store_pc: usize| -> Option<u16> {
        if !fusible(store_pc) {
            return None;
        }
        match code[store_pc] {
            Instruction::PutLocal(l)
            | Instruction::InitializeLocal(l)
            | Instruction::PutLocalCheck(l) => Some(l),
            Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                if fusible(store_pc + 1) && matches!(code[store_pc + 1], Instruction::Drop) =>
            {
                Some(l)
            }
            _ => None,
        }
    };

    let mut add_cand = |l: u16| {
        if usize::from(l) < local_count && seen_cand.insert(l) {
            candidate_locals.push(l);
        }
    };

    let mut skip_add_until = 0usize;
    for (pc, insn) in code.iter().enumerate() {
        let Some(depth) = analysis.depth[pc] else {
            continue;
        };
        match *insn {
            Instruction::Object if !plan.reuse_literals.contains_key(&pc) => {
                if let Some(last_pc) = scan_any_plain_literal_end(function, analysis, pc)
                    && fusible(last_pc + 1)
                {
                    let next_pc = last_pc + 1;
                    if matches!(code[next_pc], Instruction::DefineField(_)) {
                        child_obj_for_field.insert(next_pc, pc);
                    } else if let Some(l) = consuming_target(next_pc) {
                        obj_for_put.insert(next_pc, pc);
                        add_cand(l);
                    }
                }
            }
            Instruction::Construct(argc) if no_spilled_temps && argc <= 16 => {
                let store_pc = pc + 1;
                if let Some(l) = consuming_target(store_pc)
                    && let Some(base) = depth.checked_sub(2 + u32::from(argc))
                    && let Some(start_pc) = find_expr_start(analysis, pc, base)
                {
                    new_for_put.insert(store_pc, (pc, start_pc));
                    add_cand(l);
                }
            }
            Instruction::ArrayFrom(count) if no_spilled_temps && count <= 32 => {
                let store_pc = pc + 1;
                if let Some(l) = consuming_target(store_pc)
                    && let Some(base) = depth.checked_sub(u32::from(count))
                    && let Some(start_pc) = find_expr_start(analysis, pc, base)
                {
                    array_for_put.insert(store_pc, (pc, start_pc));
                    add_cand(l);
                }
            }
            Instruction::Add if no_spilled_temps && pc >= skip_add_until && fusible(pc) => {
                // Match `concat_chain`'s exact string-constant entry condition so
                // `Lowerer::concat_chain(pc)` produces the same `extra`.
                let right_is_str = pc >= 1
                    && matches!(code[pc - 1], Instruction::PushConst(c) if is_string_const(function, c));
                let left_is_str = pc >= 2
                    && fusible(pc - 1)
                    && is_simple_push(&code[pc - 1])
                    && matches!(code[pc - 2], Instruction::PushConst(c) if is_string_const(function, c));
                if right_is_str || left_is_str {
                    let room = (255usize.saturating_sub(temp_base as usize))
                        .saturating_sub(depth as usize);
                    let mut extra = 0usize;
                    let mut at = pc + 1;
                    while extra < room.min(MAX_CONCAT_OPERANDS - 2)
                        && fusible(at)
                        && fusible(at + 1)
                        && is_plain_concat_push(function, &code[at])
                        && matches!(code[at + 1], Instruction::Add)
                    {
                        extra += 1;
                        at += 2;
                    }
                    let last_add = pc + 2 * extra;
                    skip_add_until = last_add + 1;
                    let store_pc = last_add + 1;
                    if let Some(l) = consuming_target(store_pc)
                        && let Some(base) = depth.checked_sub(2)
                        && let Some(start_pc) = find_expr_start(analysis, pc, base)
                    {
                        concat_for_put.insert(store_pc, (pc, start_pc));
                        add_cand(l);
                    }
                }
            }
            _ => {}
        }
    }

    if candidate_locals.is_empty() {
        return plan;
    }

    // Count how many authored locals map to each physical slot: only track locals
    // that own an unshared physical slot so `DropReg` / `MoveUnique` cannot collide
    // with another local sharing the slot on a join path.
    let mut slot_share_count = vec![0u16; local_count + 1];
    for &s in coalesced_slot_of {
        if (s as usize) < slot_share_count.len() {
            slot_share_count[s as usize] += 1;
        }
    }

    let producers = LocalProducers {
        obj_for_put: &obj_for_put,
        child_obj_for_field: &child_obj_for_field,
        new_for_put: &new_for_put,
        array_for_put: &array_for_put,
        concat_for_put: &concat_for_put,
    };

    for local in candidate_locals {
        let local_idx = usize::from(local);
        if captured_locals.get(local_idx).copied().unwrap_or(true) {
            continue;
        }
        let Some(&phys_slot) = coalesced_slot_of.get(local_idx) else {
            continue;
        };
        if u32::from(phys_slot) >= window_locals || slot_share_count[phys_slot as usize] != 1 {
            continue;
        }
        // Never track a local that is live across any enclosing `catch` handler.
        let any_catch_live = (0..code.len())
            .any(|pc| analysis.depth[pc].is_some() && liveness.is_local_catch_live(pc, local));
        if any_catch_live {
            continue;
        }

        // First try Candidate A: tracked eager-drop local (plain object literal /
        // nested literal / `new Class(...)` / array literal / string concat).
        if try_plan_eager_drop_local(function, analysis, liveness, local, &producers, &mut plan) {
            continue;
        }

        // Next try Candidate C: state local initialized by 2-field plain literal and
        // updated by 2-field `ReuseObjectLit` and/or `CallPerceus` to a known `PERCEUS_UNIQUE` fn!
        try_plan_state_reuse_local(
            function,
            analysis,
            liveness,
            local,
            &obj_for_put,
            &perceus_callee_locals,
            &perceus_callee_closures,
            &mut plan,
        );
    }

    plan
}

struct LocalProducers<'a> {
    obj_for_put: &'a FxHashMap<usize, usize>,
    child_obj_for_field: &'a FxHashMap<usize, usize>,
    new_for_put: &'a FxHashMap<usize, (usize, usize)>,
    array_for_put: &'a FxHashMap<usize, (usize, usize)>,
    concat_for_put: &'a FxHashMap<usize, (usize, usize)>,
}

/// Checks whether a base constructor's `this` (`r0`) never escapes and is only
/// consumed by `GetField`, `PutField`, `GetArrayEl`, `PutArrayEl`, or `Return`.
fn try_plan_perceus_ctor(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    plan: &mut PerceusPlan,
) -> bool {
    if !analysis.catches.is_empty() {
        return false;
    }
    let code = function.code();
    let mut saw_this_write = false;
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        match *insn {
            Instruction::Gosub(_)
            | Instruction::InitialYield
            | Instruction::Yield
            | Instruction::YieldStar
            | Instruction::AsyncYieldStar
            | Instruction::Await
            | Instruction::InitDerivedConstructor => return false,
            Instruction::PushThis => {
                let Some((use_pc, rel)) = find_stack_consumer(code, analysis, pc) else {
                    return false;
                };
                match (&code[use_pc], rel) {
                    (Instruction::PutField(_), 2) => saw_this_write = true,
                    (Instruction::GetField(_), 1)
                    | (Instruction::GetArrayEl, 2)
                    | (Instruction::PutArrayEl, 3)
                    | (Instruction::CallClassInstanceInitializer, 2)
                    | (Instruction::Return, 1) => {}
                    _ => return false,
                }
            }
            _ => {}
        }
    }
    if !saw_this_write {
        return false;
    }
    plan.unit_perceus_ctor = true;
    true
}

fn try_plan_perceus_unique_param0(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    // Parameter 0 must never be reassigned (`PutArg(0)`/`SetArg(0)`) or catch-live.
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if liveness.is_arg_catch_live(pc, 0) {
            return false;
        }
        if matches!(insn, Instruction::PutArg(0) | Instruction::SetArg(0)) {
            return false;
        }
    }

    // Find all 2-field plain literals immediately followed by `Return` where param 0 is dead after!
    let metadata = function.metadata();
    // TypeScript `interface` annotations (`s: Particle` / `: Particle`) unlock
    // multi-field `ReuseObjectLit` (`2..=8` fields); untyped JS stays at 2 fields.
    let ts_max_fields = metadata
        .ts_param_hints
        .first()
        .copied()
        .into_iter()
        .chain([metadata.ts_return_hint])
        .filter_map(|hint| match hint {
            TsTypeHint::Interface { field_count } => Some(usize::from(field_count)),
            _ => None,
        })
        .max()
        .unwrap_or(2)
        .clamp(2, 8);

    let mut reuse_lits = Vec::new();
    let mut lit_ranges = Vec::new();
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Object)
            && let Some((field_pcs, keys)) =
                scan_plain_reuse_literal(function, analysis, pc, ts_max_fields)
            && let Some(&last_f) = field_pcs.last()
            && fusible(last_f + 1)
            && matches!(code[last_f + 1], Instruction::Return)
            && !liveness.is_arg_live_out(last_f, 0)
            && liveness.is_arg_live_out(pc, 0)
        {
            // If `field_pcs.len() == ts_max_fields` matches an explicit TS interface, require exact match when > 2.
            reuse_lits.push((
                pc,
                ReuseLitPlan {
                    field_pcs,
                    keys,
                    candidate: ReuseCandidate::Param0,
                },
            ));
            lit_ranges.push(pc..=last_f);
        }
    }

    if reuse_lits.is_empty() {
        return false;
    }

    // Verify every `GetArg(0)` in `code` is either:
    //  (a) immediately followed (`fusible`) by `GetField(_)` (in-place borrow!),
    //  (b) immediately followed (`fusible`) by `Return` (`return s;`), or
    //  (c) not inside a `lit_ranges` expression and dead-after (`!live_out`), where
    //      we can safely emit `EscapeReg r1` at `GetArg(0)` before it escapes!
    let mut escape_gets = FxHashSet::default();
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::GetArg(0)) {
            let next_ok = fusible(pc + 1)
                && matches!(code[pc + 1], Instruction::GetField(_) | Instruction::Return);
            if !next_ok {
                let in_reuse_lit = lit_ranges.iter().any(|r| r.contains(&pc));
                if in_reuse_lit {
                    return false;
                }
                escape_gets.insert(pc);
            }
        }
        // Reject if param 0 is mutated or any Gosub/Yield/Await/NewTarget exists.
        if matches!(
            insn,
            Instruction::PutArg(0)
                | Instruction::SetArg(0)
                | Instruction::PushNewTarget
                | Instruction::Gosub(_)
                | Instruction::InitialYield
                | Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
        ) {
            return false;
        }
    }

    // For any `Return` / `Undefined; Return` NOT preceded by `GetArg(0)` or `ReuseObjectLit`,
    // emit `DropReg r1` before `Return` so an unreturned unique `s` is reclaimed immediately!
    let mut drop_returns = FxHashSet::default();
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Return) {
            let from_get_arg0 =
                pc > 0 && fusible(pc) && matches!(code[pc - 1], Instruction::GetArg(0));
            let from_reuse = reuse_lits
                .iter()
                .any(|(_, rp)| rp.field_pcs.last().is_some_and(|&f| f + 1 == pc));
            if !from_get_arg0 && !from_reuse {
                drop_returns.insert(pc);
            }
        }
    }

    plan.unit_perceus_unique = true;
    plan.escape_param0_at_get_arg = escape_gets;
    plan.drop_param0_before_return = drop_returns;
    for (obj_pc, rp) in reuse_lits {
        let last_idx = rp.field_pcs.len() - 1;
        for (i, &f_pc) in rp.field_pcs[..last_idx].iter().enumerate() {
            plan.reuse_prefix_fields.insert(f_pc, (obj_pc, i));
        }
        plan.reuse_final_fields
            .insert(rp.field_pcs[last_idx], obj_pc);
        plan.reuse_literals.insert(obj_pc, rp);
    }
    true
}

fn try_plan_eager_drop_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    local: u16,
    producers: &LocalProducers<'_>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    let mut write_obj_pcs = Vec::new();
    let mut write_new_pcs = Vec::new();
    let mut write_array_pcs = Vec::new();
    let mut write_concat_pcs = Vec::new();
    let mut write_put_pcs = Vec::new();

    struct ReadUse {
        drop_pc: Option<usize>,
        chained_drop_pc: Option<usize>,
    }
    let mut reads = Vec::new();

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        use Instruction as I;
        let is_consuming_put = matches!(
            *insn,
            I::PutLocal(l) | I::InitializeLocal(l) | I::PutLocalCheck(l) if l == local
        );
        let is_set_drop = matches!(
            *insn,
            I::SetLocal(l) | I::SetLocalCheck(l)
                if l == local && fusible(pc + 1) && matches!(code[pc + 1], I::Drop)
        );
        if is_consuming_put || is_set_drop {
            let end_check = if is_set_drop { pc + 1 } else { pc };
            let start_pc = if let Some(&obj_pc) = producers.obj_for_put.get(&pc) {
                write_obj_pcs.push(obj_pc);
                obj_pc
            } else if let Some(&(new_pc, start)) = producers.new_for_put.get(&pc) {
                write_new_pcs.push(new_pc);
                start
            } else if let Some(&(arr_pc, start)) = producers.array_for_put.get(&pc) {
                write_array_pcs.push(arr_pc);
                start
            } else if let Some(&(add_pc, start)) = producers.concat_for_put.get(&pc) {
                write_concat_pcs.push(add_pc);
                start
            } else {
                return false;
            };
            if (start_pc..=end_check).any(|k| liveness.is_local_catch_live(k, local))
                || (start_pc..pc).any(|k| insn_touches_local(&code[k], local))
            {
                return false;
            }
            write_put_pcs.push(pc);
            continue;
        }
        match *insn {
            I::SetLocal(l)
            | I::SetLocalCheck(l)
            | I::CloseLocal(l)
            | I::InitializeDerivedLocal(l)
            | I::InitializePrivateName(l)
            | I::InitializePrivateMethod(l)
            | I::InitializePrivateAccessor(l)
            | I::ReturnDerived(l)
                if l == local =>
            {
                return false;
            }
            I::GetLocal(l) | I::GetLocalCheck(l) if l == local => {
                let Some((use_pc, rel)) = find_stack_consumer(code, analysis, pc) else {
                    return false;
                };
                let read_use = match (&code[use_pc], rel) {
                    (I::GetField(_), 1) => {
                        let chained = (fusible(use_pc + 1)
                            && matches!(code[use_pc + 1], I::GetField(_)))
                        .then_some(use_pc + 1);
                        ReadUse {
                            drop_pc: Some(use_pc),
                            chained_drop_pc: chained,
                        }
                    }
                    (I::GetArrayEl, 2)
                    | (I::PutField(_), 2)
                    | (I::PutArrayEl, 3)
                    | (I::TypeOf, 1)
                    | (I::Not, 1)
                    | (I::StrictEq, 1 | 2)
                    | (I::StrictNeq, 1 | 2) => ReadUse {
                        drop_pc: Some(use_pc),
                        chained_drop_pc: None,
                    },
                    (I::Insert3, 3)
                        if fusible(use_pc + 1)
                            && matches!(code[use_pc + 1], I::PutArrayEl)
                            && fusible(use_pc + 2)
                            && matches!(code[use_pc + 2], I::Drop) =>
                    {
                        ReadUse {
                            drop_pc: Some(use_pc + 1),
                            chained_drop_pc: None,
                        }
                    }
                    (I::IsUndefinedOrNull, 1) => {
                        let fused_jump =
                            fusible(use_pc + 1) && matches!(code[use_pc + 1], I::IfTrue(_));
                        ReadUse {
                            drop_pc: (!fused_jump).then_some(use_pc),
                            chained_drop_pc: None,
                        }
                    }
                    (I::IfTrue(_) | I::IfFalse(_), 1) => ReadUse {
                        drop_pc: None,
                        chained_drop_pc: None,
                    },
                    _ => return false,
                };
                reads.push(read_use);
            }
            _ => {}
        }
    }

    if write_put_pcs.is_empty() || reads.is_empty() {
        return false;
    }

    // Check whether all writes are plain object literals with direct nested
    // plain-literal children, and every read is a 2-step `local.a.b` chain so
    // `UniqueParent` + `Borrowed` validates cleanly.
    let mut owned_children: Vec<(usize, usize)> = Vec::new();
    let only_plain_objs = !write_obj_pcs.is_empty()
        && write_new_pcs.is_empty()
        && write_array_pcs.is_empty()
        && write_concat_pcs.is_empty();
    if only_plain_objs && reads.iter().all(|r| r.chained_drop_pc.is_some()) {
        for &obj_pc in &write_obj_pcs {
            if let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc) {
                for (field_pc, _) in fields {
                    if let Some(&child_obj_pc) = producers.child_obj_for_field.get(&field_pc)
                        && !plan.tracked_object_pcs.contains(&child_obj_pc)
                        && !plan.reuse_literals.contains_key(&child_obj_pc)
                    {
                        owned_children.push((field_pc, child_obj_pc));
                    }
                }
            }
        }
    }
    let use_chained = !owned_children.is_empty();

    let mut drops = Vec::new();
    let mut seen_drops: FxHashSet<usize> = FxHashSet::default();
    for r in &reads {
        let drop_pc = if use_chained {
            r.chained_drop_pc
        } else {
            r.drop_pc
        };
        if let Some(d_pc) = drop_pc
            && !liveness.is_local_live_out(d_pc, local)
            && seen_drops.insert(d_pc)
        {
            if plan.drop_after_use.contains_key(&d_pc) {
                return false;
            }
            drops.push(d_pc);
        }
    }
    if drops.is_empty() {
        return false;
    }

    // If any branch sits between a write and its drop, emit `DropReg` before
    // overwriting `local` so skipped branches don't leak across loop iterations.
    let mut conditional_puts = Vec::new();
    for &put_pc in &write_put_pcs {
        let next_drop = drops.iter().copied().filter(|&d| d > put_pc).min();
        let has_branch = match next_drop {
            Some(d) => ((put_pc + 1)..d).any(|k| {
                matches!(
                    code[k],
                    Instruction::IfTrue(_) | Instruction::IfFalse(_) | Instruction::Goto(_)
                )
            }),
            None => true,
        };
        if has_branch {
            conditional_puts.push(put_pc);
        }
    }

    for obj_pc in write_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
    }
    for (field_pc, child_obj_pc) in owned_children {
        plan.tracked_object_pcs.insert(child_obj_pc);
        plan.owned_child_init_pcs.insert(field_pc);
    }
    for new_pc in write_new_pcs {
        plan.tracked_new_pcs.insert(new_pc);
    }
    for arr_pc in write_array_pcs {
        plan.tracked_array_pcs.insert(arr_pc);
    }
    for add_pc in write_concat_pcs {
        plan.tracked_concat_pcs.insert(add_pc);
    }
    for d_pc in drops {
        plan.drop_after_use.insert(d_pc, local);
    }
    for put_pc in conditional_puts {
        plan.drop_before_put.insert(put_pc);
    }
    plan.tracked_locals.insert(local);
    true
}

#[allow(clippy::too_many_arguments)]
fn try_plan_state_reuse_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    local: u16,
    obj_for_put: &FxHashMap<usize, usize>,
    perceus_callee_locals: &FxHashSet<u16>,
    perceus_callee_closures: &FxHashSet<u16>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    let mut init_obj_pcs = Vec::new();
    let mut self_reuse_lits = Vec::new();
    let mut perceus_calls = Vec::new();
    let mut consumed_get_pcs = FxHashSet::default();

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        let is_consuming_write = matches!(
            *insn,
            Instruction::PutLocal(l)
                | Instruction::InitializeLocal(l)
                | Instruction::PutLocalCheck(l)
                if l == local
        ) || matches!(
            *insn,
            Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                if l == local && fusible(pc + 1) && matches!(code[pc + 1], Instruction::Drop)
        );
        if is_consuming_write {
            // Case 1: Preceded by a plain literal `{ ... }` ending at `pc - 1` (`fusible(pc)`).
            let mut matched = false;
            if pc > 0
                && fusible(pc)
                && let Some(&cand_obj) = obj_for_put.get(&pc)
                && !plan.reuse_literals.contains_key(&cand_obj)
            {
                let catch_safe = !(cand_obj..=pc).any(|k| liveness.is_local_catch_live(k, local));
                let reads_local = ((cand_obj + 1)..pc).any(|k| {
                    matches!(
                        code[k],
                        Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local
                    )
                });
                if let Some((field_pcs, keys)) =
                    scan_plain_reuse_literal(function, analysis, cand_obj, 2)
                    && field_pcs.last() == Some(&(pc - 1))
                    && catch_safe
                {
                    if reads_local {
                        self_reuse_lits.push((
                            cand_obj,
                            ReuseLitPlan {
                                field_pcs,
                                keys,
                                candidate: ReuseCandidate::Local(local),
                            },
                        ));
                        matched = true;
                    } else if !liveness.is_local_live_in(cand_obj, local) {
                        init_obj_pcs.push(cand_obj);
                        matched = true;
                    }
                } else if catch_safe && !reads_local && !liveness.is_local_live_in(cand_obj, local)
                {
                    init_obj_pcs.push(cand_obj);
                    matched = true;
                }
            }

            // Case 2: Preceded by `Call(argc)` (`argc >= 1`) to a known `PERCEUS_UNIQUE` callee.
            if !matched
                && pc >= 3
                && fusible(pc)
                && let Instruction::Call(argc) = code[pc - 1]
                && (1..=4).contains(&argc)
            {
                let call_pc = pc - 1;
                if let Some(get_s_pc) = find_perceus_call_arg0(
                    code,
                    analysis,
                    call_pc,
                    argc,
                    local,
                    perceus_callee_locals,
                    perceus_callee_closures,
                ) && !(get_s_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
                    && !((get_s_pc + 1)..pc).any(|k| insn_touches_local(&code[k], local))
                {
                    consumed_get_pcs.insert(get_s_pc);
                    perceus_calls.push((call_pc, PerceusCallSite { arg0_local: local }));
                    matched = true;
                }
            }

            if !matched {
                return false;
            }
        } else if matches!(
            *insn,
            Instruction::SetLocal(l)
                | Instruction::SetLocalCheck(l)
                | Instruction::CloseLocal(l)
                | Instruction::InitializeDerivedLocal(l)
                | Instruction::InitializePrivateName(l)
                | Instruction::InitializePrivateMethod(l)
                | Instruction::InitializePrivateAccessor(l)
                | Instruction::ReturnDerived(l)
                if l == local
        ) {
            return false;
        }
    }

    if init_obj_pcs.is_empty() || (self_reuse_lits.is_empty() && perceus_calls.is_empty()) {
        return false;
    }

    let mut escape_gets = Vec::new();
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(*insn, Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local) {
            if consumed_get_pcs.contains(&pc) {
                continue;
            }
            if fusible(pc + 1) && matches!(code[pc + 1], Instruction::GetField(_)) {
                continue;
            }
            if !liveness.is_local_live_out(pc, local) {
                escape_gets.push(pc);
            } else {
                return false;
            }
        }
    }

    for obj_pc in init_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
    }
    for (obj_pc, rp) in self_reuse_lits {
        let last_idx = rp.field_pcs.len() - 1;
        for (i, &f_pc) in rp.field_pcs[..last_idx].iter().enumerate() {
            plan.reuse_prefix_fields.insert(f_pc, (obj_pc, i));
        }
        plan.reuse_final_fields
            .insert(rp.field_pcs[last_idx], obj_pc);
        plan.reuse_literals.insert(obj_pc, rp);
    }
    for (call_pc, site) in perceus_calls {
        plan.perceus_calls.insert(call_pc, site);
    }
    for esc_pc in escape_gets {
        plan.escape_local_at_get.insert(esc_pc);
    }
    plan.tracked_locals.insert(local);
    true
}

/// Matches `<load callee>; GetLocal(local); <argc-1 simple args>; Call(argc)` at `call_pc`.
fn find_perceus_call_arg0(
    code: &[Instruction],
    analysis: &Analysis,
    call_pc: usize,
    argc: u16,
    local: u16,
    perceus_callee_locals: &FxHashSet<u16>,
    perceus_callee_closures: &FxHashSet<u16>,
) -> Option<usize> {
    let call_depth = analysis.depth[call_pc]?;
    let arg0_depth = call_depth.checked_sub(u32::from(argc))?;
    let callee_depth = arg0_depth.checked_sub(1)?;

    let mut arg0_pc = None;
    for pc in (0..call_pc).rev() {
        if analysis.label[pc + 1] {
            return None;
        }
        let d = analysis.depth[pc]?;
        if d == arg0_depth && arg0_pc.is_none() {
            match code[pc] {
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local => {
                    arg0_pc = Some(pc);
                }
                _ => return None,
            }
        }
        if d == callee_depth {
            let known_callee = match code[pc] {
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    perceus_callee_locals.contains(&l)
                }
                Instruction::GetVar(cv)
                | Instruction::GetVarUndef(cv)
                | Instruction::GetVarRef(cv)
                | Instruction::GetVarRefCheck(cv) => perceus_callee_closures.contains(&cv),
                _ => false,
            };
            return known_callee.then_some(arg0_pc?);
        }
    }
    None
}

fn insn_touches_local(insn: &Instruction, local: u16) -> bool {
    matches!(
        *insn,
        Instruction::GetLocal(l)
            | Instruction::GetLocalCheck(l)
            | Instruction::PutLocal(l)
            | Instruction::InitializeLocal(l)
            | Instruction::PutLocalCheck(l)
            | Instruction::SetLocal(l)
            | Instruction::SetLocalCheck(l)
            | Instruction::SetLocalUninitialized(l)
            | Instruction::CloseLocal(l)
            | Instruction::InitializeDerivedLocal(l)
            | Instruction::ReturnDerived(l)
            if l == local
    )
}
