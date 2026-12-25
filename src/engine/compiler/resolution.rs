//! Resolve lexical names, declaration hoists, scope lifecycles, and closure
//! captures directly on Register HIR ([`HirTree`] / [`HirFunction`]).

mod reuse;

pub(in crate::engine::compiler) use reuse::ResolvedRefCache;
#[cfg(test)]
pub(crate) use reuse::stats as reuse_stats;

use reuse::{
    CompactBindingKind, ResolvedIdentTarget, ReuseBuilder, can_cache_ident_access,
    is_parameter_scope, materialize_ident_op, target_valid_for_function,
};

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BlockId, ClosureKey, ClosureSource, ClosureVariable, ClosureVariableKind, ClosureVariableName,
    FunctionId, FunctionKind, HirConstant, HirFunction, HirInsn, HirOp, HirRegionKind,
    HirTerminator, HirTree, IdentAccess, LocalInfo, RegionId, SummaryRef, VReg, VRegRange,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::{
    BindingKind, BindingStorage, IrBinding, IrHoistedFunction, ResolvedBinding,
    binding_kind_from_closure_flags, binding_kinds_compatible,
};
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::{NameId, NameTable};
use crate::engine::compiler::pseudo_binding::{
    PseudoBinding, find_or_create_own_pseudo_binding, install_pseudo_binding_prologues,
    install_pseudo_binding_prologues_single,
};
use crate::engine::value::{JsString, PrimitiveValue as Value};

use super::{MAX_BYTECODE_STACK, MAX_LOCAL_VARIABLES, module, private_reference};

/// Post-order DFS over the function tree (children before parents).
fn function_resolution_order(tree: &HirTree) -> Result<Vec<FunctionId>, Error> {
    if tree.functions.is_empty() {
        return Err(Error::internal("compiler produced no root function"));
    }
    let mut first = vec![0_usize; tree.functions.len() + 1];
    for function_id in 1..tree.functions.len() {
        let parent = tree
            .func(function_id)
            .parent
            .ok_or_else(|| Error::internal("non-root function has no parent"))?
            .function;
        if parent >= function_id {
            return Err(Error::internal(
                "function parent must precede its child in the arena",
            ));
        }
        first[parent + 1] += 1;
    }
    for index in 1..first.len() {
        first[index] += first[index - 1];
    }
    let mut children = vec![0_usize; tree.functions.len().saturating_sub(1)];
    let mut next = first.clone();
    for function_id in 1..tree.functions.len() {
        let parent = tree.func(function_id).parent.map_or(0, |p| p.function);
        children[next[parent]] = function_id;
        next[parent] += 1;
    }
    if tree.func(0).parent.is_some() {
        return Err(Error::internal("root function unexpectedly has a parent"));
    }

    let mut order = Vec::with_capacity(tree.functions.len());
    let mut stack = vec![(0_usize, false)];
    while let Some((function_id, visited)) = stack.pop() {
        if visited {
            order.push(function_id);
            continue;
        }
        stack.push((function_id, true));
        for &child in children[first[function_id]..first[function_id + 1]]
            .iter()
            .rev()
        {
            stack.push((child, false));
        }
    }
    if order.len() != tree.functions.len() {
        return Err(Error::internal("function arena is not one rooted tree"));
    }
    Ok(order)
}

/// Cross-function summary resolution on a Pass-1 outline [`HirTree`].
///
/// Seeds global & module declarations, resolves module exports, and runs
/// child-first capture / pseudo-binding / private-name resolution purely over
/// each function's compact `summary_refs` while retaining zero `HirBlock`s or
/// `HirInsn`s. Clears `summary_refs` immediately after each function finishes.
pub(super) fn resolve_outline_tree(tree: &mut HirTree) -> Result<(), Error> {
    seed_global_declarations(tree)?;
    seed_module_bindings(tree)?;
    module::resolve_module_exports(tree)?;

    let order = function_resolution_order(tree)?;
    let mut has_eval_chain = vec![false; tree.functions.len()];
    for (id, slot) in tree.functions.iter().enumerate() {
        if let Some(func) = slot.as_deref() {
            let parent_eval = func.parent.is_some_and(|p| has_eval_chain[p.function]);
            has_eval_chain[id] = func.has_direct_eval || parent_eval;
        }
    }

    #[cfg(test)]
    {
        if reuse::stats::is_active() {
            let mut sum_bytes: u64 = 0;
            for slot in &tree.functions {
                if let Some(func) = slot.as_deref()
                    && let Some(outline) = func.outline.as_deref()
                {
                    sum_bytes += (outline.summary_refs.len() * size_of::<SummaryRef>()) as u64;
                }
            }
            reuse::stats::update(|s| {
                s.total_summary_ref_bytes += sum_bytes;
                if sum_bytes > s.peak_summary_ref_bytes {
                    s.peak_summary_ref_bytes = sum_bytes;
                }
            });
        }
    }

    let mut builder = ReuseBuilder::new();
    for function_id in order {
        builder.reset();
        let (refs, has_param_scope) = {
            let func = tree.func_mut(function_id);
            let has_param_scope = func.parameter_scope.is_some();
            let outline = func
                .outline
                .as_deref_mut()
                .ok_or_else(|| Error::internal("outline resolution missing FunctionOutline"))?;
            (std::mem::take(&mut outline.summary_refs), has_param_scope)
        };
        let func_has_eval = has_eval_chain[function_id];
        for item in refs {
            match item {
                SummaryRef::Ident {
                    scope,
                    name,
                    span,
                    access,
                } => {
                    #[cfg(test)]
                    reuse::stats::update(|s| s.pass1_ident_total += 1);
                    let cacheable = can_cache_ident_access(access)
                        && (!has_param_scope
                            || !is_parameter_scope(&tree.func(function_id).scopes, scope));
                    if cacheable
                        && let Some(target) = builder.lookup(scope, name)
                        && materialize_ident_op(target, access, VReg::NONE, func_has_eval).is_some()
                    {
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass1_ident_reused += 1);
                        continue;
                    }
                    #[cfg(test)]
                    reuse::stats::update(|s| s.pass1_ident_full += 1);
                    let (_, target) = resolve_identifier_with_target(
                        tree,
                        function_id,
                        scope,
                        name,
                        span,
                        access,
                        VReg::NONE,
                        VReg::NONE,
                    )?;
                    if cacheable && let Some(target) = target {
                        builder.insert(scope, name, target);
                    }
                }
                SummaryRef::ImportMeta => {
                    #[cfg(test)]
                    reuse::stats::update(|s| s.pass1_import_meta_total += 1);
                    if builder.import_meta_slot().is_some() {
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass1_import_meta_reused += 1);
                        continue;
                    }
                    let op = resolve_import_meta(tree, function_id)?;
                    if let HirOp::GetCapture { slot, check: true } = op {
                        builder.set_import_meta_slot(slot);
                    }
                }
                SummaryRef::Private {
                    scope,
                    name,
                    access,
                } => {
                    #[cfg(test)]
                    reuse::stats::update(|s| s.pass1_private_total += 1);
                    let _ = private_reference::resolve_private_field_operation(
                        tree,
                        function_id,
                        scope,
                        name,
                        access,
                        VReg::NONE,
                        VReg::NONE,
                    )?;
                }
            }
        }
        let func = tree.func_mut(function_id);
        let cache = builder.finish(
            func.scopes.len(),
            func.closure_variables.len(),
            func_has_eval,
        );
        #[cfg(test)]
        if reuse::stats::is_active() {
            let bytes = cache.heap_bytes() as u64;
            let active = cache.is_active();
            let hash_mode = cache.is_hash_table();
            reuse::stats::update(|s| {
                s.functions_total += 1;
                if active {
                    s.functions_with_cache += 1;
                }
                if hash_mode {
                    s.functions_hash_mode += 1;
                }
                s.total_cache_bytes += bytes;
            });
        }
        func.resolved_refs = cache;
    }

    for slot in &mut tree.functions {
        if let Some(func) = slot.as_deref_mut() {
            let count = func.constants.len();
            if let Some(outline) = func.outline.as_deref_mut() {
                outline.resolution_constant_count = count;
            }
        }
    }
    Ok(())
}

/// Verify Pass-2 re-parsed module bindings align 1-to-1 with Pass-1's resolved
/// module table before trusting cached `ModuleLocal` / `ImportMeta` slots on
/// the module root. Any index or identity divergence conservatively disables
/// reuse for the module root so Pass 2 falls back to the authoritative full
/// resolver.
pub(super) fn module_bindings_aligned(
    resolved_mod: &module::IrModule,
    parsed_mod: &module::IrModule,
) -> bool {
    resolved_mod.bindings.len() == parsed_mod.bindings.len()
        && resolved_mod
            .bindings
            .iter()
            .zip(&parsed_mod.bindings)
            .all(|(r, p)| {
                r.name == p.name
                    && r.is_import_meta == p.is_import_meta
                    && r.import == p.import
                    && r.declaration.is_some() == p.declaration.is_some()
            })
}

/// Resolve, hoist, expand scopes, fold constant branches, validate QuickJS
/// logical stack depth, and verify ONE materialized [`HirFunction`] at a time
/// using ancestor skeletons in `tree`.
pub(super) fn resolve_single_function_hir(
    tree: &mut HirTree,
    func_id: FunctionId,
    mut hir_fn: Box<HirFunction>,
    parsed_module: Option<&module::IrModule>,
    captured_locals: &[bool],
) -> Result<Box<HirFunction>, Error> {
    #[derive(Clone, Copy)]
    enum UnresolvedSlot {
        Ident {
            block: BlockId,
            insn: usize,
            op_index: u32,
        },
        ImportMeta {
            block: BlockId,
            insn: usize,
        },
        Private {
            block: BlockId,
            insn: usize,
            op_index: u32,
        },
    }

    #[cfg(test)]
    #[derive(Clone, Copy)]
    enum DiffCheck {
        Ident { op_index: u32, cached: HirOp },
        ImportMeta { cached: HirOp },
    }

    // Take the compact Pass-1 cache off the skeleton up front so it is always
    // dropped on completion OR error.
    let cache = tree.functions[func_id]
        .as_deref_mut()
        .map(|skel| std::mem::take(&mut skel.resolved_refs))
        .unwrap_or_default();
    #[cfg(test)]
    if cache.is_active() {
        reuse::stats::update(|s| s.caches_consumed_by_pass2 += 1);
    }

    let module_aligned = if matches!(hir_fn.kind, FunctionKind::Module) {
        match (tree.module.as_ref(), parsed_module) {
            (Some(resolved_mod), Some(parsed_mod)) => {
                module_bindings_aligned(resolved_mod, parsed_mod)
            }
            _ => false,
        }
    } else {
        true
    };
    let cache_valid = module_aligned && cache.matches_function(&hir_fn);
    let has_param_scope = hir_fn.parameter_scope.is_some();
    let mut unresolved = Vec::new();
    #[cfg(test)]
    let mut diff_checks: Vec<DiffCheck> = Vec::new();
    #[cfg(test)]
    let diff_verify = reuse::stats::is_diff_verify();

    {
        let cold_idents = &hir_fn.cold.unresolved_idents;
        let scopes = &hir_fn.scopes;
        let param_len = hir_fn.parameters.len();
        let local_len = hir_fn.locals.len();
        let closure_vars = &hir_fn.closure_variables;
        let hir_kind = hir_fn.kind;
        for (bi, block) in hir_fn.blocks.iter_mut().enumerate() {
            let bb = BlockId(bi as u32);
            for (ii, insn) in block.ops.iter_mut().enumerate() {
                match insn.op {
                    HirOp::UnresolvedIdent(op_index) => {
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass2_ident_total += 1);
                        let entry = cold_idents[op_index as usize];
                        let is_param = has_param_scope && is_parameter_scope(scopes, entry.scope);
                        if cache_valid && !is_param && can_cache_ident_access(entry.access) {
                            if let Some(target) = cache.lookup_ident(entry.scope, entry.name)
                                && target_valid_for_function(
                                    target,
                                    param_len,
                                    local_len,
                                    closure_vars,
                                )
                                && let Some(op) = materialize_ident_op(
                                    target,
                                    entry.access,
                                    entry.val,
                                    cache.has_direct_eval_chain(),
                                )
                            {
                                #[cfg(test)]
                                {
                                    reuse::stats::record_hit_source(target);
                                    if diff_verify {
                                        diff_checks.push(DiffCheck::Ident {
                                            op_index,
                                            cached: op,
                                        });
                                    }
                                }
                                insn.op = op;
                                continue;
                            }
                            #[cfg(test)]
                            reuse::stats::record_fallback_reason(
                                cache_valid,
                                module_aligned,
                                is_param,
                                entry.access,
                                cache.lookup_ident(entry.scope, entry.name),
                                cache.has_direct_eval_chain(),
                            );
                        } else {
                            #[cfg(test)]
                            reuse::stats::record_fallback_reason(
                                cache_valid,
                                module_aligned,
                                is_param,
                                entry.access,
                                None,
                                cache.has_direct_eval_chain(),
                            );
                        }
                        unresolved.push(UnresolvedSlot::Ident {
                            block: bb,
                            insn: ii,
                            op_index,
                        });
                    }
                    HirOp::ImportMeta { .. } => {
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass2_import_meta_total += 1);
                        if cache_valid
                            && let Some(op) =
                                cache.resolve_import_meta_checked(hir_kind, closure_vars)
                        {
                            #[cfg(test)]
                            {
                                reuse::stats::update(|s| s.pass2_import_meta_reused += 1);
                                if diff_verify {
                                    diff_checks.push(DiffCheck::ImportMeta { cached: op });
                                }
                            }
                            insn.op = op;
                            continue;
                        }
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass2_import_meta_fallback += 1);
                        unresolved.push(UnresolvedSlot::ImportMeta {
                            block: bb,
                            insn: ii,
                        });
                    }
                    HirOp::UnresolvedPrivate(op_index) => {
                        #[cfg(test)]
                        reuse::stats::update(|s| s.pass2_private_total += 1);
                        unresolved.push(UnresolvedSlot::Private {
                            block: bb,
                            insn: ii,
                            op_index,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    // Release the compact Pass-1 cache immediately before fallback/hoists/scope expansion.
    drop(cache);

    #[cfg(test)]
    let need_tree_swap = !unresolved.is_empty() || !diff_checks.is_empty();
    #[cfg(not(test))]
    let need_tree_swap = !unresolved.is_empty();

    if need_tree_swap {
        let saved_skeleton = tree.functions[func_id].replace(hir_fn);
        let resolve_res: Result<(), Error> = (|| {
            #[cfg(test)]
            for check in diff_checks {
                match check {
                    DiffCheck::Ident { op_index, cached } => {
                        let entry = tree.func(func_id).cold.unresolved_idents[op_index as usize];
                        let span = tree.func(func_id).cold.span(entry.span);
                        let full_op = resolve_identifier(
                            tree,
                            func_id,
                            entry.scope,
                            entry.name,
                            span,
                            entry.access,
                            entry.val,
                            entry.env,
                        )?;
                        reuse::stats::update(|s| {
                            s.diff_checked += 1;
                            if full_op != cached {
                                s.diff_mismatches += 1;
                            }
                        });
                        if full_op != cached {
                            return Err(Error::internal(format!(
                                "resolution reuse mismatch for {:?} (access {:?}): cached {:?} != full {:?}",
                                tree.names.name(entry.name),
                                entry.access,
                                cached,
                                full_op
                            )));
                        }
                    }
                    DiffCheck::ImportMeta { cached } => {
                        let full_op = resolve_import_meta(tree, func_id)?;
                        reuse::stats::update(|s| {
                            s.diff_import_meta_checked += 1;
                            if full_op != cached {
                                s.diff_import_meta_mismatches += 1;
                            }
                        });
                        if full_op != cached {
                            return Err(Error::internal(format!(
                                "import.meta reuse mismatch: cached {:?} != full {:?}",
                                cached, full_op
                            )));
                        }
                    }
                }
            }
            for slot in unresolved {
                match slot {
                    UnresolvedSlot::Ident {
                        block,
                        insn,
                        op_index,
                    } => {
                        let entry = tree.func(func_id).cold.unresolved_idents[op_index as usize];
                        let span = tree.func(func_id).cold.span(entry.span);
                        let op = resolve_identifier(
                            tree,
                            func_id,
                            entry.scope,
                            entry.name,
                            span,
                            entry.access,
                            entry.val,
                            entry.env,
                        )?;
                        tree.func_mut(func_id).blocks[block.index()].ops[insn].op = op;
                    }
                    UnresolvedSlot::ImportMeta { block, insn } => {
                        let op = resolve_import_meta(tree, func_id)?;
                        tree.func_mut(func_id).blocks[block.index()].ops[insn].op = op;
                    }
                    UnresolvedSlot::Private {
                        block,
                        insn,
                        op_index,
                    } => {
                        let entry = tree.func(func_id).cold.unresolved_privates[op_index as usize];
                        let op = private_reference::resolve_private_field_operation(
                            tree,
                            func_id,
                            entry.scope,
                            entry.name,
                            entry.access,
                            entry.obj,
                            entry.val,
                        )?;
                        tree.func_mut(func_id).blocks[block.index()].ops[insn].op = op;
                    }
                }
            }
            Ok(())
        })();

        hir_fn = match saved_skeleton {
            Some(skel) => tree.functions[func_id]
                .replace(skel)
                .expect("materialized HIR present"),
            None => tree.functions[func_id]
                .take()
                .expect("materialized HIR present"),
        };
        resolve_res?;
    }

    if func_id == 0 {
        install_global_function_hoists_single(&mut hir_fn)?;
    }
    install_function_body_hoists_single(&mut hir_fn)?;
    install_pseudo_binding_prologues_single(&mut hir_fn)?;
    if func_id == 0
        && let (Some(resolved_mod), Some(parsed_mod)) = (tree.module.as_ref(), parsed_module)
    {
        install_module_declaration_hoists_single(&mut hir_fn, resolved_mod, parsed_mod)?;
    }
    expand_scopes_and_build_local_info_single(&mut hir_fn, captured_locals)?;
    fold_constant_branches(&mut hir_fn);
    validate_compat_stack_limit(&mut hir_fn)?;
    hir_fn.sync_live_counts();
    #[cfg(test)]
    if let Err(err) = crate::engine::compiler::hir::verify::verify_function(&hir_fn) {
        return Err(Error::internal(format!("HIR verification failed: {err}")));
    }
    hir_fn.release_post_resolution_tables();
    Ok(hir_fn)
}

/// Complete post-parse resolution on [`HirTree`]:
/// 1. Seed global & module declarations and resolve module exports.
/// 2. Resolve identifiers, `import.meta`, and private fields child-first in
///    exact parse encounter order (matching `resolve_outline_tree` so capture
///    slot ordering and error priority stay identical to the streaming path).
/// 3. Install global/function-body/pseudo-binding/module hoists.
/// 4. Compute captured locals, build `LocalInfo`, and expand `EnterScope`,
///    `PrepareCatchScope`, and `LeaveScope` markers.
/// 5. Fold constant branches, sync live counts, and release cold resolution
///    side tables. When `validate_stack` is true (test-only `compile_*_hir`),
///    also validate the QuickJS compatibility stack bound and verify HIR here;
///    in production single-pass lowering, `lower_tree_node` performs stack
///    validation child-first right after `with`/eval checks so error ordering
///    matches `lower_streaming_node`.
#[cfg(test)]
pub(super) fn resolve_hir_tree(tree: &mut HirTree) -> Result<(), Error> {
    resolve_hir_tree_inner(tree, true)
}

/// Resolve a full single-pass script [`HirTree`] prior to child-first lowering
/// (`lower_full_tree_into`), leaving `validate_compat_stack_limit` to
/// `lower_tree_node` so `with` and stack-overflow error priority matches
/// streaming compilation.
pub(super) fn resolve_hir_tree_for_lowering(tree: &mut HirTree) -> Result<(), Error> {
    resolve_hir_tree_inner(tree, false)
}

fn resolve_hir_tree_inner(tree: &mut HirTree, validate_stack: bool) -> Result<(), Error> {
    seed_global_declarations(tree)?;
    seed_module_bindings(tree)?;
    module::resolve_module_exports(tree)?;

    #[derive(Clone, Copy)]
    enum UnresolvedKind {
        Ident(u32),
        ImportMeta,
        Private(u32),
        /// Tentative LHS private read popped from `blocks` by
        /// `take_tail_member_reference` (e.g. `o.#a = o.#b`), still recorded
        /// in `cold.unresolved_privates` at its original parse-encounter span.
        OrphanPrivate(u32),
    }

    #[derive(Clone, Copy)]
    struct UnresolvedSlot {
        /// Exact parse-encounter sort key: `(span_id, kind_tag, op_index)`.
        /// `HirColdOps::add_span` assigns monotonically non-decreasing `SpanId`s
        /// in parse order, and `op_index` strictly orders same-span ops.
        order_key: (u32, u8, u32),
        block: BlockId,
        insn: usize,
        kind: UnresolvedKind,
    }

    let order = function_resolution_order(tree)?;
    let mut has_eval_chain = vec![false; tree.functions.len()];
    for (id, slot) in tree.functions.iter().enumerate() {
        if let Some(func) = slot.as_deref() {
            let parent_eval = func.parent.is_some_and(|p| has_eval_chain[p.function]);
            has_eval_chain[id] = func.has_direct_eval || parent_eval;
        }
    }

    let mut unresolved = Vec::new();
    let mut builder = ReuseBuilder::new();
    for function_id in order {
        unresolved.clear();
        builder.reset();
        let (has_param_scope, needs_sort) = {
            let function = tree.func(function_id);
            let mut prev_key = (0_u32, 0_u8, 0_u32);
            let mut needs_sort = false;
            let cold = &function.cold;
            let num_privates = cold.unresolved_privates.len();
            let mut seen_privates_count = 0_usize;
            for (bi, block) in function.blocks.iter().enumerate() {
                let bb = BlockId(bi as u32);
                for (ii, insn) in block.ops.iter().enumerate() {
                    let slot = match insn.op {
                        HirOp::UnresolvedIdent(op_index) => {
                            let span_id = cold.unresolved_idents[op_index as usize].span.0;
                            UnresolvedSlot {
                                order_key: (span_id, 0, op_index),
                                block: bb,
                                insn: ii,
                                kind: UnresolvedKind::Ident(op_index),
                            }
                        }
                        HirOp::ImportMeta { span, .. } => UnresolvedSlot {
                            order_key: (span.0, 1, ii as u32),
                            block: bb,
                            insn: ii,
                            kind: UnresolvedKind::ImportMeta,
                        },
                        HirOp::UnresolvedPrivate(op_index) => {
                            seen_privates_count += 1;
                            let span_id = cold.unresolved_privates[op_index as usize].span.0;
                            UnresolvedSlot {
                                order_key: (span_id, 2, op_index),
                                block: bb,
                                insn: ii,
                                kind: UnresolvedKind::Private(op_index),
                            }
                        }
                        _ => continue,
                    };
                    if slot.order_key < prev_key {
                        needs_sort = true;
                    }
                    prev_key = slot.order_key;
                    unresolved.push(slot);
                }
            }
            if seen_privates_count < num_privates {
                let mut seen = vec![false; num_privates];
                for slot in &unresolved {
                    if let UnresolvedKind::Private(op_index) = slot.kind {
                        seen[op_index as usize] = true;
                    }
                }
                for (idx, is_seen) in seen.into_iter().enumerate() {
                    if !is_seen {
                        let op_index = idx as u32;
                        let span_id = cold.unresolved_privates[idx].span.0;
                        let slot = UnresolvedSlot {
                            order_key: (span_id, 2, op_index),
                            block: BlockId(0),
                            insn: 0,
                            kind: UnresolvedKind::OrphanPrivate(op_index),
                        };
                        if slot.order_key < prev_key {
                            needs_sort = true;
                        }
                        prev_key = slot.order_key;
                        unresolved.push(slot);
                    }
                }
            }
            (function.parameter_scope.is_some(), needs_sort)
        };

        if needs_sort {
            unresolved.sort_unstable_by_key(|slot| slot.order_key);
        }

        let func_has_eval = has_eval_chain[function_id];
        for slot in unresolved.drain(..) {
            match slot.kind {
                UnresolvedKind::Ident(op_index) => {
                    let entry = tree.func(function_id).cold.unresolved_idents[op_index as usize];
                    let cacheable = can_cache_ident_access(entry.access)
                        && (!has_param_scope
                            || !is_parameter_scope(&tree.func(function_id).scopes, entry.scope));
                    if cacheable
                        && let Some(target) = builder.lookup(entry.scope, entry.name)
                        && let Some(op) =
                            materialize_ident_op(target, entry.access, entry.val, func_has_eval)
                    {
                        tree.func_mut(function_id).blocks[slot.block.index()].ops[slot.insn].op =
                            op;
                        continue;
                    }
                    let span = tree.func(function_id).cold.span(entry.span);
                    let (op, target) = resolve_identifier_with_target(
                        tree,
                        function_id,
                        entry.scope,
                        entry.name,
                        span,
                        entry.access,
                        entry.val,
                        entry.env,
                    )?;
                    if cacheable && let Some(target) = target {
                        builder.insert(entry.scope, entry.name, target);
                    }
                    tree.func_mut(function_id).blocks[slot.block.index()].ops[slot.insn].op = op;
                }
                UnresolvedKind::ImportMeta => {
                    let op = if let Some(slot_idx) = builder.import_meta_slot() {
                        HirOp::GetCapture {
                            slot: slot_idx,
                            check: true,
                        }
                    } else {
                        let op = resolve_import_meta(tree, function_id)?;
                        if let HirOp::GetCapture {
                            slot: slot_idx,
                            check: true,
                        } = op
                        {
                            builder.set_import_meta_slot(slot_idx);
                        }
                        op
                    };
                    tree.func_mut(function_id).blocks[slot.block.index()].ops[slot.insn].op = op;
                }
                UnresolvedKind::Private(op_index) => {
                    let entry = tree.func(function_id).cold.unresolved_privates[op_index as usize];
                    let op = private_reference::resolve_private_field_operation(
                        tree,
                        function_id,
                        entry.scope,
                        entry.name,
                        entry.access,
                        entry.obj,
                        entry.val,
                    )?;
                    tree.func_mut(function_id).blocks[slot.block.index()].ops[slot.insn].op = op;
                }
                UnresolvedKind::OrphanPrivate(op_index) => {
                    let entry = tree.func(function_id).cold.unresolved_privates[op_index as usize];
                    private_reference::resolve_private_field_reference_only(
                        tree,
                        function_id,
                        entry.scope,
                        entry.name,
                    )?;
                }
            }
        }
    }

    install_global_function_hoists(tree)?;
    install_function_body_hoists(tree)?;
    install_pseudo_binding_prologues(tree)?;
    #[cfg(test)]
    install_module_declaration_hoists(tree)?;
    #[cfg(not(test))]
    debug_assert!(
        tree.module.is_none(),
        "single-pass Full resolution is reserved for scripts"
    );
    expand_scopes_and_build_local_info(tree)?;

    for slot in &mut tree.functions {
        let Some(function) = slot.as_deref_mut() else {
            continue;
        };
        fold_constant_branches(function);
        if validate_stack {
            validate_compat_stack_limit(function)?;
        }
        function.sync_live_counts();
        #[cfg(test)]
        if validate_stack
            && let Err(err) = crate::engine::compiler::hir::verify::verify_function(function)
        {
            return Err(Error::internal(format!("HIR verification failed: {err}")));
        }
        function.release_post_resolution_tables();
    }

    Ok(())
}

/// QuickJS adds every Program declaration to the root GLOBAL_DECL list in
/// source order before child-first identifier resolution.
fn seed_global_declarations(tree: &mut HirTree) -> Result<(), Error> {
    let declarations = tree
        .func(0)
        .global_declarations
        .iter()
        .map(|d| {
            (
                d.name,
                d.is_lexical,
                d.is_const,
                d.function_constant.is_some(),
            )
        })
        .collect::<Vec<_>>();

    for (declaration_index, (name, is_lexical, is_const, is_function)) in
        declarations.into_iter().enumerate()
    {
        let js_name = tree.names.js_string(name)?;
        let name_index = ensure_string_constant(tree.func_mut(0), js_name)?;
        let closure_index = push_closure_variable(
            tree.func_mut(0),
            ClosureVariable {
                source: ClosureSource::GlobalDeclaration,
                name: ClosureVariableName::Constant(name_index),
                is_lexical,
                is_const,
                kind: if is_function {
                    ClosureVariableKind::GlobalFunction
                } else {
                    ClosureVariableKind::Normal
                },
            },
        )?;
        tree.func_mut(0).global_declarations[declaration_index].closure_index = Some(closure_index);
    }
    Ok(())
}

/// Convert the parser's typed module bindings into root VarRef descriptors.
fn seed_module_bindings(tree: &mut HirTree) -> Result<(), Error> {
    let Some(module) = tree.module.as_ref() else {
        return Ok(());
    };
    let bindings = module
        .bindings
        .iter()
        .map(|b| (b.name, b.declaration, b.import, b.is_import_meta))
        .collect::<Vec<_>>();
    for (binding_index, (name, declaration, import, is_import_meta)) in
        bindings.into_iter().enumerate()
    {
        let js_name = tree.names.js_string(name)?;
        let name_index = ensure_string_constant(tree.func_mut(0), js_name)?;
        let (source, is_lexical, is_const, kind) = if is_import_meta {
            if declaration.is_some() || import.is_some() {
                return Err(Error::internal(
                    "import.meta binding acquired a declaration or import",
                ));
            }
            (
                ClosureSource::ModuleImportMeta,
                true,
                true,
                ClosureVariableKind::Normal,
            )
        } else {
            match import {
                Some(module::ModuleImportKind::Named) => (
                    if declaration.is_some() {
                        ClosureSource::ModuleImportCollision
                    } else {
                        ClosureSource::ModuleImport
                    },
                    true,
                    true,
                    ClosureVariableKind::ModuleImportView,
                ),
                Some(module::ModuleImportKind::Namespace) => (
                    if declaration.is_some() {
                        ClosureSource::ModuleImportCollision
                    } else {
                        ClosureSource::ModuleDeclaration
                    },
                    true,
                    true,
                    ClosureVariableKind::Normal,
                ),
                None => match declaration.ok_or_else(|| {
                    Error::internal("module binding has neither an import nor a declaration")
                })? {
                    module::ModuleDeclarationOrigin::Var
                    | module::ModuleDeclarationOrigin::Function { .. } => (
                        ClosureSource::ModuleDeclaration,
                        false,
                        false,
                        ClosureVariableKind::Normal,
                    ),
                    module::ModuleDeclarationOrigin::Lexical { is_const } => (
                        ClosureSource::ModuleDeclaration,
                        true,
                        is_const,
                        ClosureVariableKind::Normal,
                    ),
                },
            }
        };
        let closure_index = push_closure_variable(
            tree.func_mut(0),
            ClosureVariable {
                source,
                name: ClosureVariableName::Constant(name_index),
                is_lexical,
                is_const,
                kind,
            },
        )?;
        tree.module
            .as_mut()
            .and_then(|m| m.bindings.get_mut(binding_index))
            .ok_or_else(|| Error::internal("module binding moved while seeding"))?
            .closure_index = Some(closure_index);
    }
    Ok(())
}

/// Prepend hoisted Program function declarations to the root entry block.
fn install_global_function_hoists(tree: &mut HirTree) -> Result<(), Error> {
    install_global_function_hoists_single(tree.func_mut(0))
}

fn install_global_function_hoists_single(root: &mut HirFunction) -> Result<(), Error> {
    let declarations = root
        .global_declarations
        .iter()
        .filter_map(|d| d.function_constant.map(|c| (d.name, c)))
        .collect::<Vec<_>>();
    if declarations.is_empty() {
        return Ok(());
    }

    let mut prefix = Vec::with_capacity(declarations.len().saturating_mul(2));
    for (name, constant) in declarations {
        let target = root
            .first_global_declaration(name)
            .and_then(|d| d.closure_index)
            .ok_or_else(|| Error::internal("global function hoist target was not seeded"))?;
        let val = root.fresh_vreg();
        prefix.push(HirInsn::new(val, None, HirOp::MakeClosure(constant)));
        prefix.push(HirInsn::new(
            VReg::NONE,
            None,
            HirOp::PutGlobal {
                slot: target,
                val,
                define: true,
            },
        ));
    }
    root.blocks[BlockId::ENTRY.index()].ops.splice(0..0, prefix);
    Ok(())
}

/// Dual-entry module guard: link-time passes truthy `this` to initialize var
/// and function cells and return `undefined`; evaluation passes `undefined` and
/// jumps straight to authored module code.
#[cfg(test)]
fn install_module_declaration_hoists(tree: &mut HirTree) -> Result<(), Error> {
    let Some(module) = tree.module.take() else {
        return Ok(());
    };
    let res = install_module_declaration_hoists_single(tree.func_mut(0), &module, &module);
    tree.module = Some(module);
    res
}

fn install_module_declaration_hoists_single(
    root: &mut HirFunction,
    resolved_module: &module::IrModule,
    parsed_module: &module::IrModule,
) -> Result<(), Error> {
    let mut initializers = Vec::new();
    for binding_id in &parsed_module.declaration_order {
        let parsed_binding = parsed_module.binding(*binding_id)?;
        let resolved_binding = resolved_module.binding(*binding_id)?;
        if parsed_binding.name != resolved_binding.name
            || parsed_binding.is_import_meta != resolved_binding.is_import_meta
            || parsed_binding.import != resolved_binding.import
        {
            return Err(Error::internal(
                "module declaration binding misaligned between Pass 1 and Pass 2",
            ));
        }
        let declaration = parsed_binding.declaration.ok_or_else(|| {
            Error::internal("module declaration order referenced an import-only binding")
        })?;
        let value = match declaration {
            module::ModuleDeclarationOrigin::Var if parsed_binding.import.is_none() => Some(None),
            module::ModuleDeclarationOrigin::Function {
                constant,
                inferred_name,
                ..
            } => Some(Some((constant, inferred_name))),
            module::ModuleDeclarationOrigin::Var
            | module::ModuleDeclarationOrigin::Lexical { .. } => None,
        };
        if let Some(value) = value {
            let slot = resolved_binding
                .closure_index
                .ok_or_else(|| Error::internal("module initializer closure was not seeded"))?;
            initializers.push((slot, value));
        }
    }

    let entry_region = root.blocks[BlockId::ENTRY.index()].region;
    let body_bb = root.alloc_block(entry_region);
    let link_bb = root.alloc_block(RegionId::NONE);

    // Move the original entry block body to `body_bb`.
    let old_ops = std::mem::take(&mut root.blocks[BlockId::ENTRY.index()].ops);
    let old_term = std::mem::replace(
        &mut root.blocks[BlockId::ENTRY.index()].term,
        HirTerminator::Unreachable,
    );
    let old_term_site = root.blocks[BlockId::ENTRY.index()].term_site;
    let old_peak = root.blocks[BlockId::ENTRY.index()].compat_stack_peak;
    root.blocks[BlockId::ENTRY.index()].term_site = HirInsn::NO_SITE;
    root.blocks[BlockId::ENTRY.index()].compat_stack_peak = 0;

    let body = &mut root.blocks[body_bb.index()];
    body.ops = old_ops;
    body.term = old_term;
    body.term_site = old_term_site;
    body.compat_stack_peak = old_peak;

    // Redirect any existing edge targeting ENTRY (defensive) to `body_bb`.
    for bi in 1..root.blocks.len() {
        root.blocks[bi].term.for_each_succ_mut(|t| {
            if *t == BlockId::ENTRY {
                *t = body_bb;
            }
        });
    }

    // Build `link_bb`.
    let mut link_ops = Vec::with_capacity(initializers.len().saturating_mul(3) + 1);
    for (slot, initializer) in initializers {
        let val = root.fresh_vreg();
        match initializer {
            None => link_ops.push(HirInsn::new(val, None, HirOp::Undefined)),
            Some((constant, inferred_name)) => {
                link_ops.push(HirInsn::new(val, None, HirOp::MakeClosure(constant)));
                if let Some(name) = inferred_name {
                    link_ops.push(HirInsn::new(
                        VReg::NONE,
                        None,
                        HirOp::SetName { func: val, name },
                    ));
                }
            }
        }
        link_ops.push(HirInsn::new(
            VReg::NONE,
            None,
            HirOp::InitCapture { slot, val },
        ));
    }
    let undef = root.fresh_vreg();
    link_ops.push(HirInsn::new(undef, None, HirOp::Undefined));
    root.blocks[link_bb.index()].ops = link_ops;
    root.blocks[link_bb.index()].term = HirTerminator::Return(undef);

    // Build new `ENTRY` block dispatching on `this`.
    let this_v = root.fresh_vreg();
    root.blocks[BlockId::ENTRY.index()].region = RegionId::NONE;
    root.blocks[BlockId::ENTRY.index()]
        .ops
        .push(HirInsn::new(this_v, None, HirOp::This));
    root.blocks[BlockId::ENTRY.index()].term = HirTerminator::Branch {
        cond: this_v,
        then_block: link_bb,
        then_args: VRegRange::EMPTY,
        else_block: body_bb,
        else_args: VRegRange::EMPTY,
    };
    Ok(())
}

/// Install `arguments`, simple `...rest`, and hoisted body function
/// declarations for non-script/non-module functions.
fn install_function_body_hoists(tree: &mut HirTree) -> Result<(), Error> {
    for function_id in 0..tree.functions.len() {
        install_function_body_hoists_single(tree.func_mut(function_id))?;
    }
    Ok(())
}

fn install_function_body_hoists_single(function: &mut HirFunction) -> Result<(), Error> {
    let kind = function.kind;
    if matches!(kind, FunctionKind::Script | FunctionKind::Module) {
        return Ok(());
    }
    let hoists = ordered_hoisted_functions(function)?;
    let arguments_local = function.arguments_local;
    let has_parameter_environment = function.parameter_scope.is_some();
    let has_pattern_parameters = function.pattern_parameter_initialization;
    let class_constructor = function.class_constructor;
    let derived_class_constructor = function.derived_class_constructor;
    let simple_rest = function
        .rest_parameter
        .filter(|_| !has_parameter_environment && !has_pattern_parameters);
    let guarded_rest = simple_rest.filter(|_| class_constructor);

    let mut prefix = Vec::new();
    if let Some(local) = arguments_local {
        let mapped = !function.strict && function.has_simple_parameter_list;
        let v = function.fresh_vreg();
        prefix.push(HirInsn::new(v, None, HirOp::Arguments { mapped }));
        prefix.push(HirInsn::new(
            VReg::NONE,
            None,
            HirOp::PutLocal {
                local,
                val: v,
                check: false,
            },
        ));
    }
    if let Some(rest) = simple_rest.filter(|_| !class_constructor) {
        let v = function.fresh_vreg();
        prefix.push(HirInsn::new(v, None, HirOp::Rest(rest)));
        prefix.push(HirInsn::new(
            VReg::NONE,
            None,
            HirOp::PutArg { arg: rest, val: v },
        ));
    }

    if !hoists.is_empty() {
        let mut body_hoists = Vec::with_capacity(hoists.len().saturating_mul(2));
        for hoist in hoists {
            let (storage, kind) = {
                let binding = &function.bindings[hoist.binding.0];
                (binding.storage, binding.kind)
            };
            let val = function.fresh_vreg();
            body_hoists.push(HirInsn::new(val, None, HirOp::MakeClosure(hoist.constant)));
            let write = match (storage, kind) {
                (BindingStorage::Argument(arg), _) => HirOp::PutArg { arg, val },
                (
                    BindingStorage::Local(_),
                    BindingKind::PrivateField { .. }
                    | BindingKind::PrivateMethod { .. }
                    | BindingKind::PrivateGetter { .. }
                    | BindingKind::PrivateSetter { .. }
                    | BindingKind::PrivateGetterSetter { .. },
                ) => {
                    return Err(Error::internal(
                        "private binding reached function hoist lowering",
                    ));
                }
                (BindingStorage::Local(local), BindingKind::Lexical { .. }) => HirOp::PutLocal {
                    local,
                    val,
                    check: true,
                },
                (BindingStorage::Local(local), _) => HirOp::PutLocal {
                    local,
                    val,
                    check: false,
                },
                (BindingStorage::Global | BindingStorage::Module(_), _) => {
                    return Err(Error::internal(
                        "ordinary function hoist targeted non-frame storage",
                    ));
                }
            };
            body_hoists.push(HirInsn::new(VReg::NONE, None, write));
        }
        let body_scope = function.body_scope;
        let (bb_idx, pos) = function
            .blocks
            .iter()
            .enumerate()
            .find_map(|(bi, b)| {
                b.ops
                    .iter()
                    .position(|insn| insn.op == HirOp::EnterScope(body_scope))
                    .map(|p| (bi, p + 1))
            })
            .ok_or_else(|| Error::internal("function body has no scope entry"))?;
        function.blocks[bb_idx].ops.splice(pos..pos, body_hoists);
    }

    if !prefix.is_empty() {
        function.blocks[BlockId::ENTRY.index()]
            .ops
            .splice(0..0, prefix);
    }

    if let Some(rest) = guarded_rest {
        let (bb_idx, guard) = function
            .blocks
            .iter()
            .enumerate()
            .find_map(|(bi, b)| {
                b.ops
                    .iter()
                    .position(|insn| insn.op == HirOp::CheckCtor)
                    .map(|p| (bi, p))
            })
            .ok_or_else(|| Error::internal("class rest constructor lost its call guard"))?;
        // Base constructors emit CheckCtor, This, ActiveFunction, InitFields (4 ops).
        // Derived constructors emit CheckCtor (1 op).
        let after_guard = if derived_class_constructor {
            guard + 1
        } else {
            guard + 4
        };
        let v = function.fresh_vreg();
        let rest_ops = [
            HirInsn::new(v, None, HirOp::Rest(rest)),
            HirInsn::new(VReg::NONE, None, HirOp::PutArg { arg: rest, val: v }),
        ];
        function.blocks[bb_idx]
            .ops
            .splice(after_guard..after_guard, rest_ops);
    }

    function.function_hoists_installed = true;
    Ok(())
}

pub(super) fn ordered_hoisted_functions(
    function: &HirFunction,
) -> Result<Vec<IrHoistedFunction>, Error> {
    let mut hoists = function.hoisted_functions.clone();
    for hoist in &hoists {
        let binding = function
            .bindings
            .get(hoist.binding.0)
            .ok_or_else(|| Error::internal("hoisted function binding is out of bounds"))?;
        if matches!(
            binding.storage,
            BindingStorage::Module(_) | BindingStorage::Global
        ) {
            return Err(Error::internal(
                "ordinary function hoist targeted non-frame storage",
            ));
        }
    }
    hoists.sort_by_key(|hoist| match function.bindings[hoist.binding.0].storage {
        BindingStorage::Argument(index) => (0_u8, index),
        BindingStorage::Local(index) => (1_u8, index),
        BindingStorage::Module(_) | BindingStorage::Global => unreachable!("validated above"),
    });
    Ok(hoists)
}

#[derive(Debug, Default)]
struct ScopeLifecycle {
    tdz_locals: Vec<u16>,
    function_entries: Vec<(u32, u16)>,
    close_locals: Vec<u16>,
}

/// Compute captured locals across the tree, build per-local `LocalInfo`, and
/// expand `EnterScope`, `PrepareCatchScope`, and `LeaveScope` markers in every
/// function.
fn expand_scopes_and_build_local_info(tree: &mut HirTree) -> Result<(), Error> {
    let mut captured_locals = tree
        .functions
        .iter()
        .map(|slot| vec![false; slot.as_deref().map_or(0, |f| f.locals.len())])
        .collect::<Vec<_>>();
    for function_id in 1..tree.functions.len() {
        let function = tree.func(function_id);
        let parent = function
            .parent
            .ok_or_else(|| {
                Error::internal("non-root function has no parent while expanding scopes")
            })?
            .function;
        let parent_captured = captured_locals
            .get_mut(parent)
            .ok_or_else(|| Error::internal("captured-local parent is out of bounds"))?;
        for descriptor in &function.closure_variables {
            let ClosureSource::ParentLocal(index) = descriptor.source else {
                continue;
            };
            let cell = parent_captured.get_mut(usize::from(index)).ok_or_else(|| {
                Error::internal("child closure captures an out-of-bounds parent local")
            })?;
            *cell = true;
        }
    }

    for (function_id, captured) in captured_locals.iter().enumerate() {
        expand_scopes_and_build_local_info_single(tree.func_mut(function_id), captured)?;
    }
    Ok(())
}

fn expand_scopes_and_build_local_info_single(
    function: &mut HirFunction,
    captured: &[bool],
) -> Result<(), Error> {
    // Build compact `LocalInfo` table for the backend.
    let mut local_info = vec![
        LocalInfo {
            name: None,
            is_lexical: false,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::Normal,
        };
        function.locals.len()
    ];
    for binding in &function.bindings {
        let BindingStorage::Local(index) = binding.storage else {
            continue;
        };
        let info = local_info
            .get_mut(usize::from(index))
            .ok_or_else(|| Error::internal("local binding info is out of bounds"))?;
        let storage_scope = function
            .scopes
            .get(binding.storage_scope.index())
            .ok_or_else(|| Error::internal("local binding scope is out of bounds"))?;
        let is_parameter_initializer = storage_scope.is_parameter_initializer
            && storage_scope.kind != crate::engine::compiler::model::scope::ScopeKind::Parameter;
        let (is_lexical, kind) = match binding.kind {
            BindingKind::Lexical { .. } => (true, ClosureVariableKind::Normal),
            BindingKind::Normal | BindingKind::FunctionName { .. } => {
                (false, ClosureVariableKind::Normal)
            }
            BindingKind::PrivateField { .. } => (true, ClosureVariableKind::PrivateField),
            BindingKind::PrivateMethod { .. } => (true, ClosureVariableKind::PrivateMethod),
            BindingKind::PrivateGetter { .. } => (true, ClosureVariableKind::PrivateGetter),
            BindingKind::PrivateSetter { .. } => (true, ClosureVariableKind::PrivateSetter),
            BindingKind::PrivateGetterSetter { .. } => {
                (true, ClosureVariableKind::PrivateGetterSetter)
            }
        };
        *info = LocalInfo {
            name: Some(binding.name),
            is_lexical,
            is_parameter_initializer,
            kind,
        };
    }
    function.local_info = local_info;

    // Build per-scope enter/leave lifecycles.
    let mut scoped_constants = vec![None; function.bindings.len()];
    for scoped in &function.scoped_functions {
        let slot = scoped_constants
            .get_mut(scoped.binding.0)
            .ok_or_else(|| Error::internal("scoped function binding is out of bounds"))?;
        if slot.replace(scoped.constant).is_some() {
            return Err(Error::internal(
                "scoped function binding has more than one child record",
            ));
        }
    }
    let lifecycles = function
        .scopes
        .iter()
        .map(|scope| {
            let mut lc = ScopeLifecycle::default();
            for &binding_id in scope.bindings.iter().rev() {
                let binding = function
                    .bindings
                    .get(binding_id.0)
                    .ok_or_else(|| Error::internal("scope binding is out of bounds"))?;
                let is_lexical = matches!(
                    binding.kind,
                    BindingKind::Lexical { .. }
                        | BindingKind::PrivateField { .. }
                        | BindingKind::PrivateMethod { .. }
                        | BindingKind::PrivateGetter { .. }
                        | BindingKind::PrivateSetter { .. }
                        | BindingKind::PrivateGetterSetter { .. }
                );
                if !is_lexical {
                    continue;
                }
                let BindingStorage::Local(index) = binding.storage else {
                    continue;
                };
                if let Some(constant) = scoped_constants[binding_id.0] {
                    lc.function_entries.push((constant, index));
                } else {
                    lc.tdz_locals.push(index);
                }
                if captured[usize::from(index)] {
                    lc.close_locals.push(index);
                }
            }
            Ok(lc)
        })
        .collect::<Result<Vec<_>, Error>>()?;

    // Expand scope markers in every block.
    for bi in 0..function.blocks.len() {
        let has_marker = function.blocks[bi].ops.iter().any(|insn| {
            matches!(
                insn.op,
                HirOp::EnterScope(_) | HirOp::PrepareCatchScope(_) | HirOp::LeaveScope(_)
            )
        });
        if !has_marker {
            continue;
        }
        let old_ops = std::mem::take(&mut function.blocks[bi].ops);
        let mut new_ops = Vec::with_capacity(old_ops.len());
        for insn in old_ops {
            match insn.op {
                HirOp::EnterScope(scope) => {
                    let lc = lifecycles
                        .get(scope.index())
                        .ok_or_else(|| Error::internal("scope entry is out of bounds"))?;
                    for &local in &lc.tdz_locals {
                        new_ops.push(HirInsn::new(VReg::NONE, None, HirOp::ClearLocal(local)));
                    }
                    for &(constant, local) in &lc.function_entries {
                        let val = function.fresh_vreg();
                        new_ops.push(HirInsn::new(val, None, HirOp::MakeClosure(constant)));
                        new_ops.push(HirInsn::new(
                            VReg::NONE,
                            None,
                            HirOp::InitLocal { local, val },
                        ));
                    }
                }
                HirOp::PrepareCatchScope(scope) => {
                    let lc = lifecycles.get(scope.index()).ok_or_else(|| {
                        Error::internal("catch scope preparation is out of bounds")
                    })?;
                    if !lc.function_entries.is_empty() {
                        return Err(Error::internal(
                            "catch parameter scope contains a function entry",
                        ));
                    }
                    for &local in &lc.tdz_locals {
                        let val = function.fresh_vreg();
                        new_ops.push(HirInsn::new(val, None, HirOp::Undefined));
                        new_ops.push(HirInsn::new(
                            VReg::NONE,
                            None,
                            HirOp::InitLocal { local, val },
                        ));
                    }
                }
                HirOp::LeaveScope(scope) => {
                    let lc = lifecycles
                        .get(scope.index())
                        .ok_or_else(|| Error::internal("scope exit is out of bounds"))?;
                    for &local in &lc.close_locals {
                        new_ops.push(HirInsn::new(VReg::NONE, None, HirOp::CloseLocal(local)));
                    }
                }
                _ => new_ops.push(insn),
            }
        }
        function.blocks[bi].ops = new_ops;
    }
    Ok(())
}

/// QuickJS-compatible local constant branch folding: if a block's `Branch`
/// condition is defined in the same block by a pure constant (`Undefined`,
/// `Null`, `False`, `True`, `ConstInt`), replace the terminator with `Goto`.
fn fold_constant_branches(function: &mut HirFunction) {
    for block in &mut function.blocks {
        let HirTerminator::Branch {
            cond,
            then_block,
            then_args,
            else_block,
            else_args,
        } = block.term
        else {
            continue;
        };
        let truthy = block.ops.iter().rev().find_map(|insn| {
            if insn.dst != cond {
                return None;
            }
            match insn.op {
                HirOp::Undefined | HirOp::Null | HirOp::False => Some(false),
                HirOp::True => Some(true),
                HirOp::ConstInt(n) => Some(n != 0),
                _ => None,
            }
        });
        if let Some(t) = truthy {
            block.term = if t {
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
        }
    }
}

/// Verify QuickJS's reachable logical stack depth bound (`MAX_BYTECODE_STACK`).
pub(in crate::engine::compiler) fn validate_compat_stack_limit(
    function: &mut HirFunction,
) -> Result<(), Error> {
    let mut visited = vec![false; function.blocks.len()];
    let mut worklist = Vec::new();
    if !function.blocks.is_empty() {
        visited[BlockId::ENTRY.index()] = true;
        worklist.push(BlockId::ENTRY);
    }
    let mut max_stack = 0_u32;
    while let Some(bb) = worklist.pop() {
        let block = &function.blocks[bb.index()];
        if block.compat_stack_peak > max_stack {
            max_stack = block.compat_stack_peak;
        }
        // Enclosing catch handlers are reachable if any block inside them is reachable.
        let mut reg = block.region;
        while !reg.is_none() {
            let r = &function.regions[reg.index()];
            if let HirRegionKind::Catch { handler } = r.kind
                && !visited[handler.index()]
            {
                visited[handler.index()] = true;
                worklist.push(handler);
            }
            reg = r.parent;
        }
        block.term.for_each_succ(|target| {
            if !visited[target.index()] {
                visited[target.index()] = true;
                worklist.push(target);
            }
        });
    }
    if usize::try_from(max_stack).unwrap_or(usize::MAX) > MAX_BYTECODE_STACK {
        return Err(Error::new(ErrorKind::JsInternal, "stack overflow"));
    }
    function.max_compat_stack = max_stack as u16;
    Ok(())
}

/// Read back a name the parser prologue interned.
pub(super) fn lookup_interned_name(tree: &HirTree, name: &str) -> Result<NameId, Error> {
    tree.names
        .lookup(name)
        .ok_or_else(|| Error::internal("compiler name was not interned by the parser"))
}

#[allow(clippy::too_many_arguments)]
fn resolve_identifier(
    tree: &mut HirTree,
    function_id: FunctionId,
    use_scope: ScopeId,
    name: NameId,
    span: Span,
    access: IdentAccess,
    val: VReg,
    env: VReg,
) -> Result<HirOp, Error> {
    resolve_identifier_with_target(tree, function_id, use_scope, name, span, access, val, env)
        .map(|(op, _)| op)
}

#[allow(clippy::too_many_arguments)]
fn resolve_identifier_with_target(
    tree: &mut HirTree,
    function_id: FunctionId,
    use_scope: ScopeId,
    name: NameId,
    span: Span,
    access: IdentAccess,
    val: VReg,
    env: VReg,
) -> Result<(HirOp, Option<ResolvedIdentTarget>), Error> {
    if access == IdentAccess::AnnexBPut {
        let binding = find_or_create_own_binding(tree, function_id, use_scope, name, span)?
            .ok_or_else(|| Error::internal("Annex B root binding was not registered"))?;
        if binding.kind != BindingKind::Normal {
            return Err(Error::internal(
                "Annex B root write resolved to a non-ordinary binding",
            ));
        }
        if binding.storage == BindingStorage::Global {
            let slot = capture_global_path(tree, function_id, name)?;
            return Ok((
                HirOp::PutGlobal {
                    slot,
                    val,
                    define: false,
                },
                None,
            ));
        }
        let HirTree {
            functions, names, ..
        } = tree;
        let func = functions[function_id]
            .as_deref_mut()
            .expect("function present");
        let op = binding_op(func, names, binding, IdentAccess::Put, name, val)?;
        return Ok((op, None));
    }

    let pseudo = PseudoBinding::from_name(tree.names.name(name));
    if pseudo.is_some()
        && !matches!(access, IdentAccess::Get | IdentAccess::GetOrUndefined)
        && !(pseudo == Some(PseudoBinding::This) && access == IdentAccess::InitializeDerivedThis)
    {
        return Err(Error::internal(
            "pseudo binding received a non-read operation",
        ));
    }

    let mut owner = function_id;
    let mut scope = use_scope;
    loop {
        let terminal_scope_kind = loop {
            let (scope_kind, parent, exact) = {
                let function = tree.func(owner);
                let current = function
                    .scopes
                    .get(scope.index())
                    .ok_or_else(|| Error::internal("identifier use scope is out of bounds"))?;
                let exact = current
                    .binding_named(name, &function.bindings)
                    .and_then(|binding| function.bindings.get(binding.0))
                    .map(|binding: &IrBinding| ResolvedBinding {
                        storage: binding.storage,
                        kind: binding.kind,
                    });
                (current.kind, current.parent, exact)
            };

            if let Some(binding) = exact {
                return resolved_binding_op(
                    tree,
                    owner,
                    function_id,
                    binding,
                    access,
                    name,
                    val,
                    env,
                    pseudo.is_some(),
                );
            }

            let Some(parent) = parent else {
                break scope_kind;
            };
            scope = parent;
        };

        let own_binding = if let Some(pseudo) = pseudo {
            find_or_create_own_pseudo_binding(tree, owner, pseudo, span)?
        } else {
            if tree.names.name(name) == "arguments"
                && access == IdentAccess::Delete
                && matches!(
                    tree.func(owner).kind,
                    FunctionKind::Ordinary | FunctionKind::Method
                )
            {
                return Ok((HirOp::False, None));
            }
            if matches!(tree.func(owner).kind, FunctionKind::Eval(_)) {
                None
            } else if terminal_scope_kind
                == crate::engine::compiler::model::scope::ScopeKind::Parameter
            {
                find_or_create_parameter_special_binding(tree, owner, name, span)?
            } else {
                find_or_create_own_binding(tree, owner, ScopeId(0), name, span)?
            }
        };
        if let Some(binding) = own_binding {
            return resolved_binding_op(
                tree,
                owner,
                function_id,
                binding,
                access,
                name,
                val,
                env,
                pseudo.is_some(),
            );
        }

        let Some(parent) = tree.func(owner).parent else {
            break;
        };
        owner = parent.function;
        scope = parent.definition_scope;
    }

    if pseudo.is_some() {
        return Err(Error::internal(
            "pseudo binding escaped every authenticated function owner",
        ));
    }
    let slot = capture_global_path(tree, function_id, name)?;
    let has_eval = function_or_ancestor_has_direct_eval(tree, function_id);
    let target = Some(ResolvedIdentTarget::global(slot));
    let op = match access {
        IdentAccess::Get => HirOp::GetGlobal {
            slot,
            or_undef: false,
        },
        IdentAccess::GetOrUndefined => HirOp::GetGlobal {
            slot,
            or_undef: true,
        },
        IdentAccess::Delete => HirOp::DeleteGlobal(slot),
        IdentAccess::Put => HirOp::PutGlobal {
            slot,
            val,
            define: false,
        },
        IdentAccess::PrepareRef if has_eval => HirOp::GlobalRef(slot),
        IdentAccess::PrepareRef => HirOp::Undefined,
        IdentAccess::PutPreparedRef if has_eval => {
            let js_name = tree.names.js_string(name)?;
            let name_const = ensure_string_constant(tree.func_mut(function_id), js_name)?;
            HirOp::PutRef {
                env,
                name: name_const,
                val,
            }
        }
        IdentAccess::PutPreparedRef => HirOp::PutGlobal {
            slot,
            val,
            define: false,
        },
        IdentAccess::Initialize => {
            return Err(Error::internal(
                "lexical initializer did not resolve to its owning local",
            ));
        }
        IdentAccess::InitializeDerivedThis => {
            return Err(Error::internal(
                "derived this initializer escaped its authenticated binding",
            ));
        }
        IdentAccess::AnnexBPut => {
            return Err(Error::internal(
                "Annex B write escaped its dedicated resolver path",
            ));
        }
    };
    Ok((op, target))
}

fn resolve_import_meta(tree: &mut HirTree, consuming_function: FunctionId) -> Result<HirOp, Error> {
    let binding = tree
        .module
        .as_ref()
        .ok_or_else(|| Error::internal("import.meta escaped module compilation"))?
        .bindings
        .iter()
        .enumerate()
        .find_map(|(index, binding)| {
            binding
                .is_import_meta
                .then_some(module::ModuleBindingId(index))
        })
        .ok_or_else(|| Error::internal("import.meta has no hidden module binding"))?;
    let name = tree
        .names
        .lookup(module::MODULE_IMPORT_META_BINDING_NAME)
        .ok_or_else(|| Error::internal("import.meta binding name was not interned"))?;
    resolved_binding_op(
        tree,
        0,
        consuming_function,
        ResolvedBinding {
            storage: BindingStorage::Module(binding),
            kind: BindingKind::Lexical { is_const: true },
        },
        IdentAccess::Get,
        name,
        VReg::NONE,
        VReg::NONE,
        false,
    )
    .map(|(op, _)| op)
}

fn function_or_ancestor_has_direct_eval(tree: &HirTree, mut function_id: FunctionId) -> bool {
    loop {
        let f = tree.func(function_id);
        if f.has_direct_eval {
            return true;
        }
        let Some(parent) = f.parent else {
            return false;
        };
        function_id = parent.function;
    }
}

#[allow(clippy::too_many_arguments)]
fn resolved_binding_op(
    tree: &mut HirTree,
    defining_function: FunctionId,
    consuming_function: FunctionId,
    binding: ResolvedBinding,
    access: IdentAccess,
    name: NameId,
    val: VReg,
    env: VReg,
    is_pseudo: bool,
) -> Result<(HirOp, Option<ResolvedIdentTarget>), Error> {
    if binding.storage == BindingStorage::Global {
        return global_declaration_op(
            tree,
            consuming_function,
            binding.kind,
            access,
            name,
            val,
            env,
        );
    }
    if let BindingStorage::Module(binding_id) = binding.storage
        && defining_function == consuming_function
    {
        let slot = module_binding_closure_index(tree, binding_id)?;
        let import_lexical_collision = tree
            .module
            .as_ref()
            .and_then(|m| m.binding(binding_id).ok())
            .is_some_and(|b| {
                b.import.is_some()
                    && matches!(
                        b.declaration,
                        Some(module::ModuleDeclarationOrigin::Lexical { .. })
                    )
            });
        let HirTree {
            functions, names, ..
        } = tree;
        let func = functions[consuming_function]
            .as_deref_mut()
            .expect("function present");
        let op = module_binding_op(
            func,
            names,
            slot,
            binding.kind,
            access,
            name,
            val,
            import_lexical_collision,
        )?;
        let init_allowed =
            import_lexical_collision || matches!(binding.kind, BindingKind::Lexical { .. });
        let target = CompactBindingKind::from_binding_kind(binding.kind)
            .map(|k| ResolvedIdentTarget::module_local(slot, k, init_allowed));
        return Ok((op, target));
    }
    if defining_function == consuming_function {
        let HirTree {
            functions, names, ..
        } = tree;
        let func = functions[consuming_function]
            .as_deref_mut()
            .expect("function present");
        let op = binding_op(func, names, binding, access, name, val)?;
        let target = if is_pseudo {
            match binding.storage {
                BindingStorage::Local(local) => Some(ResolvedIdentTarget::pseudo_local(
                    local,
                    matches!(binding.kind, BindingKind::Lexical { is_const: false }),
                )),
                _ => None,
            }
        } else {
            match binding.storage {
                BindingStorage::Argument(arg) => Some(ResolvedIdentTarget::arg(arg)),
                BindingStorage::Local(local) => CompactBindingKind::from_binding_kind(binding.kind)
                    .map(|k| ResolvedIdentTarget::local(local, k)),
                BindingStorage::Module(_) | BindingStorage::Global => None,
            }
        };
        return Ok((op, target));
    }
    let (slot, kind) = capture_binding_path(
        tree,
        defining_function,
        consuming_function,
        binding,
        name,
        false,
        false,
    )?;
    let HirTree {
        functions, names, ..
    } = tree;
    let func = functions[consuming_function]
        .as_deref_mut()
        .expect("function present");
    let op = closure_binding_op(func, names, slot, kind, access, name, val)?;
    let target = if is_pseudo {
        Some(ResolvedIdentTarget::pseudo_capture(
            slot,
            matches!(kind, BindingKind::Lexical { is_const: false }),
        ))
    } else {
        CompactBindingKind::from_binding_kind(kind).map(|k| ResolvedIdentTarget::capture(slot, k))
    };
    Ok((op, target))
}

fn module_binding_closure_index(
    tree: &HirTree,
    binding: module::ModuleBindingId,
) -> Result<u16, Error> {
    tree.module
        .as_ref()
        .ok_or_else(|| Error::internal("module binding has no module record"))?
        .binding(binding)?
        .closure_index
        .ok_or_else(|| Error::internal("module binding closure was not seeded"))
}

fn binding_storage_is_module_import_view(
    tree: &HirTree,
    storage: BindingStorage,
) -> Result<bool, Error> {
    let BindingStorage::Module(binding) = storage else {
        return Ok(false);
    };
    let index = module_binding_closure_index(tree, binding)?;
    let kind = tree
        .func(0)
        .closure_variables
        .get(usize::from(index))
        .map(|d| d.kind)
        .ok_or_else(|| Error::internal("module binding descriptor is missing"))?;
    Ok(kind == ClosureVariableKind::ModuleImportView)
}

#[allow(clippy::too_many_arguments)]
fn module_binding_op(
    function: &mut HirFunction,
    names: &mut NameTable,
    slot: u16,
    kind: BindingKind,
    access: IdentAccess,
    name: NameId,
    val: VReg,
    import_lexical_collision: bool,
) -> Result<HirOp, Error> {
    if access == IdentAccess::Initialize {
        if import_lexical_collision || matches!(kind, BindingKind::Lexical { .. }) {
            return Ok(HirOp::InitCapture { slot, val });
        }
        return Err(Error::internal(
            "ordinary module binding used lexical initialization",
        ));
    }
    closure_binding_op(function, names, slot, kind, access, name, val)
}

fn global_declaration_op(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    kind: BindingKind,
    access: IdentAccess,
    name: NameId,
    val: VReg,
    env: VReg,
) -> Result<(HirOp, Option<ResolvedIdentTarget>), Error> {
    let binding_is_lexical = match kind {
        BindingKind::Normal => false,
        BindingKind::Lexical { .. } => true,
        _ => {
            return Err(Error::internal(
                "unexpected binding kind reached global declaration resolution",
            ));
        }
    };
    let descriptor_is_lexical =
        binding_is_lexical && !tree.func(0).first_global_declaration_is_normal(name);
    let slot =
        capture_global_declaration_path(tree, consuming_function, name, descriptor_is_lexical)?;
    let target = Some(ResolvedIdentTarget::global_decl(slot, binding_is_lexical));
    let op = match access {
        IdentAccess::Get => HirOp::GetGlobal {
            slot,
            or_undef: false,
        },
        IdentAccess::GetOrUndefined => HirOp::GetGlobal {
            slot,
            or_undef: true,
        },
        IdentAccess::Delete => HirOp::DeleteGlobal(slot),
        IdentAccess::Initialize if binding_is_lexical => HirOp::PutGlobal {
            slot,
            val,
            define: true,
        },
        IdentAccess::Initialize => {
            return Err(Error::internal(
                "ordinary global declaration used lexical initialization",
            ));
        }
        IdentAccess::InitializeDerivedThis => {
            return Err(Error::internal(
                "derived this initializer resolved to a global binding",
            ));
        }
        IdentAccess::Put => HirOp::PutGlobal {
            slot,
            val,
            define: false,
        },
        IdentAccess::PrepareRef => {
            if function_or_ancestor_has_direct_eval(tree, consuming_function) {
                HirOp::GlobalRef(slot)
            } else {
                HirOp::Undefined
            }
        }
        IdentAccess::PutPreparedRef => {
            if function_or_ancestor_has_direct_eval(tree, consuming_function) {
                let js_name = tree.names.js_string(name)?;
                let name_const =
                    ensure_string_constant(tree.func_mut(consuming_function), js_name)?;
                HirOp::PutRef {
                    env,
                    name: name_const,
                    val,
                }
            } else {
                HirOp::PutGlobal {
                    slot,
                    val,
                    define: false,
                }
            }
        }
        IdentAccess::AnnexBPut => {
            return Err(Error::internal(
                "Annex B write reached declaration-bound global resolution",
            ));
        }
    };
    Ok((op, target))
}

fn capture_global_declaration_path(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    name: NameId,
    is_lexical: bool,
) -> Result<u16, Error> {
    let path = take_ancestor_path(tree, consuming_function, None)?;

    let (root_index, root_descriptor) = tree
        .func(0)
        .first_global_declaration_of(name, is_lexical)
        .and_then(|d| d.closure_index)
        .and_then(|index| {
            tree.func(0)
                .closure_variables
                .get(usize::from(index))
                .copied()
                .map(|descriptor| (index, descriptor))
        })
        .ok_or_else(|| Error::internal("global declaration closure was not seeded"))?;
    let mut source = ClosureSource::ParentGlobal(root_index);
    let mut final_index = Some(root_index);
    for &function_id in path.iter().skip(1) {
        let js_name = tree.names.js_string(name)?;
        let name_index = ensure_string_constant(tree.func_mut(function_id), js_name)?;
        let descriptor = ClosureVariable {
            source,
            name: ClosureVariableName::Constant(name_index),
            is_lexical: root_descriptor.is_lexical,
            is_const: root_descriptor.is_const,
            kind: root_descriptor.kind,
        };
        let index = ensure_closure_variable(tree.func_mut(function_id), descriptor)?;
        source = ClosureSource::ParentGlobal(index);
        final_index = Some(index);
    }
    tree.path_scratch = path;
    final_index.ok_or_else(|| Error::internal("global declaration closure path was empty"))
}

fn capture_global_path(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    name: NameId,
) -> Result<u16, Error> {
    let path = take_ancestor_path(tree, consuming_function, None)?;

    let mut source = ClosureSource::Global;
    let mut final_index = None;
    for &function_id in &path {
        let js_name = tree.names.js_string(name)?;
        let name_index = ensure_string_constant(tree.func_mut(function_id), js_name)?;
        let descriptor = ClosureVariable {
            source,
            name: ClosureVariableName::Constant(name_index),
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        };
        let index = ensure_closure_variable(tree.func_mut(function_id), descriptor)?;
        source = ClosureSource::ParentGlobal(index);
        final_index = Some(index);
    }
    tree.path_scratch = path;
    final_index.ok_or_else(|| Error::internal("global closure path was empty"))
}

pub(super) fn ensure_string_constant(
    function: &mut HirFunction,
    name: JsString,
) -> Result<u32, Error> {
    if let Some(&index) = function
        .string_constants
        .as_deref()
        .and_then(|map| map.get(&name))
    {
        return Ok(index);
    }
    function.append_constant(HirConstant::Primitive(Value::String(name)))
}

fn find_or_create_parameter_special_binding(
    tree: &mut HirTree,
    function_id: FunctionId,
    name: NameId,
    span: Span,
) -> Result<Option<ResolvedBinding>, Error> {
    let function = tree.func(function_id);
    let arguments = tree.names.name(name) == "arguments"
        && matches!(function.kind, FunctionKind::Ordinary | FunctionKind::Method)
        && !function.parameters.contains(&Some(name));
    let private_name = function.private_name_binding && function.function_name == Some(name);
    if arguments {
        find_or_create_own_binding(tree, function_id, ScopeId(0), name, span)
    } else if private_name {
        find_or_create_private_function_name_binding(tree, function_id, name, span)
    } else {
        Ok(None)
    }
}

fn find_or_create_private_function_name_binding(
    tree: &mut HirTree,
    function_id: FunctionId,
    name: NameId,
    span: Span,
) -> Result<Option<ResolvedBinding>, Error> {
    let function = tree.func(function_id);
    if !function.private_name_binding || function.function_name != Some(name) {
        return Ok(None);
    }
    if let Some(index) = function.function_name_local {
        let kind = BindingKind::FunctionName {
            is_const: function.strict,
        };
        if function
            .bindings
            .iter()
            .any(|b| b.name == name && b.storage == BindingStorage::Local(index) && b.kind == kind)
        {
            return Ok(Some(ResolvedBinding {
                storage: BindingStorage::Local(index),
                kind,
            }));
        }
        return Err(Error::internal(
            "function-name local is missing its private binding",
        ));
    }

    let function = tree.func_mut(function_id);
    if function.locals.len() >= MAX_LOCAL_VARIABLES {
        return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span));
    }
    let index = u16::try_from(function.locals.len())
        .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
    let kind = BindingKind::FunctionName {
        is_const: function.strict,
    };
    let root = function.var_scope;
    let insertion = function.scopes[root.index()]
        .bindings
        .iter()
        .position(|b| function.bindings[b.0].name == name)
        .unwrap_or(function.scopes[root.index()].bindings.len());
    function.locals.push(name);
    function.function_name_local = Some(index);
    let binding = function.add_binding(root, root, name, BindingStorage::Local(index), kind, None);
    let appended = function.scopes[root.index()]
        .bindings
        .pop()
        .ok_or_else(|| Error::internal("function-name binding was not appended"))?;
    if appended != binding {
        return Err(Error::internal(
            "function-name binding append order is malformed",
        ));
    }
    function.scopes[root.index()]
        .bindings
        .insert(insertion, binding);
    function.rebuild_scope_name_index(root);
    Ok(Some(ResolvedBinding {
        storage: BindingStorage::Local(index),
        kind,
    }))
}

pub(super) fn find_or_create_own_binding(
    tree: &mut HirTree,
    function_id: FunctionId,
    start_scope: ScopeId,
    name: NameId,
    span: Span,
) -> Result<Option<ResolvedBinding>, Error> {
    let is_arguments = tree.names.name(name) == "arguments";
    let function = tree.func(function_id);
    if start_scope.index() >= function.scopes.len() {
        return Err(Error::internal("identifier use scope is out of bounds"));
    }
    if let Some(binding) = function.binding_from_scope(start_scope, name) {
        return Ok(Some(binding));
    }
    if is_arguments && function.arguments_forbidden {
        return Ok(None);
    }
    if is_arguments && matches!(function.kind, FunctionKind::Ordinary | FunctionKind::Method) {
        let function = tree.func_mut(function_id);
        if function.arguments_local.is_some() {
            return Err(Error::internal(
                "implicit arguments local is missing its root binding",
            ));
        }
        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(
                Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
            );
        }
        let index = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.arguments_local = Some(index);
        let var_scope = function.var_scope;
        function.add_binding(
            var_scope,
            var_scope,
            name,
            BindingStorage::Local(index),
            BindingKind::Normal,
            None,
        );
        return Ok(Some(ResolvedBinding {
            storage: BindingStorage::Local(index),
            kind: BindingKind::Normal,
        }));
    }
    find_or_create_private_function_name_binding(tree, function_id, name, span)
}

fn binding_op(
    function: &mut HirFunction,
    names: &mut NameTable,
    binding: ResolvedBinding,
    access: IdentAccess,
    name: NameId,
    val: VReg,
) -> Result<HirOp, Error> {
    match (binding.storage, binding.kind, access) {
        (BindingStorage::Module(_) | BindingStorage::Global, _, _) => Err(Error::internal(
            "non-frame binding reached local binding op selection",
        )),
        (
            _,
            BindingKind::PrivateField { .. }
            | BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateSetter { .. }
            | BindingKind::PrivateGetterSetter { .. },
            _,
        ) => Err(Error::internal(
            "private binding reached ordinary identifier op selection",
        )),
        (BindingStorage::Argument(arg), _, IdentAccess::Get | IdentAccess::GetOrUndefined) => {
            Ok(HirOp::GetArg(arg))
        }
        (BindingStorage::Argument(_) | BindingStorage::Local(_), _, IdentAccess::Delete) => {
            Ok(HirOp::False)
        }
        (
            BindingStorage::Argument(_),
            _,
            IdentAccess::Initialize | IdentAccess::InitializeDerivedThis,
        ) => Err(Error::internal(
            "lexical initializer resolved to an argument binding",
        )),
        (BindingStorage::Argument(arg), _, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
            Ok(HirOp::PutArg { arg, val })
        }
        (
            BindingStorage::Local(local),
            BindingKind::Normal | BindingKind::FunctionName { .. },
            IdentAccess::Get | IdentAccess::GetOrUndefined,
        ) => Ok(HirOp::GetLocal {
            local,
            check: false,
        }),
        (
            BindingStorage::Local(local),
            BindingKind::Lexical { .. },
            IdentAccess::Get | IdentAccess::GetOrUndefined,
        ) => Ok(HirOp::GetLocal { local, check: true }),
        (BindingStorage::Local(local), BindingKind::Lexical { .. }, IdentAccess::Initialize) => {
            Ok(HirOp::InitLocal { local, val })
        }
        (
            BindingStorage::Local(local),
            BindingKind::Lexical { is_const: false },
            IdentAccess::InitializeDerivedThis,
        ) => Ok(HirOp::InitDerivedLocal { local, val }),
        (
            BindingStorage::Local(_),
            BindingKind::Normal
            | BindingKind::FunctionName { .. }
            | BindingKind::Lexical { is_const: true },
            IdentAccess::InitializeDerivedThis,
        ) => Err(Error::internal(
            "derived this initializer resolved to a non-mutable lexical local",
        )),
        (
            BindingStorage::Local(_),
            BindingKind::Normal | BindingKind::FunctionName { .. },
            IdentAccess::Initialize,
        ) => Err(Error::internal(
            "lexical initializer resolved to an ordinary local",
        )),
        (
            BindingStorage::Local(local),
            BindingKind::Normal,
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => Ok(HirOp::PutLocal {
            local,
            val,
            check: false,
        }),
        (
            BindingStorage::Local(local),
            BindingKind::Lexical { is_const: false },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => Ok(HirOp::PutLocal {
            local,
            val,
            check: true,
        }),
        (
            BindingStorage::Local(_),
            BindingKind::Lexical { is_const: true },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => {
            let name_const = ensure_string_constant(function, names.js_string(name)?)?;
            Ok(HirOp::ThrowConstAssign(name_const))
        }
        (
            BindingStorage::Local(_),
            BindingKind::FunctionName { is_const },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => function_name_write_op(function, names, name, is_const),
        (_, _, IdentAccess::PrepareRef) => Ok(HirOp::Undefined),
        (_, _, IdentAccess::AnnexBPut) => Err(Error::internal(
            "Annex B write reached ordinary binding op selection",
        )),
    }
}

fn closure_binding_op(
    function: &mut HirFunction,
    names: &mut NameTable,
    slot: u16,
    kind: BindingKind,
    access: IdentAccess,
    name: NameId,
    val: VReg,
) -> Result<HirOp, Error> {
    match (kind, access) {
        (
            BindingKind::PrivateField { .. }
            | BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateSetter { .. }
            | BindingKind::PrivateGetterSetter { .. },
            _,
        ) => Err(Error::internal(
            "private binding reached ordinary identifier closure selection",
        )),
        (
            BindingKind::Normal | BindingKind::FunctionName { .. },
            IdentAccess::Get | IdentAccess::GetOrUndefined,
        ) => Ok(HirOp::GetCapture { slot, check: false }),
        (BindingKind::Lexical { .. }, IdentAccess::Get | IdentAccess::GetOrUndefined) => {
            Ok(HirOp::GetCapture { slot, check: true })
        }
        (_, IdentAccess::Delete) => Ok(HirOp::False),
        (_, IdentAccess::Initialize) => Err(Error::internal(
            "lexical initializer crossed a function boundary",
        )),
        (BindingKind::Lexical { is_const: false }, IdentAccess::InitializeDerivedThis) => {
            Ok(HirOp::InitDerivedCapture { slot, val })
        }
        (_, IdentAccess::InitializeDerivedThis) => Err(Error::internal(
            "derived this initializer crossed a non-mutable lexical binding",
        )),
        (BindingKind::Normal, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
            Ok(HirOp::PutCapture {
                slot,
                val,
                check: false,
            })
        }
        (
            BindingKind::Lexical { is_const: false },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => Ok(HirOp::PutCapture {
            slot,
            val,
            check: true,
        }),
        (
            BindingKind::Lexical { is_const: true },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => {
            let name_const = ensure_string_constant(function, names.js_string(name)?)?;
            Ok(HirOp::ThrowConstAssign(name_const))
        }
        (
            BindingKind::FunctionName { is_const },
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => function_name_write_op(function, names, name, is_const),
        (_, IdentAccess::PrepareRef) => Ok(HirOp::Undefined),
        (_, IdentAccess::AnnexBPut) => {
            Err(Error::internal("Annex B write crossed a function boundary"))
        }
    }
}

fn function_name_write_op(
    function: &mut HirFunction,
    names: &mut NameTable,
    name: NameId,
    is_const: bool,
) -> Result<HirOp, Error> {
    if is_const {
        let name_const = ensure_string_constant(function, names.js_string(name)?)?;
        return Ok(HirOp::ThrowConstAssign(name_const));
    }
    Ok(HirOp::Nop)
}

const fn closure_kind(kind: BindingKind) -> ClosureVariableKind {
    match kind {
        BindingKind::Normal | BindingKind::Lexical { .. } => ClosureVariableKind::Normal,
        BindingKind::FunctionName { .. } => ClosureVariableKind::FunctionName,
        BindingKind::PrivateField { .. } => ClosureVariableKind::PrivateField,
        BindingKind::PrivateMethod { .. } => ClosureVariableKind::PrivateMethod,
        BindingKind::PrivateGetter { .. } => ClosureVariableKind::PrivateGetter,
        BindingKind::PrivateSetter { .. } => ClosureVariableKind::PrivateSetter,
        BindingKind::PrivateGetterSetter { .. } => ClosureVariableKind::PrivateGetterSetter,
    }
}

fn take_ancestor_path(
    tree: &mut HirTree,
    function: FunctionId,
    until: Option<FunctionId>,
) -> Result<Vec<FunctionId>, Error> {
    let mut path = std::mem::take(&mut tree.path_scratch);
    path.clear();
    let mut cursor = function;
    while Some(cursor) != until {
        path.push(cursor);
        match tree.func(cursor).parent {
            Some(parent) => cursor = parent.function,
            None if until.is_none() => break,
            None => return Err(Error::internal("closure binding owner is not an ancestor")),
        }
    }
    path.reverse();
    Ok(path)
}

pub(super) fn capture_binding_path(
    tree: &mut HirTree,
    defining_function: FunctionId,
    consuming_function: FunctionId,
    binding: ResolvedBinding,
    name: NameId,
    retain_name: bool,
    erase_function_name: bool,
) -> Result<(u16, BindingKind), Error> {
    let module_import_view = binding_storage_is_module_import_view(tree, binding.storage)?;
    let path = take_ancestor_path(tree, consuming_function, Some(defining_function))?;

    let may_lose_function_name = matches!(binding.kind, BindingKind::FunctionName { .. })
        && matches!(tree.func(defining_function).kind, FunctionKind::Ordinary);
    let original_kind = binding.kind;
    let requested_kind = if erase_function_name && may_lose_function_name {
        BindingKind::Normal
    } else {
        original_kind
    };
    let mut source = match binding.storage {
        BindingStorage::Argument(index) => ClosureSource::ParentArgument(index),
        BindingStorage::Local(index) => ClosureSource::ParentLocal(index),
        BindingStorage::Module(binding) => {
            ClosureSource::ParentClosure(module_binding_closure_index(tree, binding)?)
        }
        BindingStorage::Global => {
            return Err(Error::internal(
                "global binding reached local closure capture",
            ));
        }
    };
    let mut final_index = None;
    let mut final_kind = None;
    for &function_id in &path {
        let needs_name = retain_name
            || matches!(
                original_kind,
                BindingKind::Lexical { .. }
                    | BindingKind::FunctionName { .. }
                    | BindingKind::PrivateField { .. }
                    | BindingKind::PrivateMethod { .. }
                    | BindingKind::PrivateGetter { .. }
                    | BindingKind::PrivateSetter { .. }
                    | BindingKind::PrivateGetterSetter { .. }
            );
        let descriptor_name = if needs_name {
            let js_name = tree.names.js_string(name)?;
            ClosureVariableName::Constant(ensure_string_constant(
                tree.func_mut(function_id),
                js_name,
            )?)
        } else {
            ClosureVariableName::None
        };
        let descriptor = ClosureVariable {
            source,
            name: descriptor_name,
            is_lexical: matches!(
                requested_kind,
                BindingKind::Lexical { .. }
                    | BindingKind::PrivateField { .. }
                    | BindingKind::PrivateMethod { .. }
                    | BindingKind::PrivateGetter { .. }
                    | BindingKind::PrivateSetter { .. }
                    | BindingKind::PrivateGetterSetter { .. }
            ),
            is_const: matches!(
                requested_kind,
                BindingKind::Lexical { is_const: true }
                    | BindingKind::FunctionName { is_const: true }
                    | BindingKind::PrivateField { .. }
                    | BindingKind::PrivateMethod { .. }
                    | BindingKind::PrivateGetter { .. }
                    | BindingKind::PrivateSetter { .. }
                    | BindingKind::PrivateGetterSetter { .. }
            ),
            kind: if module_import_view {
                ClosureVariableKind::ModuleImportView
            } else {
                closure_kind(requested_kind)
            },
        };
        let (index, actual_kind) = ensure_captured_closure_variable(
            tree.func_mut(function_id),
            descriptor,
            requested_kind,
        )?;
        source = ClosureSource::ParentClosure(index);
        final_index = Some(index);
        final_kind = Some(actual_kind);
    }
    tree.path_scratch = path;
    final_index
        .zip(final_kind)
        .ok_or_else(|| Error::internal("closure path did not cross a function boundary"))
}

fn ensure_captured_closure_variable(
    function: &mut HirFunction,
    descriptor: ClosureVariable,
    requested_kind: BindingKind,
) -> Result<(u16, BindingKind), Error> {
    let found = match ClosureKey::of(&descriptor) {
        ClosureKey::Named(..) => function
            .closure_variables
            .iter()
            .position(|c| c.source == descriptor.source),
        key => find_closure_variable(function, key),
    };
    if let Some(index) = found {
        let candidate = &mut function.closure_variables[index];
        let actual_kind = binding_kind_from_closure_descriptor(*candidate)?;
        let function_name_erasure = matches!(
            (actual_kind, requested_kind),
            (BindingKind::FunctionName { .. }, BindingKind::Normal)
                | (BindingKind::Normal, BindingKind::FunctionName { .. })
        );
        if !binding_kinds_compatible(actual_kind, requested_kind) && !function_name_erasure {
            return Err(Error::internal(
                "closure storage source has conflicting binding metadata",
            ));
        }
        match (candidate.name, descriptor.name) {
            (ClosureVariableName::None, ClosureVariableName::Constant(_)) => {
                candidate.name = descriptor.name;
                if matches!(ClosureKey::of(candidate), ClosureKey::Named(..)) {
                    rebuild_closure_index(function);
                }
            }
            (ClosureVariableName::Constant(left), ClosureVariableName::Constant(right))
                if left != right =>
            {
                return Err(Error::internal(
                    "closure storage source has conflicting binding names",
                ));
            }
            _ => {}
        }
        let index = u16::try_from(index)
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"))?;
        return Ok((index, actual_kind));
    }
    let index = push_closure_variable(function, descriptor)?;
    Ok((index, requested_kind))
}

fn binding_kind_from_closure_descriptor(descriptor: ClosureVariable) -> Result<BindingKind, Error> {
    binding_kind_from_closure_flags(descriptor.kind, descriptor.is_lexical, descriptor.is_const)
        .ok_or_else(|| {
            Error::internal("captured closure descriptor has inconsistent binding metadata")
        })
}

pub(super) fn ensure_closure_variable(
    function: &mut HirFunction,
    descriptor: ClosureVariable,
) -> Result<u16, Error> {
    if let Some(index) = find_closure_variable(function, ClosureKey::of(&descriptor)) {
        if function.closure_variables[index] != descriptor {
            return Err(Error::internal(
                "closure storage source has conflicting binding metadata",
            ));
        }
        return u16::try_from(index)
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"));
    }
    push_closure_variable(function, descriptor)
}

pub(super) fn push_closure_variable(
    function: &mut HirFunction,
    descriptor: ClosureVariable,
) -> Result<u16, Error> {
    if function.closure_variables.len() >= MAX_LOCAL_VARIABLES {
        return Err(Error::new(
            ErrorKind::JsInternal,
            "too many closure variables",
        ));
    }
    let index = u16::try_from(function.closure_variables.len())
        .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"))?;
    function.closure_variables.push(descriptor);
    match &mut function.closure_index {
        Some(closure_index) => {
            closure_index
                .entry(ClosureKey::of(&descriptor))
                .or_insert(index);
        }
        None => rebuild_closure_index(function),
    }
    Ok(index)
}

fn find_closure_variable(function: &HirFunction, key: ClosureKey) -> Option<usize> {
    let Some(closure_index) = &function.closure_index else {
        return function
            .closure_variables
            .iter()
            .position(|c| ClosureKey::of(c) == key);
    };
    let index = usize::from(*closure_index.get(&key)?);
    function
        .closure_variables
        .get(index)
        .is_some_and(|c| ClosureKey::of(c) == key)
        .then_some(index)
}

fn rebuild_closure_index(function: &mut HirFunction) {
    if function.closure_variables.len() <= 8 {
        function.closure_index = None;
        return;
    }
    let closure_index = function.closure_index.get_or_insert_with(Box::default);
    closure_index.clear();
    for (index, variable) in function.closure_variables.iter().enumerate() {
        closure_index
            .entry(ClosureKey::of(variable))
            .or_insert(index as u16);
    }
}
